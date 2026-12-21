//! What the reverse direction does with a name it does not recognise.
//!
//! The forward direction refuses an unknown function, because emitting one
//! produces SQL that fails at run time with `no such function` long after
//! translation reported success. Coming back, the same reasoning holds against
//! PostgreSQL, so the catch-all refuses too. Three things earn a passthrough:
//! this crate's inventory says both engines answer the name the same way, the
//! caller declared it, or an arm translates it into something PostgreSQL has.
//!
//! The inventory's claim that PostgreSQL has a name is checked against a real
//! server in `tests/it/gauntlet/reverse.rs`. What is checked here is the rule.

use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};
use sql_traits::structs::ParserDB;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

fn schema() -> ParserDB {
    Pg2Sqlite::default()
        .sql("CREATE TABLE t (id INT PRIMARY KEY, s TEXT, n INT, r REAL, ts TIMESTAMP);")
        .expect("the fixture parses")
        .build_schema()
        .expect("the fixture builds a schema")
}

fn reverse_with(sqlite: &str, options: &Pg2SqliteOptions) -> Result<String, Error> {
    Pg2Sqlite::default()
        .reverse_sql(sqlite, &schema(), options)
        .map(|statements| statements.iter().map(ToString::to_string).collect::<Vec<_>>().join("; "))
}

fn reverse(sqlite: &str) -> Result<String, Error> {
    reverse_with(sqlite, &Pg2SqliteOptions::default())
}

#[test]
fn a_name_neither_engine_shares_refuses() {
    let error = reverse("SELECT levenshtein(s, 'x') FROM t")
        .expect_err("nothing says PostgreSQL has this name");

    let message = error.to_string();
    assert!(
        message.contains("levenshtein")
            && message.contains("function levenshtein() does not exist")
            && message.contains("with_user_defined_functions"),
        "the refusal names what PostgreSQL would answer and how to declare it, got: {message}"
    );
}

#[test]
fn a_declared_name_passes_through() {
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["levenshtein"]);
    let postgres = reverse_with("SELECT levenshtein(s, 'x') FROM t", &options)
        .expect("the caller says PostgreSQL has it");

    assert!(postgres.contains("levenshtein(s, 'x')"), "got: {postgres}");
}

#[test]
fn a_sqlite_only_name_refuses_with_its_own_reason() {
    for (sqlite, fragment) in [
        ("SELECT sqlite_source_id() FROM t", "names the SQLite build"),
        ("SELECT glob('a*', s) FROM t", "LIKE or a regular expression"),
        ("SELECT likely(n) FROM t", "planner hint"),
        ("SELECT zeroblob(4) FROM t", "repeat("),
        ("SELECT jsonb_extract(s, '$.a') FROM t", "binary encoding"),
        ("SELECT format('%d', n) FROM t", "printf"),
        ("SELECT log2(r) FROM t", "log(2, x)"),
        ("SELECT soundex(s) FROM t", "fuzzystrmatch"),
    ] {
        let error =
            reverse(sqlite).expect_err(&format!("`{sqlite}` has no PostgreSQL counterpart"));
        let message = error.to_string();
        assert!(
            message.contains(fragment),
            "the refusal for `{sqlite}` should say why, expected {fragment:?}, got: {message}"
        );
    }
}

/// The same document walked as rows rather than read as a value. PostgreSQL's
/// `json_each` answers two columns where SQLite's answers eight, and refuses an
/// array outright, so passing the name through emitted something else entirely.
#[test]
fn a_sqlite_only_row_source_refuses() {
    for (sqlite, fragment) in [
        ("SELECT value FROM json_each(s)", "json_array_elements"),
        ("SELECT value FROM json_tree(s)", "recursively"),
    ] {
        let error = reverse(sqlite).expect_err("the two engines do not answer the same rows");
        assert!(
            error.to_string().contains(fragment),
            "the refusal should say what PostgreSQL has, expected {fragment:?}, got: {error}"
        );
    }
}

/// Going out, a geometry name passes through when SQLiteGIS is declared. Coming
/// back it does too, so the option means the same thing in both directions.
#[test]
fn a_geometry_name_passes_through_when_sqlitegis_is_declared() {
    let sqlite = "SELECT ST_Distance(s, s) FROM t";

    let refused = reverse(sqlite).expect_err("without the option nothing vouches for the name");
    assert!(refused.to_string().contains("st_distance"), "got: {refused}");

    let options = Pg2SqliteOptions::default().with_sqlitegis_enabled();
    let postgres = reverse_with(sqlite, &options).expect("the option says both sides have PostGIS");
    assert!(postgres.contains("ST_Distance"), "got: {postgres}");
}

/// The names PostgreSQL answers and SQLite does not.
///
/// The refusal that shipped told a caller `var_pop()` "is not a PostgreSQL
/// function", which PostgreSQL's own catalogue contradicts, and the same
/// message covered around 150 further names the forward direction already
/// matches on. A name reaches here whenever the SQLite side carries the
/// PostgreSQL spelling, which is what an extension-backed aggregate and a
/// hand-written query both look like.
#[test]
fn a_postgres_only_name_passes_through() {
    for sqlite in [
        "SELECT var_pop(r) FROM t",
        "SELECT var_samp(r) FROM t",
        "SELECT stddev_pop(r) FROM t",
        "SELECT stddev_samp(r) FROM t",
        "SELECT variance(r) FROM t",
        "SELECT stddev(r) FROM t",
        "SELECT corr(r, r) FROM t",
        "SELECT md5(s) FROM t",
        "SELECT to_char(ts, 'YYYY') FROM t",
        "SELECT split_part(s, ',', 1) FROM t",
        "SELECT initcap(s) FROM t",
        "SELECT least(n, 1) FROM t",
        "SELECT date_trunc('day', ts) FROM t",
        "SELECT regr_slope(r, r) FROM t",
    ] {
        let postgres =
            reverse(sqlite).unwrap_or_else(|error| panic!("`{sqlite}` should reverse: {error}"));
        Parser::parse_sql(&PostgreSqlDialect {}, &postgres)
            .unwrap_or_else(|error| panic!("`{postgres}` should parse as PostgreSQL: {error}"));
    }
}
