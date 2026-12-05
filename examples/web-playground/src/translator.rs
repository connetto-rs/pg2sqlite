//! Thin wrapper around pg2sqlite's forward translation pipeline.

use pg2sqlite::{
    errors::Error as PgError,
    manifest::TranslationManifest,
    prelude::{HelperFunction, Pg2Sqlite, Pg2SqliteOptions},
    script::Script,
};
use sql_traits::prelude::ParserDB;
use sqlparser::ast::Statement;

use crate::{
    request::declaring_role,
    state::{ErrorCategory, TranslationError, TranslationStats},
};

pub struct TranslationOutput {
    pub sqlite_sql: String,
    /// The SQL functions every connection registers before running the script.
    pub functions: Vec<HelperFunction>,
    pub stats: TranslationStats,
    pub manifest: Result<TranslationManifest, TranslationError>,
    /// The schema the PostgreSQL declares, which the diagrams draw.
    pub postgres_schema: Result<ParserDB, PgError>,
    /// The statements of the script, which the diagrams read the SQLite schema
    /// from.
    pub statements: Vec<Statement>,
}

/// `elapsed_ms_fn` is injected so the browser can pass
/// `web_sys::Performance::now`-based timing without coupling to wasm-bindgen.
/// `FnMut` so we can call it twice.
pub fn translate(
    pg_sql: &str,
    options: &Pg2SqliteOptions,
    mut elapsed_ms_fn: impl FnMut() -> f64,
) -> Result<TranslationOutput, TranslationError> {
    let start = elapsed_ms_fn();
    let translator = Pg2Sqlite::default().sql(&declaring_role(pg_sql)).map_err(classify_error)?;
    let mut script = translator.translate(options).map_err(classify_error)?;

    let elapsed_ms = elapsed_ms_fn() - start;
    let functions = std::mem::take(&mut script.functions);
    let statements = script.into_vec();
    let sqlite_sql = statements.iter().map(ToString::to_string).collect::<Vec<_>>().join(";\n");

    Ok(TranslationOutput {
        sqlite_sql,
        functions,
        stats: TranslationStats { statement_count: statements.len(), elapsed_ms },
        manifest: translator.translation_manifest(options).map_err(classify_error),
        postgres_schema: translator.build_schema(),
        statements,
    })
}

/// No `translate_statement_against_schema` API exists, so we prepend the
/// schema, translate the combined SQL, and discard the leading statements.
pub fn translate_query(
    pg_query: &str,
    pg_schema_sql: &str,
    options: &Pg2SqliteOptions,
) -> Result<String, TranslationError> {
    let pg_schema_sql = declaring_role(pg_schema_sql);
    let schema_stmts = Pg2Sqlite::default()
        .sql(&pg_schema_sql)
        .and_then(|t| t.translate(options).map(pg2sqlite::script::Script::into_vec))
        .map_err(classify_error)?;
    let combined_sql = format!("{pg_schema_sql};\n{pg_query}");
    let combined_stmts = Pg2Sqlite::default()
        .sql(&combined_sql)
        .and_then(|t| t.translate(options).map(pg2sqlite::script::Script::into_vec))
        .map_err(classify_error)?;
    let tail = combined_stmts.into_iter().skip(schema_stmts.len()).collect::<Vec<_>>();
    Ok(tail.iter().map(ToString::to_string).collect::<Vec<_>>().join(";\n"))
}

/// Schema is re-parsed every call because the playground keeps the PG input as
/// the source of truth rather than carrying a `ParserDB` through state.
pub fn reverse_translate(
    sqlite_sql: &str,
    pg_schema_sql: &str,
    options: &Pg2SqliteOptions,
) -> Result<String, TranslationError> {
    let translator =
        Pg2Sqlite::default().sql(&declaring_role(pg_schema_sql)).map_err(classify_error)?;
    let schema = translator.build_schema().map_err(classify_error)?;
    let stmts = translator.reverse_sql(sqlite_sql, &schema, options).map_err(classify_error)?;
    Ok(stmts.iter().map(ToString::to_string).collect::<Vec<_>>().join(";\n"))
}

fn classify_error(err: PgError) -> TranslationError {
    let category = match &err {
        PgError::SqlParse(..) => ErrorCategory::Parser,
        PgError::SchemaError(_) => ErrorCategory::Schema,
        PgError::TranslationRefusal(_)
        | PgError::UnsupportedReverseStatement { .. }
        | PgError::UnsupportedRlsExpressionVariant { .. }
        | PgError::UnsupportedSchemaQualification { .. } => ErrorCategory::Unsupported,
        PgError::SessionVariableMappingNotFound { .. }
        | PgError::RlsAuditTableNameRequired
        | PgError::MissingPrimaryKeyInUpsert { .. } => ErrorCategory::ConfigRequired,
        _ => ErrorCategory::Other,
    };

    TranslationError { category, message: err.to_string() }
}

/// `pg_sql` translated under `options`, beside the translator holding it.
pub fn translate_example(
    pg_sql: &str,
    options: &Pg2SqliteOptions,
) -> Result<(Pg2Sqlite, Script), TranslationError> {
    let translator = Pg2Sqlite::default().sql(&declaring_role(pg_sql)).map_err(classify_error)?;
    let script = translator.translate(options).map_err(classify_error)?;
    Ok((translator, script))
}

/// The statements of `script` initializing a fresh database, pretty printed,
/// leaving out the connection setup every translation repeats.
pub fn initialization(script: &Script) -> String {
    script.files.iter().map(|statement| format!("{statement:#};")).collect::<Vec<_>>().join("\n\n")
}
