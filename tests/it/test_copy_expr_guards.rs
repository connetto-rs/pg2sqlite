//! Refusal guards for expression lowerings that copy an operand (C7–C13).
//!
//! Several lowerings write one operand into multiple output positions, so a
//! volatile operand is evaluated more often than PostgreSQL evaluates it and
//! the copies disagree. Each guard checks the copied operand with
//! `is_replayable` before emitting. A stable operand continues to translate
//! and execute correctly.
//!
//! `c()` is the volatile probe for refusal tests: unknown to the crate, so
//! `is_replayable` conservatively returns false, and the construct-specific
//! guard fires before the function translator can complain. `random()` is
//! the probe for the "should not refuse" companions: volatile and known, so
//! it translates but still keeps `is_replayable` false.

use pg2sqlite::prelude::Pg2SqliteOptions;
use run_translated::run_translated_with;

use crate::helpers::run_translated;

/// A stable FROM expression translates and executes; PostgreSQL answers 'ell'
/// for SUBSTRING('hello' FROM 2 FOR 3).
#[test]
fn substring_stable_from_executes_correctly() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT NOT NULL); \
         INSERT INTO t VALUES (1, 'hello'); \
         SELECT SUBSTRING(s FROM 2 FOR 3) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("ell".to_string())]);
}

/// A stable prefix translates and executes; PostgreSQL answers row 1 for
/// 'hello' ^@ 'hel'.
#[test]
fn starts_with_stable_prefix_executes_correctly() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT NOT NULL); \
         INSERT INTO t VALUES (1, 'hello'), (2, 'world'); \
         SELECT id FROM t WHERE s ^@ 'hel';",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// A stable source translates and executes; PostgreSQL answers 'hXYlo' for
/// OVERLAY('hello' PLACING 'XY' FROM 2 FOR 2).
#[test]
fn overlay_stable_source_executes_correctly() {
    let rows = run_translated_with(
        "CREATE TABLE t (id INT PRIMARY KEY, s TEXT NOT NULL); \
         INSERT INTO t VALUES (1, 'hello'); \
         SELECT OVERLAY(s PLACING 'XY' FROM 2 FOR 2) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("hXYlo".to_string())]);
}

/// A stable doc with a numeric path element translates and executes; PostgreSQL
/// answers 20 for `[10,20,30] #> '{1}'`.
#[test]
fn json_path_stable_doc_with_numeric_hop_executes_correctly() {
    let rows = run_translated::run_translated_with_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY, doc TEXT NOT NULL); \
         INSERT INTO t VALUES (1, '[10,20,30]'); \
         SELECT doc #> '{1}' FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("20".to_string())]);
}

/// A stable doc with two keys translates and executes; PostgreSQL answers true
/// (1) when both keys exist.
#[test]
fn question_and_stable_doc_multiple_keys_executes_correctly() {
    let rows = run_translated::run_translated_with_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY, doc TEXT NOT NULL); \
         INSERT INTO t VALUES (1, '{\"k1\":\"v1\",\"k2\":\"v2\"}'); \
         SELECT (doc ?& ARRAY['k1','k2']) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// A stable doc with two keys translates and executes; PostgreSQL answers true
/// (1) when any key exists.
#[test]
fn question_pipe_stable_doc_multiple_keys_executes_correctly() {
    let rows = run_translated::run_translated_with_parserdb(
        "CREATE TABLE t (id INT PRIMARY KEY, doc TEXT NOT NULL); \
         INSERT INTO t VALUES (1, '{\"k1\":\"v1\"}'); \
         SELECT (doc ?| ARRAY['k1','missing']) FROM t;",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("1".to_string())]);
}

/// A stable operand takes the zoned shift and keeps its offset.
#[test]
fn timetz_interval_stable_operand_executes_correctly() {
    let rows = run_translated_with(
        "SELECT CAST('03:04:05.5+02' AS TIMETZ) + interval '1 hour';",
        &Pg2SqliteOptions::default(),
    );
    assert_eq!(rows, vec![Some("04:04:05.5+02:00".to_string())]);
}
