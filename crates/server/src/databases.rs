//! The databases of this process: SQLite here, the files in the storage
//! program. One connection per database, which all copies of the code using it
//! share. A copy waits in line for it at most until its own deadline.
//!
//! What customer code gets to read says nothing about ids, paths or owner
//! numbers, and neither do the log lines.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use iso4_core::{
    Copies, Database, DatabaseBinding, Query, QueryCounters, QueryError, QueryLimits, QueryRows,
    RowsRefused, RunEnd, RunError, SqlValue, Statement,
};
use iso4_sqlite::{InterruptHandle, ValueRef};
use iso4_storage::{Error, LinkError, Refusal, StoreId, WorkerId};
use iso4_storage_link::{Deadline, Endpoint};
use iso4_types::DatabaseId;

/// How often someone in the line looks whether their run is over.
const LOOK: Duration = Duration::from_millis(100);
/// How long storage may still answer once the run is over. An aborted run must
/// not make a save unknown that is about to be confirmed.
const LAST_ANSWER: Duration = Duration::from_millis(100);

/// Without an endpoint, no prefix can have a database.
#[derive(Default)]
pub struct Databases {
    endpoint: Option<Arc<Endpoint>>,
    /// The prefixes keep them open.
    open: Mutex<HashMap<DatabaseId, Weak<Stored>>>,
}

impl Databases {
    /// Lets the storage program connect at `path`. Between the file rules and
    /// the filter for system calls, see [`Endpoint`].
    pub fn bind(path: &Path) -> std::io::Result<Self> {
        Ok(Self {
            endpoint: Some(Arc::new(Endpoint::bind(path)?)),
            open: Mutex::default(),
        })
    }

    /// Opens nothing yet: the first query does.
    pub fn get(&self, id: DatabaseId) -> Result<DatabaseBinding, RunError> {
        let Some(endpoint) = &self.endpoint else {
            return Err(RunError::Internal(
                "the prefix asks for a database, but this runtime was started without \
                 --storage-socket"
                    .to_string(),
            ));
        };
        let mut open = self.open.lock().unwrap_or_else(PoisonError::into_inner);
        let held = open.get(&id).and_then(Weak::upgrade);
        let database = held.unwrap_or_else(|| {
            open.retain(|_, database| database.strong_count() > 0);
            let database = Arc::new(Stored {
                endpoint: Arc::clone(endpoint),
                id,
                line: Mutex::default(),
                moved: Condvar::new(),
            });
            open.insert(id, Arc::downgrade(&database));
            database
        });
        Ok(DatabaseBinding { id, database })
    }
}

struct Stored {
    endpoint: Arc<Endpoint>,
    id: DatabaseId,
    line: Mutex<Line>,
    /// Someone left the line, or the connection is free again.
    moved: Condvar,
}

#[derive(Default)]
struct Line {
    next: u64,
    waiting: VecDeque<u64>,
    /// Someone uses the connection, or opens it.
    taken: bool,
    connection: Option<Connection>,
    /// The copies that may use it.
    copies: Arc<Copies>,
}

struct Connection {
    database: iso4_sqlite::Database,
    /// Shared with the session inside `database`.
    deadline: Deadline,
}

/// One caller's time with the database. Ends when dropped.
struct Turn<'a> {
    stored: &'a Stored,
    connection: Option<Connection>,
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut line = self.stored.line();
        line.connection = self.connection.take();
        line.taken = false;
        self.stored.moved.notify_all();
    }
}

impl Stored {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// First come, first served. `None` once `deadline` has passed or the caller
    /// is `over`, also if the database is free.
    fn turn(&self, deadline: Instant, over: &dyn Fn() -> bool) -> Option<Turn<'_>> {
        let mut line = self.line();
        let me = line.next;
        line.next += 1;
        line.waiting.push_back(me);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() || over() {
                line.waiting.retain(|other| *other != me);
                self.moved.notify_all();
                return None;
            }
            if !line.taken && line.waiting.front() == Some(&me) {
                break;
            }
            line = self
                .moved
                .wait_timeout(line, left.min(LOOK))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
        }
        line.waiting.pop_front();
        line.taken = true;
        Some(Turn {
            stored: self,
            connection: line.connection.take(),
        })
    }

    fn open(&self, deadline: Deadline) -> Result<Connection, iso4_sqlite::Error> {
        let session = self
            .endpoint
            .open_store(
                WorkerId::from_bytes(self.id.worker),
                StoreId::from_bytes(self.id.store),
                self.id.owner,
                &deadline,
            )
            .map_err(iso4_sqlite::Error::Storage)?;
        Ok(Connection {
            database: iso4_sqlite::Database::open(session)?,
            deadline,
        })
    }

    fn run(
        &self,
        turn: &mut Turn<'_>,
        query: &Query<'_>,
        statement: &Statement<'_>,
        rows: &mut dyn QueryRows,
    ) -> Result<QueryCounters, QueryError> {
        let held = turn.connection.take();
        let deadline = match &held {
            Some(connection) => connection.deadline.clone(),
            None => Deadline::new(query.deadline),
        };
        deadline.set(query.deadline);
        let opened = match held {
            Some(connection) => Ok(connection),
            None => {
                let _waiting = EndWithRun::new(query, &deadline, None);
                self.open(deadline.clone())
            }
        };
        let connection = opened.map_err(|e| {
            let why = match &e {
                iso4_sqlite::Error::Storage(e) => why(e),
                iso4_sqlite::Error::Sqlite(_) => "SQLite cannot read it",
            };
            iso4_core::log!("[iso4-v8] a database could not be opened: {why}");
            failed(format!("the database could not be opened: {why}"))
        })?;
        let database = &connection.database;
        let params: Vec<ValueRef<'_>> = statement.params.iter().map(to_sqlite).collect();
        let done = {
            let _running = EndWithRun::new(query, &deadline, Some(database.interrupter()));
            database.query(
                &iso4_sqlite::Run {
                    now_ms: query.now_ms,
                    stop: &|| query.run.over() || Instant::now() >= query.deadline,
                    last_rowid: query.last_rowid,
                },
                statement.sql,
                &params,
                &mut Output(rows),
            )
        };
        // Whatever SQLite says, this connection is of no more use. Without it,
        // the next query opens the database again.
        if let Some(e) = database.failure() {
            let why = why(e);
            if database.outcome_unknown() {
                iso4_core::log!("[iso4-v8] nobody knows whether a save is there: {why}");
                let run_over = query.run.over() || Instant::now() >= query.deadline;
                // Before this turn ends, so that none of them gets another one.
                std::mem::take(&mut self.line().copies).end();
                return Err(QueryError::OutcomeUnknown { run_over });
            }
            iso4_core::log!("[iso4-v8] a database failed during a query: {why}");
            return Err(failed(format!(
                "the database failed during the query: {why}; nothing of the statement is saved"
            )));
        }
        if !database.is_stuck() {
            turn.connection = Some(connection);
        }
        done.map(|counters| QueryCounters {
            changes: counters.changes,
            last_insert_rowid: counters.last_insert_rowid,
            rows_read: counters.rows_read,
            rows_written: counters.rows_written,
        })
        .map_err(|e| match e {
            iso4_sqlite::QueryError::Blocked(why) => QueryError::Blocked(why),
            iso4_sqlite::QueryError::Refused => QueryError::Refused,
            iso4_sqlite::QueryError::Failed { message, code } => QueryError::Failed {
                message,
                sqlite_code: code,
                statement: Some(0),
            },
        })
    }
}

/// While it lives, the end of the run also ends the waiting for storage and
/// what SQLite does.
struct EndWithRun<'a>(&'a dyn RunEnd);

impl<'a> EndWithRun<'a> {
    fn new(query: &Query<'a>, deadline: &Deadline, sql: Option<InterruptHandle>) -> Self {
        let (deadline, until) = (deadline.clone(), query.deadline);
        let end = Arc::new(move || {
            deadline.set(until.min(Instant::now() + LAST_ANSWER));
            if let Some(sql) = &sql {
                sql.interrupt();
            }
        });
        let on_end = Arc::clone(&end);
        query.run.on_end(Some(Box::new(move || on_end())));
        // It may have been over before.
        if query.run.over() {
            end();
        }
        Self(query.run)
    }
}

impl Drop for EndWithRun<'_> {
    fn drop(&mut self) {
        self.0.on_end(None);
    }
}

impl Database for Stored {
    fn query(
        &self,
        query: &Query<'_>,
        rows: &mut dyn QueryRows,
    ) -> Result<Vec<QueryCounters>, QueryError> {
        let [statement] = query.statements else {
            return Err(failed(format!(
                "internal error: a query has one statement, got {}",
                query.statements.len()
            )));
        };
        let mut turn = self
            .turn(query.deadline, &|| query.run.over() || query.copies.over())
            .ok_or_else(|| failed("other queries kept the database busy for too long".into()))?;
        self.run(&mut turn, query, statement, rows)
            .map(|counters| vec![counters])
    }

    fn limits(&self) -> QueryLimits {
        QueryLimits {
            sql: iso4_sqlite::MAX_SQL,
            params: iso4_sqlite::MAX_PARAMS,
            bytes: iso4_sqlite::MAX_VALUE,
            bytes_together: iso4_sqlite::MAX_MEMORY as usize,
        }
    }

    fn copies(&self) -> Arc<Copies> {
        Arc::clone(&self.line().copies)
    }
}

/// An error that SQLite did not report.
fn failed(message: String) -> QueryError {
    QueryError::Failed {
        message,
        sqlite_code: None,
        statement: None,
    }
}

/// The text of the error itself can name ids, owner numbers and paths.
fn why(e: &Error) -> &'static str {
    match e {
        Error::Refused(Refusal::OldOwner { .. }) => "it has a new owner",
        Error::Refused(Refusal::Deleted) | Error::NoSuchWorker | Error::NoSuchStore => {
            "it does not exist"
        }
        Error::Refused(_) => "storage refused",
        Error::InUse => "it is in use",
        Error::UnknownFormat { .. } => "its format is unknown",
        Error::Damaged { .. } => "it is damaged",
        Error::Broken | Error::Io(_) => "storage could not read or write",
        Error::Link(LinkError::TimedOut) => "storage did not answer in time",
        Error::Link(LinkError::Lost | LinkError::Unconfirmed { .. }) => {
            "the connection to storage was lost or took too long"
        }
        Error::Link(LinkError::TooManyOpen) => "too many databases are open",
        Error::Link(_) => "storage does not accept this process",
    }
}

fn to_sqlite<'a>(value: &SqlValue<'a>) -> ValueRef<'a> {
    match *value {
        SqlValue::Null => ValueRef::Null,
        SqlValue::Integer(n) => ValueRef::Integer(n),
        SqlValue::Real(n) => ValueRef::Real(n),
        SqlValue::Text(text) => ValueRef::Text(text),
        SqlValue::Blob(bytes) => ValueRef::Blob(bytes),
    }
}

/// Hands SQLite's rows on to the engine.
struct Output<'a>(&'a mut dyn QueryRows);

impl iso4_sqlite::Output for Output<'_> {
    fn columns(
        &mut self,
        names: &mut dyn ExactSizeIterator<Item = &str>,
    ) -> Result<(), iso4_sqlite::Refused> {
        self.0
            .columns(names)
            .map_err(|RowsRefused| iso4_sqlite::Refused)
    }

    fn row(
        &mut self,
        values: &mut dyn ExactSizeIterator<Item = ValueRef<'_>>,
    ) -> Result<(), iso4_sqlite::Refused> {
        let mut values = values.map(|value| match value {
            ValueRef::Null => SqlValue::Null,
            ValueRef::Integer(n) => SqlValue::Integer(n),
            ValueRef::Real(n) => SqlValue::Real(n),
            ValueRef::Text(text) => SqlValue::Text(text),
            ValueRef::Blob(bytes) => SqlValue::Blob(bytes),
        });
        self.0
            .row(&mut values)
            .map_err(|RowsRefused| iso4_sqlite::Refused)
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    fn with_stored(name: &str, test: impl FnOnce(&Stored)) {
        let path = std::env::temp_dir().join(format!("iso4-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        test(&Stored {
            endpoint: Arc::new(Endpoint::bind(&path).unwrap()),
            id: DatabaseId {
                worker: [1; 16],
                store: [2; 16],
                owner: 1,
            },
            line: Mutex::default(),
            moved: Condvar::new(),
        });
        let _ = std::fs::remove_file(&path);
    }

    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(20)
    }

    #[test]
    fn a_caller_past_its_deadline_gets_no_free_database() {
        with_stored("turn-free", |stored| {
            assert!(stored.turn(Instant::now(), &|| false).is_none());
            assert!(stored.line().waiting.is_empty());
            assert!(stored.turn(soon(), &|| false).is_some());
        });
    }

    #[test]
    fn a_waiter_past_its_deadline_leaves_a_database_that_got_free() {
        with_stored("turn-waiter", |stored| {
            let first = stored.turn(soon(), &|| false).unwrap();
            let deadline = Instant::now() + Duration::from_secs(2);
            std::thread::scope(|scope| {
                let late = scope.spawn(|| stored.turn(deadline, &|| false).is_none());
                let next = scope.spawn(|| {
                    while stored.line().next < 2 {
                        std::thread::yield_now();
                    }
                    stored.turn(soon(), &|| false).is_some()
                });
                // The database gets free after the deadline, but before the
                // waiter can look.
                let mut line = loop {
                    let line = stored.line();
                    if line.waiting.len() == 2 {
                        break line;
                    }
                    drop(line);
                    assert!(Instant::now() < deadline, "the waiters came too late");
                    std::thread::yield_now();
                };
                std::thread::sleep(
                    deadline.saturating_duration_since(Instant::now()) + Duration::from_millis(20),
                );
                line.taken = false;
                drop(line);
                assert!(late.join().unwrap());
                assert!(next.join().unwrap());
            });
            drop(first);
        });
    }
}
