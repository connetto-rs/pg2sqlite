//! R2-20: A bare `vector` column (no dimension) currently silently emits no
//! vec0 virtual table or sync triggers, leaving the index story broken without
//! any message to the caller. After the fix a `LossyDrop` warning is emitted
//! naming the column and explaining that vec0 needs an explicit dimension.

use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};

use crate::helpers::catalogs::on_server;

/// Translate the schema and return any warnings.
fn warnings_for(sql: &str) -> Vec<TranslationWarning> {
    let batch = Pg2Sqlite::default().sql(sql).expect("parse");
    on_server(&batch, |server| server.translate_with_report(&Pg2SqliteOptions::default()))
        .expect("translate")
        .warnings
}

/// A `vector` column without a dimension count must warn.
#[test]
fn dimensionless_vector_column_emits_lossy_drop_warning() {
    let warnings = warnings_for(
        "CREATE EXTENSION vector; CREATE TABLE docs (id INT PRIMARY KEY, embedding vector);",
    );
    let has_warning = warnings.iter().any(|w| {
        matches!(
            w,
            TranslationWarning::LossyDrop { construct, .. }
                if construct.to_lowercase().contains("embedding")
                    || construct.to_lowercase().contains("vector")
                    || construct.to_lowercase().contains("dimension")
        )
    });
    assert!(
        has_warning,
        "dimensionless vector column must emit a LossyDrop warning, got: {warnings:?}"
    );
}

/// A `vector(384)` column (with dimension) must not warn - it is fully
/// supported.
#[test]
fn dimensioned_vector_column_does_not_warn() {
    let warnings = warnings_for(
        "CREATE EXTENSION vector; CREATE TABLE docs (id INT PRIMARY KEY, embedding vector(384));",
    );
    // Only a vec0 table is emitted. No LossyDrop warning about a missing
    // dimension.
    let has_dimension_warning = warnings.iter().any(|w| {
        matches!(
            w,
            TranslationWarning::LossyDrop { construct, .. }
                if construct.to_lowercase().contains("dimension")
        )
    });
    assert!(
        !has_dimension_warning,
        "a vector(384) column must not warn about missing dimension, got: {warnings:?}"
    );
}
