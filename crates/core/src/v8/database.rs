//! `env.db`: the global `env` of a prefix prepared with a database, and its
//! functions. Each call is a query to the database, a batch too. It runs on the
//! customer's thread: inside the call if nobody else has the database, else in a
//! turn of its own once it is its turn.
//!
//! No customer code may run while the database is held: it could wait for
//! itself. So parameters are read before, promises settle after, and the
//! arrays and objects of a result are only built in ways that call no setter.

use std::cell::Cell;
use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::database::{
    Interrupt, Place, Query, QueryCounters, QueryError, QueryLimits, QueryRows, RowsRefused,
    RunEnd, SqlValue, Statement, Work,
};
use crate::errors::{DbOutcomeUnknown, FailureOutput, RunError};
use crate::types::{HostGlobalDef, DEFAULT_WALL_TIME_MS};
use crate::v8::globals::{data_global_value, define_global};
use crate::v8::isolate::TerminationReason;
use crate::v8::isolate::{free_memory, with_short_isolate};
use crate::v8::runloop::{
    finish_turn, BudgetEpoch, RunFacts, RunPhase, RunState, ScanOutcome, TurnGuard,
};
use crate::v8::runtable::{
    attributed_token_and_state, install_cped_rider, slot_table, RunCallState, RunTable,
};
use crate::v8::ReasonCell;

const ENV: &str = "env";
const DB: &str = "db";

/// The largest integer a JavaScript number holds exactly.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

const ERR_QUERY: &str = "ERR_DB_QUERY";
const ERR_BLOCKED: &str = "ERR_DB_BLOCKED";
const ERR_INT_PRECISION: &str = "ERR_DB_INT_PRECISION";
const ERR_TOO_LARGE: &str = "ERR_DB_RESULT_TOO_LARGE";
const ERR_TRANSACTION: &str = "ERR_DB_TRANSACTION_UNSUPPORTED";

const NO_MEMORY: &str = "a value does not fit into memory";

/// About what one waiting query takes outside the isolate, in bytes.
const WAITING_SIZE: usize = 512;

/// The most that the SQL of a batch may have in all, in bytes. Each statement
/// and each value counts with what it takes besides its text.
const BATCH_TEXTS: usize = 16 << 20;
const STATEMENT_SIZE: usize = 256;
const VALUE_SIZE: usize = 96;

/// About what a result takes besides its rows and names.
const RESULT_SIZE: u64 = 1024;

/// A result up to this size is not measured against the free memory.
const SMALL_RESULT: u64 = 64 << 10;
/// The largest result of a sandbox without a memory limit.
const UNCAPPED_RESULT: u64 = 64 << 20;

fn reserved(what: &str) -> RunError {
    RunError::ReservedName(format!(
        "global 'env' {what}: with a database, the runtime puts 'db' into it"
    ))
}

/// Refuses a host global `env` that `db` cannot be put into. Reads the value of
/// a data global in an isolate of its own, with the prefix's memory cap; without
/// one it makes no isolate.
pub(crate) fn check_env_global(
    globals: &[HostGlobalDef],
    hard_memory_mb: u32,
    brand_key: &str,
) -> Result<(), RunError> {
    for def in globals {
        match def {
            HostGlobalDef::Data { name, blob, .. } if name == ENV => {
                with_short_isolate(hard_memory_mb, brand_key, |scope| {
                    let env = data_global_value(scope, name, blob)?;
                    env_object(scope, env).map(|_| ())
                })?;
            }
            HostGlobalDef::Bridge { name, .. }
            | HostGlobalDef::StringExpr { name, .. }
            | HostGlobalDef::Shim { name, .. }
                if name == ENV =>
            {
                return Err(reserved("must be a plain data object"));
            }
            _ => {}
        }
    }
    Ok(())
}

/// The host's `env` as an object without a `db`, or why it cannot be used.
fn env_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    env: v8::Local<'s, v8::Value>,
) -> Result<v8::Local<'s, v8::Object>, RunError> {
    let plain = v8::Object::new(scope).get_prototype(scope);
    // Arrays, maps and host types such as `Request` have another prototype.
    let env = v8::Local::<v8::Object>::try_from(env)
        .ok()
        .filter(|env| env.get_prototype(scope) == plain)
        .ok_or_else(|| reserved("must be a plain data object"))?;
    let has_db = key(scope, DB)
        .and_then(|db| env.has_own_property(scope, db))
        .ok_or_else(install_failed)?;
    if has_db {
        return Err(reserved("has its own 'db'"));
    }
    Ok(env)
}

fn install_failed() -> RunError {
    RunError::Internal("failed to install env.db".to_string())
}

/// Puts `db` into the host's `env`, or into a new one. Only for a context no
/// customer code has run in.
pub(super) fn install_env_db(
    scope: &mut v8::PinScope,
    globals: &[HostGlobalDef],
) -> Result<(), RunError> {
    let failed = install_failed;
    let hosts = globals
        .iter()
        .any(|def| matches!(def, HostGlobalDef::Data { name, .. } if name == ENV));
    let db_key = key(scope, DB).ok_or_else(failed)?;
    let env = if hosts {
        let env_key = key(scope, ENV).ok_or_else(failed)?;
        let global = scope.get_current_context().global(scope);
        let env = global.get(scope, env_key.into()).ok_or_else(failed)?;
        env_object(scope, env)?
    } else {
        let env = v8::Object::new(scope);
        define_global(scope, ENV, env.into(), true)?;
        env
    };
    let db = v8::Object::new(scope);
    let functions = [
        ("query", v8::Function::builder(query_callback)),
        ("batch", v8::Function::builder(batch_callback)),
        ("exec", v8::Function::builder(exec_callback)),
        ("transaction", v8::Function::builder(transaction_callback)),
    ];
    for (name, function) in functions {
        let function = function
            .constructor_behavior(v8::ConstructorBehavior::Throw)
            .build(scope)
            .ok_or_else(failed)?;
        let name = key_string(scope, name).ok_or_else(failed)?;
        function.set_name(name);
        db.create_data_property(scope, name.into(), function.into())
            .ok_or_else(failed)?;
    }
    env.create_data_property(scope, db_key, db.into())
        .filter(|done| *done)
        .ok_or_else(failed)?;
    Ok(())
}

/// Other libraries offer it, so it says what to do instead.
fn transaction_callback(
    scope: &mut v8::PinScope,
    _args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return;
    };
    rv.set(resolver.get_promise(scope).into());
    let message = "env.db.transaction() is not supported: customer code cannot hold the database. \
                   Use env.db.batch(), which saves several statements together or not at all.";
    let error = db_error(scope, ERR_TRANSACTION, message, None);
    resolver.reject(scope, error);
}

impl RunEnd for ReasonCell {
    fn over(&self) -> bool {
        self.get().is_some()
    }

    fn on_end(&self, interrupt: Option<Interrupt>) {
        self.on_end(interrupt);
    }
}

/// Which function was called.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Query,
    Batch,
    Exec,
}

/// A statement as customer code gave it.
struct Given<'s> {
    sql: v8::Local<'s, v8::String>,
    params: Vec<Param<'s>>,
}

/// A run's queries that are not done.
#[derive(Default)]
pub(super) struct Queries {
    /// In the order of the calls, which the line keeps.
    open: VecDeque<Open>,
    /// How many of `open` the run waits for, once its code has ended.
    awaited: Option<usize>,
    /// The same for the end of the run, if that was counted while the result still
    /// waits.
    awaited_at_end: Option<usize>,
    /// How many of `open`, from the first on, a report has named as unknown. The
    /// end does not wait for them.
    named: usize,
}

struct Open {
    /// `None` while the query runs, and once it may not go on any more: the run
    /// is at a limit or aborted, which ends it in a moment. Until then the call
    /// stays open, so that this is always how the run ends.
    place: Option<Box<dyn Place>>,
    /// Since when it can go on.
    ready_at: Option<Instant>,
    resolver: v8::Global<v8::PromiseResolver>,
    started_ms: f64,
    step: Step,
}

enum Step {
    /// In the line. Everything customer code gave is kept in the isolate, so that
    /// it counts as its memory.
    Waiting {
        kind: Kind,
        /// From [`keep`]; nobody else has it.
        statements: v8::Global<v8::Array>,
    },
    Running,
    /// The save is on its way. The result is there, but customer code has not
    /// seen it. `None` if it could not be made.
    Saving(Option<QueryResult>),
}

/// `durationMs` is still missing.
struct QueryResult {
    /// Of a batch, the list of all.
    result: v8::Global<v8::Value>,
    metas: Vec<v8::Global<v8::Object>>,
}

impl Queries {
    /// The one that goes on first.
    fn first(&self) -> Option<usize> {
        self.open.iter().position(|query| query.place.is_some())
    }

    fn ready(&self) -> Option<(usize, Instant)> {
        let first = self.first()?;
        Some((first, self.open.get(first)?.ready_at?))
    }

    /// Whether one can go on since `at`, which nobody has noted yet.
    fn look(&mut self, at: Instant) -> bool {
        let first = self.first().and_then(|first| self.open.get_mut(first));
        let new = first.filter(|query| {
            query.ready_at.is_none() && query.place.as_ref().is_some_and(|place| place.ready())
        });
        new.is_some_and(|query| {
            query.ready_at = Some(at);
            true
        })
    }

    /// It is done.
    fn remove(&mut self, at: usize) {
        self.open.remove(at);
        for awaited in [&mut self.awaited, &mut self.awaited_at_end] {
            *awaited = awaited.map(|awaited| awaited - usize::from(at < awaited));
        }
        self.named -= usize::from(at < self.named);
    }
}

/// What nobody knows about a save of the run if it ends now.
pub(super) fn unknown_save(rs: &RunState) -> Option<DbOutcomeUnknown> {
    let table = rs.table();
    table.database.as_ref()?;
    // SAFETY: the pointer is null or valid for the rest of the turn.
    let state = unsafe { table.state_ptr(rs.token).as_ref() }?;
    let queries = state.queries.borrow();
    queries.open.iter().find_map(|query| match &query.place {
        Some(place) if matches!(query.step, Step::Saving(_)) => {
            if !place.ready() {
                return Some(DbOutcomeUnknown::OwnAtItsEnd);
            }
            matches!(place.saved(), Err(QueryError::OutcomeUnknown))
                .then_some(DbOutcomeUnknown::Own)
        }
        _ => None,
    })
}

/// The failure of a run that a limit, an abort or something else outside its
/// code ended. With an unknown save, that is what its caller has to know.
pub(super) fn name_unknown_save(rs: &RunState, failure: &mut FailureOutput) {
    if matches!(
        failure.error,
        RunError::RuntimeError(_) | RunError::HostBridge(_)
    ) {
        return;
    }
    if let Some(why) = unknown_save(rs) {
        failure.error = RunError::DbOutcomeUnknown(why);
    }
}

/// Whether the end of the run has to wait: the code has ended, but not all
/// queries it called until then are done. Those it calls later do not count.
pub(super) fn end_waits(rs: &RunState) -> bool {
    let table = rs.table();
    if table.database.is_none() {
        return false;
    }
    // SAFETY: the pointer is null or valid for the rest of the turn.
    let Some(state) = (unsafe { table.state_ptr(rs.token).as_ref() }) else {
        return false;
    };
    let mut queries = state.queries.borrow_mut();
    let open = queries.open.len();
    let waits = *queries.awaited.get_or_insert(open) > queries.named;
    if !waits {
        // Work after the result ends another time.
        queries.awaited = None;
    }
    waits
}

/// The next [`end_waits`] counts the queries open then.
pub(super) fn count_again(rs: &RunState) {
    // SAFETY: the pointer is null or valid for the rest of the turn.
    if let Some(state) = unsafe { rs.table().state_ptr(rs.token).as_ref() } {
        state.queries.borrow_mut().awaited = None;
    }
}

/// The queries open now are those the end of the run waits for.
pub(super) fn count_for_the_end(rs: &RunState) {
    // SAFETY: the pointer is null or valid for the rest of the turn.
    if let Some(state) = unsafe { rs.table().state_ptr(rs.token).as_ref() } {
        let mut queries = state.queries.borrow_mut();
        queries.awaited_at_end = Some(queries.open.len());
    }
}

/// The result is out: [`end_waits`] goes by [`count_for_the_end`].
pub(super) fn take_count_for_the_end(rs: &RunState) {
    // SAFETY: the pointer is null or valid for the rest of the turn.
    if let Some(state) = unsafe { rs.table().state_ptr(rs.token).as_ref() } {
        let mut queries = state.queries.borrow_mut();
        queries.awaited = queries.awaited_at_end.take();
    }
}

/// The time for the work after the result is over, but a body still streams: only
/// a save that is on its way stays, and the end of the run does not wait for that.
/// The isolate must be locked.
pub(super) fn drop_unsent(rs: &RunState) {
    // SAFETY: the pointer is null or valid for the rest of the turn.
    if let Some(state) = unsafe { rs.table().state_ptr(rs.token).as_ref() } {
        let mut queries = state.queries.borrow_mut();
        let saving = |query: &Open| matches!(query.step, Step::Saving(_));
        queries.open.retain(saving);
        queries.named = queries.open.len();
        queries.awaited = None;
    }
}

/// Whether the run only waits for its queries.
pub(super) fn code_ended(rs: &RunState) -> bool {
    let table = rs.table();
    // SAFETY: the pointer is null or valid for the rest of the turn.
    table.database.is_some()
        && unsafe { table.state_ptr(rs.token).as_ref() }
            .is_some_and(|state| state.queries.borrow().awaited.is_some())
}

/// Since when a query of the run can go on, if one can.
pub(super) fn ready_query(rs: &RunState) -> Option<Instant> {
    let table = rs.table();
    table.database.as_ref()?;
    // SAFETY: the pointer is null or valid for the rest of the turn.
    let state = unsafe { table.state_ptr(rs.token).as_ref() }?;
    let ready = state.queries.borrow().ready();
    ready.map(|(_, at)| at)
}

/// Notes which queries can go on. Their runs then count as touched, like one
/// whose timers changed.
pub(super) fn note_ready_queries(table: &RunTable) {
    if table.database.is_none() {
        return;
    }
    for (token, at) in table.ready_queries.take() {
        let runs = table.runs.borrow();
        let Some(state) = runs.get(&token) else {
            continue;
        };
        if state.queries.borrow_mut().look(at) {
            table.timers_touched.borrow_mut().insert(token);
        }
    }
}

/// The run is over, but its state stays until its isolate has a turn. Nobody
/// waits for it that long.
pub(super) fn leave_line(rs: &RunState) {
    // SAFETY: the pointer is null or valid until the next turn.
    if let Some(state) = unsafe { rs.table().state_ptr(rs.token).as_ref() } {
        for query in &mut state.queries.borrow_mut().open {
            query.place = None;
            query.ready_at = None;
        }
    }
}

/// One turn for the run's query that can go on.
pub(super) fn query_turn(
    isolate: &mut v8::Isolate,
    context: &v8::Global<v8::Context>,
    facts: &RunFacts<'_>,
    rs: &mut RunState,
) -> ScanOutcome {
    let in_grace = matches!(rs.phase, RunPhase::Grace(_));
    let _turn = TurnGuard::begin(facts.guard, rs);
    let _epoch = BudgetEpoch::enter(rs.active_budget());

    v8::scope!(let scope, isolate);
    let context_local = v8::Local::new(scope, context);
    let scope = &mut v8::ContextScope::new(scope, context_local);

    crate::webtypes::advance_frozen_clock(scope);
    rs.table().current_token.set(rs.token);
    install_cped_rider(scope, rs.token);

    v8::tc_scope!(let scope, scope);
    query_on(scope, rs.table(), rs.token);
    scope.perform_microtask_checkpoint();
    finish_turn(scope, facts, rs, in_grace)
}

/// Does the next step of the query that is ready.
fn query_on(scope: &mut v8::PinScope, table: &RunTable, token: u64) {
    // SAFETY: the pointer is null or valid for the rest of the turn.
    let Some(state) = (unsafe { table.state_ptr(token).as_ref() }) else {
        return;
    };
    let mut queries = state.queries.borrow_mut();
    let Some((at, _)) = queries.ready() else {
        return;
    };
    let Some(query) = queries.open.get_mut(at) else {
        return;
    };
    query.ready_at = None;
    let step = std::mem::replace(&mut query.step, Step::Running);
    match step {
        Step::Waiting { kind, statements } => {
            drop(queries);
            let kept = v8::Local::new(scope, statements);
            if let Some(statements) = recall(scope, kept) {
                run_query(scope, table, state, at, kind, statements, None);
            }
        }
        Step::Saving(result) => {
            let saved = query.place.take().map(|place| place.saved());
            let (resolver, started_ms) = (query.resolver.clone(), query.started_ms);
            queries.remove(at);
            drop(queries);
            let resolver = v8::Local::new(scope, resolver);
            match saved {
                Some(Ok(())) => resolve(scope, resolver, result, started_ms),
                Some(Err(QueryError::Failed {
                    message,
                    sqlite_code,
                    ..
                })) => {
                    let error = db_error(scope, ERR_QUERY, &message, sqlite_code);
                    resolver.reject(scope, error);
                }
                // All copies end, and this run knows why.
                Some(Err(_)) => {
                    if let Some(reason) = scope.get_slot::<Arc<ReasonCell>>() {
                        reason.replace(TerminationReason::Database(DbOutcomeUnknown::Own));
                        scope.terminate_execution();
                    }
                }
                None => {}
            }
        }
        Step::Running => return,
    }
    // Its wake can have come before this one was done.
    state.queries.borrow_mut().look(Instant::now());
}

/// `env.db.query(sql, params?)`.
fn query_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    rv: v8::ReturnValue,
) {
    call(scope, &args, rv, Kind::Query);
}

/// `env.db.batch([[sql, params?], …])`.
fn batch_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    rv: v8::ReturnValue,
) {
    call(scope, &args, rv, Kind::Batch);
}

/// `env.db.exec(sql)`.
fn exec_callback<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: v8::FunctionCallbackArguments<'s>,
    rv: v8::ReturnValue,
) {
    call(scope, &args, rv, Kind::Exec);
}

fn call<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    mut rv: v8::ReturnValue,
    kind: Kind,
) {
    let Some(table) = slot_table(scope) else {
        return;
    };
    let Some(database) = &table.database else {
        return;
    };
    let (token, state) = attributed_token_and_state(scope, table);
    // SAFETY: the pointer is null or valid for the rest of the turn.
    let Some(state) = (unsafe { state.as_ref() }) else {
        refuse_outside_a_run(scope);
        return;
    };
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return;
    };
    rv.set(resolver.get_promise(scope).into());

    let bytes = EndOfBatch(&table.batch_bytes, table.batch_bytes.get());
    let limits = database.limits();
    let read = match kind {
        Kind::Query => read_query(scope, args, limits).map_err(|why| (None, why)),
        Kind::Batch => read_batch(scope, args, limits, &table.batch_bytes),
        Kind::Exec => read_exec(scope, args, limits).map_err(|why| (None, why)),
    };
    let statements = match read {
        Ok(statements) => statements,
        Err((statement, why)) => {
            let error = match why {
                Unusable::Wrong(message) => {
                    statement_error(scope, ERR_QUERY, &message, None, statement)
                }
                Unusable::TooLarge(message, code) => {
                    statement_error(scope, ERR_QUERY, &message, Some(code), statement)
                }
                Unusable::Thrown(error) => v8::Local::new(scope, error),
                Unusable::RunEnds => return,
            };
            resolver.reject(scope, error);
            return;
        }
    };
    if statements.is_empty() {
        let none = v8::Array::new(scope, 0);
        resolver.resolve(scope, none.into());
        return;
    }
    // Nothing of customer code runs from here on until the query runs or waits,
    // so the line has the order of the calls.
    let ready = Arc::clone(&table.ready_queries);
    let place = Arc::clone(database).line_up(Arc::new(move || ready.tell(token)));
    let started_ms = crate::webtypes::wall_now_ms();
    let first = place.ready();
    let step = if first {
        Step::Running
    } else {
        let Some(kept) = keep(scope, &statements) else {
            drop(place);
            let error = db_error(scope, ERR_QUERY, NO_MEMORY, None);
            resolver.reject(scope, error);
            return;
        };
        Step::Waiting {
            kind,
            statements: v8::Global::new(scope, kept),
        }
    };
    let at = {
        let mut queries = state.queries.borrow_mut();
        queries.open.push_back(Open {
            place: Some(place),
            ready_at: None,
            resolver: v8::Global::new(scope, resolver),
            started_ms,
            step,
        });
        queries.open.len() - 1
    };
    if first {
        run_query(scope, table, state, at, kind, statements, Some(bytes));
    }
}

/// Gives back what the batch counted.
struct EndOfBatch<'a>(&'a Cell<usize>, usize);

impl Drop for EndOfBatch<'_> {
    fn drop(&mut self) {
        self.0.set(self.1);
    }
}

/// Runs the open query number `at`, whose turn it is. Without a save it is done
/// then.
fn run_query(
    scope: &mut v8::PinScope,
    table: &RunTable,
    state: &RunCallState,
    at: usize,
    kind: Kind,
    given: Vec<Given<'_>>,
    bytes: Option<EndOfBatch<'_>>,
) {
    let (place, resolver, started_ms) = {
        let mut queries = state.queries.borrow_mut();
        let Some(query) = queries.open.get_mut(at) else {
            return;
        };
        let resolver = v8::Local::new(scope, &query.resolver);
        (query.place.take(), resolver, query.started_ms)
    };
    let (Some(mut place), Some(copies), Some(reason)) = (
        place,
        table.copies.borrow().clone(),
        scope.get_slot::<Arc<ReasonCell>>().cloned(),
    ) else {
        return;
    };
    let copied: Vec<(String, Vec<Copied>)> = given
        .iter()
        .map(|Given { sql, params }| {
            let params = params.iter().map(|param| param.copy(scope)).collect();
            (sql.to_rust_string_lossy(scope), params)
        })
        .collect();
    let params: Vec<Vec<SqlValue<'_>>> = copied
        .iter()
        .map(|(_, params)| params.iter().map(Copied::borrow).collect())
        .collect();
    let statements: Vec<Statement<'_>> = copied
        .iter()
        .zip(&params)
        .map(|((sql, _), params)| Statement { sql, params })
        .collect();
    let work = match (kind, &*statements) {
        (Kind::Query, [statement]) => Work::One(*statement),
        (Kind::Exec, [text]) => Work::Exec(text.sql),
        _ => Work::Batch(&statements),
    };
    let deadline = table
        .wait_deadline
        .get()
        .unwrap_or_else(|| Instant::now() + Duration::from_millis(u64::from(DEFAULT_WALL_TIME_MS)));
    let query = Query {
        work,
        now_ms: crate::webtypes::frozen_now_ms(scope).unwrap_or_else(crate::webtypes::wall_now_ms)
            as i64,
        deadline,
        run: &*reason,
        copies: &copies,
        last_rowid: &state.last_rowid,
    };
    let mut rows = Rows {
        scope,
        results: Vec::new(),
        refused: None,
        size: Size {
            used: 0,
            limit: SMALL_RESULT,
            measured: Measured::No,
        },
    };
    let done = place.query(&query, &mut rows);
    // Settling the promise can run customer code that calls the next one.
    drop(statements);
    drop(params);
    drop(copied);
    drop(given);
    drop(bytes);
    let saving = done.as_ref().is_ok_and(|ran| ran.saving);
    let place = saving.then_some(place);
    // From here on the database is free, or a save closes it for everybody, and
    // customer code may run.
    let Rows {
        scope,
        results,
        refused,
        size,
    } = rows;
    // Only a batch is a list, so other errors name none.
    let of = |statement: Option<usize>| statement.filter(|_| kind == Kind::Batch);
    let last = results.len().checked_sub(1);
    let error = match done {
        Ok(ran) => {
            let result = make_result(scope, kind, &results, &ran.counters, &reason);
            let mut queries = state.queries.borrow_mut();
            if ran.saving {
                if let Some(query) = queries.open.get_mut(at) {
                    query.place = place;
                    query.step = Step::Saving(result);
                }
                return;
            }
            queries.remove(at);
            drop(queries);
            resolve(scope, resolver, result, started_ms);
            return;
        }
        Err(QueryError::Failed { .. }) if reason.over() || Instant::now() >= deadline => return,
        Err(QueryError::Failed {
            message,
            sqlite_code,
            statement,
        }) => statement_error(scope, ERR_QUERY, &message, sqlite_code, of(statement)),
        Err(QueryError::Blocked { why, statement }) => {
            statement_error(scope, ERR_BLOCKED, &why, None, of(statement))
        }
        Err(QueryError::Refused) => match refused {
            Some(Unfit::Integer(column)) => {
                let name = results
                    .last()
                    .and_then(|result| result.names.get(column))
                    .map(|name| name.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                let message = format!(
                    "column '{name}' holds an integer a JavaScript number cannot hold exactly; \
                     read it as text: CAST(… AS TEXT)"
                );
                statement_error(scope, ERR_INT_PRECISION, &message, None, of(last))
            }
            Some(Unfit::NoMemory) => statement_error(scope, ERR_QUERY, NO_MEMORY, None, of(last)),
            Some(Unfit::TooLarge) => {
                let what = match kind {
                    Kind::Query | Kind::Exec => "the result is",
                    Kind::Batch => "the results up to here are",
                };
                let message = format!(
                    "{what} larger than {:.1} MB, half of the memory the sandbox has left; \
                     nothing was saved. Read fewer rows or columns, for example with LIMIT",
                    size.limit as f64 / f64::from(1 << 20)
                );
                statement_error(scope, ERR_TOO_LARGE, &message, None, of(last))
            }
            // The termination takes over once this callback returns.
            Some(Unfit::RunEnds) | None => return,
        },
        // Nothing was sent yet.
        Err(QueryError::OutcomeUnknown) => return,
    };
    state.queries.borrow_mut().remove(at);
    resolver.reject(scope, error);
}

fn resolve(
    scope: &mut v8::PinScope,
    resolver: v8::Local<v8::PromiseResolver>,
    result: Option<QueryResult>,
    started_ms: f64,
) {
    // The milliseconds that `Date.now()` counts, not some from here on: a query
    // is no finer clock than others.
    let duration_ms = (crate::webtypes::wall_now_ms() - started_ms).max(0.0);
    let Some(QueryResult { result, metas }) = result else {
        return;
    };
    for meta in metas {
        v8::scope!(let scope, scope);
        let meta = v8::Local::new(scope, meta);
        if put_number(scope, meta, "durationMs", duration_ms).is_none() {
            return;
        }
    }
    let result = v8::Local::new(scope, result);
    resolver.resolve(scope, result);
}

/// Refused like a call to the host: the prefix fails if it does not catch it.
fn refuse_outside_a_run(scope: &mut v8::PinScope) {
    let message = "env.db cannot be used while a prefix evaluates: no run exists at \
                   that stage. Do the call in run() code instead.";
    let message = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    let error = v8::Exception::error(scope, message);
    if let (Some(error), Some(key)) = (
        error.to_object(scope),
        key(scope, "__iso4_prefix_bridge_call"),
    ) {
        let yes = v8::Boolean::new(scope, true);
        error.create_data_property(scope, key, yes.into());
    }
    scope.throw_exception(error);
}

/// A parameter that SQL can take.
enum Param<'s> {
    Null,
    Integer(i64),
    Real(f64),
    Text(v8::Local<'s, v8::String>),
    Blob(v8::Local<'s, v8::Uint8Array>),
}

impl Param<'_> {
    fn copy(&self, scope: &mut v8::PinScope) -> Copied {
        match self {
            Self::Null => Copied::Null,
            Self::Integer(n) => Copied::Integer(*n),
            Self::Real(n) => Copied::Real(*n),
            Self::Text(text) => Copied::Text(text.to_rust_string_lossy(scope)),
            Self::Blob(bytes) => {
                let mut copy = vec![0; bytes.byte_length()];
                let copied = bytes.copy_contents(&mut copy);
                copy.truncate(copied);
                Copied::Blob(copy)
            }
        }
    }
}

/// A parameter, copied out of JavaScript.
enum Copied {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Copied {
    fn borrow(&self) -> SqlValue<'_> {
        match self {
            Self::Null => SqlValue::Null,
            Self::Integer(n) => SqlValue::Integer(*n),
            Self::Real(n) => SqlValue::Real(*n),
            Self::Text(text) => SqlValue::Text(text.as_bytes()),
            Self::Blob(bytes) => SqlValue::Blob(bytes),
        }
    }
}

/// The statements as they are now, for later: an array for each, the SQL first,
/// and one more value for what the waiting takes. `None` without memory for it.
fn keep<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    statements: &[Given<'s>],
) -> Option<v8::Local<'s, v8::Array>> {
    let mut all: Vec<v8::Local<v8::Value>> = Vec::with_capacity(statements.len() + 1);
    for Given { sql, params } in statements {
        let mut kept: Vec<v8::Local<v8::Value>> = Vec::with_capacity(params.len() + 1);
        kept.push((*sql).into());
        for param in params {
            kept.push(match param {
                Param::Null => v8::null(scope).into(),
                Param::Integer(n) => v8::BigInt::new_from_i64(scope, *n).into(),
                Param::Real(n) => v8::Number::new(scope, *n).into(),
                // Nobody can change a string.
                Param::Text(text) => (*text).into(),
                Param::Blob(bytes) => {
                    let copy = |to: &mut [u8]| _ = bytes.copy_contents(to);
                    new_bytes(scope, bytes.byte_length(), copy)?.into()
                }
            });
        }
        all.push(v8::Array::new_with_elements(scope, &kept).into());
    }
    all.push(new_bytes(scope, WAITING_SIZE, |_| {})?.into());
    Some(v8::Array::new_with_elements(scope, &all))
}

/// The statements that [`keep`] kept.
fn recall<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    kept: v8::Local<'s, v8::Array>,
) -> Option<Vec<Given<'s>>> {
    let mut statements = Vec::new();
    for i in 0..kept.length().saturating_sub(1) {
        let kept = v8::Local::<v8::Array>::try_from(kept.get_index(scope, i)?).ok()?;
        let sql = v8::Local::<v8::String>::try_from(kept.get_index(scope, 0)?).ok()?;
        let mut params = Vec::new();
        for i in 1..kept.length() {
            params.push(check_param(kept.get_index(scope, i)?).ok()?);
        }
        statements.push(Given { sql, params });
    }
    Some(statements)
}

enum Unusable {
    Wrong(String),
    /// With the code SQLite has for it.
    TooLarge(String, &'static str),
    /// Reading them ran customer code, which threw this.
    Thrown(v8::Global<v8::Value>),
    RunEnds,
}

/// Checks both arguments and reads the parameters. Elements can be getters.
fn read_query<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    limits: QueryLimits,
) -> Result<Vec<Given<'s>>, Unusable> {
    let sql = check_sql(scope, args.get(0), limits)?;
    let values = read_params(scope, args.get(1), limits)?;
    // No customer code runs from here on: a getter that queries again would hold
    // one more set of copies each time.
    let params = check_params(scope, values, limits, &mut 0)?;
    Ok(vec![Given { sql, params }])
}

/// The same for a list of statements. An error can name one of them.
fn read_batch<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    limits: QueryLimits,
    texts: &Cell<usize>,
) -> Result<Vec<Given<'s>>, (Option<usize>, Unusable)> {
    let wrong = |message: &str| (None, Unusable::Wrong(message.into()));
    if !args.get(1).is_undefined() {
        return Err(wrong("env.db.batch() takes only the list of statements"));
    }
    let list = v8::Local::<v8::Array>::try_from(args.get(0))
        .map_err(|_| wrong("the statements must be an array of [sql, params]"))?;
    // One text can be in it many times, and only its copies are large.
    let count = |bytes: usize| {
        texts.set(texts.get().saturating_add(bytes));
        if texts.get() <= BATCH_TEXTS {
            return Ok(());
        }
        let message = format!(
            "the batch is too large: the SQL of its statements, with about {STATEMENT_SIZE} bytes \
             for each and {VALUE_SIZE} for each parameter, can have at most {} MB in all",
            BATCH_TEXTS >> 20
        );
        Err((None, Unusable::TooLarge(message, "SQLITE_TOOBIG")))
    };
    count((list.length() as usize).saturating_mul(STATEMENT_SIZE))?;
    let mut read = Vec::new();
    for i in 0..list.length() {
        let at = |why| (Some(i as usize), why);
        let shape = || at(Unusable::Wrong("must be [sql] or [sql, params]".into()));
        let statement = get(scope, list, i).map_err(at)?;
        let statement = v8::Local::<v8::Array>::try_from(statement).map_err(|_| shape())?;
        if !(1..=2).contains(&statement.length()) {
            return Err(shape());
        }
        let sql = get(scope, statement, 0).map_err(at)?;
        let params = match statement.length() {
            1 => Vec::new(),
            _ => {
                let params = get(scope, statement, 1).map_err(at)?;
                read_params(scope, params, limits).map_err(at)?
            }
        };
        count(params.len() * VALUE_SIZE)?;
        read.push((sql, params));
    }
    // No customer code runs from here on, as in a query.
    let mut statements = Vec::with_capacity(read.len());
    let mut together = 0;
    for (i, (sql, params)) in read.into_iter().enumerate() {
        let at = |why| (Some(i), why);
        let sql = check_sql(scope, sql, limits).map_err(at)?;
        count(sql.utf8_length(scope))?;
        let params = check_params(scope, params, limits, &mut together).map_err(at)?;
        statements.push(Given { sql, params });
    }
    Ok(statements)
}

/// The text of an exec, all of it as one statement.
fn read_exec<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    args: &v8::FunctionCallbackArguments<'s>,
    limits: QueryLimits,
) -> Result<Vec<Given<'s>>, Unusable> {
    if !args.get(1).is_undefined() {
        let message = "env.db.exec() takes only SQL, without parameters";
        return Err(Unusable::Wrong(message.into()));
    }
    let sql = check_sql(scope, args.get(0), limits)?;
    let params = Vec::new();
    Ok(vec![Given { sql, params }])
}

fn check_sql<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    sql: v8::Local<'s, v8::Value>,
    limits: QueryLimits,
) -> Result<v8::Local<'s, v8::String>, Unusable> {
    let sql = v8::Local::<v8::String>::try_from(sql)
        .map_err(|_| Unusable::Wrong("the SQL must be a string".into()))?;
    if sql.length() > limits.sql || sql.utf8_length(scope) > limits.sql {
        let message = format!("the SQL can have at most {} bytes", limits.sql);
        return Err(Unusable::TooLarge(message, "SQLITE_TOOBIG"));
    }
    Ok(sql)
}

/// An element, which can be a getter.
fn get<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    list: v8::Local<'s, v8::Array>,
    i: u32,
) -> Result<v8::Local<'s, v8::Value>, Unusable> {
    v8::tc_scope!(let tc, scope);
    list.get_index(tc, i).ok_or_else(|| match tc.exception() {
        Some(error) if !tc.has_terminated() => Unusable::Thrown(v8::Global::new(tc, error)),
        _ => Unusable::RunEnds,
    })
}

fn read_params<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    list: v8::Local<'s, v8::Value>,
    limits: QueryLimits,
) -> Result<Vec<v8::Local<'s, v8::Value>>, Unusable> {
    if list.is_undefined() {
        return Ok(Vec::new());
    }
    let list = v8::Local::<v8::Array>::try_from(list)
        .map_err(|_| Unusable::Wrong("the parameters must be an array".into()))?;
    // Many entries can be one large value, which the sandbox holds only once.
    if list.length() as usize > limits.params {
        return Err(Unusable::Wrong(format!(
            "a statement takes at most {} parameters, {} were given",
            limits.params,
            list.length()
        )));
    }
    (0..list.length()).map(|i| get(scope, list, i)).collect()
}

/// `together` is what the parameters of the whole call have so far, in bytes.
fn check_params<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    values: Vec<v8::Local<'s, v8::Value>>,
    limits: QueryLimits,
    together: &mut usize,
) -> Result<Vec<Param<'s>>, Unusable> {
    let mut params = Vec::with_capacity(values.len());
    for (i, value) in values.into_iter().enumerate() {
        let bytes = size_of_param(scope, value, limits.bytes);
        if bytes > limits.bytes {
            let message = format!(
                "parameter {}: a value can have at most {} MB",
                i + 1,
                limits.bytes >> 20
            );
            return Err(Unusable::TooLarge(message, "SQLITE_TOOBIG"));
        }
        *together += bytes;
        if *together > limits.bytes_together {
            let message = format!(
                "the parameters together are larger than {} MB",
                limits.bytes_together >> 20
            );
            return Err(Unusable::TooLarge(message, "SQLITE_NOMEM"));
        }
        params.push(
            check_param(value)
                .map_err(|what| Unusable::Wrong(format!("parameter {}: {what}", i + 1)))?,
        );
    }
    Ok(params)
}

/// How many bytes [`Param::copy`] copies, or some number above `limit`.
fn size_of_param(scope: &mut v8::PinScope, value: v8::Local<v8::Value>, limit: usize) -> usize {
    if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
        // Counting bytes first makes one piece of a text put together from many.
        match text.length() {
            units if units > limit => units,
            _ => text.utf8_length(scope),
        }
    } else if let Ok(bytes) = v8::Local::<v8::Uint8Array>::try_from(value) {
        bytes.byte_length()
    } else {
        0
    }
}

/// Converts nothing that would call customer code, such as `toString`.
fn check_param(value: v8::Local<'_, v8::Value>) -> Result<Param<'_>, String> {
    if value.is_null() {
        return Ok(Param::Null);
    }
    if value.is_boolean() {
        return Ok(Param::Integer(value.is_true().into()));
    }
    if let Ok(number) = v8::Local::<v8::Number>::try_from(value) {
        let n = number.value();
        // -0 too: a REAL does not go into every INTEGER column.
        let whole = n.trunc() == n && n.abs() <= MAX_SAFE_INTEGER as f64;
        return Ok(if whole {
            Param::Integer(n as i64)
        } else {
            Param::Real(n)
        });
    }
    if let Ok(big) = v8::Local::<v8::BigInt>::try_from(value) {
        return match big.i64_value() {
            (n, true) => Ok(Param::Integer(n)),
            _ => Err("the bigint does not fit into 64 bits".into()),
        };
    }
    if let Ok(text) = v8::Local::<v8::String>::try_from(value) {
        return Ok(Param::Text(text));
    }
    if let Ok(bytes) = v8::Local::<v8::Uint8Array>::try_from(value) {
        return Ok(Param::Blob(bytes));
    }
    Err(if value.is_undefined() {
        "undefined is no value; use null".into()
    } else {
        "must be null, a boolean, a number, a bigint, a string or a Uint8Array".into()
    })
}

/// Why [`Rows`] refused.
enum Unfit {
    /// In this column.
    Integer(usize),
    NoMemory,
    /// The result as a whole.
    TooLarge,
    RunEnds,
}

/// How much memory a result takes, about, and how much it may.
struct Size {
    used: u64,
    limit: u64,
    /// How the limit came about.
    measured: Measured,
}

#[derive(Clone, Copy, PartialEq)]
enum Measured {
    No,
    /// With garbage counted as used.
    Roughly,
    Exactly,
}

impl Size {
    /// Counts `more` bytes before they are used.
    fn grow(&mut self, scope: &mut v8::PinScope, more: u64) -> Result<(), Unfit> {
        while self.used + more > self.limit {
            let collect = match self.measured {
                Measured::No => false,
                Measured::Roughly => true,
                Measured::Exactly => return Err(Unfit::TooLarge),
            };
            let free = free_memory(scope, collect);
            self.limit = free.map_or(UNCAPPED_RESULT, |free| (free + self.used) / 2);
            self.measured = if collect || free.is_none() {
                Measured::Exactly
            } else {
                Measured::Roughly
            };
        }
        self.used += more;
        Ok(())
    }
}

/// About what V8 needs for a value besides its place in the row.
fn size_of_value(value: &SqlValue<'_>) -> u64 {
    match value {
        SqlValue::Null => 0,
        SqlValue::Integer(_) | SqlValue::Real(_) => 16,
        // Two bytes a character unless all are Latin-1.
        SqlValue::Text(text) if text.is_ascii() => 24 + text.len() as u64,
        SqlValue::Text(text) => 24 + 2 * text.len() as u64,
        // The array, its buffer and what the allocator adds.
        SqlValue::Blob(bytes) => 256 + bytes.len() as u64,
    }
}

/// What one statement returned.
#[derive(Default)]
struct Returned<'s> {
    names: Vec<v8::Local<'s, v8::String>>,
    rows: Vec<v8::Local<'s, v8::Value>>,
}

/// Turns rows into arrays as SQLite steps through them.
struct Rows<'a, 's, 'i> {
    scope: &'a mut v8::PinScope<'s, 'i>,
    /// Of each statement that began.
    results: Vec<Returned<'s>>,
    refused: Option<Unfit>,
    size: Size,
}

impl Rows<'_, '_, '_> {
    fn refuse<T>(&mut self, why: Unfit) -> Result<T, RowsRefused> {
        self.refused = Some(why);
        Err(RowsRefused)
    }
}

impl QueryRows for Rows<'_, '_, '_> {
    fn columns(
        &mut self,
        names: &mut dyn ExactSizeIterator<Item = &str>,
    ) -> Result<(), RowsRefused> {
        let mut result = Returned::default();
        let mut unfit = self.size.grow(self.scope, RESULT_SIZE).err();
        for name in names {
            let size = size_of_value(&SqlValue::Text(name.as_bytes()));
            unfit = unfit.or_else(|| self.size.grow(self.scope, size).err());
            if unfit.is_some() {
                break;
            }
            match key_string(self.scope, name) {
                Some(name) => result.names.push(name),
                None => unfit = Some(Unfit::NoMemory),
            }
        }
        // Also if it does not fit, as the error names the statement.
        self.results.push(result);
        unfit.map_or(Ok(()), |why| self.refuse(why))
    }

    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = SqlValue<'_>>,
    ) -> Result<(), RowsRefused> {
        // V8 stops a run only in JavaScript; here the heap would grow on.
        let ends = self
            .scope
            .get_slot::<Arc<ReasonCell>>()
            .is_some_and(|reason| reason.get().is_some());
        if ends {
            return self.refuse(Unfit::RunEnds);
        }
        let built = {
            v8::escapable_handle_scope!(let inner, self.scope);
            let mut row = Vec::with_capacity(values.len());
            // The array, and one place for each value.
            let empty = 48 + 8 * values.len() as u64;
            let mut unfit = self.size.grow(inner, empty).err();
            for (column, value) in values.enumerate() {
                if unfit.is_some() {
                    break;
                }
                let made = match self.size.grow(inner, size_of_value(&value)) {
                    Ok(()) => to_js(inner, column, value),
                    Err(why) => Err(why),
                };
                match made {
                    Ok(value) => row.push(value),
                    Err(why) => unfit = Some(why),
                }
            }
            match unfit {
                Some(why) => Err(why),
                None => {
                    let row: v8::Local<v8::Value> =
                        v8::Array::new_with_elements(inner, &row).into();
                    Ok(inner.escape(row))
                }
            }
        };
        match built {
            Ok(row) => {
                if let Some(result) = self.results.last_mut() {
                    result.rows.push(row);
                }
                Ok(())
            }
            Err(why) => self.refuse(why),
        }
    }
}

fn to_js<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    column: usize,
    value: SqlValue<'_>,
) -> Result<v8::Local<'s, v8::Value>, Unfit> {
    Ok(match value {
        SqlValue::Null => v8::null(scope).into(),
        SqlValue::Integer(n) => safe_integer(scope, n).ok_or(Unfit::Integer(column))?,
        SqlValue::Real(n) => v8::Number::new(scope, n).into(),
        SqlValue::Text(text) => v8::String::new_from_utf8(scope, text, v8::NewStringType::Normal)
            .ok_or(Unfit::NoMemory)?
            .into(),
        SqlValue::Blob(bytes) => {
            let copy = |to: &mut [u8]| to.copy_from_slice(bytes);
            new_bytes(scope, bytes.len(), copy)
                .ok_or(Unfit::NoMemory)?
                .into()
        }
    })
}

/// `bytes` where V8 counts them, out of reach of customer code. `None` without
/// memory for them.
pub(super) fn keep_bytes(
    scope: &mut v8::PinScope,
    bytes: &[u8],
) -> Option<v8::Global<v8::Uint8Array>> {
    let kept = new_bytes(scope, bytes.len(), |to| to.copy_from_slice(bytes))?;
    Some(v8::Global::new(scope, kept))
}

/// What [`keep_bytes`] kept.
pub(super) fn kept_bytes(scope: &v8::PinScope, kept: &v8::Global<v8::Uint8Array>) -> Vec<u8> {
    let kept = v8::Local::new(scope, kept);
    let mut bytes = vec![0; kept.byte_length()];
    kept.copy_contents(&mut bytes);
    bytes
}

/// Through the isolate's allocator, so that it counts as its memory.
fn new_bytes<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    len: usize,
    fill: impl FnOnce(&mut [u8]),
) -> Option<v8::Local<'s, v8::Uint8Array>> {
    let buffer = v8::ArrayBuffer::maybe_new(scope, len)?;
    if let Some(data) = buffer.data() {
        // SAFETY: the buffer is new, so it is initialized, has `len` bytes and
        // nobody else sees it.
        fill(unsafe { std::slice::from_raw_parts_mut(data.as_ptr().cast::<u8>(), len) });
    }
    v8::Uint8Array::new(scope, buffer, 0, len)
}

fn safe_integer<'s>(scope: &mut v8::PinScope<'s, '_>, n: i64) -> Option<v8::Local<'s, v8::Value>> {
    (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
        .contains(&n)
        .then(|| v8::Number::new(scope, n as f64).into())
}

/// What the call resolves with, `durationMs` missing. `None` if the run ends.
fn make_result(
    scope: &mut v8::PinScope,
    kind: Kind,
    results: &[Returned<'_>],
    counters: &[QueryCounters],
    run: &ReasonCell,
) -> Option<QueryResult> {
    let mut objects: Vec<v8::Local<v8::Value>> = Vec::with_capacity(results.len());
    let mut metas = Vec::with_capacity(results.len());
    for (Returned { names, rows }, counters) in results.iter().zip(counters) {
        if run.over() {
            return None;
        }
        v8::escapable_handle_scope!(let inner, scope);
        let (result, meta) = result_object(inner, names, rows, *counters)?;
        metas.push(v8::Global::new(inner, meta));
        let result: v8::Local<v8::Value> = result.into();
        objects.push(inner.escape(result));
    }
    let result = match kind {
        Kind::Query => *objects.first()?,
        Kind::Exec => v8::undefined(scope).into(),
        Kind::Batch => v8::Array::new_with_elements(scope, &objects).into(),
    };
    Some(QueryResult {
        result: v8::Global::new(scope, result),
        metas,
    })
}

/// `{ columns, raw, rows, meta }` without `durationMs`, and its `meta`. `rows` is built when it is first read.
fn result_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    names: &[v8::Local<'s, v8::String>],
    rows: &[v8::Local<'s, v8::Value>],
    counters: QueryCounters,
) -> Option<(v8::Local<'s, v8::Object>, v8::Local<'s, v8::Object>)> {
    let names: Vec<v8::Local<v8::Value>> = names.iter().map(|name| (*name).into()).collect();
    let columns: v8::Local<v8::Value> = v8::Array::new_with_elements(scope, &names).into();
    let raw: v8::Local<v8::Value> = v8::Array::new_with_elements(scope, rows).into();

    let meta = v8::Object::new(scope);
    put_number(scope, meta, "changes", counters.changes as f64)?;
    match safe_integer(scope, counters.last_insert_rowid) {
        Some(rowid) => {
            put(scope, meta, "lastInsertRowid", rowid)?;
        }
        None => {
            let name = key(scope, "lastInsertRowid")?;
            meta.set_lazy_data_property(scope, name, unsafe_rowid_getter)?;
        }
    }
    put_number(scope, meta, "rowsRead", counters.rows_read as f64)?;
    put_number(scope, meta, "rowsWritten", counters.rows_written as f64)?;

    let result = v8::Object::new(scope);
    put(scope, result, "columns", columns)?;
    put(scope, result, "raw", raw)?;
    let source = v8::Array::new_with_elements(scope, &[columns, raw]);
    let name = key(scope, "rows")?;
    result.set_lazy_data_property_with_data(
        scope,
        name,
        rows_getter,
        source.into(),
        v8::PropertyAttribute::NONE,
        v8::SideEffectType::HasNoSideEffect,
        v8::SideEffectType::HasSideEffect,
    )?;
    put(scope, result, "meta", meta.into())?;
    Some((result, meta))
}

/// Builds `rows` from `raw`: one object per row, the last of equal names wins.
/// An exception or a termination on the way stays pending.
fn rows_getter(
    scope: &mut v8::PinScope,
    _name: v8::Local<v8::Name>,
    args: v8::PropertyCallbackArguments,
    mut rv: v8::ReturnValue<v8::Value>,
) {
    let build = || -> Option<v8::Local<v8::Value>> {
        let source = v8::Local::<v8::Array>::try_from(args.data()).ok()?;
        let columns = v8::Local::<v8::Array>::try_from(source.get_index(scope, 0)?).ok()?;
        let raw = v8::Local::<v8::Array>::try_from(source.get_index(scope, 1)?).ok()?;
        let mut names = Vec::with_capacity(columns.length() as usize);
        for i in 0..columns.length() {
            // A name again, whatever customer code has put there meanwhile.
            let name = columns.get_index(scope, i)?.to_string(scope)?;
            names.push(v8::Local::<v8::Name>::from(name));
        }
        let mut rows: Vec<v8::Local<v8::Value>> = Vec::with_capacity(raw.length() as usize);
        for i in 0..raw.length() {
            let values = raw.get_index(scope, i)?.to_object(scope)?;
            let row = v8::Object::new(scope);
            for (column, name) in names.iter().enumerate() {
                let value = values.get_index(scope, column as u32)?;
                row.create_data_property(scope, *name, value)?;
            }
            rows.push(row.into());
        }
        Some(v8::Array::new_with_elements(scope, &rows).into())
    };
    if let Some(rows) = build() {
        rv.set(rows);
    }
}

/// Stands in for a `lastInsertRowid` that does not fit: only reading it fails.
fn unsafe_rowid_getter(
    scope: &mut v8::PinScope,
    _name: v8::Local<v8::Name>,
    _args: v8::PropertyCallbackArguments,
    _rv: v8::ReturnValue<v8::Value>,
) {
    let message = "lastInsertRowid is an integer a JavaScript number cannot hold exactly";
    let error = db_error(scope, ERR_INT_PRECISION, message, None);
    scope.throw_exception(error);
}

/// An `Error` with a `code`, and SQLite's own code if there is one.
fn db_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &str,
    message: &str,
    sqlite_code: Option<&str>,
) -> v8::Local<'s, v8::Value> {
    let message = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    let error = v8::Exception::error(scope, message);
    if let Some(object) = error.to_object(scope) {
        for (name, value) in [("code", Some(code)), ("sqliteCode", sqlite_code)] {
            if let Some(value) = value.and_then(|value| v8::String::new(scope, value)) {
                put(scope, object, name, value.into());
            }
        }
    }
    error
}

/// The same, and which statement of a batch it was, counted from 0.
fn statement_error<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    code: &str,
    message: &str,
    sqlite_code: Option<&str>,
    statement: Option<usize>,
) -> v8::Local<'s, v8::Value> {
    let Some(at) = statement else {
        return db_error(scope, code, message, sqlite_code);
    };
    let message = format!("statements[{at}]: {message}");
    let error = db_error(scope, code, &message, sqlite_code);
    if let Some(object) = error.to_object(scope) {
        put_number(scope, object, "statement", at as f64);
    }
    error
}

fn put_number(
    scope: &mut v8::PinScope,
    object: v8::Local<v8::Object>,
    name: &str,
    value: f64,
) -> Option<bool> {
    let value = v8::Number::new(scope, value).into();
    put(scope, object, name, value)
}

/// Defines the property; no setter on a prototype runs.
fn put(
    scope: &mut v8::PinScope,
    object: v8::Local<v8::Object>,
    name: &str,
    value: v8::Local<v8::Value>,
) -> Option<bool> {
    let name = key(scope, name)?;
    object.create_data_property(scope, name, value)
}

fn key<'s>(scope: &mut v8::PinScope<'s, '_>, name: &str) -> Option<v8::Local<'s, v8::Name>> {
    key_string(scope, name).map(Into::into)
}

fn key_string<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    name: &str,
) -> Option<v8::Local<'s, v8::String>> {
    v8::String::new_from_utf8(scope, name.as_bytes(), v8::NewStringType::Internalized)
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::Mutex;

    use super::*;
    use crate::database::{Copies, Database, Ran, Wake};
    use crate::testval::{to_blob, TestValue as WireValue};
    use crate::v8::testsupport::{call_spec, grace_limits, value_of};
    use crate::v8::{
        create_instance_core, init_platform, run_call_on_core, CallOutcome, FailureOutput, Limits,
        OomRunLabel, Output, PrefixSpec, RunIo,
    };

    type Answer = dyn Fn(&Query<'_>, &mut dyn QueryRows) -> Result<Vec<QueryCounters>, QueryError>
        + Send
        + Sync;

    /// Stands in for a database: notes the parameters and gives `answer`.
    struct StandIn {
        copies: Mutex<Arc<Copies>>,
        held: AtomicBool,
        /// A query came in while another one held the database.
        overlapped: AtomicBool,
        queries: AtomicUsize,
        params: Mutex<Vec<String>>,
        answer: Box<Answer>,
    }

    /// It is always everybody's turn.
    struct FirstInLine(Arc<StandIn>);

    impl Place for FirstInLine {
        fn ready(&self) -> bool {
            true
        }

        fn query(
            &mut self,
            query: &Query<'_>,
            rows: &mut dyn QueryRows,
        ) -> Result<Ran, QueryError> {
            Ok(Ran {
                counters: self.0.query(query, rows)?,
                saving: false,
            })
        }

        fn saved(&self) -> Result<(), QueryError> {
            unreachable!("nothing is saved")
        }
    }

    impl StandIn {
        fn query(
            &self,
            query: &Query<'_>,
            rows: &mut dyn QueryRows,
        ) -> Result<Vec<QueryCounters>, QueryError> {
            if self.held.swap(true, Ordering::SeqCst) {
                self.overlapped.store(true, Ordering::SeqCst);
            }
            self.queries.fetch_add(1, Ordering::SeqCst);
            let statements = match &query.work {
                Work::One(statement) => std::slice::from_ref(statement),
                Work::Batch(statements) => statements,
                Work::Exec(_) => &[],
            };
            for statement in statements {
                let params = statement.params.iter().map(|param| match param {
                    SqlValue::Blob(bytes) if bytes.len() > 1000 => "large".into(),
                    _ => format!("{param:?}"),
                });
                self.params.lock().unwrap().extend(params);
            }
            let answer = (self.answer)(query, rows);
            self.held.store(false, Ordering::SeqCst);
            answer
        }
    }

    impl Database for StandIn {
        fn line_up(self: Arc<Self>, _: Wake) -> Box<dyn Place> {
            Box::new(FirstInLine(self))
        }

        fn limits(&self) -> QueryLimits {
            QueryLimits {
                sql: 100_000,
                params: 100,
                bytes: 2 << 20,
                bytes_together: 64 << 20,
            }
        }

        fn copies(&self) -> Arc<Copies> {
            Arc::clone(&self.copies.lock().unwrap())
        }
    }

    fn stand_in(
        answer: impl Fn(&Query<'_>, &mut dyn QueryRows) -> Result<Vec<QueryCounters>, QueryError>
            + Send
            + Sync
            + 'static,
    ) -> Arc<StandIn> {
        Arc::new(StandIn {
            copies: Mutex::default(),
            held: AtomicBool::new(false),
            overlapped: AtomicBool::new(false),
            queries: AtomicUsize::new(0),
            params: Mutex::new(Vec::new()),
            answer: Box::new(answer),
        })
    }

    /// Answers with these rows.
    fn with_rows(
        names: &'static [&'static str],
        rows: Vec<Vec<SqlValue<'static>>>,
        counters: QueryCounters,
    ) -> Arc<StandIn> {
        stand_in(move |_, out| {
            let refused = |_| QueryError::Refused;
            out.columns(&mut names.iter().copied()).map_err(refused)?;
            for row in &rows {
                out.row(&mut row.iter().copied()).map_err(refused)?;
            }
            Ok(vec![counters])
        })
    }

    fn nothing() -> Arc<StandIn> {
        with_rows(&[], vec![], QueryCounters::default())
    }

    fn attempt(
        code: &str,
        globals: &[HostGlobalDef],
        database: Option<Arc<StandIn>>,
        memory_mb: u32,
        limits: Limits,
    ) -> Result<CallOutcome, FailureOutput> {
        init_platform();
        let database = database.map(|database| database as Arc<dyn Database>);
        let spec = PrefixSpec {
            code,
            filename: "<prefix>",
            globals,
            code_cache: None,
            database: database.as_ref(),
        };
        let mut core = create_instance_core(spec, &[], memory_mb, OomRunLabel::NONE, None)?;
        Ok(run_call_on_core(
            &mut core,
            &[],
            limits,
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("f", &[]),
        ))
    }

    fn call(body: &str, database: &Arc<StandIn>, limits: Limits) -> Result<Output, RunError> {
        let code = format!("export async function f() {{ {body} }}");
        attempt(&code, &[], Some(Arc::clone(database)), 0, limits)
            .and_then(|outcome| outcome.result)
            .map_err(|failure| failure.error)
    }

    /// What `body` returns, which must be a string.
    fn text(body: &str, database: &Arc<StandIn>) -> String {
        match value_of(&call(body, database, Limits::default()).unwrap()) {
            WireValue::String(text) => text,
            other => panic!("expected a string, got {other:?}"),
        }
    }

    #[test]
    fn parameters_arrive_as_sql_values() {
        let database = nothing();
        text(
            "await env.db.query('', [null, true, false, 7, -(2 ** 53 - 1), 2 ** 53, -0, 0.5, \
               9223372036854775807n, 'ü\\0', new Uint8Array([1, 2, 3]).subarray(1)]); \
             await env.db.query(''); return ''",
            &database,
        );
        let params = database.params.lock().unwrap().join(" ");
        assert_eq!(
            params,
            "Null Integer(1) Integer(0) Integer(7) Integer(-9007199254740991) \
             Real(9007199254740992.0) Integer(0) Real(0.5) Integer(9223372036854775807) \
             Text([195, 188, 0]) Blob([2, 3])"
        );
    }

    #[test]
    fn wrong_arguments_never_reach_the_database() {
        let database = nothing();
        for (args, message) in [
            ("", "the SQL must be a string"),
            ("{ toString() { return '' } }", "the SQL must be a string"),
            ("'', 1", "the parameters must be an array"),
            ("'', new Proxy([], {})", "the parameters must be an array"),
            ("'', [1, undefined]", "parameter 2: undefined is no value; use null"),
            (
                "'', [2n ** 63n]",
                "parameter 1: the bigint does not fit into 64 bits",
            ),
            (
                "'', [{ toString() { return '' } }]",
                "parameter 1: must be null, a boolean, a number, a bigint, a string or a Uint8Array",
            ),
        ] {
            let body = format!(
                "return await env.db.query({args}).then(() => 'no error', \
                   (e) => [e instanceof Error, e.code, 'sqliteCode' in e, e.message].join('|'))"
            );
            assert_eq!(
                text(&body, &database),
                format!("true|ERR_DB_QUERY|false|{message}"),
                "{args}"
            );
        }
        let thrown = text(
            "const params = []; \
             Object.defineProperty(params, 0, { get() { throw new TypeError('mine') } }); \
             return await env.db.query('', params).catch((e) => String(e))",
            &database,
        );
        assert_eq!(thrown, "TypeError: mine");
        assert_eq!(database.queries.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn a_result_has_columns_raw_rows_and_meta() {
        let database = with_rows(
            &["a", "b", "a", "__proto__"],
            vec![
                vec![
                    SqlValue::Integer(MAX_SAFE_INTEGER),
                    SqlValue::Text("ü".as_bytes()),
                    SqlValue::Null,
                    SqlValue::Real(0.5),
                ],
                vec![SqlValue::Null; 4],
            ],
            QueryCounters {
                changes: 1,
                last_insert_rowid: 2,
                rows_read: 3,
                rows_written: 4,
            },
        );
        let out = text(
            "const r = await env.db.query(''); \
             const whole = Number.isInteger(r.meta.durationMs) && r.meta.durationMs >= 0; \
             delete r.meta.durationMs; \
             return JSON.stringify([whole, Object.keys(r), r.columns, r.raw, r.rows, r.meta, \
               r.rows === r.rows, Object.getPrototypeOf(r.rows[0]) === Object.prototype])",
            &database,
        );
        assert_eq!(
            out,
            r#"[true,["columns","raw","rows","meta"],["a","b","a","__proto__"],"#.to_string()
                + r#"[[9007199254740991,"ü",null,0.5],[null,null,null,null]],"#
                + r#"[{"a":null,"b":"ü","__proto__":0.5},{"a":null,"b":null,"__proto__":null}],"#
                + r#"{"changes":1,"lastInsertRowid":2,"rowsRead":3,"rowsWritten":4},true,true]"#
        );

        let blobs = with_rows(
            &["x", "none"],
            vec![vec![SqlValue::Blob(&[1, 2]), SqlValue::Blob(&[])]],
            QueryCounters::default(),
        );
        let out = text(
            "const [[x, none]] = (await env.db.query('')).raw; \
             return [x.constructor.name, x, x.buffer.byteLength, none.length].join('|')",
            &blobs,
        );
        assert_eq!(out, "Uint8Array|1,2|2|0");
        // The whole result can leave the sandbox, with `rows`.
        let out = call("return env.db.query('')", &blobs, Limits::default()).unwrap();
        let WireValue::Object(fields) = value_of(&out) else {
            panic!("expected an object")
        };
        assert!(matches!(&fields[2], (name, WireValue::Array(rows))
            if name == "rows" && rows.len() == 1));
    }

    /// Counted from its own start, `durationMs` tells a query of 0.9 ms from one
    /// of 1.1 ms, whenever they begin. `Date.now()` tells them apart only by the
    /// milliseconds that begin meanwhile, and a query must not know more.
    #[test]
    fn a_duration_counts_the_milliseconds_that_begin_meanwhile() {
        let since_1970 = || {
            let now = std::time::SystemTime::now();
            now.duration_since(std::time::UNIX_EPOCH).unwrap()
        };
        // Waits a little longer each time, and notes from when until when.
        let seen = Arc::new(Mutex::new(Vec::new()));
        let notes = Arc::clone(&seen);
        let database = stand_in(move |_, out| {
            let mut notes = notes.lock().unwrap();
            let from = since_1970();
            let until = from + Duration::from_micros(300 + notes.len() as u64 * 7);
            while since_1970() < until {
                std::hint::spin_loop();
            }
            notes.push((from, since_1970()));
            out.columns(&mut [].into_iter()).unwrap();
            Ok(vec![QueryCounters::default()])
        });
        let out = text(
            "const all = []; for (let i = 0; i < 200; i++) \
               all.push((await env.db.query('')).meta.durationMs); return all.join()",
            &database,
        );
        let seen = seen.lock().unwrap();
        let (mut compared, mut longer) = (0, 0);
        for ((from, until), got) in seen.iter().zip(out.split(',')) {
            // Too close to the next millisecond to know from here.
            let near = |t: &Duration| !(100..900).contains(&(t.as_micros() % 1000));
            if near(from) || near(until) {
                continue;
            }
            let expected = until.as_millis() - from.as_millis();
            let got: u128 = got.parse().unwrap();
            assert!(got >= expected, "{got}: {from:?} to {until:?}");
            // The thread can be paused just before or after what is noted.
            longer += u32::from(got > expected);
            compared += 1;
        }
        assert!(compared > 50, "{compared}");
        assert!(longer < compared / 3, "{longer} of {compared}");
    }

    /// Rows of `value`, until they are refused or there are `most`.
    fn many(value: SqlValue<'static>, most: usize) -> (Arc<StandIn>, Arc<AtomicUsize>) {
        let taken = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&taken);
        let database = stand_in(move |_, out| {
            count.store(0, Ordering::SeqCst);
            out.columns(&mut ["x"].into_iter()).unwrap();
            for _ in 0..most {
                out.row(&mut [value].into_iter())
                    .map_err(|_| QueryError::Refused)?;
                count.fetch_add(1, Ordering::SeqCst);
            }
            Ok(vec![QueryCounters::default()])
        });
        (database, taken)
    }

    #[test]
    fn a_result_too_large_for_the_sandbox_is_an_error_and_the_run_goes_on() {
        static LARGE: [u8; 1_000_000] = [b'a'; 1_000_000];
        const MB: usize = 1 << 20;
        let run = |body: &str, database: &Arc<StandIn>, memory_mb| {
            let code = format!("export async function f() {{ {body} }}");
            attempt(
                &code,
                &[],
                Some(Arc::clone(database)),
                memory_mb,
                Limits {
                    cpu_time_ms: 60_000,
                    wall_time_ms: 60_000,
                    ..Limits::default()
                },
            )
            .and_then(|outcome| outcome.result)
            .map(|out| value_of(&out))
            .map_err(|failure| failure.error)
            .unwrap()
        };
        let body = "const { code } = await env.db.query('').catch((e) => e); \
             const { message } = await env.db.query('').catch((e) => e); \
             return code + '|' + message";
        let (text, blob) = (SqlValue::Text(&LARGE), SqlValue::Blob(&LARGE));
        for (memory_mb, limit_mb, value) in [
            (32, 16, text),
            (32, 16, blob),
            (32, 16, SqlValue::Text(b"some words")),
            (32, 16, SqlValue::Integer(1 << 40)),
            (32, 16, SqlValue::Null),
            (128, 64, text),
            (128, 64, blob),
            (0, 64, text),
            (0, 64, blob),
        ] {
            let each = 56 + size_of_value(&value) as usize;
            let (database, taken) = many(value, usize::MAX);
            let WireValue::String(out) = run(body, &database, memory_mb) else {
                panic!("no text")
            };
            assert!(
                out.starts_with("ERR_DB_RESULT_TOO_LARGE|the result is larger than "),
                "{memory_mb} MB: {out}"
            );
            let taken = taken.load(Ordering::SeqCst) * each;
            assert!(
                taken <= limit_mb * MB && taken + 2 * MB > limit_mb * MB * 7 / 8,
                "{memory_mb} MB, {each} bytes a row: {taken}"
            );
        }

        // Garbage of the run itself is no reason to refuse.
        let (database, _) = many(SqlValue::Text(&LARGE), 8);
        let out = run(
            "let rows = 0; for (let i = 0; i < 50; i++) rows += (await env.db.query('')).raw.length; \
             return rows",
            &database,
            32,
        );
        assert_eq!(out, WireValue::Number(400.0));
    }

    #[test]
    fn a_getter_that_queries_again_adds_no_copies() {
        let database = nothing();
        let used = || {
            let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
            let peak = status.lines().find_map(|line| line.strip_prefix("VmHWM:"));
            peak.and_then(|kb| kb.trim().trim_end_matches(" kB").parse::<u64>().ok())
                .unwrap_or(0)
        };
        let before = used();
        // 41 calls inside each other, with 32 MB of parameters each.
        let out = text(
            "const mb = new Uint8Array(1 << 20); let left = 40; \
             const ask = () => { \
               const list = Array(32).fill(mb); \
               Object.defineProperty(list, 32, { get() { if (left-- > 0) ask(); return 1 } }); \
               return env.db.query('', list) }; \
             await ask(); return 'done'",
            &database,
        );
        assert_eq!(out, "done");
        assert_eq!(database.queries.load(Ordering::SeqCst), 41);
        let more = used().saturating_sub(before) >> 10;
        assert!(more < 600, "{more} MB more");
    }

    /// One value can be in the list many times, and only its copies are large.
    #[test]
    fn parameters_are_refused_before_they_are_copied() {
        let database = nothing();
        let out = text(
            "const mb = new Uint8Array(1 << 20); const out = []; \
             for (const list of [Array(1e6).fill(mb), [new Uint8Array((2 << 20) + 1)], \
                 ['\u{e9}'.repeat((1 << 20) + 1)], Array(65).fill(mb), Array(64).fill(mb)]) \
               out.push(await env.db.query('', list).then(() => 'ok', (e) => e.sqliteCode + ' ' + e.message)); \
             await env.db.query('x'.repeat(100_001)).catch((e) => out.push(e.sqliteCode + ' ' + e.message)); \
             return out.join('|')",
            &database,
        );
        assert_eq!(
            out,
            "undefined a statement takes at most 100 parameters, 1000000 were given\
             |SQLITE_TOOBIG parameter 1: a value can have at most 2 MB\
             |SQLITE_TOOBIG parameter 1: a value can have at most 2 MB\
             |SQLITE_NOMEM the parameters together are larger than 64 MB|ok\
             |SQLITE_TOOBIG the SQL can have at most 100000 bytes"
        );
        assert_eq!(database.queries.load(Ordering::SeqCst), 1);
    }

    /// Every statement returns its number and what it was given.
    fn echo() -> Arc<StandIn> {
        stand_in(|query, out| {
            let refused = |_| QueryError::Refused;
            let Work::Batch(statements) = query.work else {
                panic!("not a batch")
            };
            for (i, statement) in statements.iter().enumerate() {
                out.columns(&mut ["at", "sql", "params"].into_iter())
                    .map_err(refused)?;
                let row = [
                    SqlValue::Integer(i as i64),
                    SqlValue::Text(statement.sql.as_bytes()),
                    SqlValue::Integer(statement.params.len() as i64),
                ];
                out.row(&mut row.into_iter()).map_err(refused)?;
            }
            let counters = |i| QueryCounters {
                changes: i as u64,
                ..QueryCounters::default()
            };
            Ok((0..statements.len()).map(counters).collect())
        })
    }

    #[test]
    fn a_batch_gives_a_result_for_each_statement() {
        let database = echo();
        let out = text(
            "const all = await env.db.batch([['a', [1, null]], ['b'], ['c', undefined]], undefined); \
             const times = all.map((r) => r.meta.durationMs); \
             for (const r of all) delete r.meta.durationMs; \
             return JSON.stringify([Array.isArray(all), all.map((r) => [r.raw[0], r.rows[0].at, \
               r.meta.changes, Object.keys(r).join()]), times.every((t) => t === times[0] && t >= 0), \
               await env.db.batch([])])",
            &database,
        );
        let keys = "columns,raw,rows,meta";
        assert_eq!(
            out,
            format!(
                r#"[true,[[[0,"a",2],0,0,"{keys}"],[[1,"b",0],1,1,"{keys}"],[[2,"c",0],2,2,"{keys}"]],true,[]]"#
            )
        );
        // An empty one asks nobody, and one statement is a batch too.
        assert_eq!(database.queries.load(Ordering::SeqCst), 1);
        let one = "return JSON.stringify((await env.db.batch([['x']])).map((r) => r.raw))";
        assert_eq!(text(one, &database), r#"[[[0,"x",0]]]"#);
    }

    #[test]
    fn exec_takes_a_text_and_gives_nothing() {
        let database = stand_in(|query, _| match query.work {
            Work::Exec("a; b") => Ok(vec![]),
            Work::Exec(sql) => Err(QueryError::Failed {
                message: sql.into(),
                sqlite_code: Some("SQLITE_ERROR"),
                statement: None,
            }),
            _ => panic!("not an exec"),
        });
        let out = text(
            "const out = [await env.db.exec('a; b'), await env.db.exec('a; b', undefined)]; \
             for (const args of [['x'], [], [1], [['x']], ['x', []], ['x', [1]], ['x'.repeat(100_001)], ['é'.repeat(50_001)]]) \
               out.push(await env.db.exec(...args).catch((e) => e.message + JSON.stringify(e))); \
             return out.map(String).join('|')",
            &database,
        );
        let wrong = r#"{"code":"ERR_DB_QUERY"}"#;
        let sql = format!("the SQL must be a string{wrong}");
        let more = format!("env.db.exec() takes only SQL, without parameters{wrong}");
        let failed = r#"x{"code":"ERR_DB_QUERY","sqliteCode":"SQLITE_ERROR"}"#;
        let long = "the SQL can have at most 100000 bytes\
            {\"code\":\"ERR_DB_QUERY\",\"sqliteCode\":\"SQLITE_TOOBIG\"}";
        let expected = [
            "undefined",
            "undefined",
            failed,
            &sql,
            &sql,
            &sql,
            &more,
            &more,
            long,
            long,
        ];
        assert_eq!(out, expected.join("|"));
        assert_eq!(database.queries.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_wrong_batch_never_reaches_the_database() {
        let database = nothing();
        let list = "the statements must be an array of [sql, params]";
        let shape = "statements[1]: must be [sql] or [sql, params]";
        let other = "env.db.batch() takes only the list of statements";
        for (args, message, statement) in [
            ("", list, None),
            ("'SELECT 1'", list, None),
            ("{ length: 1, 0: ['x'] }", list, None),
            ("new Set([['x']])", list, None),
            ("[['x']], {}", other, None),
            ("[['x']], null", other, None),
            ("[], { mode: 'x' }", other, None),
            ("[['x'], 'x']", shape, Some(1)),
            ("[['x'], []]", shape, Some(1)),
            ("[['x'], , ['x']]", shape, Some(1)),
            ("[['x'], ['x', [], 1]]", shape, Some(1)),
            ("[['x'], { sql: 'x' }]", shape, Some(1)),
            ("[[1]]", "statements[0]: the SQL must be a string", Some(0)),
            (
                "[['x'], ['x', 1]]",
                "statements[1]: the parameters must be an array",
                Some(1),
            ),
            (
                "[['x'], ['x', [1, undefined]]]",
                "statements[1]: parameter 2: undefined is no value; use null",
                Some(1),
            ),
            (
                "[['x', Array(101).fill(1)]]",
                "statements[0]: a statement takes at most 100 parameters, 101 were given",
                Some(0),
            ),
        ] {
            let body = format!(
                "return await env.db.batch({args}).then(() => 'no error', \
                   (e) => [e.code, 'sqliteCode' in e, e.statement, e.message].join('|'))"
            );
            let statement = statement.map_or_else(String::new, |at: usize| at.to_string());
            assert_eq!(
                text(&body, &database),
                format!("ERR_DB_QUERY|false|{statement}|{message}"),
                "{args}"
            );
        }
        // What customer code throws while it is read is thrown as it is.
        let thrown = text(
            "const bad = ['x', []]; \
             Object.defineProperty(bad, 0, { get() { throw new TypeError('mine') } }); \
             return await env.db.batch([['x'], bad]).catch((e) => String(e) + ('statement' in e))",
            &database,
        );
        assert_eq!(thrown, "TypeError: minefalse");
        assert_eq!(database.queries.load(Ordering::SeqCst), 0);
    }

    /// One text or value can be in the list many times, and only its copies are
    /// large.
    #[test]
    fn a_batch_is_measured_before_it_is_copied() {
        let database = nothing();
        let out = text(
            "const mb = new Uint8Array(1 << 20), sql = 'x'.repeat(100_000); \
             const values = (n) => Array(n).fill(['x', [mb]]); \
             const out = []; \
             for (const list of [values(64), values(65), [['x', [new Uint8Array((2 << 20) + 1)]]], \
                 Array(167).fill([sql]), Array(168).fill([sql]), Array(2 ** 32 - 1), \
                 Array(1e5).fill(['x']), Array(5000).fill(['x', Array(100).fill(null)]), \
                 [['x'], [sql + 'x']]]) \
               out.push(await env.db.batch(list).then(() => 'ok', \
                 (e) => [e.sqliteCode, e.statement, e.message.slice(0, 40)].join(' '))); \
             return out.join('|')",
            &database,
        );
        let texts = "SQLITE_TOOBIG  the batch is too large: the SQL of its s";
        assert_eq!(
            out,
            format!(
                "ok|SQLITE_NOMEM 64 statements[64]: the parameters together \
                 |SQLITE_TOOBIG 0 statements[0]: parameter 1: a value can \
                 |ok|{texts}|{texts}|{texts}|{texts}\
                 |SQLITE_TOOBIG 1 statements[1]: the SQL can have at most "
            )
        );
        assert_eq!(database.queries.load(Ordering::SeqCst), 2);
    }

    /// The getter of an element can call the next batch, and so on.
    #[test]
    fn batches_inside_each_other_have_one_limit() {
        let database = nothing();
        let out = text(
            "const list = Array(40_000).fill(['x']); let inner; \
             Object.defineProperty(list, 39_999, { get() { \
               inner ??= env.db.batch(Array(40_000).fill(['x'])).catch((e) => e.sqliteCode); \
               return ['x'] } }); \
             const count = (list) => env.db.batch(list).then((r) => r.length); \
             return [await count(list), await inner, await count(list)].join()",
            &database,
        );
        assert_eq!(out, "1,SQLITE_TOOBIG,1");
    }

    /// A getter for `then` runs when a batch is over, so its bytes are free.
    #[test]
    fn a_batch_called_by_the_end_of_another_has_its_own_limit() {
        let database = nothing();
        let out = text(
            "const list = Array(100).fill(['x'.repeat(90_000)]); let inner; \
             Object.defineProperty(Array.prototype, 'then', { configurable: true, get() { \
               if (!inner) { inner = 1; inner = env.db.batch(list) } } }); \
             const outer = env.db.batch(list); delete Array.prototype.then; \
             return [await outer, await inner.catch((e) => [e.message])].map((r) => r.length + String(r[0])).join()",
            &database,
        );
        assert_eq!(out, "1[object Object],1[object Object]");
    }

    #[test]
    fn an_error_of_a_batch_names_the_statement() {
        let failed = |statement| QueryError::Failed {
            message: "no such table: t".into(),
            sqlite_code: Some("SQLITE_ERROR"),
            statement,
        };
        let blocked = QueryError::Blocked {
            why: "not allowed".into(),
            statement: Some(1),
        };
        let caught = "return await env.db.batch([['a'], ['b']]).catch((e) => \
            e.message + JSON.stringify(e))";
        let sqlite = r#""code":"ERR_DB_QUERY","sqliteCode":"SQLITE_ERROR""#;
        for (error, expected) in [
            (
                failed(Some(1)),
                format!(r#"statements[1]: no such table: t{{{sqlite},"statement":1}}"#),
            ),
            (failed(None), format!("no such table: t{{{sqlite}}}")),
            (
                blocked,
                r#"statements[1]: not allowed{"code":"ERR_DB_BLOCKED","statement":1}"#.into(),
            ),
        ] {
            let database = stand_in(move |_, _| Err(error.clone()));
            assert_eq!(text(caught, &database), expected);
        }
        // The rows know themselves which one it was.
        let database = stand_in(|_, out| {
            for value in [1, MAX_SAFE_INTEGER + 1] {
                out.columns(&mut ["n"].into_iter()).unwrap();
                out.row(&mut [SqlValue::Integer(value)].into_iter())
                    .map_err(|_| QueryError::Refused)?;
            }
            unreachable!("the second is refused")
        });
        let out = text(caught, &database);
        assert!(
            out.starts_with("statements[1]: column 'n' holds")
                && out.ends_with(r#"{"code":"ERR_DB_INT_PRECISION","statement":1}"#),
            "{out}"
        );
    }

    /// Each of them is small, all together are not.
    #[test]
    fn the_results_of_a_batch_have_one_limit() {
        let database = stand_in(|query, out| {
            let Work::Batch(statements) = query.work else {
                panic!("not a batch")
            };
            for _ in statements {
                let row = [SqlValue::Text(&[b'a'; 1_000_000])];
                out.columns(&mut ["x"].into_iter())
                    .and_then(|()| out.row(&mut row.into_iter()))
                    .map_err(|_| QueryError::Refused)?;
            }
            Ok(vec![QueryCounters::default(); statements.len()])
        });
        let code = "export const f = async () => { \
            const large = await env.db.batch(Array(20).fill(['x'])).catch((e) => e); \
            const fits = await env.db.batch(Array(10).fill(['x'])); \
            return [large.code, large.statement >= 10 && large.statement <= 16, \
              large.message.includes('the results up to here are larger'), fits.length].join() }";
        let limits = Limits {
            cpu_time_ms: 60_000,
            wall_time_ms: 60_000,
            ..Limits::default()
        };
        let out = attempt(code, &[], Some(database), 32, limits)
            .and_then(|outcome| outcome.result)
            .unwrap();
        let expected = "ERR_DB_RESULT_TOO_LARGE,true,true,10";
        assert_eq!(value_of(&out), WireValue::String(expected.into()));
    }

    #[test]
    fn a_transaction_is_refused_and_batch_named() {
        let database = nothing();
        let out = text(
            "let called = false; \
             const promise = env.db.transaction(() => { called = true }); \
             return await promise.catch((e) => [called, e.code, e.message].join('|'))",
            &database,
        );
        assert!(
            out.starts_with("false|ERR_DB_TRANSACTION_UNSUPPORTED|") && out.contains("batch()"),
            "{out}"
        );
    }

    #[test]
    fn an_integer_beyond_a_number_is_an_error() {
        let limit = MAX_SAFE_INTEGER + 1;
        let database = with_rows(
            &["id", "big"],
            vec![vec![SqlValue::Integer(1), SqlValue::Integer(-limit)]],
            QueryCounters::default(),
        );
        let out = text(
            "return await env.db.query('').catch((e) => e.code + '|' + e.message)",
            &database,
        );
        assert!(
            out.starts_with("ERR_DB_INT_PRECISION|column 'big' holds"),
            "{out}"
        );

        let database = with_rows(
            &[],
            vec![],
            QueryCounters {
                changes: 1,
                last_insert_rowid: limit,
                ..QueryCounters::default()
            },
        );
        let out = text(
            "const { meta } = await env.db.query(''); \
             const read = () => { try { return meta.lastInsertRowid } catch (e) { return e.code } }; \
             return [meta.changes, read(), read()].join('|')",
            &database,
        );
        assert_eq!(out, "1|ERR_DB_INT_PRECISION|ERR_DB_INT_PRECISION");
    }

    #[test]
    fn errors_reach_the_call_with_both_codes() {
        let database = stand_in(|_, _| {
            Err(QueryError::Failed {
                message: "no such table: t".into(),
                sqlite_code: Some("SQLITE_ERROR"),
                statement: Some(0),
            })
        });
        let out = text(
            "return await env.db.query('').catch((e) => \
               [e instanceof Error, e.message, JSON.stringify(e), e.stack.includes('<prefix>')].join('|'))",
            &database,
        );
        assert_eq!(
            out,
            r#"true|no such table: t|{"code":"ERR_DB_QUERY","sqliteCode":"SQLITE_ERROR"}|true"#
        );
        let uncaught = call("await env.db.query('')", &database, Limits::default());
        assert_eq!(uncaught.map(|_| ()).unwrap_err().code(), "ERR_USER_CODE");
    }

    /// Everything here that is customer code calls the database again. If one
    /// of them ran while it is held, the calls would overlap.
    #[test]
    fn no_customer_code_runs_while_the_database_is_held() {
        let database = with_rows(
            &["a", "b"],
            vec![vec![SqlValue::Integer(1), SqlValue::Text(b"x")]; 3],
            QueryCounters::default(),
        );
        let out = text(
            "let depth = 0, ran = new Set(); \
             const again = (who) => { \
               if (depth > 0) return; \
               depth++; ran.add(who); env.db.query('', []); depth-- \
             }; \
             const params = [1, 2, 3]; \
             Object.defineProperty(params, 0, { get() { again('getter'); return 1 } }); \
             delete params[1]; delete params[2]; \
             Object.setPrototypeOf(params, new Proxy(Array.prototype, { \
               get(target, name, self) { again('proxy'); return name === '1' ? 5 : 6 } })); \
             const hooks = [[Array.prototype, '0'], [Array.prototype, '1'], \
               [Object.prototype, 'columns'], [Object.prototype, 'raw'], [Object.prototype, 'rows'], \
               [Object.prototype, 'meta'], [Object.prototype, 'changes'], [Object.prototype, 'a']]; \
             for (const [on, name] of hooks) \
               Object.defineProperty(on, name, { configurable: true, \
                 set() { again('setter ' + name) }, get() { again('get ' + name) } }); \
             Object.defineProperty(Object.prototype, 'then', { configurable: true, \
               get() { again('then') } }); \
             const list = [['', params], ['', params]]; \
             Object.defineProperty(list, 0, { get() { again('list'); return ['', params] } }); \
             await env.db.batch(list); \
             const r = await env.db.query('', params); \
             const rows = r.rows; \
             for (const [on, name] of hooks) delete on[name]; \
             delete Object.prototype.then; \
             return JSON.stringify([[...ran], r.raw, rows, r.columns])",
            &database,
        );
        assert_eq!(
            out,
            r#"[["list","getter","proxy","then"],[[1,"x"],[1,"x"],[1,"x"]],"#.to_string()
                + r#"[{"a":1,"b":"x"},{"a":1,"b":"x"},{"a":1,"b":"x"}],["a","b"]]"#
        );
        assert!(!database.overlapped.load(Ordering::SeqCst));
        assert!(database.queries.load(Ordering::SeqCst) >= 4);
    }

    #[test]
    fn a_query_while_the_prefix_evaluates_is_refused_like_a_host_call() {
        let database = nothing();
        let run = |code: &str| {
            attempt(code, &[], Some(Arc::clone(&database)), 0, Limits::default())
                .and_then(|outcome| outcome.result)
                .map(|out| value_of(&out))
                .map_err(|failure| failure.error.code().to_string())
        };
        assert_eq!(
            run("await env.db.query('SELECT 1'); export function f() {}"),
            Err("ERR_PREFIX_BRIDGE_CALL".to_string())
        );
        assert_eq!(
            run("let e; try { env.db.query('') } catch { e = 'caught' } export const f = () => e"),
            Ok(WireValue::String("caught".into()))
        );
        assert_eq!(database.queries.load(Ordering::SeqCst), 0);
    }

    fn data_env(value: &WireValue) -> HostGlobalDef {
        HostGlobalDef::Data {
            name: ENV.into(),
            blob: to_blob(value),
            enumerable: true,
        }
    }

    #[test]
    fn env_is_the_hosts_own_plus_db() {
        let code = "export const f = () => JSON.stringify([typeof env, \
                      typeof env === 'object' && [Object.keys(env), typeof env.db, env.a]])";
        let run = |globals: &[HostGlobalDef], database| {
            attempt(code, globals, database, 0, Limits::default())
                .and_then(|outcome| outcome.result)
                .map(|out| value_of(&out))
                .map_err(|failure| failure.error.code().to_string())
        };
        let text = |s: &str| Ok(WireValue::String(s.into()));
        let host = [data_env(&WireValue::Object(vec![(
            "a".into(),
            WireValue::Number(1.0),
        )]))];
        assert_eq!(run(&[], None), text(r#"["undefined",false]"#));
        assert_eq!(
            run(&host, None),
            text(r#"["object",[["a"],"undefined",1]]"#)
        );
        assert_eq!(
            run(&[], Some(nothing())),
            text(r#"["object",[["db"],"object",null]]"#)
        );
        assert_eq!(
            run(&host, Some(nothing())),
            text(r#"["object",[["a","db"],"object",1]]"#)
        );
    }

    /// Gives in place of a result the time SQL sees, and how long it may wait.
    fn times() -> Arc<StandIn> {
        stand_in(|query, out| {
            let left = query.deadline.saturating_duration_since(Instant::now());
            let row = [
                SqlValue::Integer(query.now_ms),
                SqlValue::Integer(left.as_millis() as i64),
            ];
            out.columns(&mut ["now", "left"].into_iter())
                .and_then(|()| out.row(&mut row.into_iter()))
                .map_err(|_| QueryError::Refused)?;
            Ok(vec![QueryCounters::default()])
        })
    }

    #[test]
    fn a_query_gets_the_frozen_time_and_the_wall_limit_of_the_turn() {
        let database = times();
        let limits = Limits {
            wall_time_ms: 2_000,
            ..grace_limits()
        };
        let out = call(
            "const at = async () => (await env.db.query('')).rows[0]; \
             const before = Date.now(); const first = await at(); \
             await new Promise((r) => setTimeout(r, 300)); \
             const second = await at(); \
             waitUntil((async () => { await new Promise((r) => setTimeout(r, 1)); \
               const late = await at(); \
               if (late.left <= 2000 || late.left > 5000) throw new Error('left ' + late.left) \
             })()); \
             return JSON.stringify([first.now === before, second.now - first.now >= 300, \
               first.left > 1000 && first.left <= 2000, second.left <= first.left - 250])",
            &database,
            limits,
        )
        .unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("[true,true,true,true]".into())
        );
        let grace = out.background.expect("a grace phase ran");
        assert_eq!(grace.error, None);
        assert_eq!(database.queries.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn a_query_in_the_grace_phase_gets_what_is_left_of_its_limit() {
        let limits = Limits {
            grace_ms: 1_000,
            ..Limits::default()
        };
        let out = call(
            "waitUntil((async () => { await new Promise((r) => setTimeout(r, 600)); \
               const { left } = (await env.db.query('')).rows[0]; \
               if (left <= 0 || left > 500) throw new Error('left ' + left) \
             })())",
            &times(),
            limits,
        )
        .unwrap();
        assert_eq!(out.background.expect("a grace phase ran").error, None);
    }

    /// V8 ends a run only in JavaScript, so the rows have to look themselves.
    #[test]
    fn rows_stop_when_the_run_is_over() {
        let (database, taken) = many(SqlValue::Null, usize::MAX);
        let limits = Limits {
            cpu_time_ms: 20,
            ..Limits::default()
        };
        let error = call(
            "return (await env.db.query('')).raw.length",
            &database,
            limits,
        );
        assert!(matches!(error, Err(RunError::CpuTimeout)), "{error:?}");
        // Far from the largest result.
        let taken = taken.load(Ordering::SeqCst);
        assert!(taken > 0 && taken < 1_000_000, "{taken}");
    }
}
