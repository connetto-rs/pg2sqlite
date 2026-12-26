//! Tests for the `Pg2Sqlite` struct methods.
//!
//! Exercises the filesystem-backed loaders (`file`, `ups`, `ups_until`) and
//! their downstream translation, which all depend on the `std` feature.

#![cfg(feature = "std")]

use std::io::Write;

use pg2sqlite::{options::Pg2SqliteOptions, pg2sqlite::Pg2Sqlite};
use tempfile::{NamedTempFile, TempDir};

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

/// Each statement keeps the exact text it was written as and its byte offset
/// in the text of the `sql` call that parsed it, past multi-byte characters
/// and across the lines of a dollar-quoted body.
#[test]
fn statements_keep_their_source_text() {
    let first = "CREATE TABLE t (name TEXT DEFAULT 'é'); CREATE FUNCTION f() RETURNS int\n\
                 LANGUAGE plpgsql AS $$\nBEGIN\n  RETURN 1;\nEND;\n$$ ;";
    let second = "-- 'ü'\n  CREATE INDEX t_name ON t (name)";
    let translator = Pg2Sqlite::default().sql(first).unwrap().sql(second).unwrap();

    let retained: Vec<(&str, usize, &str)> = translator
        .source_statements()
        .map(|statement| (statement.text(), statement.offset(), statement.source()))
        .collect();
    let function_start = first.find("CREATE FUNCTION").unwrap();
    assert_eq!(
        retained,
        [
            ("CREATE TABLE t (name TEXT DEFAULT 'é')", 0, first),
            (&first[function_start..first.len() - 2], function_start, first),
            ("CREATE INDEX t_name ON t (name)", second.find("CREATE").unwrap(), second),
        ]
    );
    assert!(retained[1].0.ends_with("END;\n$$"));
    for statement in translator.source_statements() {
        let reparsed = sqlparser::parser::Parser::parse_sql(
            &sqlparser::dialect::PostgreSqlDialect {},
            statement.text(),
        )
        .unwrap();
        assert_eq!(reparsed.iter().collect::<Vec<_>>(), [statement.statement()]);
    }
}

#[test]
fn test_file() {
    let mut file = NamedTempFile::new().unwrap();
    write!(file, "CREATE TABLE test_file (id INT);").unwrap();
    let path = file.path();

    let translator = BothCatalogs::default().file(path).unwrap();
    let result = translator.translate(&Pg2SqliteOptions::default()).unwrap().into_vec();
    assert_eq!(result.len(), 2, "the script leads with the dialect pragma");
    assert!(result[0].to_string().contains("case_sensitive_like"));
    assert!(result[1].to_string().contains("CREATE TABLE test_file"));
    // Execute to prove real SQLite accepts the translated DDL.
    let sqls: Vec<String> = result.iter().map(ToString::to_string).collect();
    crate::helpers::apply_bare_statements(&sqls);
}

#[test]
fn test_ups_until() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let dir1 = root.join("01");
    std::fs::create_dir(&dir1).unwrap();
    let file1_path = dir1.join("up.sql");
    std::fs::write(&file1_path, "CREATE TABLE t1 (id INT);").unwrap();

    let dir2 = root.join("02");
    std::fs::create_dir(&dir2).unwrap();
    let file2_path = dir2.join("up.sql");
    std::fs::write(&file2_path, "CREATE TABLE t2 (id INT);").unwrap();

    let dir3 = root.join("03");
    std::fs::create_dir(&dir3).unwrap();
    let file3_path = dir3.join("up.sql");
    std::fs::write(&file3_path, "CREATE TABLE t3 (id INT);").unwrap();

    let translator = Pg2Sqlite::ups_until(root, &file2_path).unwrap();
    let result = translator.translate(&Pg2SqliteOptions::default()).unwrap().into_vec();

    assert_eq!(result.len(), 3, "one pragma plus the two migrations");
    assert!(result[0].to_string().contains("case_sensitive_like"));
    assert!(result[1].to_string().contains("CREATE TABLE t1"));
    assert!(result[2].to_string().contains("CREATE TABLE t2"));
    // Execute to prove real SQLite accepts the translated DDL.
    let sqls: Vec<String> = result.iter().map(ToString::to_string).collect();
    crate::helpers::apply_bare_statements(&sqls);
}

#[test]
fn test_ups_until_stop_not_found() {
    let dir = TempDir::new().unwrap();
    let root = dir.path();

    let dir1 = root.join("01");
    std::fs::create_dir(&dir1).unwrap();
    std::fs::write(dir1.join("up.sql"), "CREATE TABLE t1 (id INT);").unwrap();

    let dir2 = root.join("02");
    std::fs::create_dir(&dir2).unwrap();
    std::fs::write(dir2.join("up.sql"), "CREATE TABLE t2 (id INT);").unwrap();

    // Existing file, but not a discovered up.sql migration path.
    let stop_at = root.join("not_a_migration.sql");
    std::fs::write(&stop_at, "-- not an up migration").unwrap();

    let result = Pg2Sqlite::ups_until(root, &stop_at);
    assert!(result.is_err(), "Expected ups_until to fail when stop_at is not in up.sql set");
    let err = result.unwrap_err().to_string();
    assert!(
        err.contains("not found among discovered up.sql migrations"),
        "Expected not-found migration error, got: {err}"
    );
}

#[test]
fn test_index_skipped_for_role_without_access() {
    let sql = r#"
        CREATE ROLE app_user;
        CREATE TABLE private_docs(id INTEGER PRIMARY KEY, title TEXT);
        CREATE INDEX private_docs_title_idx ON private_docs(title);
    "#;
    let options = Pg2SqliteOptions::default()
        .with_deployment(crate::helpers::deployment::deployment(["app_user"], []))
        .acting_as("app_user");
    let stmts = BothCatalogs::default().sql(sql).unwrap().translate(&options).unwrap().into_vec();
    assert!(
        stmts.iter().all(|s| !s.to_string().contains("CREATE INDEX private_docs_title_idx")),
        "Index should be filtered for role without SELECT"
    );
    // Execute to prove real SQLite accepts the translated DDL.
    let sqls: Vec<String> = stmts.iter().map(ToString::to_string).collect();
    crate::helpers::apply_bare_statements(&sqls);
}

/// `translate_to_sql` must return `Vec<String>` of SQL text directly.
#[test]
fn translate_to_sql_returns_strings() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "CREATE TABLE convenience_test (id INTEGER PRIMARY KEY, val TEXT);";
    let sql_strings = BothCatalogs::default()
        .sql(sql)?
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec();
    assert!(!sql_strings.is_empty(), "translate_to_sql must return at least one statement");
    assert!(
        sql_strings[0].contains("case_sensitive_like"),
        "First string must be the dialect pragma, got: {}",
        sql_strings[0]
    );
    assert!(
        sql_strings[1].to_uppercase().contains("CREATE TABLE"),
        "the CREATE TABLE follows the pragma, got: {}",
        sql_strings[1]
    );

    // The returned strings must be valid SQLite.
    crate::helpers::apply_statements(&sql_strings);
    Ok(())
}
