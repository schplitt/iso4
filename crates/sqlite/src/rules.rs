//! Which SQL is refused, and the fixed limits of a statement.
//!
//! All copies of the customer's code share one connection. So a statement must
//! leave nothing on it that another one meets: no open transaction, no
//! temporary table, no setting.

use std::ffi::c_int;

use rusqlite::{ffi, Connection};

/// The largest value, and the largest row that is stored, in bytes.
pub const MAX_VALUE: usize = 2 * 1024 * 1024;

/// The longest SQL text, in bytes.
pub const MAX_SQL: usize = 100_000;

/// The most parameters of a statement.
pub const MAX_PARAMS: usize = 100;

/// What SQLite may use in this process, in bytes. It has one limit for all
/// databases, and no way to take the cache of one for another.
pub const MAX_MEMORY: i64 = 64 * 1024 * 1024;

const LIMITS: [(c_int, c_int); 11] = [
    (ffi::SQLITE_LIMIT_LENGTH, MAX_VALUE as c_int),
    (ffi::SQLITE_LIMIT_SQL_LENGTH, MAX_SQL as c_int),
    (ffi::SQLITE_LIMIT_COLUMN, 100),
    (ffi::SQLITE_LIMIT_EXPR_DEPTH, 100),
    (ffi::SQLITE_LIMIT_COMPOUND_SELECT, 5),
    // How long a compiled statement may be, not how much it may do.
    (ffi::SQLITE_LIMIT_VDBE_OP, 25_000),
    (ffi::SQLITE_LIMIT_FUNCTION_ARG, 127),
    (ffi::SQLITE_LIMIT_LIKE_PATTERN_LENGTH, 50),
    (ffi::SQLITE_LIMIT_VARIABLE_NUMBER, MAX_PARAMS as c_int),
    (ffi::SQLITE_LIMIT_TRIGGER_DEPTH, 10),
    // VACUUM attaches one itself; ATTACH is refused.
    (ffi::SQLITE_LIMIT_ATTACHED, 1),
];

/// They only read.
const PRAGMAS: [&str; 10] = [
    "foreign_key_check",
    "foreign_key_list",
    "index_info",
    "index_list",
    "index_xinfo",
    "integrity_check",
    "quick_check",
    "table_info",
    "table_list",
    "table_xinfo",
];

/// Kinds of virtual tables that SQL can create. `json_each`, `json_tree` and
/// the table functions of pragmas need no creating.
const MODULES: [&str; 2] = ["fts5", "fts5vocab"];

/// Tables of the runtime itself.
const RESERVED: &str = "_iso4_";

pub const VACUUM_INTO: &str = "VACUUM INTO is not allowed: there are no files; use VACUUM";

/// Whether this is a VACUUM INTO. The authorizer hears nothing of the name if it
/// is empty, so the compiled statement tells.
pub fn is_vacuum_into(connection: &Connection, sql: &str) -> rusqlite::Result<bool> {
    let sql = first_word_on(sql);
    if !sql
        .get(..6)
        .is_some_and(|word| word.eq_ignore_ascii_case("vacuum"))
    {
        return Ok(false);
    }
    let explain = format!("EXPLAIN {sql}");
    let limit = |bytes: usize| {
        // SAFETY: the handle is open.
        unsafe {
            ffi::sqlite3_limit(
                connection.handle(),
                ffi::SQLITE_LIMIT_SQL_LENGTH,
                bytes as c_int,
            )
        }
    };
    // The caller's SQL may already be as long as it can be.
    limit(MAX_SQL.max(explain.len()));
    let into = connection.prepare(&explain).and_then(|mut statement| {
        let mut steps = statement.raw_query();
        while let Some(step) = steps.next()? {
            // The register with the name; 0 is a plain VACUUM.
            if step.get_ref("opcode")?.as_str()? == "Vacuum" {
                return Ok(step.get::<_, i64>("p2")? != 0);
            }
        }
        Ok(false)
    });
    limit(MAX_SQL);
    into
}

/// The SQL from its first word on. SQLite skips empty statements, but not after
/// EXPLAIN.
fn first_word_on(mut sql: &str) -> &str {
    loop {
        sql = sql.trim_start_matches([' ', '\t', '\n', '\x0c', '\r', '\u{feff}', ';']);
        let comment = if sql.starts_with("--") {
            sql.split_once('\n')
        } else if let Some(rest) = sql.strip_prefix("/*") {
            rest.split_once("*/")
        } else {
            return sql;
        };
        let Some((_, rest)) = comment else {
            return "";
        };
        sql = rest;
    }
}

/// Sets the limits, and takes out the kinds of virtual tables that are not
/// allowed: some can be used without creating one.
pub fn install(connection: &Connection) {
    let keep = [c"fts5".as_ptr(), c"fts5vocab".as_ptr(), std::ptr::null()];
    // SAFETY: the handle is open, and the list of C strings ends with null.
    unsafe {
        for (limit, value) in LIMITS {
            ffi::sqlite3_limit(connection.handle(), limit, value);
        }
        ffi::sqlite3_drop_modules(connection.handle(), keep.as_ptr().cast_mut());
    }
}

/// Where in a statement an access comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// The caller's statement, with its triggers and views.
    Statement,
    /// SQL that SQLite or a virtual table runs on the way.
    Inside,
    /// The same, of a VACUUM, which copies every table.
    Vacuum,
}

/// Why this access is refused. `a` and `b` are what SQLite's authorizer gets.
pub fn refusal(source: Source, action: c_int, a: &str, b: &str, database: &str) -> Option<String> {
    let callers = source == Source::Statement;
    match action {
        ffi::SQLITE_TRANSACTION | ffi::SQLITE_SAVEPOINT if callers => Some(
            "BEGIN, COMMIT, ROLLBACK and SAVEPOINT are not allowed: use env.db.batch() or \
             env.db.exec(), which save all their statements together or none"
                .into(),
        ),
        ffi::SQLITE_ATTACH if callers => {
            Some("ATTACH is not allowed: a program has one database".into())
        }
        // VACUUM attaches a database without a name, VACUUM INTO the new file.
        ffi::SQLITE_ATTACH if !a.is_empty() => Some(VACUUM_INTO.into()),
        ffi::SQLITE_DETACH if callers => {
            Some("DETACH is not allowed: a program has one database".into())
        }
        ffi::SQLITE_CREATE_TEMP_INDEX
        | ffi::SQLITE_CREATE_TEMP_TABLE
        | ffi::SQLITE_CREATE_TEMP_TRIGGER
        | ffi::SQLITE_CREATE_TEMP_VIEW => Some(temporary()),
        ffi::SQLITE_CREATE_INDEX
        | ffi::SQLITE_CREATE_TABLE
        | ffi::SQLITE_CREATE_TRIGGER
        | ffi::SQLITE_CREATE_VIEW
        | ffi::SQLITE_CREATE_VTABLE
            if database.eq_ignore_ascii_case("temp") =>
        {
            Some(temporary())
        }
        ffi::SQLITE_CREATE_VTABLE if !contains(&MODULES, b) => Some(format!(
            "virtual tables of the kind '{b}' are not allowed, only {}",
            MODULES.join(" and ")
        )),
        // fts5 asks for it to notice changes.
        ffi::SQLITE_PRAGMA if !callers && a.eq_ignore_ascii_case("data_version") => None,
        ffi::SQLITE_PRAGMA if !contains(&PRAGMAS, a) => Some(format!(
            "PRAGMA {a} is not allowed, only {}",
            PRAGMAS.join(", ")
        )),
        ffi::SQLITE_FUNCTION if b.eq_ignore_ascii_case("rtreecheck") => {
            Some("rtreecheck is not allowed: there are no rtree tables".into())
        }
        ffi::SQLITE_FUNCTION if b.eq_ignore_ascii_case("load_extension") => {
            Some("extensions are not allowed".into())
        }
        ffi::SQLITE_FUNCTION if contains(&["json_patch", "jsonb_patch"], b) => Some(format!(
            "{b} is not allowed: with large values it cannot be stopped; use json_set and \
             json_remove"
        )),
        // Other copies of the program change it too, and it would be a clock.
        ffi::SQLITE_FUNCTION if contains(&["changes", "total_changes"], b) => Some(format!(
            "{b}() is not allowed: use meta.changes of the result"
        )),
        // The same as a table: SQLite runs the PRAGMA inside, as fts5 does.
        ffi::SQLITE_READ if callers && a.eq_ignore_ascii_case("pragma_data_version") => {
            Some(format!("{a} is not allowed"))
        }
        // `b` is what it is asked about.
        ffi::SQLITE_PRAGMA if is_reserved(b) => Some(reserved(b)),
        // They read what every table holds, and say little about it.
        ffi::SQLITE_ANALYZE | ffi::SQLITE_REINDEX => None,
        ffi::SQLITE_PRAGMA | ffi::SQLITE_FUNCTION => None,
        _ if source != Source::Vacuum => {
            // `b` is a column there. For ALTER TABLE `a` is the database.
            let columns = [ffi::SQLITE_READ, ffi::SQLITE_UPDATE].contains(&action);
            let b = if columns { "" } else { b };
            [a, b]
                .into_iter()
                .find(|name| is_reserved(name))
                .map(reserved)
        }
        _ => None,
    }
}

pub fn is_reserved(name: &str) -> bool {
    name.get(..RESERVED.len())
        .is_some_and(|start| start.eq_ignore_ascii_case(RESERVED))
}

pub fn reserved(name: &str) -> String {
    format!("'{name}': names that start with {RESERVED} belong to the runtime")
}

fn temporary() -> String {
    "temporary tables, views and triggers are not allowed; use a normal table or WITH".into()
}

fn contains(list: &[&str], name: &str) -> bool {
    list.iter().any(|known| known.eq_ignore_ascii_case(name))
}
