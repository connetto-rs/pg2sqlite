//! In-browser SQLite connection backed by `sqlite-wasm-rs` + Diesel.
//!
//! Thread-local because Dioxus's wasm runtime is single-threaded, so `RefCell`
//! suffices.

use std::{cell::RefCell, sync::Once};

use diesel::{
    connection::SimpleConnection,
    prelude::*,
    sql_types::{BigInt, Text},
    sqlite::{SqliteConnection, SqliteFunctionBehavior},
};
use pg2sqlite::prelude::HelperFunction;

use crate::request;

/// Stand-in for every session-variable UDF (e.g. `current_app_user()`). Matches
/// seed row `owner_id = 42` so RLS policies produce visible output. Must be
/// INTEGER: SQLite does not coerce TEXT to INTEGER in trigger `NEW.column`
/// comparisons.
const SESSION_VAR_VALUE: i64 = 42;

thread_local! {
    static CONN: RefCell<Option<SqliteConnection>> = const { RefCell::new(None) };
}

static INIT_AUTO_EXTENSIONS: Once = Once::new();

unsafe extern "C" fn sqlitegis_init(
    db: *mut sqlite_wasm_rs::sqlite3,
    _pz_err_msg: *mut *mut std::ffi::c_char,
    _p_api: *const sqlite_wasm_rs::sqlite3_api_routines,
) -> std::ffi::c_int {
    unsafe { sqlitegis::sqlite::register_functions(db) }
}

fn ensure_auto_extensions() {
    INIT_AUTO_EXTENSIONS.call_once(|| unsafe {
        sqlite_wasm_rs::sqlite3_auto_extension(Some(sqlitegis_init));
        sqlite_wasm_rs::sqlite3_auto_extension(Some(std::mem::transmute::<
            *const (),
            unsafe extern "C" fn(
                *mut sqlite_wasm_rs::sqlite3,
                *mut *mut std::ffi::c_char,
                *const sqlite_wasm_rs::sqlite3_api_routines,
            ) -> std::ffi::c_int,
        >(
            sqlite_wasm_vec::sqlite3_vec_init as *const (),
        )));
    });
}

/// Why a fresh in-memory connection cannot be opened.
#[derive(Debug, thiserror::Error)]
pub enum OpenError {
    #[error(transparent)]
    Connect(#[from] diesel::ConnectionError),
    #[error("could not register the role function '{name}': {source}")]
    RoleFunction {
        name: String,
        #[source]
        source: diesel::result::Error,
    },
    #[error("could not register session-variable UDF '{name}': {source}")]
    SessionFunction {
        name: String,
        #[source]
        source: diesel::result::Error,
    },
    #[error("could not register the replica functions: {0}")]
    ReplicaFunctions(#[source] diesel::result::Error),
    #[error("could not register the SQL function '{name}': {source}")]
    Helper {
        name: String,
        #[source]
        source: diesel::result::Error,
    },
}

/// Opens a fresh in-memory connection. `role_function` names the function
/// answering [`request::PLAYGROUND_ROLE`] as the acting role, and
/// `session_var_funcs` the ones pg2sqlite emits for `current_setting`
/// references, each a no-arg stub returning `SESSION_VAR_VALUE`. With
/// `replica_functions` it registers the `jsonb`, case folding and regex
/// functions of [`request::with_replica_functions`], and then every SQL
/// function in `helpers`.
pub fn open(
    role_function: Option<&str>,
    session_var_funcs: &[String],
    replica_functions: bool,
    helpers: &[HelperFunction],
) -> Result<SqliteConnection, OpenError> {
    ensure_auto_extensions();
    let mut conn = SqliteConnection::establish(":memory:")?;
    if let Some(name) = role_function {
        conn.register_noarg_sql_function::<Text, _, _>(
            name,
            SqliteFunctionBehavior::DETERMINISTIC,
            || request::PLAYGROUND_ROLE,
        )
        .map_err(|source| OpenError::RoleFunction { name: name.to_owned(), source })?;
    }
    for name in session_var_funcs {
        conn.register_noarg_sql_function::<BigInt, _, _>(
            name,
            SqliteFunctionBehavior::DETERMINISTIC,
            || SESSION_VAR_VALUE,
        )
        .map_err(|source| OpenError::SessionFunction { name: name.clone(), source })?;
    }
    if replica_functions {
        request::jsonb_functions()
            .register(&mut conn)
            .and_then(|()| request::case_fold_functions().register(&mut conn))
            .and_then(|()| request::regex_functions().register(&mut conn))
            .map_err(OpenError::ReplicaFunctions)?;
    }
    for helper in helpers {
        helper
            .register(&mut conn)
            .map_err(|source| OpenError::Helper { name: helper.name.clone(), source })?;
    }
    Ok(conn)
}

/// Replaces the page's connection with one [`open`] returns.
pub fn reopen(
    role_function: Option<&str>,
    session_var_funcs: &[String],
    replica_functions: bool,
    helpers: &[HelperFunction],
) -> Result<(), String> {
    let conn = open(role_function, session_var_funcs, replica_functions, helpers)
        .map_err(|e| e.to_string())?;
    CONN.with(|cell| *cell.borrow_mut() = Some(conn));
    Ok(())
}

pub fn with_conn<R>(f: impl FnOnce(&mut SqliteConnection) -> R) -> R {
    CONN.with(|cell| {
        let mut borrow = cell.borrow_mut();
        let conn = borrow.as_mut().expect("db::reopen must be called before with_conn");
        f(conn)
    })
}

pub fn run_script(sql: &str) -> Result<(), String> {
    with_conn(|c| c.batch_execute(sql).map_err(|e| e.to_string()))
}
