//! A trigger body running work once per row of a query, through `FOR target
//! IN query LOOP` or `PERFORM f(...) FROM ...`, refused where the work depends
//! on the order the rows come in.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// The check and the write a loop body calls.
const HELPERS: &str = "
CREATE FUNCTION check_val(n INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
    IF n < 0 THEN RAISE EXCEPTION 'negative %', n; END IF;
END $$;
CREATE FUNCTION log_val(n INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
    INSERT INTO t_log (val) VALUES (n);
END $$;
";

/// The refusal translating a trigger on `t` that runs `body` after
/// declaring `declarations` gives.
fn refusal(declarations: &str, body: &str) -> String {
    BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE t (id INTEGER PRIMARY KEY, val INTEGER);
             CREATE TABLE t_log (val INTEGER);
             {HELPERS}
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE {declarations}
             BEGIN {body} RETURN NULL; END $$;
             CREATE TRIGGER go AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
        ))
        .and_then(|parsed| parsed.translate_to_sql(&Pg2SqliteOptions::default()))
        .expect_err("the per-row work cannot be translated")
        .to_string()
}

/// A write per row reads what the rows before it wrote.
#[test]
fn a_write_per_row_is_refused() {
    for body in [
        "FOR v IN SELECT val FROM t LOOP PERFORM log_val(v); END LOOP;",
        "PERFORM log_val(val) FROM t;",
    ] {
        let message = refusal("v INTEGER;", body);
        assert!(message.contains("writes `t_log`") && message.contains("per row"), "{message}");
    }
}
