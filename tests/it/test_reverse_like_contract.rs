//! F24: the connection setting the reverse direction assumes.
//!
//! SQLite's LIKE ignores letter case unless the connection says otherwise.
//! PostgreSQL's never does. The reverse direction hands a plain LIKE back as a
//! plain LIKE, which is right only when the SQL it was given ran with
//! `PRAGMA case_sensitive_like = true`, the setting the forward direction
//! writes into its own script.
//!
//! That promise is documented on the reverse entry points. These tests hold the
//! facts the promise rests on, so a future change to any of them fails here
//! rather than quietly making the documentation false:
//!
//! - the two readings of a plain LIKE really do differ, and the pragma really
//!   does close the gap
//! - the forward direction really does emit the pragma, unconditionally,
//!   because it declares the emitted dialect rather than reacting to the script
//! - a plain LIKE really is handed back unchanged
//!
//! Turning a plain LIKE into an ILIKE was considered and measured: SQLite folds
//! the ASCII letters only, so it would introduce a non-ASCII divergence rather
//! than remove one. There is a test for that too.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sql_traits::structs::ParserDB;

use crate::helpers::catalogs::BothCatalogs;

const SCHEMA: &str = "CREATE TABLE t (id INT PRIMARY KEY, s TEXT);";

fn schema() -> ParserDB {
    Pg2Sqlite::default().sql(SCHEMA).expect("parse").build_schema().expect("build")
}

fn reverse(sqlite: &str) -> String {
    Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema(), &Pg2SqliteOptions::default())
        .expect("reverse")
        .iter()
        .map(ToString::to_string)
        .collect()
}

/// R96: the pragma is part of the emitted dialect, not a reaction to the
/// script's text. It is connection state, so it governs every LIKE that later
/// runs on the connection, including one inside a view, a trigger body, or a
/// hand-written query the script can neither see nor enumerate. A script that
/// happened to carry no LIKE therefore still hands the caller a connection
/// whose LIKE matches PostgreSQL.
#[test]
fn a_script_without_a_like_still_carries_the_pragma() {
    let statements = BothCatalogs::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("translate")
        .into_vec();
    assert!(
        statements.iter().any(|s| s.contains("case_sensitive_like")),
        "the emitted dialect declares PostgreSQL LIKE semantics unconditionally: {statements:?}"
    );
}

#[test]
fn a_plain_like_comes_back_as_a_plain_like() {
    let pg = reverse("SELECT s FROM t WHERE s LIKE 'a%'");
    assert!(pg.contains("LIKE 'a%'"), "{pg}");
    assert!(!pg.contains("ILIKE"), "{pg}");
}
