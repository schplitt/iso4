//! What `env.db` needs from a database. The engine knows no SQL: a frontend
//! hands an implementation to [`crate::Engine::prepare`].

use std::cell::Cell;
use std::sync::Arc;
use std::time::Instant;

use crate::types::DatabaseId;

/// A value on its way into or out of a statement.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SqlValue<'a> {
    Null,
    Integer(i64),
    Real(f64),
    /// UTF-8, but what comes out of a database is not checked.
    Text(&'a [u8]),
    Blob(&'a [u8]),
}

pub struct Statement<'a> {
    pub sql: &'a str,
    pub params: &'a [SqlValue<'a>],
}

/// More than this is refused in any case.
#[derive(Clone, Copy, Debug)]
pub struct QueryLimits {
    /// Of the SQL text, in bytes.
    pub sql: usize,
    pub params: usize,
    /// Of one text or blob.
    pub bytes: usize,
    pub bytes_together: usize,
}

/// Statements that are saved together or not at all.
pub struct Query<'a> {
    pub statements: &'a [Statement<'a>],
    /// What SQL sees as the current time, in Unix milliseconds.
    pub now_ms: i64,
    /// Waiting for anything ends here, with an error.
    pub deadline: Instant,
    pub run: &'a dyn RunEnd,
    /// What SQL's `last_insert_rowid()` gives: the last row this run inserted, 0
    /// without one. The database writes back what it is after the query.
    pub last_rowid: &'a Cell<i64>,
}

/// Ends what a database does right now. Called on any thread, also when nothing
/// runs; must be quick.
pub type Interrupt = Box<dyn Fn() + Send>;

/// Tells when the run that asks is over: at a limit, or aborted. The database
/// then ends the query with an error and saves nothing of it.
pub trait RunEnd {
    fn over(&self) -> bool;
    /// Has `interrupt` called when that happens, until `None` replaces it.
    fn on_end(&self, interrupt: Option<Interrupt>);
}

/// Takes the rows of a query. It is called while the database is held, so an
/// implementation must not run customer code. After the first [`RowsRefused`]
/// it is not called again.
pub trait QueryRows {
    /// A statement begins: once for each, before its first row, also if there
    /// is no row.
    fn columns(
        &mut self,
        names: &mut dyn ExactSizeIterator<Item = &str>,
    ) -> Result<(), RowsRefused>;
    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = SqlValue<'_>>,
    ) -> Result<(), RowsRefused>;
}

/// The [`QueryRows`] do not take a value; they know why themselves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RowsRefused;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct QueryCounters {
    pub changes: u64,
    /// 0 if the statement inserted nothing.
    pub last_insert_rowid: i64,
    pub rows_read: u64,
    pub rows_written: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum QueryError {
    /// Customer code reads both: no ids, paths or owner numbers.
    Failed {
        message: String,
        sqlite_code: Option<&'static str>,
        /// Which of the statements it was, counted from 0.
        statement: Option<usize>,
    },
    /// SQL that is not allowed, and why. Customer code reads it.
    Blocked(String),
    /// The [`QueryRows`] refused a value. Nothing of the query is saved.
    Refused,
}

/// One database, shared by every copy of the code that uses it.
pub trait Database: Send + Sync {
    /// Runs the statements on the calling thread, which is the one that runs
    /// customer code. Gives the counters of each.
    fn query(
        &self,
        query: &Query<'_>,
        rows: &mut dyn QueryRows,
    ) -> Result<Vec<QueryCounters>, QueryError>;
    /// What the caller checks before it copies parameters.
    fn limits(&self) -> QueryLimits;
}

/// What [`crate::Engine::prepare`] needs for a prefix with a database.
pub struct PrepareDatabase<'a> {
    pub binding: DatabaseBinding,
    /// Of the host that prepares, see [`crate::Caller`]: tells a host type in
    /// the global `env` from plain data.
    pub brand_key: &'a str,
}

/// The database a prefix is prepared with.
#[derive(Clone)]
pub struct DatabaseBinding {
    pub id: DatabaseId,
    pub database: Arc<dyn Database>,
}
