//! Case folding follows the collation of the folded text, as PostgreSQL's
//! does.
//!
//! PostgreSQL folds by the `LC_CTYPE` of the text's collation, which for the
//! database default under a UTF-8 locale covers the whole of Unicode, while
//! SQLite's `lower` and `upper` fold ASCII only. A fold over anything but
//! ASCII text or a text collated `C` or `POSIX` therefore warns. A collation
//! other than the default, `C` and `POSIX` is refused. Every PostgreSQL answer
//! named below was read off PostgreSQL 17 under `en_US.utf8`.

use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::{catalogs::BothCatalogs, run_translated::run_translated_with};

/// The last statement of a translation under `options`, which is the probe.
fn probe(pg: &str, options: &Pg2SqliteOptions) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

/// The shape the README shows, on ASCII literals, which every collation folds
/// alike. Both halves are lowered by SQLite's builtin and the escape is the one
/// PostgreSQL applies by default.
#[test]
fn an_ascii_literal_ilike_folds_through_the_builtin() {
    assert_eq!(
        probe("SELECT 'ABC' ILIKE 'abc';", &Pg2SqliteOptions::default()),
        "SELECT lower('ABC') LIKE lower('abc') ESCAPE '\\'"
    );
    assert_eq!(
        probe("SELECT lower('ABC'), upper('abc');", &Pg2SqliteOptions::default()),
        "SELECT lower('ABC'), upper('abc')"
    );
}

/// PostgreSQL folds `Ä` by the server's `LC_CTYPE`, so each fold over text
/// that may hold more than ASCII is reported.
#[test]
fn case_folds_use_the_builtins_and_warn_beyond_ascii() {
    let translated = |statement: &str| {
        let report = Pg2Sqlite::default()
            .sql(&format!("CREATE TABLE docs (id INTEGER PRIMARY KEY, kind TEXT); {statement}"))
            .expect("parse")
            .translate_with_report(&Pg2SqliteOptions::default())
            .expect("translate");
        let warnings = report
            .warnings
            .iter()
            .filter(|warning| {
                matches!(warning, TranslationWarning::LossyDowngrade { construct, .. }
                    if construct == "case folding")
            })
            .count();
        let emitted = report.script.map(|statement| statement.to_string()).into_vec().pop();
        (emitted.expect("a statement"), warnings)
    };
    for (statement, sql) in [
        ("SELECT lower(kind) FROM docs;", "SELECT lower(kind) FROM docs"),
        ("SELECT upper('äbc');", "SELECT upper('äbc')"),
        (
            "SELECT kind ILIKE 'a%' FROM docs;",
            "SELECT lower(kind) LIKE lower('a%') ESCAPE '\\' FROM docs",
        ),
    ] {
        assert_eq!(translated(statement), (sql.to_string(), 1), "{statement}");
    }
    for statement in [
        "SELECT lower('ABC');",
        "SELECT 'ABC' ILIKE 'abc';",
        "SELECT lower(kind COLLATE \"C\") FROM docs;",
    ] {
        assert_eq!(translated(statement).1, 0, "{statement}");
    }
}

/// A text collated `C` folds ASCII only on both engines, so it keeps the
/// builtin.
#[test]
fn a_c_collated_text_keeps_the_builtin() {
    let options = Pg2SqliteOptions::default();
    assert_eq!(
        probe("CREATE TABLE t (code text COLLATE \"C\"); SELECT lower(code) FROM t;", &options),
        "SELECT lower(code) FROM t"
    );
    assert_eq!(
        probe(
            "CREATE TABLE t (email text); SELECT upper(email COLLATE \"POSIX\") FROM t;",
            &options
        ),
        "SELECT upper(email COLLATE BINARY) FROM t"
    );
}

/// PostgreSQL 18.7 leaves no collation on the column of a `UNION ALL` or a
/// `VALUES` list whose arms carry two different implicit ones, so the other
/// operand of a fold decides it and a fold with no other raises. A third
/// `VALUES` row keeps the conflict, while a further set operation over the
/// column takes the other arm's collation, as `pg_collation_for` reads. A fold
/// under the default warns, and one under `C` does not.
#[test]
fn text_without_a_collation_folds_under_another_operands() {
    let schema = Pg2Sqlite::default()
        .sql(
            r#"CREATE TABLE t (a text COLLATE "C", u text COLLATE "en-x-icu", v text COLLATE "sv-x-icu");"#,
        )
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let options = Pg2SqliteOptions::default();
    let translated = |pg: &str| {
        Pg2Sqlite::default()
            .sql(pg)
            .expect("parse the query")
            .translate_with_report_and_schema(&schema, &options)
            .map_err(|error| error.to_string())
    };
    for (pg, warned) in [
        ("SELECT x ILIKE 'a' FROM (SELECT a AS x FROM t UNION ALL SELECT u FROM t) s;", true),
        ("SELECT x ILIKE 'a' FROM (VALUES ((SELECT a FROM t)), ((SELECT u FROM t))) s (x);", true),
        (
            "SELECT x ILIKE 'a' FROM (VALUES ((SELECT u FROM t)), ((SELECT v FROM t)), ((SELECT a FROM t))) s (x);",
            true,
        ),
        (
            "SELECT x ILIKE c FROM (SELECT u AS x, a AS c FROM t UNION ALL SELECT v, a FROM t) s;",
            false,
        ),
        (
            "SELECT x ILIKE 'a' FROM (SELECT x FROM (SELECT u AS x FROM t UNION ALL SELECT v FROM t) i UNION ALL SELECT a FROM t) s;",
            false,
        ),
    ] {
        let report =
            translated(pg).unwrap_or_else(|message| panic!("PostgreSQL answers {pg}: {message}"));
        let warnings = report.warnings;
        let warns = warnings.iter().any(|warning| {
            matches!(warning, TranslationWarning::LossyDowngrade { construct, .. }
                if construct == "case folding")
        });
        assert_eq!(warns, warned, "{pg}: {warnings:?}");
    }
    for pg in [
        "SELECT x ILIKE y FROM (SELECT a AS x, a AS y FROM t UNION ALL SELECT u, u FROM t) s;",
        "SELECT lower(x) FROM (SELECT a AS x FROM t UNION ALL SELECT u FROM t) s;",
        "SELECT x ILIKE 'a' FROM (SELECT a AS x FROM t INTERSECT SELECT u FROM t) s;",
        "SELECT x ILIKE 'a' FROM (SELECT a AS x FROM t EXCEPT SELECT u FROM t) s;",
        "SELECT x ILIKE 'a' FROM (SELECT a || u AS x FROM t UNION SELECT a FROM t) s;",
        "SELECT x ILIKE 'a' FROM (SELECT a AS x FROM t) l JOIN (SELECT u AS x FROM t) r USING (x);",
    ] {
        let message = translated(pg).expect_err("PostgreSQL raises on the fold");
        assert!(message.contains("could not determine which collation to use"), "{pg}: {message}");
    }
}

/// A plain `LIKE` stays case-sensitive, which is what the emitted
/// `PRAGMA case_sensitive_like` is for and what PostgreSQL does.
#[test]
fn a_plain_like_is_case_sensitive_on_both_engines() {
    assert_eq!(
        run_translated_with("SELECT 'ABC' LIKE 'abc';", &Pg2SqliteOptions::default()),
        vec![Some("0".to_string())]
    );
}

/// PostgreSQL collates the one column of a function called in `FROM` by the
/// arguments of the call, so two calls of one function fold apart.
#[test]
fn a_fold_follows_the_arguments_of_each_call_in_from() {
    let report = BothCatalogs::default()
        .sql(
            "CREATE TABLE docs (id INT PRIMARY KEY, code TEXT COLLATE \"C\", kind TEXT);
             CREATE FUNCTION spelled(IN given TEXT, OUT said TEXT)
             LANGUAGE sql IMMUTABLE AS $$ SELECT given $$;
             CREATE VIEW folded AS
             SELECT lower(c.said) AS code, upper(c.said) AS code_up, lower(k.said) AS kind
             FROM docs d, spelled(d.code) AS c, spelled(d.kind) AS k;",
        )
        .expect("parse")
        .translate_with_report(
            &Pg2SqliteOptions::default().with_user_defined_functions(["spelled"]),
        )
        .expect("translate");
    let folds: Vec<&str> = report
        .warnings
        .iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { construct, from, .. }
                    if construct == "case folding" =>
                {
                    Some(from.as_str())
                }
                _ => None,
            }
        })
        .collect();
    assert_eq!(folds, ["lower(k.said)"]);
}
