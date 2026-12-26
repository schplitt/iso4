//! What SQLite tells about a statement while it compiles and runs it: which
//! table the statement itself inserts into, and whether it did.
//!
//! SQLite has one authorizer and one update hook per connection. Both are set
//! once, when the connection opens; a rule for statements belongs in
//! [`authorize`].

use std::ffi::{c_char, c_int, c_void, CStr, CString};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use rusqlite::types::ValueRef;
use rusqlite::{ffi, Connection, Statement};

/// Must outlive the connection it is installed on.
#[derive(Debug, Default)]
pub struct Hooks(Mutex<State>);

#[derive(Debug, Default)]
struct State {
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

    /// Compiles the statement that [`Hooks::last_insert_rowid`] is asked about.
    pub fn prepare<'c>(
        &self,
        connection: &'c Connection,
        sql: &str,
    ) -> rusqlite::Result<Statement<'c>> {
        let before = connection.last_insert_rowid();
        *self.state() = State {
            compiling: true,
            before,
            ..State::default()
        };
        let statement = connection.prepare(sql);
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

/// Allows everything. `inner` names the trigger or view an access comes from;
/// it is null for the statement itself.
unsafe extern "C" fn authorize(
    data: *mut c_void,
    action: c_int,
    table: *const c_char,
    _: *const c_char,
    database: *const c_char,
    inner: *const c_char,
) -> c_int {
    if action == ffi::SQLITE_INSERT && inner.is_null() && !table.is_null() && !database.is_null() {
        // SAFETY: `data` is what `install` passed, and SQLite passes strings
        // that live during this call.
        let (hooks, name, database) = unsafe {
            (
                &*data.cast::<Hooks>(),
                CStr::from_ptr(table),
                CStr::from_ptr(database),
            )
        };
        let mut state = hooks.state();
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
