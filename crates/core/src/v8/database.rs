//! `env.db`: the global `env` of a prefix prepared with a database, and
//! `env.db.query()`. A query runs inside the call, on the customer's thread.
//!
//! No customer code may run while the database is held: it could wait for
//! itself. So parameters are read before, promises settle after, and the
//! arrays and objects of a result are only built in ways that call no setter.

use std::sync::Arc;
use std::time::Instant;

use crate::database::{
    Query, QueryCounters, QueryError, QueryRows, RowsRefused, SqlValue, Statement,
};
use crate::errors::RunError;
use crate::types::HostGlobalDef;
use crate::v8::globals::{data_global_value, define_global};
use crate::v8::isolate::with_short_isolate;
use crate::v8::runtable::{attributed_state, slot_table, WaitDeadline};
use crate::v8::ReasonCell;

const ENV: &str = "env";
const DB: &str = "db";

/// JavaScript's `Number.MAX_SAFE_INTEGER`.
const MAX_SAFE_INTEGER: i64 = (1 << 53) - 1;

const ERR_QUERY: &str = "ERR_DB_QUERY";
const ERR_INT_PRECISION: &str = "ERR_DB_INT_PRECISION";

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
    let query = v8::Function::builder(query_callback)
        .constructor_behavior(v8::ConstructorBehavior::Throw)
        .build(scope)
        .ok_or_else(failed)?;
    let query_key = key_string(scope, "query").ok_or_else(failed)?;
    query.set_name(query_key);
    let db = v8::Object::new(scope);
    db.create_data_property(scope, query_key.into(), query.into())
        .and_then(|_| env.create_data_property(scope, db_key, db.into()))
        .filter(|done| *done)
        .ok_or_else(failed)?;
    Ok(())
}

/// `env.db.query(sql, params?)`.
fn query_callback(
    scope: &mut v8::PinScope,
    args: v8::FunctionCallbackArguments,
    mut rv: v8::ReturnValue,
) {
    let Some(table) = slot_table(scope) else {
        return;
    };
    let Some(database) = table.database.as_deref() else {
        return;
    };
    let Some(resolver) = v8::PromiseResolver::new(scope) else {
        return;
    };
    rv.set(resolver.get_promise(scope).into());
    if attributed_state(scope, table).is_null() {
        let error = outside_a_run_error(scope);
        resolver.reject(scope, error);
        return;
    }

    let params = match read_params(scope, &args) {
        Ok(params) => params,
        Err(NoParams::Wrong(message)) => {
            let error = db_error(scope, ERR_QUERY, &message, None);
            resolver.reject(scope, error);
            return;
        }
        Err(NoParams::Thrown(error)) => {
            let error = v8::Local::new(scope, error);
            resolver.reject(scope, error);
            return;
        }
        Err(NoParams::RunEnds) => return,
    };
    let sql = args.get(0).to_rust_string_lossy(scope);
    let params: Vec<SqlValue<'_>> = params.iter().map(Param::borrow).collect();
    let started = Instant::now();
    // Every run has one: a wall limit of zero is refused.
    let deadline = table.wait_deadline.get().unwrap_or(WaitDeadline {
        at: started,
        guarded: false,
    });
    let query = Query {
        statements: &[Statement {
            sql: &sql,
            params: &params,
        }],
        now_ms: crate::webtypes::frozen_now_ms(scope).unwrap_or_else(crate::webtypes::wall_now_ms)
            as i64,
        deadline: deadline.at,
    };
    let mut rows = Rows {
        scope,
        names: Vec::new(),
        rows: Vec::new(),
        refused: None,
    };
    let done = database.query(&query, &mut rows);
    // From here on the database is free, and customer code may run.
    let Rows {
        scope,
        names,
        rows,
        refused,
    } = rows;
    // Whole milliseconds, so that a query is no finer clock than others.
    let duration_ms = started.elapsed().as_millis() as f64;
    let error = match done {
        Ok(counters) => {
            // One statement, so one entry.
            let counters = counters.first().copied().unwrap_or_default();
            if let Some(result) = result_object(scope, &names, &rows, counters, duration_ms) {
                resolver.resolve(scope, result.into());
            }
            return;
        }
        // The wall guard ends the run in a moment. Until then the call stays
        // open, so that the run always ends as a timeout.
        Err(QueryError::Failed { .. }) if deadline.guarded && Instant::now() >= deadline.at => {
            return
        }
        Err(QueryError::Failed {
            message,
            sqlite_code,
            ..
        }) => db_error(scope, ERR_QUERY, &message, sqlite_code),
        Err(QueryError::Refused) => match refused {
            Some(Unfit::Integer(column)) => {
                let name = names
                    .get(column)
                    .map(|name| name.to_rust_string_lossy(scope))
                    .unwrap_or_default();
                let message = format!(
                    "column '{name}' holds an integer outside JavaScript's safe integer range; \
                     read it as text: CAST(… AS TEXT)"
                );
                db_error(scope, ERR_INT_PRECISION, &message, None)
            }
            Some(Unfit::NoMemory) => {
                db_error(scope, ERR_QUERY, "a value does not fit into memory", None)
            }
            // The termination takes over once this callback returns.
            Some(Unfit::RunEnds) | None => return,
        },
    };
    resolver.reject(scope, error);
}

/// Marked like the error of a call to the host: a prefix that awaits it and
/// does not catch it fails.
fn outside_a_run_error<'s>(scope: &mut v8::PinScope<'s, '_>) -> v8::Local<'s, v8::Value> {
    let message = "env.db.query() cannot be called while a prefix evaluates: no run exists at \
                   that stage. Call it from a function exported by the prefix.";
    let message = v8::String::new(scope, message).unwrap_or_else(|| v8::String::empty(scope));
    let error = v8::Exception::error(scope, message);
    if let (Some(error), Some(key)) = (
        error.to_object(scope),
        key(scope, "__iso4_prefix_bridge_call"),
    ) {
        let yes = v8::Boolean::new(scope, true);
        error.create_data_property(scope, key, yes.into());
    }
    error
}

/// A parameter, copied out of JavaScript.
enum Param {
    Null,
    Integer(i64),
    Real(f64),
    Text(String),
    Blob(Vec<u8>),
}

impl Param {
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

enum NoParams {
    Wrong(String),
    /// Reading them ran customer code, which threw this.
    Thrown(v8::Global<v8::Value>),
    RunEnds,
}

/// Checks both arguments and reads the parameters. Elements can be getters.
fn read_params(
    scope: &mut v8::PinScope,
    args: &v8::FunctionCallbackArguments,
) -> Result<Vec<Param>, NoParams> {
    if !args.get(0).is_string() {
        return Err(NoParams::Wrong("the SQL must be a string".into()));
    }
    let list = args.get(1);
    if list.is_undefined() {
        return Ok(Vec::new());
    }
    let list = v8::Local::<v8::Array>::try_from(list)
        .map_err(|_| NoParams::Wrong("the parameters must be an array".into()))?;
    v8::tc_scope!(let tc, scope);
    let mut params = Vec::new();
    for i in 0..list.length() {
        let Some(value) = list.get_index(tc, i) else {
            return Err(match tc.exception() {
                Some(error) if !tc.has_terminated() => NoParams::Thrown(v8::Global::new(tc, error)),
                _ => NoParams::RunEnds,
            });
        };
        params.push(
            read_param(tc, value)
                .map_err(|what| NoParams::Wrong(format!("parameter {}: {what}", i + 1)))?,
        );
    }
    Ok(params)
}

/// Converts nothing that would call customer code, such as `toString`.
fn read_param(scope: &mut v8::PinScope, value: v8::Local<v8::Value>) -> Result<Param, String> {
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
            _ => Err("the bigint does not fit into a signed 64-bit integer".into()),
        };
    }
    if value.is_string() {
        return Ok(Param::Text(value.to_rust_string_lossy(scope)));
    }
    if let Ok(bytes) = v8::Local::<v8::Uint8Array>::try_from(value) {
        let mut copy = vec![0; bytes.byte_length()];
        let copied = bytes.copy_contents(&mut copy);
        copy.truncate(copied);
        return Ok(Param::Blob(copy));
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
    RunEnds,
}

/// Turns rows into arrays as SQLite steps through them.
struct Rows<'a, 's, 'i> {
    scope: &'a mut v8::PinScope<'s, 'i>,
    names: Vec<v8::Local<'s, v8::String>>,
    rows: Vec<v8::Local<'s, v8::Value>>,
    refused: Option<Unfit>,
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
        for name in names {
            let Some(name) = key_string(self.scope, name) else {
                return self.refuse(Unfit::NoMemory);
            };
            self.names.push(name);
        }
        Ok(())
    }

    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = SqlValue<'_>>,
    ) -> Result<(), RowsRefused> {
        // Only the return to JavaScript finishes a termination; until then the
        // rows would go on filling the heap.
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
            let mut unfit = None;
            for (column, value) in values.enumerate() {
                match to_js(inner, column, value) {
                    Ok(value) => row.push(value),
                    Err(why) => {
                        unfit = Some(why);
                        break;
                    }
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
                self.rows.push(row);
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
            // Through the isolate's allocator, so that it counts as its memory.
            let buffer = v8::ArrayBuffer::maybe_new(scope, bytes.len()).ok_or(Unfit::NoMemory)?;
            if let Some(data) = buffer.data() {
                // SAFETY: the buffer is new and has `bytes.len()` bytes.
                unsafe {
                    std::ptr::copy_nonoverlapping(
                        bytes.as_ptr(),
                        data.as_ptr().cast::<u8>(),
                        bytes.len(),
                    );
                }
            }
            v8::Uint8Array::new(scope, buffer, 0, bytes.len())
                .ok_or(Unfit::NoMemory)?
                .into()
        }
    })
}

fn safe_integer<'s>(scope: &mut v8::PinScope<'s, '_>, n: i64) -> Option<v8::Local<'s, v8::Value>> {
    (-MAX_SAFE_INTEGER..=MAX_SAFE_INTEGER)
        .contains(&n)
        .then(|| v8::Number::new(scope, n as f64).into())
}

/// `{ columns, raw, rows, meta }`. `rows` is built when it is first read.
fn result_object<'s>(
    scope: &mut v8::PinScope<'s, '_>,
    names: &[v8::Local<'s, v8::String>],
    rows: &[v8::Local<'s, v8::Value>],
    counters: QueryCounters,
    duration_ms: f64,
) -> Option<v8::Local<'s, v8::Object>> {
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
    put_number(scope, meta, "durationMs", duration_ms)?;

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
    Some(result)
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
    let message = "lastInsertRowid is outside JavaScript's safe integer range";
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
    use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU32, AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::Duration;

    use super::*;
    use crate::database::{Database, DatabaseBinding};
    use crate::link::Outbound;
    use crate::prefix::PrefixData;
    use crate::testval::{to_blob, TestValue as WireValue};
    use crate::v8::testsupport::{
        again_if, call_spec, stamped_link, until_in_order, value_of, Attempt, Sent,
    };
    use crate::v8::{
        alloc_run_token, core_loops, create_instance_core, init_platform, run_call_on_core,
        CallJob, CallOutcome, EpilogueSpec, FailureOutput, GraceStatus, Limits, OomRunLabel,
        Output, PrefixSpec, RoutedEvent, RunEvent, RunIo, RunTable,
    };
    use crate::warm::{spawn_instance, InstanceHandle};

    type Answer = dyn Fn(&Query<'_>, &mut dyn QueryRows) -> Result<Vec<QueryCounters>, QueryError>
        + Send
        + Sync;

    /// What one query brought to the stand-in.
    struct Seen {
        at: Instant,
        deadline: Instant,
        now_ms: i64,
        sql: String,
        params: Vec<String>,
    }

    /// Stands in for a database: notes each query and gives `answer`.
    struct StandIn {
        held: AtomicBool,
        /// A query came in while another one held the database.
        overlapped: AtomicBool,
        queries: AtomicUsize,
        seen: Mutex<Vec<Seen>>,
        /// Queries that ended in [`QueryError::Failed`].
        failures: AtomicUsize,
        answer: Box<Answer>,
    }

    impl Database for StandIn {
        fn query(
            &self,
            query: &Query<'_>,
            rows: &mut dyn QueryRows,
        ) -> Result<Vec<QueryCounters>, QueryError> {
            let at = Instant::now();
            if self.held.swap(true, Ordering::SeqCst) {
                self.overlapped.store(true, Ordering::SeqCst);
            }
            self.queries.fetch_add(1, Ordering::SeqCst);
            let [statement] = query.statements else {
                panic!("one statement at a time")
            };
            self.seen.lock().unwrap().push(Seen {
                at,
                deadline: query.deadline,
                now_ms: query.now_ms,
                sql: statement.sql.to_string(),
                params: statement.params.iter().map(|p| format!("{p:?}")).collect(),
            });
            let answer = (self.answer)(query, rows);
            if matches!(answer, Err(QueryError::Failed { .. })) {
                self.failures.fetch_add(1, Ordering::SeqCst);
            }
            self.held.store(false, Ordering::SeqCst);
            answer
        }
    }

    fn stand_in(
        answer: impl Fn(&Query<'_>, &mut dyn QueryRows) -> Result<Vec<QueryCounters>, QueryError>
            + Send
            + Sync
            + 'static,
    ) -> Arc<StandIn> {
        Arc::new(StandIn {
            held: AtomicBool::new(false),
            overlapped: AtomicBool::new(false),
            queries: AtomicUsize::new(0),
            seen: Mutex::new(Vec::new()),
            failures: AtomicUsize::new(0),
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
            "await env.db.query('  SELECT \\'ü\\', ?1 ;\\n ', [null, true, false, 7, -(2 ** 53 - 1), 2 ** 53, -0, 0.5, \
               9223372036854775807n, 'ü\\0', new Uint8Array([1, 2, 3]).subarray(1)]); \
             await env.db.query(''); return ''",
            &database,
        );
        let seen = database.seen.lock().unwrap();
        assert_eq!(seen[0].sql, "  SELECT 'ü', ?1 ;\n ");
        let params: Vec<_> = seen.iter().map(|query| &query.params).collect();
        let [given, omitted] = params[..] else {
            panic!("expected two queries, got {params:?}")
        };
        assert_eq!(
            given.join(" "),
            "Null Integer(1) Integer(0) Integer(7) Integer(-9007199254740991) \
             Real(9007199254740992.0) Integer(0) Real(0.5) Integer(9223372036854775807) \
             Text([195, 188, 0]) Blob([2, 3])"
        );
        assert!(omitted.is_empty(), "{omitted:?}");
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
                "parameter 1: the bigint does not fit into a signed 64-bit integer",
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

    #[test]
    fn the_duration_includes_the_time_in_the_database() {
        let took = Arc::new(Mutex::new(Duration::ZERO));
        let note = Arc::clone(&took);
        let database = stand_in(move |_, _| {
            let from = Instant::now();
            std::thread::sleep(Duration::from_millis(20));
            *note.lock().unwrap() = from.elapsed();
            Ok(vec![QueryCounters::default()])
        });
        let from = Instant::now();
        let reported = text(
            "return String((await env.db.query('')).meta.durationMs)",
            &database,
        );
        let most = from.elapsed().as_millis();
        let least = took.lock().unwrap().as_millis();
        let reported: u128 = reported.parse().unwrap();
        assert!(
            (least..=most).contains(&reported),
            "{reported} ms is not within {least} ms to {most} ms"
        );
    }

    #[test]
    fn an_integer_beyond_a_number_is_an_error() {
        for beyond in [MAX_SAFE_INTEGER + 1, -MAX_SAFE_INTEGER - 1] {
            let database = with_rows(
                &["id", "big"],
                vec![vec![SqlValue::Integer(1), SqlValue::Integer(beyond)]],
                QueryCounters::default(),
            );
            let out = text(
                "return await env.db.query('').then(() => 'no error', (e) => e.code + '|' + e.message)",
                &database,
            );
            assert_eq!(
                out,
                "ERR_DB_INT_PRECISION|column 'big' holds an integer outside JavaScript's safe \
                 integer range; read it as text: CAST(… AS TEXT)",
                "{beyond}"
            );

            let database = with_rows(
                &[],
                vec![],
                QueryCounters {
                    changes: 1,
                    last_insert_rowid: beyond,
                    ..QueryCounters::default()
                },
            );
            let out = text(
                "const { meta } = await env.db.query(''); \
                 const read = () => { try { return meta.lastInsertRowid } \
                   catch (e) { return e.code + '|' + e.message } }; \
                 return JSON.stringify([meta.changes, read(), read() === read()])",
                &database,
            );
            assert_eq!(
                out,
                "[1,\"ERR_DB_INT_PRECISION|lastInsertRowid is outside JavaScript's safe integer \
                 range\",true]",
                "{beyond}"
            );
        }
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
            "let depth = 0; \
             const again = (who) => { \
               if (depth > 0) return; \
               depth++; env.db.query(who, []); depth-- \
             }; \
             const params = [1, 2, 3]; \
             Object.defineProperty(params, 0, { get() { again('getter'); return 1 } }); \
             delete params[1]; delete params[2]; \
             Object.setPrototypeOf(params, new Proxy(Array.prototype, { \
               get(target, name, self) { again('proxy ' + name); return name === '1' ? 5 : 6 } })); \
             const hooks = [[Array.prototype, '0'], [Array.prototype, '1'], \
               [Object.prototype, 'columns'], [Object.prototype, 'raw'], [Object.prototype, 'rows'], \
               [Object.prototype, 'meta'], [Object.prototype, 'changes'], [Object.prototype, 'a']]; \
             for (const [on, name] of hooks) \
               Object.defineProperty(on, name, { configurable: true, \
                 set() { again('setter ' + name) }, get() { again('get ' + name) } }); \
             Object.defineProperty(Object.prototype, 'then', { configurable: true, \
               get() { again('then') } }); \
             const r = await env.db.query('outer', params); \
             const rows = r.rows; \
             for (const [on, name] of hooks) delete on[name]; \
             delete Object.prototype.then; \
             return JSON.stringify([r.raw, rows, r.columns])",
            &database,
        );
        assert_eq!(
            out,
            r#"[[[1,"x"],[1,"x"],[1,"x"]],"#.to_string()
                + r#"[{"a":1,"b":"x"},{"a":1,"b":"x"},{"a":1,"b":"x"}],["a","b"]]"#
        );
        assert!(!database.overlapped.load(Ordering::SeqCst));
        // Each parameter is read once and in order; `then` belongs to the promise.
        let seen = database.seen.lock().unwrap();
        let queries: Vec<_> = seen
            .iter()
            .map(|query| format!("{} [{}]", query.sql, query.params.join(", ")))
            .collect();
        assert_eq!(
            queries,
            [
                "getter []",
                "proxy 1 []",
                "proxy 2 []",
                "outer [Integer(1), Integer(5), Integer(6)]",
                "then []"
            ]
        );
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
            run("const e = await env.db.query('').catch(() => 'caught'); export const f = () => e"),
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

    #[test]
    fn a_global_with_another_name_may_be_anything() {
        init_platform();
        let globals = [
            HostGlobalDef::Data {
                name: "list".into(),
                blob: to_blob(&WireValue::Array(vec![])),
                enumerable: true,
            },
            HostGlobalDef::bridge("call"),
        ];
        for global in globals {
            let checked = check_env_global(std::slice::from_ref(&global), 0, "brand");
            assert!(checked.is_ok(), "{:?}", checked.err());
        }
    }

    /// Gives in place of a result the time SQL sees. Returns once the real clock
    /// is past that time, and fails if it does not get there.
    fn times() -> Arc<StandIn> {
        stand_in(|query, out| {
            out.columns(&mut ["now"].into_iter())
                .and_then(|()| out.row(&mut [SqlValue::Integer(query.now_ms)].into_iter()))
                .map_err(|_| QueryError::Refused)?;
            let gives_up = Instant::now() + Duration::from_secs(1);
            while crate::webtypes::wall_now_ms() as i64 <= query.now_ms {
                if Instant::now() >= gives_up {
                    return Err(QueryError::Failed {
                        message: "the real clock did not move on".into(),
                        sqlite_code: None,
                        statement: None,
                    });
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(vec![QueryCounters::default()])
        })
    }

    #[test]
    fn a_query_gets_the_frozen_time_and_the_wall_limit_of_the_turn() {
        let limits = Limits {
            wall_time_ms: 45_000,
            grace_ms: 60_000,
            ..Limits::default()
        };
        until_in_order(|| {
            let database = times();
            let (result, _, sent) = call_with_host(
                "const frozen = async () => { \
                   const now = Date.now(); \
                   env.db.query('lets the real clock move on'); \
                   return (await env.db.query('')).rows[0].now === now \
                 }; \
                 const first = await frozen(); \
                 await new Promise((r) => setTimeout(r, 300)); \
                 const second = await frozen(); \
                 waitUntil((async () => { await new Promise((r) => setTimeout(r, 1)); \
                   if (!await frozen()) throw new Error('not the frozen time') \
                 })()); \
                 return [first, second].join('|')",
                Arc::clone(&database),
                limits,
            );
            let failures = database.failures.load(Ordering::SeqCst);
            again_if(failures > 0, "the real clock did not move on")?;
            let out = result.map_err(|failure| failure.error).unwrap();
            assert_eq!(value_of(&out), WireValue::String("true|true".into()));
            let grace = out.background.expect("a grace phase ran");
            assert_eq!((grace.status, grace.error), (GraceStatus::Settled, None));
            let seen = database.seen.lock().unwrap();
            assert_eq!(seen.len(), 6);
            assert!(seen[2].now_ms - seen[0].now_ms >= 300);
            // Two queries in each turn; the grace phase begins in the second.
            for query in &seen[..4] {
                assert_limit_left(query, &sent, seen[0].at, limits.wall_time_ms);
            }
            for query in &seen[4..] {
                assert_limit_left(query, &sent, seen[2].at, limits.grace_ms);
            }
            Ok(())
        });
    }

    #[test]
    fn a_query_in_the_grace_phase_gets_what_is_left_of_its_limit() {
        let limits = Limits {
            wall_time_ms: 45_000,
            grace_ms: 60_000,
            ..Limits::default()
        };
        let database = nothing();
        let (result, _, sent) = call_with_host(
            "waitUntil((async () => { await new Promise((r) => setTimeout(r, 600)); \
               await env.db.query('') })())",
            Arc::clone(&database),
            limits,
        );
        let out = result.map_err(|failure| failure.error).unwrap();
        let grace = out.background.expect("a grace phase ran");
        assert_eq!((grace.status, grace.error), (GraceStatus::Settled, None));
        let seen = database.seen.lock().unwrap();
        assert_eq!(seen.len(), 1);
        assert_limit_left(&seen[0], &sent, sent.started(), limits.grace_ms);
    }

    /// Gives up only once its deadline has passed.
    fn too_late() -> Arc<StandIn> {
        stand_in(|query, _| {
            std::thread::sleep(query.deadline.saturating_duration_since(Instant::now()));
            Err(QueryError::Failed {
                message: "database is locked".into(),
                sqlite_code: Some("SQLITE_BUSY"),
                statement: Some(0),
            })
        })
    }

    /// How a run ended, the streamed text or why the stream broke off (`None` if
    /// the stream did not end), and the run's own stamps.
    type Ended = (
        Result<Output, FailureOutput>,
        Option<Result<String, String>>,
        Arc<Sent>,
    );

    fn call_with_host(body: &str, database: Arc<StandIn>, limits: Limits) -> Ended {
        call_on(&instance_of(body, database), limits)
    }

    /// An instance whose calls run `body`.
    fn instance_of(body: &str, database: Arc<StandIn>) -> InstanceHandle {
        init_platform();
        let id = crate::types::DatabaseId {
            worker: [1; 16],
            store: [2; 16],
            owner: 3,
        };
        let prefix = Arc::new(PrefixData {
            id: 0,
            code: format!("export async function f() {{ {body} }}"),
            filename: None,
            hash: [0; 16],
            heap: Default::default(),
            globals: Vec::new(),
            declared_globals: Vec::new(),
            declared_imports: Vec::new(),
            code_cache: Default::default(),
            database: Some(DatabaseBinding { id, database }),
        });
        let brand_key = crate::webcodec::brand_key_for_token(&[0xab; 16]);
        spawn_instance(&core_loops().expect("core loops"), prefix, 0, brand_key)
    }

    /// Calls the instance with a host that can take one stream.
    fn call_on(instance: &InstanceHandle, limits: Limits) -> Ended {
        let (link, host, sent) = stamped_link();
        let (done, outcome) = crossbeam_channel::bounded(1);
        let token = alloc_run_token();
        let job = Box::new(CallJob {
            token,
            limits,
            globals: Vec::new(),
            io: RunIo::Instance { link },
            observer: Arc::clone(&sent) as _,
            call_id_counter: Arc::new(AtomicU32::new(0)),
            call: call_spec("f", &[]),
            epilogue: Some(EpilogueSpec {
                run_id: 1,
                report_memory: false,
            }),
            release: Some(Box::new(move |outcome| {
                done.send(outcome).ok();
            })),
            ctl_slot: None,
            place: None,
        });
        instance
            .sender()
            .send(RoutedEvent::new(token, RunEvent::Job(job)))
            .expect("the instance takes the job");
        let outcome = outcome
            .recv_timeout(Duration::from_secs(120))
            .expect("the run ends");
        let (mut text, mut streamed) = (String::new(), None);
        for (_, message) in host.try_iter() {
            match message {
                Outbound::StreamChunk { .. } | Outbound::StreamEnd { .. } if streamed.is_some() => {
                    panic!("after the end of the stream: {message:?}")
                }
                Outbound::StreamChunk { data, .. } => text += &String::from_utf8(data).unwrap(),
                Outbound::StreamEnd { error, .. } => {
                    streamed = Some(error.map_or(Ok(std::mem::take(&mut text)), Err));
                }
                _ => {}
            }
        }
        (outcome.result, streamed, sent)
    }

    const LATE: &str = "const late = () => env.db.query('').then(() => 'no error', \
                          (e) => [e.code, e.sqliteCode, e.message].join('|'));";
    const LATE_ERROR: &str = "ERR_DB_QUERY|SQLITE_BUSY|database is locked";

    /// The machine may use up the limit before the first query comes in; then the
    /// attempt says nothing.
    fn query_came_in_time(database: &StandIn, sent: &Sent, limit_ms: u32) -> Attempt {
        let started = sent.started();
        let spent = match database.seen.lock().unwrap().first() {
            Some(query) => query.at - started,
            None => started.elapsed(),
        };
        let over = spent >= Duration::from_millis(limit_ms.into());
        again_if(over, "the limit was over before the first query came in")
    }

    /// No wall guard ends such a turn, so the error has to arrive.
    #[test]
    fn a_late_failure_reaches_a_body_that_still_streams() {
        let limits = Limits {
            wall_time_ms: 2_000,
            ..Limits::default()
        };
        let body =
            format!("{LATE} async function* g() {{ yield await late() }} return new Response(g())");
        until_in_order(|| {
            let database = too_late();
            let (result, streamed, sent) = call_with_host(&body, Arc::clone(&database), limits);
            query_came_in_time(&database, &sent, limits.wall_time_ms)?;
            assert_eq!(streamed, Some(Ok(LATE_ERROR.to_string())));
            assert!(result.is_ok(), "{:?}", result.err());
            Ok(())
        });
    }

    #[test]
    fn a_late_failure_reaches_wait_until_beside_an_open_stream() {
        let limits = Limits {
            grace_ms: 1_000,
            ..Limits::default()
        };
        let body = format!(
            "{LATE} let say; const said = new Promise((r) => {{ say = r }}); \
             waitUntil((async () => {{ await new Promise((r) => setTimeout(r, 1)); \
               say(await late()) }})()); \
             async function* g() {{ yield await said }} return new Response(g())"
        );
        until_in_order(|| {
            let database = too_late();
            let (result, streamed, sent) = call_with_host(&body, Arc::clone(&database), limits);
            query_came_in_time(&database, &sent, limits.grace_ms)?;
            assert_eq!(streamed, Some(Ok(LATE_ERROR.to_string())));
            assert!(result.is_ok(), "{:?}", result.err());
            Ok(())
        });
    }

    /// In the turn that starts the call, and in a later one.
    #[test]
    fn a_late_failure_under_the_wall_guard_is_a_timeout() {
        let limits = Limits {
            wall_time_ms: 2_000,
            ..Limits::default()
        };
        for before in ["", "await new Promise((r) => setTimeout(r, 1));"] {
            let body = format!("{LATE} {before} return await late()");
            until_in_order(|| {
                let database = too_late();
                let (result, _, sent) = call_with_host(&body, Arc::clone(&database), limits);
                query_came_in_time(&database, &sent, limits.wall_time_ms)?;
                let error = result.map(|_| ()).unwrap_err().error;
                assert!(matches!(error, RunError::WallTimeout), "{error:?}");
                assert_eq!(database.failures.load(Ordering::SeqCst), 1, "{before}");
                Ok(())
            });
        }
    }

    /// A deadline that has passed, and a guard that does not fire: this shows
    /// what customer code could see before the guard does.
    #[test]
    fn a_late_failure_under_the_wall_guard_leaves_the_call_open() {
        init_platform();
        let table = Arc::new(AtomicPtr::<RunTable>::default());
        let of_the_core = Arc::clone(&table);
        let guarded = Arc::new(AtomicBool::new(false));
        let was_guarded = Arc::clone(&guarded);
        let stand_in = stand_in(move |query, _| {
            // SAFETY: a query runs inside a call, and the core that owns
            // the table outlives it.
            let table = unsafe { &*of_the_core.load(Ordering::SeqCst) };
            if query.statements[0].sql == "pass" {
                let passed = WaitDeadline::guarded(Instant::now());
                table.wait_deadline.set(Some(passed));
                return Ok(vec![QueryCounters::default()]);
            }
            let deadline = table.wait_deadline.get();
            was_guarded.store(deadline.is_some_and(|d| d.guarded), Ordering::SeqCst);
            Err(QueryError::Failed {
                message: "database is locked".into(),
                sqlite_code: Some("SQLITE_BUSY"),
                statement: Some(0),
            })
        });
        let database: Arc<dyn Database> = Arc::clone(&stand_in) as _;
        let spec = PrefixSpec {
            code: "export async function f() { await env.db.query('pass'); \
                     return await Promise.race([ \
                       env.db.query('').then(() => 'a result', () => 'an error'), \
                       new Promise((r) => setTimeout(() => r('open'), 1))]) }",
            filename: "<prefix>",
            globals: &[],
            code_cache: None,
            database: Some(&database),
        };
        let mut core = create_instance_core(spec, &[], 0, OomRunLabel::NONE, None)
            .map_err(|failure| failure.error)
            .unwrap();
        let of_the_core: *const RunTable = &*core.run_table;
        table.store(of_the_core.cast_mut(), Ordering::SeqCst);
        let outcome = run_call_on_core(
            &mut core,
            &[],
            Limits::default(),
            &[],
            &[],
            RunIo::None,
            Arc::new(AtomicU32::new(0)),
            &call_spec("f", &[]),
        );
        let out = outcome.result.map_err(|failure| failure.error).unwrap();
        assert_eq!(value_of(&out), WireValue::String("open".into()));
        let seen = stand_in.seen.lock().unwrap();
        assert_eq!(seen.len(), 2, "both queries reach the database");
        assert!(seen[1].deadline <= seen[1].at, "the deadline has passed");
        assert!(
            guarded.load(Ordering::SeqCst),
            "the deadline is the guard's"
        );
        assert_eq!(stand_in.failures.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_run_that_ends_while_parameters_are_read_queries_no_more() {
        let limits = Limits {
            wall_time_ms: 2_000,
            ..Limits::default()
        };
        let body = "const params = []; \
                    Object.defineProperty(params, 0, { get() { env.db.query('reading'); for (;;); } }); \
                    await env.db.query('', params).catch(() => env.db.query('again'))";
        until_in_order(|| {
            let database = nothing();
            let (result, _, sent) = call_with_host(body, Arc::clone(&database), limits);
            query_came_in_time(&database, &sent, limits.wall_time_ms)?;
            let error = result.map(|_| ()).unwrap_err().error;
            assert!(matches!(error, RunError::WallTimeout), "{error:?}");
            let seen = database.seen.lock().unwrap();
            let queries: Vec<_> = seen.iter().map(|query| query.sql.as_str()).collect();
            assert_eq!(queries, ["reading"]);
            Ok(())
        });
    }

    /// The turn of `query` began after `before`, with `left` of its limit.
    fn assert_deadline(query: &Seen, before: Instant, left: Duration) {
        let (earliest, latest) = (before + left, query.at + left);
        assert!(
            earliest <= query.deadline && query.deadline <= latest,
            "{:?} too early, {:?} too late",
            earliest.saturating_duration_since(query.deadline),
            query.deadline.saturating_duration_since(latest)
        );
    }

    /// The deadline is what the turns from that of `first` on, and the waits
    /// between them, left of the limit.
    fn assert_limit_left(query: &Seen, sent: &Sent, first: Instant, limit_ms: u32) {
        let (began, counted) = sent.turn_at(first, query.at);
        let limit = Duration::from_millis(limit_ms.into());
        assert_deadline(query, began, limit.saturating_sub(counted));
    }

    /// In the call that starts the instance, and in one on the warm instance.
    #[test]
    fn the_first_query_of_a_warm_call_gets_the_wall_limit() {
        let database = nothing();
        let limits = Limits {
            wall_time_ms: 45_000,
            ..Limits::default()
        };
        let whole = Duration::from_millis(limits.wall_time_ms.into());
        let instance = instance_of("await env.db.query('')", Arc::clone(&database));
        for call in 0..2 {
            let before = Instant::now();
            let (result, ..) = call_on(&instance, limits);
            assert!(result.is_ok(), "{:?}", result.err());
            let seen = database.seen.lock().unwrap();
            assert_eq!(seen.len(), call + 1);
            assert_deadline(&seen[call], before, whole);
        }
    }

    /// Once the background work is done, its limit binds the stream no more.
    #[test]
    fn a_stream_that_outlives_wait_until_gets_the_whole_wall_limit() {
        let limits = Limits {
            wall_time_ms: 45_000,
            grace_ms: 1_000,
            ..Limits::default()
        };
        // The first query runs in the turn before that of the second.
        let body = "const pause = () => new Promise((r) => setTimeout(r, 1)); \
                    const work = pause(); waitUntil(work); \
                    async function* g() { await work; env.db.query(''); \
                      await pause(); await env.db.query(''); yield 'done' } \
                    return new Response(g())";
        let database = nothing();
        let (result, streamed, _) = call_with_host(body, Arc::clone(&database), limits);
        assert_eq!(streamed, Some(Ok("done".to_string())));
        assert!(result.is_ok(), "{:?}", result.err());
        let seen = database.seen.lock().unwrap();
        assert_eq!(seen.len(), 2);
        let whole = Duration::from_millis(limits.wall_time_ms.into());
        assert_deadline(&seen[1], seen[0].at, whole);
    }

    #[test]
    fn a_value_that_does_not_fit_into_memory_is_an_error_with_a_code() {
        let database = stand_in(|_, out| {
            out.columns(&mut ["x"].into_iter())
                .and_then(|()| out.row(&mut [SqlValue::Blob(&vec![0; 64 << 20])].into_iter()))
                .map_err(|_| QueryError::Refused)?;
            Ok(vec![QueryCounters::default()])
        });
        let code = "export const f = () => env.db.query('').then(() => 'no error', \
                      (e) => [e.name, e.code, e.message].join('|'))";
        let outcome = attempt(code, &[], Some(database), 32, Limits::default())
            .map_err(|failure| failure.error)
            .unwrap();
        let out = outcome.result.map_err(|failure| failure.error).unwrap();
        assert_eq!(
            value_of(&out),
            WireValue::String("Error|ERR_DB_QUERY|a value does not fit into memory".into())
        );
    }

    /// No JavaScript runs between two rows, so the rows have to look for the end
    /// of the run themselves.
    #[test]
    fn rows_stop_when_the_run_is_over_its_memory() {
        let refused = Arc::new(AtomicBool::new(false));
        let note = Arc::clone(&refused);
        let database = stand_in(move |_, out| {
            out.columns(&mut ["x"].into_iter())
                .map_err(|_| QueryError::Refused)?;
            for _ in 0..100_000_000 {
                let row = out.row(&mut [SqlValue::Text(&[b'x'; 1000])].into_iter());
                if row.is_err() {
                    note.store(true, Ordering::SeqCst);
                    return Err(QueryError::Refused);
                }
            }
            Ok(vec![QueryCounters::default()])
        });
        let code = "export async function f() { return (await env.db.query('')).raw.length }";
        let outcome = attempt(code, &[], Some(database), 32, Limits::default())
            .map_err(|failure| failure.error)
            .unwrap();
        let error = outcome.result.map(|_| ()).map_err(|failure| failure.error);
        assert!(matches!(error, Err(RunError::MemoryLimit)), "{error:?}");
        assert!(refused.load(Ordering::SeqCst), "no row was refused");
    }
}
