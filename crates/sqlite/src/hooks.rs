//! What SQLite tells about a statement while it compiles and runs it: which
//! table the statement itself inserts into, whether it did, and what it may not
//! do (see [`rules`]).
//!
//! SQLite has one authorizer and one update hook per connection. Both are set
//! once, when the connection opens.

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::fallible_iterator::FallibleIterator as _;
use rusqlite::types::ValueRef;
use rusqlite::{ffi, Batch, Connection, Statement};

use crate::rules::{self, Source};

/// Must outlive the connection it is installed on.
#[derive(Debug, Default)]
pub struct Hooks(Mutex<State>);

#[derive(Debug, Default)]
struct State {
    /// The rules hold only for the statements of [`Hooks::rules`].
    rules: bool,
    /// SQLite runs a VACUUM.
    vacuum: bool,
    /// The statement has an ALTER TABLE. The new name of a table is not told.
    alters: bool,
    /// Why the statement was refused.
    refused: Option<String>,
    /// The caller's statement is being compiled, not one that SQLite or a
    /// virtual table compiles on the way.
    compiling: bool,
    /// What the statement itself inserts into.
    target: Option<Table>,
    /// SQLite's last rowid before the statement.
    before: i64,
    /// The target got a row with exactly that rowid.
    same_again: bool,
}

#[derive(Debug, PartialEq, Eq)]
struct Table {
    database: CString,
    name: CString,
}

impl Hooks {
    pub fn install(connection: &Connection) -> Arc<Self> {
        let hooks = Arc::new(Self::default());
        let data = Arc::as_ptr(&hooks).cast_mut().cast::<c_void>();
        // SAFETY: the handle is open, and the caller keeps the hooks longer
        // than the connection. `Hooks` is `Sync`, so shared access is enough.
        unsafe {
            ffi::sqlite3_set_authorizer(connection.handle(), Some(authorize), data);
            ffi::sqlite3_update_hook(connection.handle(), Some(updated), data);
        }
        hooks
    }

    /// Never held while SQLite is called, since it calls back.
    fn state(&self) -> MutexGuard<'_, State> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Until the guard is dropped, statements have to follow the rules.
    pub fn rules(&self) -> Rules<'_> {
        *self.state() = State {
            rules: true,
            ..State::default()
        };
        Rules(self)
    }

    /// Why SQL was refused since [`Hooks::rules`], if it was.
    pub fn refused(&self) -> Option<String> {
        self.state().refused.take()
    }

    pub fn alters(&self) -> bool {
        self.state().alters
    }

    /// Compiles the statement that [`Hooks::last_insert_rowid`] is asked about.
    pub fn prepare<'c>(
        &self,
        connection: &'c Connection,
        sql: &str,
    ) -> rusqlite::Result<Statement<'c>> {
        let before = connection.last_insert_rowid();
        {
            let mut state = self.state();
            *state = State {
                rules: state.rules,
                compiling: true,
                before,
                ..State::default()
            };
        }
        // `Connection::prepare` takes more of the stack for each further statement.
        let mut statements = Batch::new(connection, sql);
        let statement = (|| {
            let first = statements.next()?.ok_or(rusqlite::Error::Empty)?;
            match statements.next()? {
                None => Ok(first),
                Some(_) => Err(rusqlite::Error::MultipleStatement),
            }
        })();
        self.state().compiling = false;
        statement
    }

    /// The last rowid the statement itself inserted, 0 if it inserted none.
    /// `changes` is how many rows it changed itself.
    pub fn last_insert_rowid(&self, connection: &Connection, changes: u64) -> i64 {
        let now = connection.last_insert_rowid();
        let (target, before, same_again) = {
            let mut state = self.state();
            (state.target.take(), state.before, state.same_again)
        };
        // SQLite keeps the old value for a statement that inserts nothing, and
        // puts it back after a trigger.
        let inserted = target.is_some_and(|table| {
            now != before || same_again || (changes > 0 && table.is_virtual(connection))
        });
        if inserted {
            now
        } else {
            0
        }
    }
}

pub struct Rules<'a>(&'a Hooks);

impl Drop for Rules<'_> {
    fn drop(&mut self) {
        self.0.state().rules = false;
    }
}

impl Table {
    /// The update hook hears nothing of virtual tables.
    fn is_virtual(&self, connection: &Connection) -> bool {
        let database = self.database.to_string_lossy().replace('"', "\"\"");
        let sql = format!(
            "SELECT 1 FROM \"{database}\".sqlite_schema \
             WHERE name = ?1 AND type = 'table' AND rootpage = 0"
        );
        connection
            .prepare(&sql)
            .and_then(|mut statement| {
                statement.raw_bind_parameter(1, ValueRef::Text(self.name.to_bytes()))?;
                Ok(statement.raw_query().next()?.is_some())
            })
            .unwrap_or(false)
    }
}

/// `inner` names the trigger or view an access comes from; it is null for the
/// statement itself.
unsafe extern "C" fn authorize(
    data: *mut c_void,
    action: c_int,
    a: *const c_char,
    b: *const c_char,
    database: *const c_char,
    inner: *const c_char,
) -> c_int {
    // SAFETY: SQLite passes null or strings that live during this call.
    let text = |p: *const c_char| (!p.is_null()).then(|| unsafe { CStr::from_ptr(p) });
    // SAFETY: `data` is what `install` passed.
    let mut state = unsafe { &*data.cast::<Hooks>() }.state();
    let (a, b, database) = (text(a), text(b), text(database));
    if state.rules {
        let [a, b, database] = [a, b, database].map(|s| s.unwrap_or_default().to_string_lossy());
        // Only VACUUM attaches a database while a statement runs.
        state.vacuum |= action == ffi::SQLITE_ATTACH && !state.compiling;
        state.alters |= action == ffi::SQLITE_ALTER_TABLE;
        let source = match (state.compiling, state.vacuum) {
            (true, _) => Source::Statement,
            (false, false) => Source::Inside,
            (false, true) => Source::Vacuum,
        };
        let refusal = rules::refusal(source, action, &a, &b, &database);
        if let Some(why) = refusal {
            state.refused.get_or_insert(why);
            return ffi::SQLITE_DENY;
        }
    }
    if let (ffi::SQLITE_INSERT, None, Some(name), Some(database)) =
        (action, text(inner), a, database)
    {
        // CREATE counts as an insert into the schema.
        let schema = [c"sqlite_master", c"sqlite_temp_master"].contains(&name);
        if state.compiling && !schema {
            state.target = Some(Table {
                database: database.to_owned(),
                name: name.to_owned(),
            });
        }
    }
    ffi::SQLITE_OK
}

/// A row of a table with rowids was written, by the statement or by a trigger.
unsafe extern "C" fn updated(
    data: *mut c_void,
    action: c_int,
    database: *const c_char,
    table: *const c_char,
    rowid: i64,
) {
    if action != ffi::SQLITE_INSERT {
        return;
    }
    // SAFETY: `data` is what `install` passed.
    let mut state = unsafe { &*data.cast::<Hooks>() }.state();
    if rowid != state.before || state.same_again {
        return;
    }
    // SAFETY: SQLite passes strings that live during this call.
    let (database, name) = unsafe { (CStr::from_ptr(database), CStr::from_ptr(table)) };
    state.same_again = state
        .target
        .as_ref()
        .is_some_and(|target| *target.name == *name && *target.database == *database);
}
