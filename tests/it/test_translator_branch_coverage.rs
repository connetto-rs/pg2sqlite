//! Tests for branch-coverage edge cases across forward and reverse translators.

use pg2sqlite::prelude::{Pg2SqliteOptions, Translator};
use sql_traits::structs::ParserDB;
use sqlparser::{ast::Statement, dialect::PostgreSqlDialect, parser::Parser};

fn parse_statements(sql: &str) -> Vec<Statement> {
    Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse")
}

fn parse_statement(sql: &str) -> Statement {
    parse_statements(sql).remove(0)
}

fn schema_from_sql(sql: &str) -> ParserDB {
    ParserDB::from_statements(parse_statements(sql), "test".to_string())
        .expect("schema should build from sql")
}

#[test]
fn forward_delete_translation_covers_using_join_rls_and_without_keyword_from() {
    let schema = schema_from_sql(
        r#"
        CREATE TABLE docs(id INTEGER PRIMARY KEY, owner_id INTEGER, team_id INTEGER);
        CREATE TABLE teams(id INTEGER PRIMARY KEY, owner_id INTEGER);
        ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
        ALTER TABLE teams ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs_select ON docs FOR SELECT USING (owner_id > 0);
        CREATE POLICY docs_delete ON docs FOR DELETE USING (owner_id > 0);
        CREATE POLICY teams_select ON teams FOR SELECT USING (owner_id > 0);
        "#,
    );
    let options = Pg2SqliteOptions::default();

    let stmt = parse_statement(
        "DELETE FROM docs USING docs d JOIN teams t ON d.team_id = t.id WHERE docs.owner_id = d.owner_id",
    );
    let Statement::Delete(delete) = stmt else {
        panic!("expected DELETE statement");
    };
    let translated_stmt = delete.translate(&schema, &options).expect("delete should translate");
    let Statement::Delete(translated_delete) = translated_stmt else {
        panic!("expected translated DELETE");
    };

    assert!(translated_delete.using.is_none());
    let selection_sql = translated_delete
        .selection
        .as_ref()
        .expect("expected rewritten EXISTS selection")
        .to_string();
    assert!(selection_sql.contains("EXISTS"), "unexpected selection: {selection_sql}");
    // R123: the EXISTS subquery reads the policy views under their declared
    // names, never the `_rls` backing tables, so SELECT policies apply to the
    // USING read the way PostgreSQL applies them.
    assert!(
        selection_sql.contains("FROM docs d JOIN teams t"),
        "unexpected selection: {selection_sql}"
    );
    assert!(!selection_sql.contains("_rls"), "unexpected selection: {selection_sql}");

    let stmt = parse_statement("DELETE FROM docs WHERE id = 1");
    let Statement::Delete(mut delete) = stmt else {
        panic!("expected DELETE statement");
    };
    let sqlparser::ast::FromTable::WithFromKeyword(tables) = delete.from.clone() else {
        panic!("expected WITH FROM keyword variant");
    };
    delete.from = sqlparser::ast::FromTable::WithoutKeyword(tables);

    let translated_stmt = delete.translate(&schema, &options).expect("delete should translate");
    let Statement::Delete(translated_delete) = translated_stmt else {
        panic!("expected translated DELETE");
    };
    assert!(matches!(translated_delete.from, sqlparser::ast::FromTable::WithoutKeyword(_)));
}
