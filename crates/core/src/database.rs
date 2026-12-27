//! What `env.db` needs from a database. The engine knows no SQL: a frontend
//! hands an implementation to [`crate::Engine::prepare`].

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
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

#[derive(Clone, Copy)]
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

/// What a query runs.
#[derive(Clone, Copy)]
pub enum Work<'a> {
    One(Statement<'a>),
    /// Statements that are saved together or not at all.
    Batch(&'a [Statement<'a>]),
    /// The same for all statements of a text, which take no parameters. It gives
    /// no rows and no counters.
    Exec(&'a str),
}

/// One call of customer code.
pub struct Query<'a> {
    pub work: Work<'a>,
    /// What SQL sees as the current time, in Unix milliseconds.
    pub now_ms: i64,
    /// Waiting for anything ends here, with an error.
    pub deadline: Instant,
    pub run: &'a dyn RunEnd,
    /// The copy that asks is one of these. Once they are over it gets no turn
    /// with the database any more.
    pub copies: &'a Copies,
    /// What SQL's `last_insert_rowid()` gives: the last row this run inserted, 0
    /// without one. The database writes back what it is once the query is done.
    pub last_rowid: &'a Arc<AtomicI64>,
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
        /// Which of a batch it was, counted from 0; none if it was no single one.
        statement: Option<usize>,
    },
    /// SQL that is not allowed. Customer code reads why.
    Blocked {
        why: String,
        /// As above.
        statement: Option<usize>,
    },
    /// The [`QueryRows`] refused a value. Nothing of the query is saved.
    Refused,
    /// Only from [`Place::saved`]: what the query was to save may be there or not.
    /// The database ends the [`Copies`].
    OutcomeUnknown,
}

/// What a query gives before its save.
#[derive(Debug, Default)]
pub struct Ran {
    /// Of each statement.
    pub counters: Vec<QueryCounters>,
    /// The save is on its way. The place is [`Place::ready`] again once it is
    /// known what became of it.
    pub saving: bool,
}

/// Called on any thread; must be quick.
pub type Wake = Arc<dyn Fn() + Send + Sync>;

/// One database, shared by every copy of the code that uses it.
pub trait Database: Send + Sync {
    /// Takes the next place in the line. `wake` is called each time the place
    /// becomes [`Place::ready`] later.
    fn line_up(self: Arc<Self>, wake: Wake) -> Box<dyn Place>;
    /// What the caller checks before it copies parameters.
    fn limits(&self) -> QueryLimits;
    /// What a copy that starts now belongs to.
    fn copies(&self) -> Arc<Copies>;
}

/// A place in the line for a database, for one [`Query`]. Dropped, it is free,
/// and with it the database if it was this one's turn. A save that is on its way
/// goes on, and nobody gets the database before its end.
pub trait Place: Send {
    /// Whether it is this one's turn. It stays that until the query runs.
    fn ready(&self) -> bool;
    /// Runs the statements on the calling thread, which is the one that runs
    /// customer code. Once, and only if [`Place::ready`]. It waits for no save.
    fn query(&mut self, query: &Query<'_>, rows: &mut dyn QueryRows) -> Result<Ran, QueryError>;
    /// After [`Ran::saving`] and once [`Place::ready`]: what became of the save.
    fn saved(&self) -> Result<(), QueryError>;
}

type End = Arc<dyn Fn() + Send + Sync>;

/// The running copies of the code that uses a database. They may remember what
/// they were about to save, so a save with an unknown outcome ends them all.
#[derive(Default)]
pub struct Copies {
    over: AtomicBool,
    next: AtomicU64,
    ends: Mutex<HashMap<u64, End>>,
}

impl Copies {
    /// Ends them all, on any thread. The database calls it before anyone else
    /// gets a turn, and gives new copies other [`Copies`] from then on.
    pub fn end(&self) {
        let ends = {
            let mut ends = self.ends.lock().unwrap_or_else(PoisonError::into_inner);
            self.over.store(true, Ordering::SeqCst);
            std::mem::take(&mut *ends)
        };
        for end in ends.values() {
            end();
        }
    }

    pub fn over(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }

    /// Ends them as another thread does it, seen before any copy is told.
    #[cfg(test)]
    pub(crate) fn end_untold(&self) {
        self.over.store(true, Ordering::SeqCst);
    }

    /// `end` is called once if they end before the [`Member`] is dropped, which
    /// may be at the same time. `None` if they are over already.
    pub(crate) fn join(self: &Arc<Self>, end: &End) -> Option<Member> {
        let mut ends = self.ends.lock().unwrap_or_else(PoisonError::into_inner);
        if self.over() {
            return None;
        }
        let key = self.next.fetch_add(1, Ordering::Relaxed);
        ends.insert(key, Arc::clone(end));
        Some(Member {
            copies: Arc::clone(self),
            key,
        })
    }
}

/// One copy among its [`Copies`], until dropped.
pub(crate) struct Member {
    copies: Arc<Copies>,
    key: u64,
}

impl Drop for Member {
    fn drop(&mut self) {
        let mut ends = self
            .copies
            .ends
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        ends.remove(&self.key);
    }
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
