//! The databases of this process: SQLite here, the files in the storage
//! program. One connection per database, which all copies of the code using it
//! share. They stand in line for it; none of them holds a thread for that.
//!
//! What customer code gets to read says nothing about ids, paths or owner
//! numbers, and neither do the log lines.

use std::collections::{HashMap, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

use iso4_core::{
    Copies, Database, DatabaseBinding, Place, Query, QueryCounters, QueryError, QueryLimits,
    QueryRows, RowsRefused, RunEnd, RunError, SqlValue, Statement, Wake,
};
use iso4_sqlite::{InterruptHandle, ValueRef};
use iso4_storage::{Error, LinkError, Refusal, StoreId, WorkerId};
use iso4_storage_link::{Deadline, Endpoint};
use iso4_types::DatabaseId;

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
}

#[derive(Default)]
struct Line {
    next: u64,
    waiting: VecDeque<(u64, Wake)>,
    /// Whose turn it is.
    turn: Option<u64>,
    /// There while nobody uses it, once it is open.
    connection: Option<Connection>,
    /// The copies that may use it.
    copies: Arc<Copies>,
}

struct Connection {
    database: iso4_sqlite::Database,
    /// Shared with the session inside `database`.
    deadline: Deadline,
}

/// One caller in the line.
struct InLine {
    stored: Arc<Stored>,
    me: u64,
}

impl Drop for InLine {
    fn drop(&mut self) {
        let next = {
            let mut line = self.stored.line();
            if line.turn == Some(self.me) {
                // First come, first served.
                let next = line.waiting.pop_front();
                line.turn = next.as_ref().map(|(other, _)| *other);
                next
            } else {
                line.waiting.retain(|(other, _)| *other != self.me);
                None
            }
        };
        if let Some((_, wake)) = next {
            wake();
        }
    }
}

impl Place for InLine {
    fn ready(&self) -> bool {
        self.stored.line().turn == Some(self.me)
    }

    fn query(
        &mut self,
        query: &Query<'_>,
        rows: &mut dyn QueryRows,
    ) -> Result<Vec<QueryCounters>, QueryError> {
        let [statement] = query.statements else {
            return Err(failed(format!(
                "internal error: a query has one statement, got {}",
                query.statements.len()
            )));
        };
        // Not for someone who is over, also if the database is free.
        if query.run.over() || query.copies.over() || Instant::now() >= query.deadline {
            return Err(failed("the run ended before its turn".into()));
        }
        self.stored
            .run(query, statement, rows)
            .map(|counters| vec![counters])
    }
}

impl Stored {
    fn line(&self) -> MutexGuard<'_, Line> {
        self.line.lock().unwrap_or_else(PoisonError::into_inner)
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

    /// For the one whose turn it is.
    fn run(
        &self,
        query: &Query<'_>,
        statement: &Statement<'_>,
        rows: &mut dyn QueryRows,
    ) -> Result<QueryCounters, QueryError> {
        let held = self.line().connection.take();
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
            self.line().connection = Some(connection);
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
    fn line_up(self: Arc<Self>, wake: Wake) -> Box<dyn Place> {
        let me = {
            let mut line = self.line();
            let me = line.next;
            line.next += 1;
            match line.turn {
                None => line.turn = Some(me),
                Some(_) => line.waiting.push_back((me, wake)),
            }
            me
        };
        Box::new(InLine { stored: self, me })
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
    use std::sync::mpsc::{channel, Receiver, TryRecvError};

    use super::*;

    fn with_stored(name: &str, test: impl FnOnce(&Arc<Stored>)) {
        let path = std::env::temp_dir().join(format!("iso4-{name}-{}", std::process::id()));
        let _ = std::fs::remove_file(&path);
        test(&Arc::new(Stored {
            endpoint: Arc::new(Endpoint::bind(&path).unwrap()),
            id: DatabaseId {
                worker: [1; 16],
                store: [2; 16],
                owner: 1,
            },
            line: Mutex::default(),
        }));
        let _ = std::fs::remove_file(&path);
    }

    /// A place, and what tells that it was woken.
    fn line_up(stored: &Arc<Stored>) -> (Box<dyn Place>, Receiver<()>) {
        let (woken, wakes) = channel();
        let wake = Arc::new(move || woken.send(()).unwrap());
        (Arc::clone(stored).line_up(wake), wakes)
    }

    #[test]
    fn the_line_keeps_its_order() {
        with_stored("line-order", |stored| {
            let (first, first_wakes) = line_up(stored);
            let (second, second_wakes) = line_up(stored);
            let (third, third_wakes) = line_up(stored);
            assert!(first.ready() && !second.ready() && !third.ready());
            drop(first);
            assert!(second.ready() && !third.ready());
            // Someone new comes last, also while the first one has not begun.
            let (last, last_wakes) = line_up(stored);
            drop(second);
            assert!(third.ready() && !last.ready());
            drop(third);
            assert!(last.ready());
            // Whoever comes first is not woken, everybody else once.
            assert_eq!(first_wakes.try_recv(), Err(TryRecvError::Disconnected));
            for wakes in [second_wakes, third_wakes, last_wakes] {
                assert_eq!(wakes.try_recv(), Ok(()));
                assert_eq!(wakes.try_recv(), Err(TryRecvError::Disconnected));
            }
        });
    }

    #[test]
    fn whoever_leaves_the_line_holds_nobody_back() {
        with_stored("line-leave", |stored| {
            let (first, _) = line_up(stored);
            let (gone, gone_wakes) = line_up(stored);
            let (next, next_wakes) = line_up(stored);
            drop(gone);
            assert!(first.ready() && !next.ready());
            drop(first);
            assert!(next.ready());
            assert_eq!(next_wakes.try_recv(), Ok(()));
            assert_eq!(gone_wakes.try_recv(), Err(TryRecvError::Disconnected));
            drop(next);
            assert!(stored.line().turn.is_none() && stored.line().waiting.is_empty());
        });
    }

    struct Over;

    impl RunEnd for Over {
        fn over(&self) -> bool {
            true
        }
        fn on_end(&self, _: Option<iso4_core::Interrupt>) {}
    }

    struct NoRows;

    impl QueryRows for NoRows {
        fn columns(
            &mut self,
            _: &mut dyn ExactSizeIterator<Item = &str>,
        ) -> Result<(), RowsRefused> {
            Ok(())
        }
        fn row(
            &mut self,
            _: &mut dyn ExactSizeIterator<Item = SqlValue<'_>>,
        ) -> Result<(), RowsRefused> {
            Ok(())
        }
    }

    #[test]
    fn a_run_that_is_over_gets_no_free_database() {
        with_stored("line-over", |stored| {
            let (mut place, _) = line_up(stored);
            let start = Instant::now();
            let done = place.query(
                &Query {
                    statements: &[Statement {
                        sql: "SELECT 1",
                        params: &[],
                    }],
                    now_ms: 0,
                    deadline: start + Duration::from_secs(20),
                    run: &Over,
                    copies: &Copies::default(),
                    last_rowid: &std::cell::Cell::new(0),
                },
                &mut NoRows,
            );
            assert!(matches!(done, Err(QueryError::Failed { .. })), "{done:?}");
            // It did not wait for a storage program, which does not exist here.
            assert!(start.elapsed() < Duration::from_secs(10));
        });
    }
}
