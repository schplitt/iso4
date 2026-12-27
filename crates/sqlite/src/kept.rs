//! Compiled statements kept for the next time, by their text.
//!
//! SQLite compiles a kept statement again by itself once the schema is another
//! one. [`rules`](crate::rules) would then take it for SQL that SQLite runs on
//! the way, and allow more. So no statement stays longer than the schema it was
//! compiled with, see [`Hooks::changes_schema`].
//!
//! rusqlite keeps the statements themselves; here is what [`Hooks`] learned
//! while they were compiled. Both take a statement out while it runs, put it
//! back as the newest, and drop the oldest one.

use std::cell::RefCell;
use std::collections::VecDeque;

use rusqlite::{CachedStatement, Connection, StatementStatus};

use crate::hooks::{Hooks, Table};

const MOST: usize = 32;

/// Of one statement, in bytes. All databases together share SQLite's memory.
const LARGEST: i32 = 64 * 1024;

#[derive(Debug, Default)]
pub struct Kept(RefCell<VecDeque<(String, Option<Table>)>>);

/// A statement and whether it is to be kept.
pub struct Taken<'c> {
    pub statement: CachedStatement<'c>,
    /// What it inserts into, if it stays.
    keep: Option<Option<Table>>,
}

impl Kept {
    pub fn install(connection: &Connection) {
        connection.set_prepared_statement_cache_capacity(MOST);
    }

    /// The statement with this text, compiled now unless it was kept.
    pub fn take<'c>(
        &self,
        connection: &'c Connection,
        hooks: &Hooks,
        sql: &str,
    ) -> rusqlite::Result<Taken<'c>> {
        let known = {
            let mut kept = self.0.borrow_mut();
            let at = kept.iter().position(|(text, _)| text == sql);
            at.and_then(|at| kept.remove(at))
        };
        let statement = hooks.compile(connection, || connection.prepare_cached(sql))?;
        let keep = match known {
            Some((_, target)) => {
                hooks.set_target(target.clone());
                Some(target)
            }
            // Measured before it has parameters.
            None => (hooks.is_plain() && statement.get_status(StatementStatus::MemUsed) <= LARGEST)
                .then(|| hooks.target()),
        };
        Ok(Taken { statement, keep })
    }

    pub fn put_back(&self, sql: &str, taken: Taken<'_>) {
        let Some(target) = taken.keep else {
            taken.statement.discard();
            return;
        };
        let mut kept = self.0.borrow_mut();
        kept.push_back((sql.to_owned(), target));
        if kept.len() > MOST {
            kept.pop_front();
        }
    }

    pub fn clear(&self, connection: &Connection) {
        self.0.borrow_mut().clear();
        connection.flush_prepared_statement_cache();
    }
}
