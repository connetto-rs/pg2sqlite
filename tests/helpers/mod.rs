//! Shared test helpers for pg2sqlite integration tests.

pub mod case_fold_functions;
pub mod catalogs;
pub mod deployment;
pub mod emitted_corpus;
pub mod jsonb_functions;
pub mod postgres;
pub mod raising;
pub mod raw_query;
pub mod replay;
pub mod rls;
pub mod run_translated;
pub mod statistical_aggregates;
pub mod translate;
pub mod zone_functions;

#[allow(dead_code, reason = "used by the sqlitegis test binary alone")]
#[cfg(feature = "sqlitegis")]
pub mod sqlitegis;

use std::cell::RefCell;

use diesel::{
    connection::SimpleConnection,
    prelude::*,
    sqlite::{BorrowedSqliteConnection, SqliteConnection, register_auto_extension},
};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    script::{HelperFunction, Script},
};
use rosetta_uuid::Uuid;
use sqlite_vec::sqlite3_vec_init;
use sqlparser::ast::Statement;

use crate::helpers::catalogs::BothCatalogs;

/// Translates `pg` SQL through
/// `BothCatalogs::default().sql(...).translate_to_sql(...)` and returns the
/// resulting SQLite statements as strings. Lets test files avoid the parse/
/// translate boilerplate; callers either unwrap, assert on the returned
/// `Result`, or join via `.join("\n")` for snapshot tests.
pub fn translate_pg(
    pg: &str,
    opts: &Pg2SqliteOptions,
) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    translate_script(pg, opts).map(Script::into_vec)
}

pub fn translate_pg_parserdb(
    pg: &str,
    opts: &Pg2SqliteOptions,
) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    translate_script_parserdb(pg, opts).map(Script::into_vec)
}

/// The script `pg` translates to under `opts`, its statements and helper
/// function bodies rendered.
pub fn translate_script(
    pg: &str,
    opts: &Pg2SqliteOptions,
) -> Result<Script<String>, pg2sqlite::errors::Error> {
    BothCatalogs::default().sql(pg)?.translate_to_sql(opts)
}

pub fn translate_script_parserdb(
    pg: &str,
    opts: &Pg2SqliteOptions,
) -> Result<Script<String>, pg2sqlite::errors::Error> {
    Pg2Sqlite::default().sql(pg)?.translate_to_sql(opts)
}

/// A connection from [`establish_connection`] holding the helper functions
/// of `script` and every statement of it but the one at `skipped`.
///
/// # Panics
///
/// Panics naming the function or statement SQLite refuses.
pub fn applied_script(script: &Script<String>, skipped: Option<usize>) -> SqliteConnection {
    let mut connection = establish_connection();
    script
        .register_functions(&mut connection)
        .unwrap_or_else(|error| panic!("SQLite must register the helper functions: {error}"));
    for (index, statement) in script.iter().enumerate() {
        if Some(index) == skipped {
            continue;
        }
        diesel::sql_query(statement).execute(&mut connection).unwrap_or_else(|error| {
            panic!("emitted statement must execute in SQLite: {error}\n{statement}")
        });
    }
    connection
}

/// The digits of the hash naming a helper function after its helper.
const HASH_DIGITS: usize = 16;

/// `sql` with the hash in each call of a helper function written `#`, as
/// `teams_with_#()`, so an assertion names the helper a call reads without
/// pinning the hash of its body.
#[must_use]
pub fn unhashed(sql: &str) -> String {
    let mut written = String::with_capacity(sql.len());
    let mut rest = sql;
    while let Some(position) = rest.find('_') {
        written.push_str(&rest[..=position]);
        rest = &rest[position + 1..];
        let hashed = rest.as_bytes().get(..=HASH_DIGITS).is_some_and(|name| {
            name[..HASH_DIGITS].iter().all(|digit| matches!(digit, b'0'..=b'9' | b'a'..=b'f'))
                && name[HASH_DIGITS] == b'('
        });
        if hashed {
            written.push('#');
            rest = &rest[HASH_DIGITS..];
        }
    }
    written.push_str(rest);
    written
}

/// The helper function of `script` that `statement` calls as
/// `<helper>_<hash>(...)`.
///
/// # Panics
///
/// Panics when `statement` calls no function of `script` named after
/// `helper`.
pub fn called_function<'s>(
    script: &'s Script<String>,
    statement: &str,
    helper: &str,
) -> &'s HelperFunction<String> {
    let prefix = format!("{helper}_");
    statement
        .match_indices(&prefix)
        .find_map(|(position, _)| {
            let name = statement.get(position..position + prefix.len() + HASH_DIGITS)?;
            script.functions.iter().find(|function| function.name == name)
        })
        .unwrap_or_else(|| panic!("{statement} calls no function of {helper}"))
}

/// Returns `true` when `stmt` is a translated user-level statement of `kind`
/// (case-insensitive prefix match on `"SELECT"`, `"UPDATE"`, `"DELETE"`, etc.)
/// and not a `SELECT CreateSpatialIndex(...)` call emitted by GiST index
/// translation. The `CreateSpatialIndex` exclusion is a no-op for UPDATE and
/// DELETE since `CreateSpatialIndex` is always emitted as a `SELECT`.
#[must_use]
pub fn is_user_statement(stmt: &str, kind: &str) -> bool {
    stmt.to_ascii_uppercase().trim_start().starts_with(kind) && !stmt.contains("CreateSpatialIndex")
}

/// Finds the first translated user statement of `kind`. Panics with the full
/// statement list if none is found, which gives a useful error message in
/// tests that assert a specific DML kind was emitted.
pub fn user_statement_of<'a>(stmts: &'a [String], kind: &str) -> &'a String {
    stmts
        .iter()
        .find(|s| is_user_statement(s, kind))
        .unwrap_or_else(|| panic!("no user {kind} in:\n{}", stmts.join("\n")))
}

#[declare_sql_function]
extern "SQL" {
    /// Generates a UUIDv7 value as a BLOB.
    fn uuidv7() -> diesel::sql_types::Binary;
    /// Returns the current application user ID.
    fn current_app_user() -> diesel::sql_types::Binary;
    /// Returns the current application username (for current_user mapping).
    fn current_app_username() -> diesel::sql_types::Text;
    /// Returns the current user's department (for department-based RLS).
    fn current_app_department() -> diesel::sql_types::Text;
}

// IMPORTANT: The `*_rls` backing table schemas defined below are ONLY for
// testing. Real applications should define schemas for views, not backing
// tables, which are implementation details.

diesel::table! {
    /// The backing table for users (read-only via view).
    ///
    /// **Testing only** - Real applications should use the `users` view schema.
    users_rls (id) {
        id -> Binary,
        username -> Text,
        email -> Text,
    }
}

diesel::table! {
    /// The backing table for posts (writable via view with RLS).
    ///
    /// **Testing only** - Real applications should use the `posts` view schema.
    posts_rls (id) {
        id -> Binary,
        author_id -> Binary,
        title -> Text,
        content -> Nullable<Text>,
        created_by -> Binary,
    }
}

diesel::table! {
    /// The users view (RLS-filtered).
    ///
    /// **This is what real applications should use** - the view provides transparent
    /// RLS enforcement. All queries and mutations go through this view.
    users (id) {
        id -> Binary,
        username -> Text,
        email -> Text,
    }
}

diesel::table! {
    /// The posts view (RLS-filtered).
    ///
    /// **This is what real applications should use** - the view provides transparent
    /// RLS enforcement. INSTEAD OF triggers handle INSERT/UPDATE/DELETE operations.
    posts (id) {
        id -> Binary,
        author_id -> Binary,
        title -> Text,
        content -> Nullable<Text>,
        created_by -> Binary,
    }
}

diesel::joinable!(posts_rls -> users_rls (author_id));
diesel::joinable!(posts -> users (author_id));
diesel::allow_tables_to_appear_in_same_query!(users_rls, posts_rls, users, posts);

/// A user in the system.
#[derive(Debug, Clone, Queryable, Selectable, Insertable, PartialEq, Eq)]
#[diesel(table_name = users_rls)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct User {
    /// The user's unique identifier.
    pub id: Vec<u8>,
    /// The user's username.
    pub username: String,
    /// The user's email address.
    pub email: String,
}

impl User {
    /// Creates a new user with the given details.
    #[must_use]
    pub fn new(id: Uuid, username: impl Into<String>, email: impl Into<String>) -> Self {
        Self { id: id.as_bytes().to_vec(), username: username.into(), email: email.into() }
    }

    /// Returns the user's ID as a UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        let bytes: [u8; 16] = self.id.clone().try_into().expect("Invalid UUID length");
        Uuid::from(bytes)
    }
}

/// A post created by a user.
#[derive(Debug, Clone, Queryable, Selectable, Insertable, PartialEq, Eq)]
#[diesel(table_name = posts_rls)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
pub struct Post {
    /// The post's unique identifier.
    pub id: Vec<u8>,
    /// The author's user ID.
    pub author_id: Vec<u8>,
    /// The post title.
    pub title: String,
    /// The post content (optional).
    pub content: Option<String>,
    /// The user who created this post (for RLS).
    pub created_by: Vec<u8>,
}

impl Post {
    /// Creates a new post with the given details.
    #[must_use]
    pub fn new(
        id: Uuid,
        author_id: Uuid,
        title: impl Into<String>,
        content: Option<String>,
        created_by: Uuid,
    ) -> Self {
        Self {
            id: id.as_bytes().to_vec(),
            author_id: author_id.as_bytes().to_vec(),
            title: title.into(),
            content,
            created_by: created_by.as_bytes().to_vec(),
        }
    }

    /// Returns the post's ID as a UUID.
    #[must_use]
    pub fn uuid(&self) -> Uuid {
        let bytes: [u8; 16] = self.id.clone().try_into().expect("Invalid UUID length");
        Uuid::from(bytes)
    }
}

// Thread-local storage for the current session user ID
thread_local! {
    static SESSION_USER_ID: RefCell<Option<rosetta_uuid::Uuid>> = const { RefCell::new(None) };
    static SESSION_USERNAME: RefCell<Option<String>> = const { RefCell::new(None) };
    static SESSION_DEPARTMENT: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Sets the current session user ID for RLS filtering.
pub fn set_session_user_id(user_id: &Uuid) {
    SESSION_USER_ID.with(|u| {
        *u.borrow_mut() = Some(*user_id);
    });
}

/// Sets the current session username for RLS filtering (for current_user
/// mapping).
pub fn set_session_username(username: &str) {
    SESSION_USERNAME.with(|u| {
        *u.borrow_mut() = Some(username.to_string());
    });
}

/// Sets the current session department for RLS filtering.
pub fn set_session_department(department: Option<&str>) {
    SESSION_DEPARTMENT.with(|d| {
        *d.borrow_mut() = department.map(ToString::to_string);
    });
}

/// Implementation of the current_app_username function for SQLite.
/// Returns the current username as text, or panics if not set.
fn current_app_username_impl() -> String {
    SESSION_USERNAME.with(|u| {
        (*u.borrow()).clone().expect("Session username not set - call set_session_username() first")
    })
}

/// Implementation of the current_app_department function for SQLite.
/// Returns the current department as text, or empty string if not set (mimics
/// PostgreSQL's `current_setting(name, true)`).
fn current_app_department_impl() -> String {
    SESSION_DEPARTMENT.with(|d| (*d.borrow()).clone().unwrap_or_default())
}

/// Implementation of the current_app_user function for SQLite.
/// Returns the current user ID as a blob, or panics if not set.
fn current_app_user_impl() -> rosetta_uuid::Uuid {
    SESSION_USER_ID.with(|u| {
        (*u.borrow()).expect("Session user ID not set - call set_session_user_id() first")
    })
}

/// Establishes an in-memory SQLite connection with:
/// - Foreign keys enabled
/// - Recursive triggers enabled
///
/// Note: The caller must register the uuidv7 function after calling this,
/// using the `uuidv7_utils` module generated by `#[declare_sql_function]`.
pub fn establish_connection() -> SqliteConnection {
    let mut connection =
        SqliteConnection::establish(":memory:").expect("Error connecting to in-memory SQLite");

    diesel::sql_query("PRAGMA foreign_keys = ON")
        .execute(&mut connection)
        .expect("Failed to enable foreign key constraints");

    diesel::sql_query("PRAGMA recursive_triggers = ON")
        .execute(&mut connection)
        .expect("Failed to enable recursive triggers");

    uuidv7_utils::register_impl(&mut connection, Uuid::utc_v7).expect("Failed to register uuidv7");
    current_app_user_utils::register_impl(&mut connection, current_app_user_impl)
        .expect("Failed to register current_app_user");
    current_app_username_utils::register_impl(&mut connection, current_app_username_impl)
        .expect("Failed to register current_app_username");
    current_app_department_utils::register_impl(&mut connection, current_app_department_impl)
        .expect("Failed to register current_app_department");
    jsonb_functions::register(&mut connection);
    case_fold_functions::register(&mut connection);

    connection
}

/// Common query result type for counting rows.
#[derive(QueryableByName, Debug)]
pub struct Count {
    #[diesel(sql_type = diesel::sql_types::BigInt)]
    pub count: i64,
}

/// Translates PostgreSQL SQL text into SQLite AST statements.
pub fn translate_statements(
    sql: &str,
    options: &Pg2SqliteOptions,
) -> Result<Vec<Statement>, String> {
    BothCatalogs::default()
        .sql(sql)
        .map_err(|err| err.to_string())?
        .translate(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|err| err.to_string())
}

pub fn translate_statements_parserdb(
    sql: &str,
    options: &Pg2SqliteOptions,
) -> Result<Vec<Statement>, String> {
    Pg2Sqlite::default()
        .sql(sql)
        .map_err(|err| err.to_string())?
        .translate(options)
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|err| err.to_string())
}

/// Translates PostgreSQL SQL text and returns rendered SQLite SQL.
pub fn translate_sql(sql: &str, options: &Pg2SqliteOptions) -> Result<String, String> {
    translate_statements(sql, options)
        .map(|stmts| stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))
}

pub fn translate_sql_parserdb(sql: &str, options: &Pg2SqliteOptions) -> Result<String, String> {
    translate_statements_parserdb(sql, options)
        .map(|stmts| stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))
}

/// Translates PostgreSQL SQL text and returns output statement count.
pub fn translate_count(sql: &str, options: &Pg2SqliteOptions) -> Result<usize, String> {
    translate_statements(sql, options).map(|stmts| stmts.len())
}

/// Reverse-translates SQLite SQL text back to PostgreSQL SQL.
///
/// Uses a minimal schema with table `t` for reverse translation context.
pub fn reverse_translate_sql(sql: &str) -> Result<String, String> {
    let ddl = "CREATE TABLE t (id INT PRIMARY KEY, name TEXT, val TEXT, key TEXT, value TEXT);";
    let translator = BothCatalogs::default().sql(ddl).map_err(|e| e.to_string())?;
    let options = jsonb_functions::with_functions(Pg2SqliteOptions::default());
    let stmts = translator.reverse_sql(sql, &options).map_err(|e| e.to_string())?;
    Ok(stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n"))
}

/// Translates `pg` and executes every emitted statement in a fresh in-memory
/// SQLite.
///
/// The proof an emitted script is valid SQLite: the panic names the statement
/// that was rejected and the error SQLite gave for it.
///
/// # Panics
///
/// Panics when translation fails or when an emitted statement will not
/// execute.
pub fn execute_all(pg: &str, options: &Pg2SqliteOptions) {
    applied_script(&translate_script(pg, options).expect("translation should succeed"), None);
}

pub fn execute_all_parserdb(pg: &str, options: &Pg2SqliteOptions) {
    applied_script(
        &translate_script_parserdb(pg, options).expect("translation should succeed"),
        None,
    );
}

/// The C entry point `sqlite3_vec_init` really has, which the `sqlite-vec`
/// crate declares without parameters.
type ExtensionInit = unsafe extern "C" fn(
    *mut libsqlite3_sys::sqlite3,
    *mut *mut std::ffi::c_char,
    *const libsqlite3_sys::sqlite3_api_routines,
) -> std::ffi::c_int;

/// Initialises sqlite-vec on a connection SQLite is opening.
fn sqlite_vec_extension(connection: &mut BorrowedSqliteConnection) -> QueryResult<()> {
    // SAFETY: `sqlite3_vec_init` is defined in sqlite-vec.c as
    // `int sqlite3_vec_init(sqlite3*, char**, const sqlite3_api_routines*)`,
    // so the pointer has exactly the `ExtensionInit` ABI and arity.
    let init =
        unsafe { std::mem::transmute::<*const (), ExtensionInit>(sqlite3_vec_init as *const ()) };
    let mut message: *mut std::ffi::c_char = std::ptr::null_mut();
    // SAFETY: nothing here moves or replaces the borrowed connection. `db` is
    // the handle SQLite is opening, and no diesel statement runs on it
    // meanwhile. `message` is a live, writable slot sqlite-vec may set to a
    // `sqlite3_malloc` string. A null `pApi` is valid because sqlite-vec is
    // compiled with `SQLITE_CORE` and calls the linked SQLite directly.
    let code = unsafe {
        connection
            .inner_mut()
            .with_raw_connection(|db| init(db, &raw mut message, std::ptr::null()))
    };
    if code == libsqlite3_sys::SQLITE_OK {
        return Ok(());
    }
    let text = if message.is_null() {
        String::new()
    } else {
        // SAFETY: a non-null `message` is a NUL-terminated string sqlite-vec
        // allocated with `sqlite3_malloc`, read here before its only release.
        let text = unsafe { std::ffi::CStr::from_ptr(message) }.to_string_lossy().into_owned();
        // SAFETY: SQLite's allocator owns `message`, and nothing reads it
        // after this single free.
        unsafe { libsqlite3_sys::sqlite3_free(message.cast()) };
        text
    };
    Err(diesel::result::Error::DatabaseError(
        diesel::result::DatabaseErrorKind::Unknown,
        Box::new(format!("sqlite-vec failed to load (code {code}): {text}")),
    ))
}

/// Registers sqlite-vec as an auto-extension, so every connection the process
/// opens afterwards carries it.
///
/// # Panics
///
/// Panics when SQLite refuses the registration.
#[allow(dead_code, reason = "used by the sqlite_vec and playground test binaries alone")]
pub fn register_sqlite_vec() {
    register_auto_extension(sqlite_vec_extension).expect("register sqlite-vec");
}

/// Encodes an `f32` as little-endian IEEE 754 binary16.
#[allow(dead_code, reason = "used by the sqlite_vec test binary alone")]
pub fn f32_to_f16_le(value: f32) -> [u8; 2] {
    half::f16::from_f32(value).to_le_bytes()
}

/// Opens an in-memory connection with sqlite-vec registered.
#[allow(dead_code, reason = "used by the sqlite_vec test binary alone")]
pub fn vec_connection() -> SqliteConnection {
    register_sqlite_vec();
    SqliteConnection::establish(":memory:").expect("in-memory SQLite")
}

// ── Shared translation helpers ─────────────────────────────────────────────

/// Translates `pg` with default options and returns the emitted statements
/// as strings.
pub fn translate_default_statements(pg: &str) -> Result<Vec<String>, String> {
    BothCatalogs::default()
        .sql(pg)
        .map_err(|e| e.to_string())?
        .translate(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .map(|script| script.into_vec().iter().map(ToString::to_string).collect())
        .map_err(|e| e.to_string())
}

pub fn translate_default_statements_parserdb(pg: &str) -> Result<Vec<String>, String> {
    Pg2Sqlite::default()
        .sql(pg)
        .map_err(|e| e.to_string())?
        .translate(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .map(|script| script.into_vec().iter().map(ToString::to_string).collect())
        .map_err(|e| e.to_string())
}

/// Translates `pg` with default options and returns the emitted statements
/// joined with newlines.
pub fn translate_default_joined(pg: &str) -> Result<String, String> {
    translate_default_statements(pg).map(|stmts| stmts.join("\n"))
}

pub fn translate_default_joined_parserdb(pg: &str) -> Result<String, String> {
    translate_default_statements_parserdb(pg).map(|stmts| stmts.join("\n"))
}

/// Translates `pg` with default options and returns the emitted statements
/// joined with newlines, or the translation error message when translation
/// is refused.
#[allow(dead_code, reason = "used by the sqlite_vec test binary alone")]
pub fn translate_default_or_err(pg: &str) -> String {
    match BothCatalogs::default()
        .sql(pg)
        .unwrap()
        .translate(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))
    {
        Err(e) => e.to_string(),
        Ok(script) => {
            script.into_vec().iter().map(ToString::to_string).collect::<Vec<_>>().join("\n")
        }
    }
}

/// Translates `{prefix}\n{pg}` with default options and returns the emitted
/// statements.
pub fn translate_prefixed(prefix: &str, pg: &str) -> Result<Vec<String>, String> {
    BothCatalogs::default()
        .sql(&format!("{prefix}\n{pg}"))
        .map_err(|e| e.to_string())?
        .translate_to_sql(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .map(pg2sqlite::script::Script::into_vec)
        .map_err(|e| e.to_string())
}

/// Translates `pg` with default options and returns the emitted statements
/// alongside the collected translation warnings.
pub fn translate_with_default_warnings(
    pg: &str,
) -> Result<(Vec<String>, Vec<pg2sqlite::warnings::TranslationWarning>), pg2sqlite::errors::Error> {
    let report = BothCatalogs::default()
        .sql(pg)?
        .translate_with_report(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))?;
    let stmts = report.script.iter().map(ToString::to_string).collect();
    Ok((stmts, report.warnings))
}

/// Translates `pg` with `options` and applies every emitted statement to a
/// fresh in-memory connection. The emitted DDL is the artifact under test,
/// which no typed DSL can stand in for.
pub fn apply_with_options(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let script = BothCatalogs::default().sql(pg)?.translate(options)?;
    apply_options_script(&script)
}

pub fn apply_with_options_parserdb(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let script = Pg2Sqlite::default().sql(pg)?.translate(options)?;
    apply_options_script(&script)
}

/// Translates `pg` with default options and applies every emitted statement
/// to a fresh in-memory connection.
pub fn apply_default(pg: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    apply_with_options(pg, &jsonb_functions::with_functions(Pg2SqliteOptions::default()))
}

pub fn apply_default_parserdb(pg: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    apply_with_options_parserdb(pg, &jsonb_functions::with_functions(Pg2SqliteOptions::default()))
}

/// Translates `pg` with the `rls_audit` audit table name and returns the
/// emitted statements joined with newlines.
pub fn translate_rls_sql(pg: &str) -> Result<String, Box<dyn std::error::Error>> {
    let options = case_fold_functions::with_functions(jsonb_functions::with_functions(
        Pg2SqliteOptions::default(),
    ))
    .with_rls_audit_table_name("rls_audit");
    Ok(translate_pg(pg, &options)?.join("\n"))
}

/// Translates `pg` with the `rls_audit` audit table name and applies every
/// emitted statement to a fresh in-memory connection.
pub fn apply_rls_sql(pg: &str) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let options = case_fold_functions::with_functions(jsonb_functions::with_functions(
        Pg2SqliteOptions::default(),
    ))
    .with_rls_audit_table_name("rls_audit");
    let script = translate_script(pg, &options)?;
    let mut conn = SqliteConnection::establish(":memory:")?;
    jsonb_functions::register(&mut conn);
    case_fold_functions::register(&mut conn);
    script.register_functions(&mut conn)?;
    for stmt in script.iter() {
        // Emitted DDL is not expressible via the typed DSL.
        diesel::sql_query(stmt.as_str()).execute(&mut conn)?;
    }
    Ok(conn)
}

/// Translates `pg` with `opts` and applies every emitted statement to a
/// fresh in-memory connection with recursive triggers on.
pub fn apply_translated_ddl(pg: &str, opts: &Pg2SqliteOptions) -> SqliteConnection {
    let script =
        BothCatalogs::default().sql(pg).expect("parse").translate(opts).expect("translate");
    apply_ddl_script(&script)
}

pub fn apply_translated_ddl_parserdb(pg: &str, opts: &Pg2SqliteOptions) -> SqliteConnection {
    let script = Pg2Sqlite::default().sql(pg).expect("parse").translate(opts).expect("translate");
    apply_ddl_script(&script)
}

/// Runs every statement of `stmts` on a fresh in-memory connection and
/// returns it, panicking on the first failure.
pub fn apply_statements(stmts: &[String]) -> SqliteConnection {
    let mut conn = SqliteConnection::establish(":memory:").expect("connect");
    jsonb_functions::register(&mut conn);
    for statement in stmts {
        // Emitted DDL is not expressible via the typed DSL.
        diesel::sql_query(statement)
            .execute(&mut conn)
            .unwrap_or_else(|error| panic!("emitted statement failed: {statement}: {error}"));
    }
    conn
}

/// Applies every non-query statement of `stmts` to a fresh in-memory
/// connection and returns it, proving the emitted DDL runs.
///
/// # Panics
///
/// Panics when the connection cannot be opened or a statement is rejected.
pub fn apply_ddl(stmts: &[String]) -> SqliteConnection {
    let mut conn = SqliteConnection::establish(":memory:").expect("connect");
    jsonb_functions::register(&mut conn);
    for stmt in stmts.iter().filter(|s| !s.to_ascii_uppercase().trim_start().starts_with("SELECT"))
    {
        // Emitted DDL is not expressible via the typed DSL.
        diesel::sql_query(stmt)
            .execute(&mut conn)
            .unwrap_or_else(|error| panic!("emitted DDL failed: {error}\n{stmt}"));
    }
    conn
}

/// Applies every statement of `stmts` to a fresh in-memory connection that
/// registers no function, and returns it.
///
/// # Panics
///
/// Panics when the connection cannot be opened or a statement is rejected.
pub fn apply_bare_statements(stmts: &[String]) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    for statement in stmts {
        // Emitted SQL is the artifact under test, which no typed DSL can
        // stand in for.
        connection
            .batch_execute(&format!("{statement};"))
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
    }
    connection
}

/// Executes each non-empty newline-separated statement of `output` against
/// an in-memory SQLite, proving the joined output runs.
pub fn execute_joined_statements(output: &str) {
    let mut connection = establish_connection();
    for statement in output.split('\n').filter(|statement| !statement.trim().is_empty()) {
        // Translated output is the artifact under test.
        diesel::sql_query(statement).execute(&mut connection).unwrap();
    }
}

/// Reverse-translates `sqlite_sql` against the schema built from `pg_ddl`
/// and returns the error message. Panics when the translation succeeds.
pub fn reverse_sql_err(pg_ddl: &str, sqlite_sql: &str) -> String {
    let translator = BothCatalogs::default().sql(pg_ddl).unwrap();
    translator
        .reverse_sql(sqlite_sql, &jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap_err()
        .to_string()
}

/// Reverse-translates `sqlite_sql` against `schema` and returns the joined
/// statements, or the translation error.
pub fn reverse_sql_joined(
    sqlite_sql: &str,
    schema: &sql_traits::structs::ParserDB,
) -> Result<String, pg2sqlite::errors::Error> {
    Pg2Sqlite::default()
        .reverse_sql(
            sqlite_sql,
            schema,
            &jsonb_functions::with_functions(Pg2SqliteOptions::default()),
        )
        .map(|stmts| stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

/// Asserts that `rev(sqlite_sql)` succeeds, the output contains `want`, and
/// the output parses as valid PostgreSQL.
pub fn assert_reverse_emits<F>(rev: F, sqlite_sql: &str, want: &str)
where
    F: Fn(&str) -> Result<String, pg2sqlite::errors::Error>,
{
    let out = rev(sqlite_sql).unwrap_or_else(|e| {
        panic!("{sqlite_sql}\n  expected output containing {want:?}, got Err: {e}")
    });
    assert!(out.contains(want), "{sqlite_sql}\n  expected {want:?} in: {out}");
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &out)
        .unwrap_or_else(|e| {
            panic!("{sqlite_sql}\n  reverse output is not valid PostgreSQL: {e}\n{out}")
        });
}

/// Reverse-translates `sqlite_sql` against `schema`, proves the output
/// parses as PostgreSQL, and returns it.
pub fn reverse_checked(sqlite_sql: &str, schema: &sql_traits::structs::ParserDB) -> String {
    let statements = Pg2Sqlite::default()
        .reverse_sql(
            sqlite_sql,
            schema,
            &jsonb_functions::with_functions(Pg2SqliteOptions::default()),
        )
        .expect("reverse translation");
    let sql = statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; ");
    sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, &sql)
        .expect("output parses as PostgreSQL");
    sql
}

/// Forward-translates `pg_sql` against `schema` and joins the emitted
/// statements with `; `.
pub fn forward_translate_against(pg_sql: &str, schema: &str) -> String {
    let translator = Pg2Sqlite::default().sql(schema).unwrap();
    let built = translator.build_schema().unwrap();
    let stmts =
        sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::PostgreSqlDialect {}, pg_sql)
            .unwrap();
    stmts
        .iter()
        .flat_map(|s| {
            pg2sqlite::prelude::Translator::translate(
                s,
                &built,
                &jsonb_functions::with_functions(Pg2SqliteOptions::default()),
            )
            .unwrap()
        })
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Reverse-translates `sqlite_sql` against the schema built from `schema`
/// and joins the emitted statements with `; `.
pub fn reverse_translate_against(sqlite_sql: &str, schema: &str) -> String {
    let translator = BothCatalogs::default().sql(schema).unwrap();
    translator
        .reverse_sql(sqlite_sql, &jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .unwrap()
        .into_iter()
        .map(|s| s.to_string())
        .collect::<Vec<_>>()
        .join("; ")
}

/// Evaluates `probe` in a fresh in-memory SQLite that registers no function
/// and reads the first column of the first row as `T`.
pub fn evaluate_probe<T: raw_query::FromCell>(probe: &str) -> T {
    let mut connection = SqliteConnection::establish(":memory:").expect("in-memory SQLite");
    raw_query::query_value(&mut connection, probe, [])
        .unwrap_or_else(|error| panic!("emitted probe failed: {error}\n{probe}"))
}

/// Translates `pg_sql` with default options and proves every emitted
/// statement runs in SQLite.
pub fn assert_translated_statements_run(pg_sql: &str) {
    let mut connection = establish_connection();
    for stmt in BothCatalogs::default()
        .sql(pg_sql)
        .expect("parse")
        .translate(&jsonb_functions::with_functions(Pg2SqliteOptions::default()))
        .expect("translate")
        .into_vec()
    {
        // Translated output is a runtime string that no typed DSL can carry.
        diesel::sql_query(stmt.to_string())
            .execute(&mut connection)
            .unwrap_or_else(|e| panic!("translated statement must run in SQLite: {e}\n{stmt}"));
    }
}

fn apply_options_script(
    script: &Script<Statement>,
) -> Result<SqliteConnection, Box<dyn std::error::Error>> {
    let mut conn = SqliteConnection::establish(":memory:")?;
    jsonb_functions::register(&mut conn);
    case_fold_functions::register(&mut conn);
    script.register_functions(&mut conn)?;
    for statement in script.iter() {
        // Emitted DDL is not expressible via the typed DSL.
        diesel::sql_query(statement.to_string()).execute(&mut conn)?;
    }
    Ok(conn)
}

fn apply_ddl_script(script: &Script<Statement>) -> SqliteConnection {
    let mut conn = establish_connection();
    script
        .register_functions(&mut conn)
        .unwrap_or_else(|e| panic!("SQLite must register the helper functions: {e}"));
    for statement in script.iter() {
        // DDL emitted by the translator cannot be expressed with the typed DSL.
        diesel::sql_query(statement.to_string())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("emitted DDL failed: {e}\n{statement}"));
    }
    conn
}
