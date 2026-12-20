//! Vector translation from pgvector to sqlite-vec.
//!
//! This module handles the translation of pgvector columns to sqlite-vec by
//! generating:
//! 1. The main table with vector columns as BLOB
//! 2. A companion vec0 virtual table for KNN search
//! 3. INSERT/UPDATE/DELETE triggers to keep the vec0 table synchronized
//!
//! # Performance Limitation
//!
//! **Important:** As of sqlite-vec v0.1.x, vec0 uses **brute-force search
//! only** (no ANN indexing like HNSW or IVFFlat). This means queries are O(n)
//! rather than O(log n). For large datasets (>100k vectors), this may be slow
//! compared to pgvector's indexed search.
//!
//! The sqlite-vec project is actively working on ANN support:
//! <https://github.com/asg017/sqlite-vec/issues/25>
//!
//! The translation is correct and will automatically benefit when ANN is added.
//! In the meantime, consider:
//! - Binary quantization (`vec_quantize_binary()`) for ~25x constant factor
//!   speedup
//! - Pre-filtering with WHERE clauses to reduce scan size
//! - Keeping datasets under 100k vectors for acceptable latency

use sql_traits::{
    errors::LookupError,
    traits::{ColumnLike, DataTypeLike, TableLike, VectorKind, VectorType},
};
use sqlparser::{
    ast::{
        BinaryOperator, CreateTable, Expr, Ident, ObjectName, ObjectNamePart, SelectItem, SetExpr,
        Statement, TriggerEvent, TriggerPeriod, VirtualTableModuleArgument,
    },
    tokenizer::Span,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        expr_helpers::is_not_null,
        function_helpers::{
            scalar_subquery_projection, simple_function_expr, single_quoted_literal,
        },
        object_name::{
            last_ident, quote_identifier, quoted_ident, resolve_translation_table,
            sync_trigger_name,
        },
        query_builder::{make_query, make_simple_select},
        translator_impls::rls::resolve_trigger_table_name,
    },
    options::TranslationContext,
};

/// Information about a vector column in a table.
#[derive(Debug, Clone)]
pub struct VectorColumnInfo {
    /// The name of the column.
    pub column_name: String,
    /// The number of dimensions (e.g., 384 for vector(384)).
    pub dimensions: Option<u32>,
}

/// True when `data_type` is one of pgvector's types, which needs the schema to
/// run `CREATE EXTENSION vector` and the name to resolve to the extension's
/// schema.
pub(crate) fn is_vector_data_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    data_type.vector(schema).is_some()
}

/// A pgvector type sqlite-vec has no storage for.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnstoredVector {
    /// `halfvec`, whose half-precision elements sqlite-vec cannot hold.
    HalfVec,
    /// `sparsevec`, whose positioned nonzero elements sqlite-vec cannot hold.
    SparseVec,
}

impl UnstoredVector {
    /// The unstored type `kind` names, or `None` for `vector`, which
    /// sqlite-vec stores as packed float32.
    pub(crate) const fn of(kind: VectorKind) -> Option<Self> {
        match kind {
            VectorKind::Vector => None,
            VectorKind::HalfVec => Some(Self::HalfVec),
            VectorKind::SparseVec => Some(Self::SparseVec),
        }
    }

    /// The unstored type `data_type` declares.
    pub(crate) fn declared<DB: sql_traits::traits::DatabaseLike>(
        data_type: &DB::DataType,
        schema: &DB,
    ) -> Option<Self> {
        Self::of(data_type.vector(schema)?.kind())
    }

    /// The typed refusal for a value of this type.
    #[must_use]
    pub(crate) fn refusal(self) -> Error {
        Error::forward_refusal(match self {
            Self::HalfVec => "half-precision halfvec storage is not supported by sqlite-vec",
            Self::SparseVec => "sparse sparsevec storage is not supported by sqlite-vec",
        })
    }
}

/// The pgvector type `data_type` declares when it is stored as packed float32
/// in a `BLOB`, or `None` when `data_type` is not one of pgvector's types.
///
/// # Errors
///
/// Refuses `halfvec` and `sparsevec`, which sqlite-vec cannot store.
pub(crate) fn stored_vector<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> Result<Option<VectorType>, Error> {
    let Some(vector) = data_type.vector(schema) else { return Ok(None) };
    match UnstoredVector::of(vector.kind()) {
        Some(unstored) => Err(unstored.refusal()),
        None => Ok(Some(vector)),
    }
}

/// Check if a CREATE TABLE has any vector columns.
#[must_use]
pub fn has_vector_columns<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    schema: &DB,
) -> bool {
    create_table.columns.iter().any(|col| {
        is_vector_data_type(
            crate::impls::type_kind::written_type(&col.data_type, schema).as_ref(),
            schema,
        )
    })
}

/// Extract every `vector` column of a CREATE TABLE, the float32 columns
/// sqlite-vec indexes.
#[must_use]
pub fn extract_vector_columns<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    schema: &DB,
) -> Vec<VectorColumnInfo> {
    create_table
        .columns
        .iter()
        .filter_map(|col| {
            let declared = crate::impls::type_kind::written_type(&col.data_type, schema);
            let vector = declared.vector(schema)?;
            (vector.kind() == VectorKind::Vector).then(|| {
                VectorColumnInfo {
                    column_name: col.name.value.clone(),
                    dimensions: vector.dimensions(),
                }
            })
        })
        .collect()
}

/// Find the primary key column(s) for a table.
fn find_pk_column<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    schema: &DB,
) -> Option<String> {
    for constraint in &create_table.constraints {
        if let sqlparser::ast::TableConstraint::PrimaryKey(pk) = constraint
            && let Some(first_col) = pk.columns.first()
            && let sqlparser::ast::Expr::Identifier(ident) = &first_col.column.expr
        {
            return Some(ident.value.clone());
        }
    }

    for col in &create_table.columns {
        for opt in &col.options {
            if matches!(opt.option, sqlparser::ast::ColumnOption::PrimaryKey(_)) {
                return Some(col.name.value.clone());
            }
        }
    }

    if let Ok(Some(table)) = resolve_translation_table(schema, &create_table.name)
        && let Ok(pk_iter) = table.primary_key_columns(schema)
    {
        let pk_cols: Vec<_> = pk_iter.collect();
        if pk_cols.len() == 1 {
            return Some(pk_cols[0].column_name().to_string());
        }
    }

    None
}

/// Create a vec0 virtual table statement.
fn create_vec0_virtual_table(
    vec_table_name: &str,
    pk_column: &str,
    vec_col: &VectorColumnInfo,
) -> Statement {
    let name = ObjectName(vec![ObjectNamePart::Identifier(quoted_ident(vec_table_name))]);

    // Build the module arguments for vec0:
    // vec0(pk_id INTEGER PRIMARY KEY, column_name float[N])
    let pk_arg = format!("{} INTEGER PRIMARY KEY", quote_identifier(&format!("{pk_column}_id")));
    let dim_spec = vec_col.dimensions.map_or_else(String::new, |d| format!("[{d}]"));
    let vec_arg = format!("{} float{dim_spec}", quote_identifier(&vec_col.column_name));

    let module_args = [pk_arg, vec_arg]
        .into_iter()
        .map(|value| VirtualTableModuleArgument { value, span: Span::empty() })
        .collect();

    Statement::CreateVirtualTable {
        name,
        if_not_exists: false,
        module_name: Ident::new("vec0"),
        module_args,
    }
}

fn create_vec0_triggers(
    table_name: &str,
    vec_table_name: &str,
    pk_column: &str,
    column_name: &str,
) -> Vec<Statement> {
    let name = |value: &str| ObjectName(vec![ObjectNamePart::Identifier(quoted_ident(value))]);
    let row_value = |row: &str, column: &str| {
        Expr::CompoundIdentifier(vec![Ident::new(row), quoted_ident(column)])
    };
    let insert = |pk: Expr, vector: Expr| {
        let query = make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                ast_builder::select_items(vec![pk, vector.clone()]),
                Vec::new(),
                Some(is_not_null(vector)),
            ))),
        );
        ast_builder::insert(
            name(vec_table_name),
            vec![name(&format!("{pk_column}_id")), name(column_name)],
            query,
        )
    };
    let delete = |pk: Expr| {
        ast_builder::delete(
            name(vec_table_name),
            Some(Expr::BinaryOp {
                left: Box::new(Expr::Identifier(quoted_ident(&format!("{pk_column}_id")))),
                op: BinaryOperator::Eq,
                right: Box::new(pk),
            }),
        )
    };

    let new_pk = row_value("NEW", pk_column);
    let old_pk = row_value("OLD", pk_column);
    let new_vector = row_value("NEW", column_name);
    let update_event =
        TriggerEvent::Update(vec![quoted_ident(column_name), quoted_ident(pk_column)]);
    vec![
        ast_builder::trigger(
            name(&sync_trigger_name(vec_table_name, &TriggerEvent::Insert)),
            name(table_name),
            TriggerPeriod::After,
            TriggerEvent::Insert,
            false,
            None,
            vec![insert(new_pk.clone(), new_vector.clone())],
        ),
        ast_builder::trigger(
            name(&sync_trigger_name(vec_table_name, &TriggerEvent::Delete)),
            name(table_name),
            TriggerPeriod::After,
            TriggerEvent::Delete,
            false,
            None,
            vec![delete(old_pk.clone())],
        ),
        ast_builder::trigger(
            name(&sync_trigger_name(vec_table_name, &update_event)),
            name(table_name),
            TriggerPeriod::After,
            update_event,
            false,
            None,
            vec![delete(old_pk), insert(new_pk, new_vector)],
        ),
    ]
}

/// Generate vec0 virtual table and trigger statements for a table with vector
/// columns.
///
/// # Errors
///
/// Returns an error if the table has vector columns but no single-column
/// primary key, as this is required for the synchronization triggers.
pub fn generate_vec0_statements<DB: sql_traits::traits::DatabaseLike>(
    create_table: &CreateTable,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let vector_cols = extract_vector_columns(create_table, schema);
    if vector_cols.is_empty() {
        return Ok(Vec::new());
    }

    let table_name = last_ident(&create_table.name)
        .map_or_else(|| create_table.name.to_string(), |ident| ident.value.clone());
    let pk_column = find_pk_column(create_table, schema).ok_or_else(|| {
        Error::forward_refusal(format!(
            "Table '{table_name}' with vector columns requires a single-column primary key \
             for sqlite-vec synchronization triggers."
        ))
    })?;

    let table_obj = resolve_translation_table(schema, &create_table.name)?.ok_or_else(|| {
        Error::forward_refusal(format!(
            "Table '{table_name}' not found in schema for vector sync triggers"
        ))
    })?;

    if super::overlay::is_overlaid(table_obj, options) {
        return Err(super::overlay::refusal(
            &table_name,
            "its vector index would miss the rows the overlay holds",
        ));
    }
    let trigger_table_name = resolve_trigger_table_name(&table_name, table_obj, schema, options)?;

    let mut statements = Vec::new();

    for vec_col in &vector_cols {
        // vec0 requires an explicit dimension count; a bare `vector` column
        // without one is translated to BLOB but no vec0 table or triggers are
        // emitted. Warn rather than skip silently so the caller knows the index
        // story is incomplete.
        if vec_col.dimensions.is_none() {
            emit(crate::warnings::TranslationWarning::LossyDrop {
                construct: format!("vector column '{}'", vec_col.column_name),
                reason: format!(
                    "vec0 requires an explicit dimension count (e.g. vector(384)); \
                     the column '{}' has no dimension, so no vec0 virtual table or sync \
                     triggers are emitted and the vector index is not active.",
                    vec_col.column_name
                ),
            });
            continue;
        }
        let vec_table_name = format!("{table_name}_{}_vec", vec_col.column_name);

        let create_vec0 = create_vec0_virtual_table(&vec_table_name, &pk_column, vec_col);
        statements.push(create_vec0);

        statements.extend(create_vec0_triggers(
            &trigger_table_name,
            &vec_table_name,
            &pk_column,
            &vec_col.column_name,
        ));
    }

    Ok(statements)
}

/// Wraps a text vector literal or its scalar subquery in the native float32
/// codec.
pub(crate) fn maybe_wrap_text_vector_literal(mut expr: Expr) -> Expr {
    if scalar_subquery_projection(&expr)
        .is_some_and(|projected| single_quoted_literal(projected).is_some())
        && let Expr::Subquery(query) = &mut expr
        && let SetExpr::Select(select) = query.body.as_mut()
        && let [SelectItem::UnnamedExpr(literal)] = select.projection.as_mut_slice()
    {
        let text = core::mem::replace(literal, Expr::Value(sqlparser::ast::Value::Null.into()));
        *literal = simple_function_expr("vec_f32", vec![text], None);
        return expr;
    }
    if single_quoted_literal(&expr).is_some() {
        simple_function_expr("vec_f32", vec![expr], None)
    } else {
        expr
    }
}

/// Collect `(column_name, kind)` pairs for every pgvector column on the
/// resolved schema table, preserving column ordinal order. Returns an empty
/// `Vec` when the table has no vector columns.
pub(crate) fn vector_columns_of_table<DB: sql_traits::traits::DatabaseLike>(
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
) -> Result<Vec<(String, VectorKind)>, LookupError> {
    Ok(table
        .columns(schema)?
        .filter_map(|col| {
            let vector = col.data_type(schema).vector(schema)?;
            Some((col.column_name().to_string(), vector.kind()))
        })
        .collect())
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::{ColumnOption, Statement, TableConstraint},
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use super::{find_pk_column, generate_vec0_statements};
    use crate::{options::TranslationContext, prelude::Pg2SqliteOptions};

    fn parse_statements(sql: &str) -> Vec<Statement> {
        Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse")
    }

    fn parse_create_table(sql: &str) -> sqlparser::ast::CreateTable {
        parse_statements(sql)
            .into_iter()
            .find_map(|statement| {
                match statement {
                    Statement::CreateTable(create_table) => Some(create_table),
                    _ => None,
                }
            })
            .expect("expected create table")
    }

    #[test]
    fn find_pk_column_falls_back_to_schema_metadata() {
        let schema_sql = "CREATE EXTENSION vector; CREATE TABLE docs(id INTEGER PRIMARY KEY, embedding vector(3));";
        let schema = ParserDB::from_statements(parse_statements(schema_sql), "test".to_string())
            .expect("schema should build");

        let mut create_table = parse_create_table(schema_sql);
        for col in &mut create_table.columns {
            col.options.retain(|opt| !matches!(opt.option, ColumnOption::PrimaryKey(_)));
        }
        create_table.constraints.retain(|c| !matches!(c, TableConstraint::PrimaryKey(_)));

        assert_eq!(find_pk_column(&create_table, &schema).as_deref(), Some("id"));
    }

    #[test]
    fn generate_vec0_statements_returns_empty_for_tables_without_vector_columns() {
        let sql = "CREATE TABLE plain(id INTEGER PRIMARY KEY, name TEXT);";
        let schema = ParserDB::from_statements(parse_statements(sql), "test".to_string())
            .expect("schema should build");
        let create_table = parse_create_table(sql);
        let options = Pg2SqliteOptions::default();

        let statements = generate_vec0_statements(
            &create_table,
            &schema,
            &TranslationContext::new(&options),
            &mut |_| {},
        )
        .expect("should succeed");
        assert!(
            statements.is_empty(),
            "a dimensionless vector column emits no vec0 statement, got {statements:?}"
        );
    }

    #[test]
    fn generate_vec0_statements_errors_when_table_is_missing_from_schema() {
        let create_table = parse_create_table(
            "CREATE TABLE missing(id INTEGER PRIMARY KEY, embedding vector(3));",
        );
        let schema = ParserDB::from_statements(
            parse_statements("CREATE EXTENSION vector;"),
            "test".to_string(),
        )
        .expect("schema should build");
        let options = Pg2SqliteOptions::default();

        let err = generate_vec0_statements(
            &create_table,
            &schema,
            &TranslationContext::new(&options),
            &mut |_| {},
        )
        .expect_err("missing table should error");
        assert!(err.to_string().contains("not found in schema"));
    }

    #[test]
    fn generate_vec0_statements_supports_quoted_identifiers() {
        let sql = r#"CREATE EXTENSION vector; CREATE TABLE "Vector Docs" ("doc id" INTEGER PRIMARY KEY, "embedding vec" vector(3));"#;
        let schema = ParserDB::from_statements(parse_statements(sql), "test".to_string())
            .expect("schema should build");
        let create_table = parse_create_table(sql);
        let options = Pg2SqliteOptions::default();

        let statements = generate_vec0_statements(
            &create_table,
            &schema,
            &TranslationContext::new(&options),
            &mut |_| {},
        )
        .expect("quoted identifiers should translate");
        assert!(
            statements.iter().any(|stmt| stmt.to_string().contains("CREATE TRIGGER")),
            "expected vec synchronization triggers"
        );
    }

    #[test]
    fn generate_vec0_update_trigger_tracks_primary_key_changes() {
        let sql = "CREATE EXTENSION vector; CREATE TABLE docs(id INTEGER PRIMARY KEY, embedding vector(3));";
        let schema = ParserDB::from_statements(parse_statements(sql), "test".to_string())
            .expect("schema should build");
        let create_table = parse_create_table(sql);
        let options = Pg2SqliteOptions::default();

        let statements = generate_vec0_statements(
            &create_table,
            &schema,
            &TranslationContext::new(&options),
            &mut |_| {},
        )
        .expect("should succeed");
        let update_trigger_sql = statements
            .iter()
            .map(ToString::to_string)
            .find(|sql| sql.contains("_au"))
            .expect("update trigger should be generated");

        assert!(
            update_trigger_sql.contains("AFTER UPDATE OF embedding, id"),
            "update trigger should fire on vector or PK updates: {update_trigger_sql}"
        );
        assert!(
            update_trigger_sql
                .contains("SELECT NEW.id, NEW.embedding WHERE NEW.embedding IS NOT NULL"),
            "update trigger should reinsert the row under the new key, skipping NULL: {update_trigger_sql}"
        );
        assert!(
            update_trigger_sql.contains("WHERE id_id = OLD.id"),
            "update trigger should match previous PK value: {update_trigger_sql}"
        );
    }
}
