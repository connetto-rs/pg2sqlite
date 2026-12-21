//! F19: SQLite's one-argument `group_concat` has no one-argument counterpart.
//!
//! `group_concat(x)` joins with a comma. PostgreSQL's `string_agg` requires the
//! separator: `string_agg(x)` and `string_agg(DISTINCT x)` both answer
//! `function string_agg(text) does not exist` on PostgreSQL 17. So the reverse
//! direction writes the comma out rather than dropping the argument count.
//!
//! This is a round trip the crate breaks against itself. The forward direction
//! turns `string_agg(DISTINCT x, ',')` into `group_concat(DISTINCT x)`, because
//! SQLite refuses a separator beside DISTINCT, so the one-argument spelling is
//! output the crate produces and could not read back.
//!
//! The assertions pin the emitted call text, which is what was measured against
//! PostgreSQL 17 before the fix. Parsing alone does not settle it: the broken
//! output parsed perfectly well and simply named a function that is not there.

use pg2sqlite::prelude::Pg2Sqlite;
use sql_traits::structs::ParserDB;

use crate::helpers;
const FIXTURE: &str = "CREATE TABLE tags (id INT PRIMARY KEY, name TEXT, category TEXT);";

fn schema() -> ParserDB {
    Pg2Sqlite::default().sql(FIXTURE).expect("parse").build_schema().expect("build")
}

/// Reverse-translates `sqlite` and returns the PostgreSQL text, having checked
/// it parses as PostgreSQL.
fn reverse(sqlite: &str) -> String {
    helpers::reverse_checked(sqlite, &schema())
}

#[test]
fn reverse_group_concat_preserves_separators_and_modifiers() {
    for (name, input, expectations) in &[
        (
            "a_one_argument_group_concat_gains_the_default_separator",
            "SELECT group_concat(name) FROM tags",
            &["string_agg(name, ',')"][..],
        ),
        (
            "a_distinct_group_concat_gains_the_default_separator",
            "SELECT group_concat(DISTINCT name) FROM tags",
            &["string_agg(DISTINCT name, ',')"][..],
        ),
        (
            "an_ordered_group_concat_gains_the_default_separator",
            "SELECT group_concat(name ORDER BY name DESC) FROM tags",
            &["string_agg(name, ',' ORDER BY name DESC)"][..],
        ),
        (
            "a_windowed_group_concat_gains_the_default_separator",
            "SELECT group_concat(name) OVER (ORDER BY id) FROM tags",
            &["string_agg(name, ',') OVER (ORDER BY id)"][..],
        ),
        (
            "a_within_group_order_clause_survives_the_reverse",
            "SELECT group_concat(name, ',') WITHIN GROUP (ORDER BY id) FROM tags",
            &["WITHIN GROUP", "string_agg(name, ',')"][..],
        ),
    ] {
        std::panic::catch_unwind(|| {
            let output = reverse(input);
            for expected in *expectations {
                assert!(output.contains(*expected), "{name} {output}");
            }
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn a_two_argument_group_concat_keeps_its_own_separator() {
    let sql = reverse("SELECT group_concat(name, '|') FROM tags");
    assert!(sql.contains("string_agg(name, '|')"), "{sql}");
}
