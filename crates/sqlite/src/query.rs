//! Statements with plain values, one or several that are saved together: what
//! they return, what they changed, and the names of SQLite's error codes.

use rusqlite::types::ValueRef;
use std::cell::Cell;

use rusqlite::fallible_iterator::FallibleIterator as _;
use rusqlite::{ffi, Batch, Connection, StatementStatus};

use crate::hooks::Hooks;
use crate::rules::{self, MAX_MEMORY, MAX_VALUE};
use crate::stop::{self, Stop};
use crate::{interrupted, no_memory, storage_failed, vfs, Database};

/// What statements get from the run they belong to.
pub struct Run<'a> {
    /// What SQL sees as the current time, in Unix milliseconds.
    pub now_ms: i64,
    /// Asked often. Once it says so, the statement ends, and no other begins.
    pub stop: &'a dyn Fn() -> bool,
    /// What SQL's own `last_insert_rowid()` gives. What succeeds writes back
    /// what it is then.
    pub last_rowid: &'a Cell<i64>,
}

/// One of a batch.
pub struct Statement<'a> {
    pub sql: &'a str,
    pub params: &'a [ValueRef<'a>],
}

/// Takes what a statement returns. The values are only borrowed; after the
/// first [`Refused`] nothing more comes.
pub trait Output {
    /// Once for each statement, before its first row, also if there is no row.
    fn columns(&mut self, names: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused>;
    /// As many values as there are columns.
    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>,
    ) -> Result<(), Refused>;
}

/// The [`Output`] does not take a value; it knows why itself.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Refused;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counters {
    /// Rows the statement itself inserted, changed or deleted.
    pub changes: u64,
    /// 0 if the statement inserted nothing.
    pub last_insert_rowid: i64,
    /// At least this many: the steps of full scans, or the rows returned if
    /// those are more. SQLite does not count rows it finds through an index.
    pub rows_read: u64,
    /// `changes` and what triggers and foreign keys changed.
    pub rows_written: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    Failed {
        message: String,
        /// The name of SQLite's extended code; none if SQLite never saw the
        /// statement or its values.
        code: Option<&'static str>,
    },
    /// SQL that is not allowed. Nothing of it is saved.
    Blocked(String),
    /// The [`Output`] refused a value. Nothing of it is saved.
    Refused,
}

/// Why nothing of a batch is saved.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BatchError {
    /// Counted from 0; none if it was no single one, such as a deferred foreign
    /// key, which SQLite looks at only in the end.
    pub statement: Option<usize>,
    pub error: QueryError,
}

impl From<rusqlite::Error> for BatchError {
    fn from(e: rusqlite::Error) -> Self {
        Self {
            statement: None,
            error: e.into(),
        }
    }
}

impl QueryError {
    fn before_sqlite(message: impl Into<String>) -> Self {
        Self::Failed {
            message: message.into(),
            code: None,
        }
    }
}

/// SQLite only says "string or blob too big".
const TOO_BIG: &str = "a value, or a row that is stored, can have at most 2 MB";
const NO_MEMORY: &str = "out of memory: SQL that runs at the same time can use 64 MB in all";
const _: () = assert!(MAX_MEMORY == 64 * 1024 * 1024);

impl From<Refused> for QueryError {
    fn from(_: Refused) -> Self {
        Self::Refused
    }
}

impl From<rusqlite::Error> for QueryError {
    fn from(e: rusqlite::Error) -> Self {
        let (error, message) = match e {
            rusqlite::Error::SqliteFailure(error, message) => (error, message),
            // Its own text repeats the whole statement.
            rusqlite::Error::SqlInputError { error, msg, .. } => (error, Some(msg)),
            rusqlite::Error::MultipleStatement => {
                return Self::before_sqlite("only one statement can run at a time")
            }
            rusqlite::Error::Empty => return Self::before_sqlite("there is no SQL statement"),
            other => return Self::before_sqlite(other.to_string()),
        };
        let message = message.map(|text| match text.as_str() {
            "string or blob too big" => TOO_BIG.to_owned(),
            "out of memory" => NO_MEMORY.to_owned(),
            _ => text,
        });
        Self::Failed {
            message: message
                .unwrap_or_else(|| ffi::code_to_str(error.extended_code.get()).to_owned()),
            code: Some(code_name(error.extended_code.get())),
        }
    }
}

impl Database {
    /// Runs one statement. If it is stopped, it ends with `SQLITE_INTERRUPT` and
    /// nothing of it is saved.
    ///
    /// As with [`Database::run`], look at [`Database::failure`] after an error.
    pub fn query(
        &self,
        of: &Run<'_>,
        sql: &str,
        params: &[ValueRef<'_>],
        output: &mut impl Output,
    ) -> Result<Counters, QueryError> {
        let before = of.last_rowid.get();
        let counters = self.query_unsaved(of, sql, params, output)?;
        self.save().inspect_err(|_| of.last_rowid.set(before))?;
        Ok(counters)
    }

    /// [`Database::query`] without the save. If [`Database::is_unsaved`] after
    /// it, SQLite has committed what storage does not know yet: nothing else may
    /// run before [`Database::save`], which can happen on another thread.
    pub fn query_unsaved(
        &self,
        of: &Run<'_>,
        sql: &str,
        params: &[ValueRef<'_>],
        output: &mut impl Output,
    ) -> Result<Counters, QueryError> {
        self.unsaved(of, || self.run_one(sql, params, output))
    }

    /// Runs the statements one after another in one transaction: one save, or
    /// after an error none. Otherwise like [`Database::query_unsaved`].
    pub fn batch_unsaved(
        &self,
        of: &Run<'_>,
        statements: &[Statement<'_>],
        output: &mut impl Output,
    ) -> Result<Vec<Counters>, BatchError> {
        let work = || {
            let mut counters = Vec::with_capacity(statements.len());
            for (i, statement) in statements.iter().enumerate() {
                let failed = |error| BatchError {
                    statement: Some(i),
                    error,
                };
                if stop::must_stop() {
                    return Err(failed(interrupted().into()));
                }
                let Statement { sql, params } = statement;
                let done = self.run_one(sql, params, output);
                counters.push(done.map_err(failed)?);
            }
            Ok(counters)
        };
        let done = self.unsaved(of, || transaction(&self.connection, work));
        done.map_err(|mut e| {
            if let (None, QueryError::Failed { message, .. }) = (e.statement, &mut e.error) {
                message.push_str("; nothing of the batch is saved");
            }
            e
        })
    }

    /// Runs all statements of a text, which have no parameters, in one
    /// transaction. What they return is dropped. Otherwise like
    /// [`Database::query_unsaved`].
    pub fn exec_unsaved(&self, of: &Run<'_>, sql: &str) -> Result<(), QueryError> {
        let work = || {
            no_nul(sql)?;
            let mut statements = Batch::new(&self.connection, sql);
            loop {
                if stop::must_stop() {
                    return Err(interrupted().into());
                }
                // Each only once those before it ran: it can need their tables.
                let next = self.hooks.compile(&self.connection, || statements.next())?;
                let Some(mut statement) = next else {
                    return Ok(());
                };
                let Some(own) = statement.expanded_sql() else {
                    return Err(no_memory().into());
                };
                if statement.parameter_count() > 0 {
                    return Err(QueryError::before_sqlite(
                        "env.db.exec() takes no parameters; use env.db.query() or env.db.batch()",
                    ));
                }
                run_compiled(
                    &self.connection,
                    &self.hooks,
                    &mut statement,
                    &own,
                    &[],
                    &mut Dropped,
                )?;
            }
        };
        self.unsaved(of, || transaction(&self.connection, work))
    }

    /// `work` with everything that belongs to a run. After an error of it
    /// nothing is committed.
    fn unsaved<T, E: Fails>(
        &self,
        of: &Run<'_>,
        work: impl FnOnce() -> Result<T, E>,
    ) -> Result<T, E> {
        let _clock = vfs::Clock::set(of.now_ms);
        let _rules = self.hooks.rules();
        let _stop = Stop::set(of.stop);
        let _later = vfs::Later::set();
        // SAFETY: the connection is open.
        unsafe {
            ffi::sqlite3_set_last_insert_rowid(self.connection.handle(), of.last_rowid.get());
        }
        let done = work();
        // Also if it was taken back.
        if self.hooks.changes_schema() {
            self.kept.clear(&self.connection);
        }
        self.share_memory();
        // An error has to mean that nothing is saved.
        if done.is_err() && self.is_unsaved() {
            self.control(vfs::DISCARD);
        }
        let done = done.map_err(|mut e| {
            let error = e.error();
            match self.hooks.refused() {
                Some(why) => *error = QueryError::Blocked(why),
                // SQLite may call it something else, such as out of memory.
                None if stop::told() && *error != QueryError::Refused => {
                    *error = interrupted().into();
                }
                None => {}
            }
            e
        })?;
        if self.failure().is_some() {
            return Err(storage_failed().into());
        }
        of.last_rowid.set(self.connection.last_insert_rowid());
        Ok(done)
    }

    fn run_one(
        &self,
        sql: &str,
        params: &[ValueRef<'_>],
        output: &mut impl Output,
    ) -> Result<Counters, QueryError> {
        no_nul(sql)?;
        let (connection, hooks) = (&self.connection, &*self.hooks);
        let trimmed = sql.trim_matches(BLANKS);
        // For the cache rusqlite cuts off what Rust calls a blank, and each
        // further statement takes more of the stack. SQLite needs a character
        // after the start of a comment, and counts blanks for the limit.
        let simple = trimmed.trim() == trimmed
            && trimmed.matches(';').count() < 10
            && !trimmed.ends_with("/*")
            && sql.len() <= rules::MAX_SQL;
        if !simple || hooks.changes_schema() {
            let mut statement = hooks.compile(connection, || {
                let mut statements = Batch::new(connection, sql);
                let first = statements.next()?.ok_or(rusqlite::Error::Empty)?;
                match statements.next()? {
                    None => Ok(first),
                    Some(_) => Err(rusqlite::Error::MultipleStatement),
                }
            })?;
            return run_compiled(connection, hooks, &mut statement, sql, params, output);
        }
        let sql = trimmed;
        let mut taken = self.kept.take(connection, hooks, sql)?;
        let done = run_compiled(connection, hooks, &mut taken.statement, sql, params, output);
        self.kept.put_back(sql, taken);
        done
    }

    /// Idle databases keep no cache once all together use half of what they may,
    /// so that the other half is there for whoever runs something.
    fn share_memory(&self) {
        // SAFETY: the first reads a counter; the connection is open.
        unsafe {
            if ffi::sqlite3_memory_used() > MAX_MEMORY / 2 {
                self.kept.clear(&self.connection);
                ffi::sqlite3_db_release_memory(self.connection.handle());
            }
        }
    }
}

/// An error that can come from SQLite itself.
trait Fails: From<rusqlite::Error> {
    fn error(&mut self) -> &mut QueryError;
}

impl Fails for QueryError {
    fn error(&mut self) -> &mut QueryError {
        self
    }
}

impl Fails for BatchError {
    fn error(&mut self) -> &mut QueryError {
        &mut self.error
    }
}

/// What SQLite skips between words. Others, such as U+00A0, are letters of a name.
const BLANKS: [char; 5] = [' ', '\t', '\n', '\x0c', '\r'];

/// Takes no notice of what comes back.
struct Dropped;

impl Output for Dropped {
    fn columns(&mut self, _: &mut dyn ExactSizeIterator<Item = &str>) -> Result<(), Refused> {
        Ok(())
    }

    fn row(&mut self, _: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>) -> Result<(), Refused> {
        Ok(())
    }
}

/// SQLite would stop reading there and run what came before.
fn no_nul(sql: &str) -> Result<(), QueryError> {
    if sql.contains('\0') {
        return Err(QueryError::before_sqlite("the SQL holds a NUL character"));
    }
    Ok(())
}

/// `sql` is the text of `statement`.
fn run_compiled(
    connection: &Connection,
    hooks: &Hooks,
    statement: &mut rusqlite::Statement<'_>,
    sql: &str,
    params: &[ValueRef<'_>],
    output: &mut impl Output,
) -> Result<Counters, QueryError> {
    if rules::is_vacuum_into(connection, sql)? {
        return Err(QueryError::Blocked(rules::VACUUM_INTO.into()));
    }
    let expected = statement.parameter_count();
    if params.len() != expected {
        return Err(QueryError::before_sqlite(format!(
            "the statement takes {expected} parameters, {} were given",
            params.len()
        )));
    }
    for (i, param) in params.iter().enumerate() {
        if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = param {
            if bytes.len() > MAX_VALUE {
                return Err(QueryError::Failed {
                    message: format!("parameter {}: {TOO_BIG}", i + 1),
                    code: Some("SQLITE_TOOBIG"),
                });
            }
        }
        // SQLite copies them, up to 200 MB in all.
        if stop::must_stop() {
            return Err(interrupted().into());
        }
        statement.raw_bind_parameter(i + 1, *param)?;
    }
    let written_before = connection.total_changes();
    statement.reset_status(StatementStatus::FullscanStep);
    let (returned, scanned) = if hooks.alters() {
        transaction(connection, || {
            let before = reserved_names(connection)?;
            let done = step(statement, output)?;
            match reserved_names(connection)?
                .into_iter()
                .find(|n| !before.contains(n))
            {
                Some(name) => Err(QueryError::Blocked(rules::reserved(&name))),
                None => Ok(done),
            }
        })?
    } else if !statement.readonly() && statement.column_count() > 0 {
        transaction(connection, || step(statement, output))?
    } else {
        step(statement, output)?
    };
    let rows_written = connection.total_changes() - written_before;
    // Only a statement that changes rows sets SQLite's own number anew.
    let changes = if rows_written == 0 {
        0
    } else {
        connection.changes()
    };
    Ok(Counters {
        changes,
        last_insert_rowid: hooks.last_insert_rowid(connection, changes),
        // The first row of a scan is no step.
        rows_read: returned.max(if scanned == 0 { 0 } else { scanned + 1 }),
        rows_written,
    })
}

/// The names in the schema that belong to the runtime.
fn reserved_names(connection: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut statement = connection.prepare("SELECT name FROM main.sqlite_schema")?;
    let names = statement.query_map([], |row| row.get::<_, String>(0))?;
    names
        .filter(|name| name.as_ref().map_or(true, |name| rules::is_reserved(name)))
        .collect()
}

/// Saves what `work` changes only if it succeeds. On its own, a statement that
/// writes and returns rows is saved also when its rows are not read to the end.
fn transaction<T, E: From<rusqlite::Error>>(
    connection: &Connection,
    work: impl FnOnce() -> Result<T, E>,
) -> Result<T, E> {
    if !connection.is_autocommit() {
        return work();
    }
    connection.execute_batch("BEGIN")?;
    let done = work().and_then(|done| {
        connection.execute_batch("COMMIT")?;
        Ok(done)
    });
    stop::end();
    // Some errors have ended the transaction already. The interrupt for a stop
    // comes from another thread and can also hit the rollback.
    while done.is_err() && !connection.is_autocommit() {
        match connection.execute_batch("ROLLBACK") {
            Err(e) if e.sqlite_error_code() == Some(ffi::ErrorCode::OperationInterrupted) => {}
            _ => break,
        }
    }
    done
}

/// Runs the statement to its end. The rows it returned, and the steps of its
/// full scans.
fn step(
    statement: &mut rusqlite::Statement<'_>,
    output: &mut impl Output,
) -> Result<(u64, u64), QueryError> {
    let mut returned = 0;
    let mut rows = statement.raw_query();
    while let Some(row) = rows.next()? {
        // Only right after the first step: it may compile the statement again.
        let statement: &rusqlite::Statement<'_> = row.as_ref();
        if returned == 0 {
            output.columns(&mut statement.column_names())?;
        }
        returned += 1;
        output.row(&mut Values {
            row,
            at: 0,
            count: statement.column_count(),
        })?;
    }
    drop(rows);
    if returned == 0 {
        output.columns(&mut statement.column_names())?;
    }
    let scanned = statement.reset_status(StatementStatus::FullscanStep) as u64;
    Ok((returned, scanned))
}

struct Values<'a> {
    row: &'a rusqlite::Row<'a>,
    at: usize,
    count: usize,
}

impl<'a> Iterator for Values<'a> {
    type Item = ValueRef<'a>;

    fn next(&mut self) -> Option<ValueRef<'a>> {
        if self.at == self.count {
            return None;
        }
        // Fails only for a column that does not exist.
        let value = self.row.get_ref(self.at).ok()?;
        self.at += 1;
        Some(value)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        (self.count - self.at, Some(self.count - self.at))
    }
}

impl ExactSizeIterator for Values<'_> {}

macro_rules! names {
    ($code:expr, $($name:ident)*) => {
        match $code {
            $(ffi::$name => Some(stringify!($name)),)*
            _ => None,
        }
    };
}

fn code_name(code: i32) -> &'static str {
    known_name(code)
        .or_else(|| known_name(code & 0xff))
        .unwrap_or("SQLITE_ERROR")
}

fn known_name(code: i32) -> Option<&'static str> {
    names!(code,
        SQLITE_ERROR
        SQLITE_INTERNAL
        SQLITE_PERM
        SQLITE_ABORT
        SQLITE_BUSY
        SQLITE_LOCKED
        SQLITE_NOMEM
        SQLITE_READONLY
        SQLITE_INTERRUPT
        SQLITE_IOERR
        SQLITE_CORRUPT
        SQLITE_NOTFOUND
        SQLITE_FULL
        SQLITE_CANTOPEN
        SQLITE_PROTOCOL
        SQLITE_EMPTY
        SQLITE_SCHEMA
        SQLITE_TOOBIG
        SQLITE_CONSTRAINT
        SQLITE_MISMATCH
        SQLITE_MISUSE
        SQLITE_NOLFS
        SQLITE_AUTH
        SQLITE_FORMAT
        SQLITE_RANGE
        SQLITE_NOTADB
        SQLITE_ERROR_MISSING_COLLSEQ
        SQLITE_ERROR_RETRY
        SQLITE_ERROR_SNAPSHOT
        SQLITE_ERROR_RESERVESIZE
        SQLITE_ERROR_KEY
        SQLITE_ERROR_UNABLE
        SQLITE_IOERR_READ
        SQLITE_IOERR_SHORT_READ
        SQLITE_IOERR_WRITE
        SQLITE_IOERR_FSYNC
        SQLITE_IOERR_DIR_FSYNC
        SQLITE_IOERR_TRUNCATE
        SQLITE_IOERR_FSTAT
        SQLITE_IOERR_UNLOCK
        SQLITE_IOERR_RDLOCK
        SQLITE_IOERR_DELETE
        SQLITE_IOERR_BLOCKED
        SQLITE_IOERR_NOMEM
        SQLITE_IOERR_ACCESS
        SQLITE_IOERR_CHECKRESERVEDLOCK
        SQLITE_IOERR_LOCK
        SQLITE_IOERR_CLOSE
        SQLITE_IOERR_DIR_CLOSE
        SQLITE_IOERR_SHMOPEN
        SQLITE_IOERR_SHMSIZE
        SQLITE_IOERR_SHMLOCK
        SQLITE_IOERR_SHMMAP
        SQLITE_IOERR_SEEK
        SQLITE_IOERR_DELETE_NOENT
        SQLITE_IOERR_MMAP
        SQLITE_IOERR_GETTEMPPATH
        SQLITE_IOERR_CONVPATH
        SQLITE_IOERR_VNODE
        SQLITE_IOERR_AUTH
        SQLITE_IOERR_BEGIN_ATOMIC
        SQLITE_IOERR_COMMIT_ATOMIC
        SQLITE_IOERR_ROLLBACK_ATOMIC
        SQLITE_IOERR_DATA
        SQLITE_IOERR_CORRUPTFS
        SQLITE_IOERR_IN_PAGE
        SQLITE_IOERR_BADKEY
        SQLITE_IOERR_CODEC
        SQLITE_CANTOPEN_NOTEMPDIR
        SQLITE_CANTOPEN_ISDIR
        SQLITE_CANTOPEN_FULLPATH
        SQLITE_CANTOPEN_CONVPATH
        SQLITE_CANTOPEN_DIRTYWAL
        SQLITE_CANTOPEN_SYMLINK
        SQLITE_CORRUPT_VTAB
        SQLITE_CORRUPT_SEQUENCE
        SQLITE_CORRUPT_INDEX
        SQLITE_READONLY_RECOVERY
        SQLITE_READONLY_CANTLOCK
        SQLITE_READONLY_ROLLBACK
        SQLITE_READONLY_DBMOVED
        SQLITE_READONLY_CANTINIT
        SQLITE_READONLY_DIRECTORY
        SQLITE_ABORT_ROLLBACK
        SQLITE_CONSTRAINT_CHECK
        SQLITE_CONSTRAINT_COMMITHOOK
        SQLITE_CONSTRAINT_FOREIGNKEY
        SQLITE_CONSTRAINT_FUNCTION
        SQLITE_CONSTRAINT_NOTNULL
        SQLITE_CONSTRAINT_PRIMARYKEY
        SQLITE_CONSTRAINT_TRIGGER
        SQLITE_CONSTRAINT_UNIQUE
        SQLITE_CONSTRAINT_VTAB
        SQLITE_CONSTRAINT_ROWID
        SQLITE_CONSTRAINT_PINNED
        SQLITE_CONSTRAINT_DATATYPE
        SQLITE_AUTH_USER
    )
}
