//! Options serving every acting role, on connections acting as one of them.

use std::{cell::RefCell, sync::Once};

use diesel::{
    QueryResult,
    result::Error,
    sqlite::{BorrowedSqliteConnection, SqliteConnection, register_auto_extension},
};
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};
use pg2sqlite_runtime::statement_refusals::Authorizer;

diesel::define_sql_function! {
    /// The role the connections of this thread act as.
    fn acting_role() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

thread_local! {
    static ROLE: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Registers `acting_role` on a connection SQLite is opening.
fn acting_role_extension(connection: &mut BorrowedSqliteConnection) -> QueryResult<()> {
    // SAFETY: registering a function neither moves nor replaces the borrowed
    // connection.
    let connection = unsafe { connection.inner_mut() };
    acting_role_utils::register_nondeterministic_impl(connection, || ROLE.with_borrow(Clone::clone))
}

/// Makes the connections of this thread act as `role`.
///
/// # Panics
///
/// Panics when SQLite refuses the registration.
pub fn act_as(role: &str) {
    static REGISTERED: Once = Once::new();
    REGISTERED.call_once(|| {
        register_auto_extension(acting_role_extension).expect("register the acting role");
    });
    ROLE.set(Some(role.to_owned()));
}

/// Holds `connection`, a replica serving `role`, to the statements PostgreSQL
/// lets `role` make.
///
/// # Panics
///
/// Panics when the replica records no refusals for `role`.
pub fn authorize(connection: &mut SqliteConnection, role: &str) -> Authorizer {
    let authorizer = Authorizer::load(connection, role).expect("the replica serves the role");
    authorizer.install(connection);
    authorizer
}

/// The message PostgreSQL refuses with the statement `authorizer` denied.
///
/// # Panics
///
/// Panics when `result` is anything but that denial.
pub fn denied<T>(authorizer: &Authorizer, result: QueryResult<T>) -> String {
    match result {
        Ok(_) => panic!("the authorizer let the statement run"),
        Err(error) => denial(authorizer, &error).unwrap_or_else(|| panic!("{error}")),
    }
}

/// The message PostgreSQL refuses with the statement `error` reports, when
/// `authorizer` denied it.
pub fn denial(authorizer: &Authorizer, error: &Error) -> Option<String> {
    let message = authorizer.refusal(error)?;
    Some(postgres_error(&message).expect("a PostgreSQL error").message().to_owned())
}

/// Options whose replica asks each connection for its role.
pub trait ActingAs {
    /// These options reading the acting role from the connection, those of
    /// this thread acting as `role`.
    #[must_use]
    fn acting_as(self, role: impl AsRef<str>) -> Self;
}

impl ActingAs for Pg2SqliteOptions {
    fn acting_as(self, role: impl AsRef<str>) -> Self {
        act_as(role.as_ref());
        self.with_runtime_role_function("acting_role")
    }
}
