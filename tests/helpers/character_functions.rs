//! SQLite registration for `character(n)` assignments.

use diesel::sqlite::SqliteConnection;
use pg2sqlite::prelude::{CharacterFunctions, Pg2SqliteOptions};

pub const ASSIGN: &str = "pg_character";

/// Returns the function [`register`] adds.
#[must_use]
pub fn functions() -> CharacterFunctions {
    CharacterFunctions::new(ASSIGN)
}

/// Names the function [`register`] adds.
#[must_use]
pub fn with_functions(options: Pg2SqliteOptions) -> Pg2SqliteOptions {
    options.with_character_functions(functions())
}

/// Registers the character assignment function on `connection`.
///
/// # Panics
///
/// Panics when SQLite refuses the registration.
pub fn register(connection: &mut SqliteConnection) {
    functions().register(connection).expect("register character assignments");
}
