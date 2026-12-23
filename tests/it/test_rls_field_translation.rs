//! Tests for GROUP I: RLS field-level clones.
//!
//! I1a: FunctionArgumentList.clauses not transformed in RLS
//! I1b: WindowFrame bounds not transformed in RLS
//! I1c: Function parameters not transformed in RLS

use helpers::{apply_rls_sql as apply_all, translate_rls_sql as translate};

use crate::helpers;
#[test]
#[ignore = "the server catalog stores output aliases ParserDB lacks until sqlparser-expr-eval's EE-STOREDALIASES lands, which waits on apache/datafusion-sqlparser-rs#2854"]
fn rls_window_frame_bound_appears_in_output() -> Result<(), Box<dyn std::error::Error>> {
    // Window function with ROWS BETWEEN in RLS subquery — the bound expressions
    // should be transformed if they reference columns
    let sql = r#"
        CREATE TABLE metrics (
            id INTEGER PRIMARY KEY,
            val REAL NOT NULL
        );
        ALTER TABLE metrics ENABLE ROW LEVEL SECURITY;
        CREATE POLICY psel ON metrics FOR SELECT USING (true);
        CREATE POLICY pins ON metrics FOR INSERT WITH CHECK (
            val <= (
                SELECT AVG(m.val) OVER (ORDER BY m.id ROWS BETWEEN 1 PRECEDING AND 1 FOLLOWING)
                FROM metrics m
                LIMIT 1
            )
        );
    "#;

    let output = translate(sql)?;
    let lower = output.to_lowercase();

    // The window frame with ROWS BETWEEN should survive translation
    assert!(
        lower.contains("1 preceding") || lower.contains("rows between"),
        "Window frame bounds should appear in output: {output}"
    );
    // Execute the emitted DDL to prove SQLite accepts the translated
    // statements. Translated SQL is dynamic and cannot be expressed with
    // diesel's typed DSL.
    apply_all(sql)?;
    Ok(())
}
