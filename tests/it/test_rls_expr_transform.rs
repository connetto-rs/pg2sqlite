//! Tests for RLS expression transform completeness (GROUP C).
//!
//! C1: Missing Expr arms in `transform_expr_generic` (Case, Like, IsTrue, etc.)
//! C2: SetExpr::SetOperation in `transform_query`
//! C3: Missing Expr arms in `transform_outer_table_refs`

use diesel::RunQueryDsl;
use helpers::{apply_rls_sql as apply_all, translate_rls_sql as translate};

use crate::helpers;

#[test]
fn rls_policy_with_union_transforms_both_sides() -> Result<(), Box<dyn std::error::Error>> {
    let sql = r#"
        CREATE TABLE allowed_a (id INTEGER PRIMARY KEY);
        CREATE TABLE allowed_b (id INTEGER PRIMARY KEY);
        CREATE TABLE items (
            id INTEGER PRIMARY KEY,
            val TEXT
        );
        ALTER TABLE items ENABLE ROW LEVEL SECURITY;
        CREATE POLICY psel ON items FOR SELECT USING (
            id IN (SELECT id FROM allowed_a UNION ALL SELECT id FROM allowed_b)
        );
    "#;

    let output = translate(sql)?;

    // Both sides of the UNION should appear in the translated view
    assert!(
        output.contains("allowed_a") && output.contains("allowed_b"),
        "Both sides of UNION must appear in translated RLS view, got:\n{output}"
    );
    assert!(
        output.contains("UNION ALL"),
        "UNION ALL must be preserved in translated output, got:\n{output}"
    );

    // Runtime: the view should work
    let mut conn = apply_all(sql)?;
    diesel::sql_query("INSERT INTO allowed_a VALUES (1)").execute(&mut conn)?;
    diesel::sql_query("INSERT INTO allowed_b VALUES (2)").execute(&mut conn)?;
    // These should be visible through the RLS view
    Ok(())
}

#[test]
#[ignore = "the server catalog stores output aliases ParserDB lacks until sqlparser-expr-eval's EE-STOREDALIASES lands, which waits on apache/datafusion-sqlparser-rs#2854"]
fn rls_policy_function_argument_order_by_checks_correlated_columns()
-> Result<(), Box<dyn std::error::Error>> {
    use diesel::{ExpressionMethods, QueryDsl};

    diesel::table! {
        reports (id) {
            id -> Integer,
            tenant -> Text,
        }
    }

    let sql = r#"
        CREATE TABLE ordering_keys (rank_key INTEGER, label TEXT);
        INSERT INTO ordering_keys VALUES (1, 'a'), (2, 'b');
        CREATE TABLE reports (
            id INTEGER PRIMARY KEY,
            tenant TEXT NOT NULL
        );
        ALTER TABLE reports ENABLE ROW LEVEL SECURITY;
        CREATE POLICY psel ON reports FOR SELECT USING (true);
        CREATE POLICY pins ON reports FOR INSERT WITH CHECK (
            (SELECT string_agg(label, ',' ORDER BY
                CASE WHEN tenant = 'forward' THEN rank_key ELSE -rank_key END
            ) FROM ordering_keys) = 'a,b'
        );
    "#;

    let mut conn = apply_all(sql)?;
    diesel::insert_into(reports::table)
        .values((reports::id.eq(1), reports::tenant.eq("forward")))
        .execute(&mut conn)?;
    let denied = diesel::insert_into(reports::table)
        .values((reports::id.eq(2), reports::tenant.eq("backward")))
        .execute(&mut conn)
        .expect_err("reversed aggregate order must deny the insert");
    assert!(denied.to_string().contains("row-level security policy"), "{denied}");
    diesel::insert_into(reports::table)
        .values((reports::id.eq(3), reports::tenant.eq("forward")))
        .execute(&mut conn)?;
    assert_eq!(
        reports::table.select(reports::id).order(reports::id).load::<i32>(&mut conn)?,
        vec![1, 3]
    );
    Ok(())
}

/// PostgreSQL 18 stores the policy's reads of a `VALUES` list's columns as
/// `g.n`, so the qualifier drops as it does for a table's columns and the
/// view reads as written.
#[test]
fn rls_policy_over_a_values_list_reads_its_columns_as_written()
-> Result<(), Box<dyn std::error::Error>> {
    let output = translate(
        "CREATE TABLE items (id INTEGER PRIMARY KEY); \
         ALTER TABLE items ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY psel ON items FOR SELECT USING \
         (EXISTS (SELECT 1 FROM (VALUES (1), (2)) AS g(n) WHERE n = id AND n > '0'::int));",
    )?;
    assert!(output.contains("WHERE n = id AND n > 0"), "{output}");
    Ok(())
}

/// A `WITH` query declared inside another one's scope hides the outer one of
/// its name, so the inner `SELECT` reads the inner query's column as written.
#[test]
fn rls_policy_over_a_shadowing_with_query_reads_the_innermost_one() {
    let output = translate(
        "CREATE TABLE items (id INTEGER PRIMARY KEY); \
         ALTER TABLE items ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY psel ON items FOR SELECT USING \
         (id IN (WITH a AS (SELECT 1 AS x) SELECT y FROM \
         (WITH a AS (SELECT 1 AS y) SELECT y FROM a WHERE y > '0'::int) AS s));",
    )
    .expect("the policy translates");
    assert!(output.contains("SELECT y FROM a WHERE y > 0"), "{output}");
}

/// PostgreSQL 18 stores the policy's reads of a `WITH` query's columns as
/// `a.x`, so the qualifier drops as it does for a table's columns and the
/// view reads as written.
#[test]
fn rls_policy_over_a_with_query_reads_its_columns_as_written()
-> Result<(), Box<dyn std::error::Error>> {
    let output = translate(
        "CREATE TABLE items (id INTEGER PRIMARY KEY); \
         ALTER TABLE items ENABLE ROW LEVEL SECURITY; \
         CREATE POLICY psel ON items FOR SELECT USING \
         (id IN (WITH a AS (SELECT 1 AS x) SELECT x FROM a WHERE x > '0'::int));",
    )?;
    assert!(output.contains("SELECT x FROM a WHERE x > 0"), "{output}");
    Ok(())
}
