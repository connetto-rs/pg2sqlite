#![doc = include_str!("../README.md")]

mod case_fold;
mod helper_function;
mod jsonb;
mod regex;
mod statement_refusals;

use diesel::{QueryResult, sqlite::SqliteConnection};
pub use statement_refusals::Authorizer;

/// A pg2sqlite-runtime function set a diesel `SqliteConnection` registers.
pub trait Register {
    /// Registers `self` on `connection`.
    ///
    /// # Errors
    ///
    /// The error SQLite answers when it refuses a registration.
    fn register(&self, connection: &mut SqliteConnection) -> QueryResult<()>;
}
