//! Case folding follows the collation of the folded text, as PostgreSQL's
//! does.
//!
//! PostgreSQL folds by the `LC_CTYPE` of the text's collation, which for the
//! database default under a UTF-8 locale covers the whole of Unicode, while
//! SQLite's `lower` and `upper` fold ASCII only. A fold over anything but
//! ASCII text or a text collated `C` or `POSIX` therefore calls the functions
//! `with_case_fold_functions` names, and is refused without them. Every other
//! collation is refused outright. Every PostgreSQL answer named below was read
//! off PostgreSQL 17 under `en_US.utf8`.

use pg2sqlite::prelude::{CaseFoldFunctions, Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{self, case_fold_functions, run_translated::run_translated_with};

/// The last statement of a translation under `options`, which is the probe.
fn probe(pg: &str, options: &Pg2SqliteOptions) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec()
        .pop()
        .expect("a probe statement")
}

/// The refusal `pg` earns without fold functions.
fn refusal(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("a fold by the server's LC_CTYPE must refuse without fold functions")
        .to_string()
}

/// The first column of each row `pg` answers on a replica registering the
/// harness's fold functions.
fn answer(pg: &str) -> Vec<Option<String>> {
    run_translated_with(pg, &case_fold_functions::with_functions(Pg2SqliteOptions::default()))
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

/// PostgreSQL answers `ä@example.com` for the first, so the builtin's
/// `Ä@example.com` is refused rather than emitted, naming the call and the
/// option.
#[test]
fn a_fold_by_the_server_locale_is_refused_without_fold_functions() {
    for (pg, call) in [
        ("SELECT lower('Ä@example.com');", "lower('Ä@example.com')"),
        ("SELECT upper('äbc');", "upper('äbc')"),
        ("SELECT 'ÄBC' ILIKE 'äbc';", "'ÄBC' ILIKE 'äbc'"),
        ("CREATE TABLE t (email text); SELECT lower(email) FROM t;", "lower(email)"),
        ("CREATE TABLE t (email text); SELECT upper($1) FROM t;", "upper($1)"),
    ] {
        let error = refusal(pg);
        assert!(error.contains("with_case_fold_functions"), "{pg}: {error}");
        assert!(error.contains(call), "{pg}: {error}");
    }
}

/// The registered folds answer what PostgreSQL answers under glibc.
#[test]
fn fold_functions_answer_as_the_server_does() {
    assert_eq!(answer("SELECT lower('ÄBC');"), vec![Some("äbc".to_string())]);
    assert_eq!(answer("SELECT upper('äbc');"), vec![Some("ÄBC".to_string())]);
    assert_eq!(answer("SELECT lower('ΣΙΓΜΑ');"), vec![Some("σιγμα".to_string())]);
    assert_eq!(answer("SELECT upper('straße');"), vec![Some("STRAßE".to_string())]);
    assert_eq!(answer("SELECT lower('İSTANBUL');"), vec![Some("istanbul".to_string())]);
    assert_eq!(answer("SELECT upper('ᾀᾇᾐᾗᾠᾧᾳῃῳ');"), vec![Some("ᾈᾏᾘᾟᾨᾯᾼῌῼ".to_string())]);
    assert_eq!(answer("SELECT 'ÄBC' ILIKE 'äbc';"), vec![Some("1".to_string())]);
}

/// The check PostgreSQL refuses with 23514 for `Ä@example.com` refuses on the
/// replica too, and the folded address passes on both.
#[test]
fn a_check_comparing_with_lower_refuses_what_the_server_refuses() {
    let schema = "CREATE TABLE invitations (email text NOT NULL CHECK (email = lower(email)));";
    let options = case_fold_functions::with_functions(Pg2SqliteOptions::default());
    helpers::apply_with_options(
        &format!("{schema} INSERT INTO invitations VALUES ('ä@example.com');"),
        &options,
    )
    .expect("the folded address passes the check");
    let refused = helpers::apply_with_options(
        &format!("{schema} INSERT INTO invitations VALUES ('Ä@example.com');"),
        &options,
    )
    .err()
    .expect("an address with an upper case letter fails the check");
    assert!(refused.to_string().contains("CHECK constraint failed"), "{refused}");
}

/// A text collated `C` folds ASCII only on both engines, so it keeps the
/// builtin without fold functions, and with them too.
#[test]
fn a_c_collated_text_keeps_the_builtin() {
    let functions = case_fold_functions::with_functions(Pg2SqliteOptions::default());
    for options in [Pg2SqliteOptions::default(), functions] {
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
}

/// A column of a function called in `FROM` folds by the collation of the
/// arguments the call writes, as PostgreSQL derives it, so a `C` argument
/// keeps the builtin and a default one needs the fold functions.
#[test]
fn a_function_result_column_folds_as_its_arguments() {
    let echo = "CREATE FUNCTION echo(t text) RETURNS SETOF text LANGUAGE sql AS $$ SELECT t $$;";
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["echo"]);
    let collated =
        probe(&format!("{echo} SELECT upper(e.v) FROM echo('a' COLLATE \"C\") AS e(v);"), &options);
    assert!(collated.contains("upper(e.v)"), "{collated}");
    let default = format!("{echo} SELECT upper(e.v) FROM echo('a') AS e(v);");
    let error = Pg2Sqlite::default()
        .sql(&default)
        .expect("parse")
        .translate(&options)
        .expect_err("a default-collated argument folds by the server's LC_CTYPE")
        .to_string();
    assert!(error.contains("upper(e.v)"), "{error}");
    let registered = probe(&default, &case_fold_functions::with_functions(options));
    assert!(registered.contains("pg_upper(e.v)"), "{registered}");
}

/// A collation such as `tr-TR-x-icu` folds `I` to `ı`, which the functions
/// folding by the server's `LC_CTYPE` do not answer, so it stays refused with
/// them set.
#[test]
fn another_collation_stays_refused_with_fold_functions() {
    let options = case_fold_functions::with_functions(Pg2SqliteOptions::default());
    for pg in [
        "CREATE TABLE t (name text COLLATE \"tr-TR-x-icu\"); SELECT lower(name) FROM t;",
        "CREATE TABLE t (name text); SELECT upper(name COLLATE \"tr-TR-x-icu\") FROM t;",
    ] {
        let error = Pg2Sqlite::default()
            .sql(pg)
            .expect("parse")
            .translate(&options)
            .expect_err("a fold by another collation's locale must refuse")
            .to_string();
        assert!(error.contains("is not a valid SQLite collation"), "{pg}: {error}");
    }
}

/// PostgreSQL 18.7 raises "could not determine which collation to use" for
/// `ILIKE` and `lower()` over two different implicit collations, and
/// "collation mismatch between implicit collations" for a `UNION` of them,
/// so the translation refuses rather than picking a fold.
#[test]
fn two_implicit_collations_are_refused() {
    let schema = Pg2Sqlite::default()
        .sql(r#"CREATE TABLE t (a text COLLATE "C", u text COLLATE "en-x-icu");"#)
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let options = case_fold_functions::with_functions(Pg2SqliteOptions::default());
    for pg in [
        "SELECT a ILIKE u FROM t;",
        "SELECT lower(a || u) FROM t;",
        "SELECT x ILIKE 'a' FROM (SELECT a AS x FROM t UNION SELECT u FROM t) s;",
    ] {
        let message = Pg2Sqlite::default()
            .sql(pg)
            .expect("parse the query")
            .translate_with_report_and_schema(&schema, &options)
            .expect_err("PostgreSQL raises on the fold")
            .to_string();
        assert!(message.contains("could not determine which collation to use"), "{pg}: {message}");
    }
}

/// PostgreSQL 18.7 leaves no collation on the column of a `UNION ALL` or a
/// `VALUES` list whose arms carry two different implicit ones, so the other
/// operand of a fold decides it and a fold with no other raises. A third
/// `VALUES` row keeps the conflict, while a further set operation over the
/// column takes the other arm's collation, as `pg_collation_for` reads. The
/// default folds through the registered functions and `C` through SQLite's.
#[test]
fn text_without_a_collation_folds_under_another_operands() {
    let schema = Pg2Sqlite::default()
        .sql(
            r#"CREATE TABLE t (a text COLLATE "C", u text COLLATE "en-x-icu", v text COLLATE "sv-x-icu");"#,
        )
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let options = case_fold_functions::with_functions(Pg2SqliteOptions::default());
    let translated = |pg: &str| {
        Pg2Sqlite::default()
            .sql(pg)
            .expect("parse the query")
            .translate_with_report_and_schema(&schema, &options)
            .map(|report| {
                report.script.map(|statement| statement.to_string()).into_vec().join("\n")
            })
            .map_err(|error| error.to_string())
    };
    for (pg, registered) in [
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
        let script =
            translated(pg).unwrap_or_else(|message| panic!("PostgreSQL answers {pg}: {message}"));
        assert_eq!(script.contains("pg_lower("), registered, "{pg}: {script}");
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

/// A server whose `LC_CTYPE` is `C` declares SQLite's own functions, and
/// every fold then goes through them.
#[test]
fn an_ascii_server_names_the_builtins() {
    let options = Pg2SqliteOptions::default()
        .with_case_fold_functions(CaseFoldFunctions::new("lower", "upper"));
    assert_eq!(
        probe("CREATE TABLE t (email text); SELECT lower(email) FROM t;", &options),
        "SELECT lower(email) FROM t"
    );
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
