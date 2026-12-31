//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `CreateIndex` type.

use sql_traits::traits::{ColumnLike, DatabaseLike, IndexLike, TableIndexLike, TableLike};
use sqlparser::{
    ast::{
        BinaryOperator, CreateIndex, DataType, DropTrigger, Expr, Function, FunctionArg,
        FunctionArgExpr, FunctionArguments, Ident, InTarget, IndexColumn, IndexType,
        KeyOrIndexDisplay, NullsDistinctOption, ObjectName, ObjectNamePart, ObjectType,
        OrderByExpr, OrderByOptions, Query, SetExpr, SqliteTableOption, Statement, TableConstraint,
        TriggerEvent, TriggerPeriod, UniqueConstraint, Value, VirtualTableModuleArgument,
    },
    tokenizer::Span,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        expr_helpers::concat,
        function_helpers::{plain_catalog_function_args, simple_function_expr, string_literal},
        object_name::{
            append_suffix, beside_index, fts_keys_table_name, fts_table_name, index_named,
            last_ident_value_or_display, normalize_declared_relation_name_for_sqlite,
            normalize_schema_qualified_object_name_for_sqlite, postgres_catalog_function_name,
            quoted_ident, resolve_stored_table, resolve_translation_table,
            sqlite_unqualified_object_name, stored_table_name, sync_trigger_name,
            unqualify_own_columns,
        },
        privileges::names_table_with_backing,
        query_builder::{
            from_relation, make_query, make_simple_select, plain_table_factor, single_expr_query,
        },
        session_variable::reject_runtime_role,
        shared_helpers::{ColumnReferences, extract_columns_from_expr, referenced_column_name},
        translator_impls::{
            data_type::is_string_type,
            nulls_not_distinct::{companion_index, index_column},
            postgis,
            rls::{generated_key_column, generated_table_column, resolve_trigger_table_name},
            text_search::{COLUMN_END, Configuration, literal_configuration, marks_column_ends},
            unbound_rows::Marker,
        },
        type_kind::TypeKind,
    },
};

fn plain_argument_expr(arg: &FunctionArg) -> Option<&Expr> {
    match arg {
        FunctionArg::Unnamed(FunctionArgExpr::Expr(expr)) => Some(expr),
        _ => None,
    }
}

fn tsvector_document(function: &Function) -> Option<&Expr> {
    let FunctionArguments::List(arguments) = &function.args else { return None };
    if !arguments.clauses.is_empty() {
        return None;
    }
    match arguments.args.as_slice() {
        [document] => plain_argument_expr(document),
        [config, document]
            if plain_argument_expr(config).and_then(literal_configuration).is_some() =>
        {
            plain_argument_expr(document)
        }
        _ => None,
    }
}

fn lower_argument(function: &Function) -> Option<&Expr> {
    let arguments = plain_catalog_function_args(function, "lower")?;
    let [argument] = arguments.args.as_slice() else { return None };
    plain_argument_expr(argument)
}

#[cfg_attr(feature = "std", recursive::recursive)]
fn is_reproducible_fts_document<DB: sql_traits::traits::DatabaseLike>(
    expr: &Expr,
    schema: &DB,
) -> bool {
    match expr {
        Expr::Identifier(_) | Expr::CompoundIdentifier(_) => true,
        Expr::Nested(inner) => is_reproducible_fts_document(inner, schema),
        Expr::Cast { expr, data_type, .. } => {
            is_string_type(
                crate::impls::type_kind::written_type(data_type, schema).as_ref(),
                schema,
            ) && is_reproducible_fts_document(expr, schema)
        }
        Expr::BinaryOp { left, op: BinaryOperator::StringConcat, right } => {
            is_reproducible_fts_document(left, schema)
                && is_reproducible_fts_document(right, schema)
        }
        Expr::Value(value) => {
            matches!(&value.value, Value::SingleQuotedString(text) if text.chars().all(char::is_whitespace))
        }
        Expr::Function(function) => {
            lower_argument(function)
                .is_some_and(|argument| is_reproducible_fts_document(argument, schema))
        }
        _ => false,
    }
}

/// The columns the document of `vector` joins, in order, a repeated one each
/// time. `None` unless FTS5 can reproduce the document and a blank stands
/// between each two.
pub(crate) fn columns_joined_by_blanks<DB: sql_traits::traits::DatabaseLike>(
    vector: &Function,
    schema: &DB,
) -> Option<Vec<String>> {
    #[cfg_attr(feature = "std", recursive::recursive)]
    fn join(document: &Expr, columns: &mut Vec<String>, apart: &mut bool) -> bool {
        match document {
            Expr::Nested(inner) | Expr::Cast { expr: inner, .. } => join(inner, columns, apart),
            Expr::BinaryOp { left, right, .. } => {
                join(left, columns, apart) && join(right, columns, apart)
            }
            Expr::Function(function) => {
                lower_argument(function).is_some_and(|argument| join(argument, columns, apart))
            }
            Expr::Value(value) => {
                *apart |=
                    !matches!(&value.value, Value::SingleQuotedString(text) if text.is_empty());
                true
            }
            _ => {
                let joined = columns.is_empty() || *apart;
                *apart = false;
                columns.extend(referenced_column_name(document).map(ToOwned::to_owned));
                joined
            }
        }
    }

    let document = tsvector_document(vector)
        .filter(|document| is_reproducible_fts_document(document, schema))?;
    let mut columns = Vec::new();
    join(document, &mut columns, &mut false).then_some(columns)
}

/// Returns a `to_tsvector` call FTS5 can reproduce, with the columns in its
/// document.
#[cfg_attr(feature = "std", recursive::recursive)]
fn analyze_fts_expression<'e, DB: sql_traits::traits::DatabaseLike>(
    expr: &'e Expr,
    schema: &DB,
) -> Option<(&'e Function, Vec<String>)> {
    match expr {
        Expr::Function(function) => {
            if postgres_catalog_function_name(&function.name)
                .is_none_or(|name| name != "to_tsvector")
            {
                return None;
            }
            let document = tsvector_document(function)?;
            if !is_reproducible_fts_document(document, schema) {
                return None;
            }
            match extract_columns_from_expr(document) {
                ColumnReferences::Complete(columns) if !columns.is_empty() => {
                    Some((function, columns))
                }
                ColumnReferences::Complete(_) | ColumnReferences::Unknown => None,
            }
        }
        Expr::Nested(inner) => analyze_fts_expression(inner, schema),
        _ => None,
    }
}

/// The configuration of the FTS5 index standing for an index over `keys`, and
/// the columns it holds, each once, in the order written.
///
/// # Errors
///
/// Returns why FTS5 cannot stand for the index.
pub(crate) fn fts_index_columns<'k, DB: sql_traits::traits::DatabaseLike>(
    method: Option<&IndexType>,
    keys: impl IntoIterator<Item = &'k Expr>,
    schema: &DB,
) -> Result<(Configuration, Vec<String>), String> {
    let index_type = match method {
        Some(IndexType::GIN) => "GIN",
        Some(IndexType::GiST) => "GiST",
        _ => "Index",
    };
    let mut columns: Vec<String> = Vec::new();
    let mut read_in = None;
    for key in keys {
        let Some((vector, document)) = analyze_fts_expression(key, schema) else {
            return Err(format!(
                "{index_type} index on expression '{key}' is not supported. Only to_tsvector() \
                 expressions can be translated to FTS5. For spatial data, consider SpatiaLite."
            ));
        };
        let configuration = Configuration::of(vector, schema)?;
        if *read_in.get_or_insert(configuration) != configuration {
            return Err(format!(
                "{index_type} index on expression '{key}' reads its text in another \
                 configuration than the key before it, and an FTS5 table has one tokenizer. \
                 Give each configuration its own index."
            ));
        }
        columns.extend(document);
    }
    let configuration = read_in.ok_or_else(|| format!("{index_type} index has no key."))?;
    let mut seen = alloc::collections::BTreeSet::new();
    columns.retain(|column| seen.insert(column.clone()));
    Ok((configuration, columns))
}

/// The index of `schema` that `name` names, when an FTS5 table stands for it.
pub(crate) fn full_text_index_named<'db, DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    schema: &'db DB,
) -> Result<Option<&'db DB::Index>, Error> {
    let Some(index) = index_named(name, schema) else { return Ok(None) };
    let method = index.access_method();
    if !matches!(method, Some(IndexType::GIN | IndexType::GiST)) {
        return Ok(None);
    }
    let keys = index.keys(schema)?.map(|key| key.expression());
    Ok(fts_index_columns(method, keys, schema).is_ok().then_some(index))
}

/// Drops of the triggers and tables standing for the full-text index `name`
/// names in `schema`, which still holds it. `None` for any other index.
/// `emitted` is the name SQLite would know the index itself by.
pub(crate) fn full_text_index_drops<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    emitted: &ObjectName,
    schema: &DB,
) -> Result<Option<Vec<Statement>>, Error> {
    let Some(index) = full_text_index_named(name, schema)? else { return Ok(None) };
    let Some(index_name) = index.name() else { return Ok(None) };
    let table = index.table(schema);
    let beside_index = |object: &str| beside_index(object, emitted, table.is_temporary());
    let fts_name = fts_table_name(index_name);
    let triggers = [TriggerEvent::Insert, TriggerEvent::Delete, TriggerEvent::Update(Vec::new())]
        .map(|event| {
            Statement::DropTrigger(DropTrigger {
                if_exists: false,
                trigger_name: beside_index(&sync_trigger_name(&fts_name, &event)),
                table_name: None,
                option: None,
            })
        });
    let keys_table = match FtsKey::of(table, schema, index_name)? {
        FtsKey::Rowid(_) => None,
        FtsKey::Mapped { keys_table, .. } => Some(keys_table),
    };
    let tables = core::iter::once(fts_name)
        .chain(keys_table)
        .map(|table| ast_builder::drop_object(ObjectType::Table, beside_index(&table), false));
    Ok(Some(triggers.into_iter().chain(tables).collect()))
}

/// The database the FTS5 objects of the index `index_name` on `table` are named
/// in by a statement written against `schema`, `None` where the bare name
/// reaches them. An index of a temporary table may share the name of a
/// permanent one.
pub(crate) fn fts_database<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    index_name: &str,
    schema: &DB,
) -> Option<&'static str> {
    if table.is_temporary() {
        return Some("temp");
    }
    index_named(&plain_name(index_name), schema)
        .is_some_and(|namesake| namesake.table(schema).is_temporary())
        .then_some("main")
}

/// `name`, qualified with `database` where there is one.
pub(crate) fn in_database(database: Option<&str>, name: &str) -> ObjectName {
    let mut qualified = plain_name(name);
    if let Some(database) = database {
        qualified.0.insert(0, ObjectNamePart::Identifier(Ident::new(database)));
    }
    qualified
}

/// How the rows of the FTS5 index over a table are tied to the table's rows.
pub(crate) enum FtsKey<'db> {
    /// A primary key of one integer column, which serves as the FTS5 rowid.
    Rowid(&'db str),
    /// Any other primary key, which the keys table pairs with the integer the
    /// FTS5 rows carry. The table's own rowid cannot serve, since `VACUUM` may
    /// renumber it when the table has no `INTEGER PRIMARY KEY`.
    Mapped {
        /// The keys table.
        keys_table: String,
        /// The database [`fts_database`] names for it.
        database: Option<&'static str>,
        /// The primary key columns.
        columns: Vec<&'db str>,
    },
}

/// The keys table's integer key, the FTS5 rowid, as
/// [`generated_key_column`] names it.
const KEYS_ID: &str = "id";

/// The keys table's column holding the key column `column`, prefixed so no
/// key column can take [`KEYS_ID`].
fn keys_column(column: &str) -> String {
    format!("key_{column}")
}

impl<'db> FtsKey<'db> {
    /// The key of `table` for its full-text index `index_name`.
    ///
    /// # Errors
    ///
    /// Refuses a table without a primary key, which leaves nothing to tie the
    /// FTS5 rows to.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        table: &'db <DB as DatabaseLike>::Table,
        schema: &'db DB,
        index_name: &str,
    ) -> Result<Self, Error> {
        let key: Vec<_> = table.primary_key_columns(schema)?.collect();
        match *key.as_slice() {
            [] => {
                Err(Error::forward_refusal(format!(
                    "A full-text index on '{table}' cannot be translated, because FTS5 ties its \
                     rows to the table's through the primary key and '{table}' has none. Declare \
                     a primary key.",
                    table = table.table_name(),
                )))
            }
            [column]
                if is_rowid_type(crate::impls::type_kind::column_type(column, schema), schema) =>
            {
                Ok(Self::Rowid(column.column_name()))
            }
            _ => {
                Ok(Self::Mapped {
                    keys_table: fts_keys_table_name(index_name),
                    database: None,
                    columns: key.iter().map(|&column| column.column_name()).collect(),
                })
            }
        }
    }

    /// The condition that the row `key_reference` names a key column of is
    /// among the rows `matching` answers the FTS5 rowids of, `reading`
    /// wrapping the query that reads the index.
    pub(crate) fn matched_by(
        &self,
        key_reference: impl Fn(&str) -> Expr,
        matching: Query,
        reading: impl FnOnce(Query) -> Query,
    ) -> Expr {
        let in_query = |expr: Expr, query: Query| {
            Expr::In {
                expr: Box::new(expr),
                target: InTarget::Subquery(Box::new(query)),
                negated: false,
                global: false,
            }
        };
        match self {
            Self::Rowid(column) => in_query(key_reference(column), reading(matching)),
            Self::Mapped { keys_table, database, columns } => {
                let keys = make_query(
                    None,
                    SetExpr::Select(Box::new(make_simple_select(
                        ast_builder::select_items(
                            columns
                                .iter()
                                .map(|column| Expr::Identifier(quoted_ident(&keys_column(column))))
                                .collect(),
                        ),
                        from_relation(plain_table_factor(in_database(*database, keys_table))),
                        Some(in_query(qualified(&quoted_ident(keys_table), KEYS_ID), matching)),
                    ))),
                );
                let key = match columns.as_slice() {
                    [column] => key_reference(column),
                    _ => Expr::Tuple(columns.iter().map(|column| key_reference(column)).collect()),
                };
                in_query(key, reading(keys))
            }
        }
    }

    /// The key, its keys table named in `within`.
    pub(crate) fn within(mut self, within: Option<&'static str>) -> Self {
        if let Self::Mapped { database, .. } = &mut self {
            *database = within;
        }
        self
    }

    /// The FTS5 rowid of the row `row` names, `NEW`, `OLD` or the indexed
    /// table itself.
    fn rowid_of(&self, row: &Ident) -> Expr {
        match self {
            Self::Rowid(column) => qualified(row, column),
            Self::Mapped { keys_table, database, .. } => {
                Expr::Subquery(Box::new(single_expr_query(
                    qualified(&quoted_ident(keys_table), KEYS_ID),
                    from_relation(plain_table_factor(in_database(*database, keys_table))),
                    self.key_of(row),
                )))
            }
        }
    }

    /// `<keys>.key_<column> = <row>.<column>` for every key column, the keys
    /// table row of the row `row` names. `None` when the key is the rowid.
    fn key_of(&self, row: &Ident) -> Option<Expr> {
        let Self::Mapped { keys_table, columns, .. } = self else { return None };
        let keys_table = quoted_ident(keys_table);
        columns
            .iter()
            .map(|column| {
                Expr::BinaryOp {
                    left: Box::new(qualified(&keys_table, &keys_column(column))),
                    op: BinaryOperator::Eq,
                    right: Box::new(qualified(row, column)),
                }
            })
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                }
            })
    }

    /// `INSERT INTO <keys> (key_<column>, ...) <source>`, recording the keys
    /// of the rows `source` selects the key columns of. `None` when the key is
    /// the rowid.
    fn record(&self, source: impl FnOnce(&[&str]) -> Query) -> Option<Statement> {
        let Self::Mapped { keys_table, database, columns } = self else { return None };
        Some(ast_builder::insert(
            in_database(*database, keys_table),
            columns.iter().map(|column| plain_name(&keys_column(column))).collect(),
            source(columns),
        ))
    }

    /// `DELETE FROM <keys>` the keys table row of the row `row` names. `None`
    /// when the key is the rowid.
    fn forget(&self, row: &Ident) -> Option<Statement> {
        let Self::Mapped { keys_table, database, .. } = self else { return None };
        Some(ast_builder::delete(in_database(*database, keys_table), self.key_of(row)))
    }

    /// `CREATE TABLE <keys> (id INTEGER PRIMARY KEY, key_<column> ANY NOT NULL,
    /// ..., UNIQUE (key_<column>, ...)) STRICT`. `None` when the key is the
    /// rowid.
    fn create_keys_table(&self) -> Option<Statement> {
        let Self::Mapped { keys_table, database, columns } = self else { return None };
        let keys_columns: Vec<String> = columns.iter().map(|column| keys_column(column)).collect();
        let any = DataType::Custom(
            ObjectName(vec![ObjectNamePart::Identifier(Ident::new("ANY"))]),
            Vec::new(),
        );
        let mut table = ast_builder::blank_create_table(in_database(*database, keys_table));
        table.temporary = *database == Some("temp");
        table.columns = core::iter::once(generated_key_column())
            .chain(
                keys_columns.iter().map(|column| generated_table_column(column, any.clone(), true)),
            )
            .collect();
        table.constraints = vec![TableConstraint::Unique(UniqueConstraint {
            name: None,
            index_name: None,
            index_type_display: KeyOrIndexDisplay::None,
            index_type: None,
            columns: keys_columns
                .iter()
                .map(|column| {
                    IndexColumn {
                        column: OrderByExpr {
                            expr: Expr::Identifier(quoted_ident(column)),
                            options: OrderByOptions::default(),
                            with_fill: None,
                        },
                        operator_class: None,
                    }
                })
                .collect(),
            include: Vec::new(),
            index_options: Vec::new(),
            characteristics: None,
            nulls_distinct: NullsDistinctOption::None,
            on_conflict: None,
        })];
        table.sqlite_table_options.options = vec![SqliteTableOption::Strict];
        Some(Statement::CreateTable(table))
    }
}

/// True when every value of `data_type` is an integer, which a single key
/// column needs to be the FTS5 rowid.
fn is_rowid_type<DB: sql_traits::traits::DatabaseLike>(
    data_type: &DB::DataType,
    schema: &DB,
) -> bool {
    matches!(TypeKind::of(data_type, schema), TypeKind::Integer(_) | TypeKind::Serial(_))
}

fn plain_name(value: &str) -> ObjectName {
    ObjectName(vec![ObjectNamePart::Identifier(quoted_ident(value))])
}

fn qualified(row: &Ident, column: &str) -> Expr {
    Expr::CompoundIdentifier(vec![row.clone(), quoted_ident(column)])
}

/// What an FTS5 table over `columns` indexes of each, as `read` names it.
fn indexed_texts(columns: &[String], read: impl Fn(&str) -> Expr) -> impl Iterator<Item = Expr> {
    let end = marks_column_ends(columns).then(|| format!(" {COLUMN_END}"));
    columns.iter().map(move |column| {
        match &end {
            Some(end) => concat(read(column), string_literal(end)),
            None => read(column),
        }
    })
}

/// Generate the FTS5 virtual table statement.
///
/// A rowid key reads the indexed text from the table in external content mode
/// (`content=<table>`), and a mapped key keeps no text at all (`content=''`).
/// Neither stores a second copy of the text, and so the sync triggers remove
/// a row with the FTS5 `'delete'` command, which takes the indexed values.
fn create_fts5_virtual_table(
    name: ObjectName,
    content_table: &str,
    key: &FtsKey<'_>,
    (configuration, columns): (Configuration, &[String]),
) -> Statement {
    let content = match key {
        FtsKey::Rowid(column) => {
            vec![format!("content={content_table}"), format!("content_rowid={column}")]
        }
        FtsKey::Mapped { .. } => vec!["content=''".to_string()],
    };
    let module_args = columns
        .iter()
        .map(|column| quoted_ident(column).to_string())
        .chain(content)
        .chain([format!("tokenize='{}'", configuration.tokenizer())])
        .map(|value| VirtualTableModuleArgument { value, span: Span::empty() })
        .collect();

    Statement::CreateVirtualTable {
        name,
        if_not_exists: false,
        module_name: Ident::new("fts5"),
        module_args,
    }
}

/// Generate the FTS5 sync triggers.
///
/// A row leaves the index through the FTS5 `'delete'` command, which the
/// index needs since it keeps no copy of the text it would otherwise read the
/// old values from. A mapped key also writes and deletes the row's keys table
/// row, before the FTS5 row is written and after it is deleted.
///
/// The UPDATE trigger removes the old row before it adds the new one, so a
/// word the old and new text share stays.
fn create_fts5_triggers(
    trigger_table: &ObjectName,
    (database, fts_name): (Option<&str>, &str),
    key: &FtsKey<'_>,
    columns: &[String],
) -> Vec<Statement> {
    let new = Ident::new("new");
    let old = Ident::new("old");
    let fts_table = in_database(database, fts_name);
    let target_columns = || {
        core::iter::once(plain_name("rowid")).chain(columns.iter().map(|column| plain_name(column)))
    };
    let insert_new = || {
        let values = core::iter::once(key.rowid_of(&new))
            .chain(indexed_texts(columns, |column| qualified(&new, column)))
            .collect();
        let insert = ast_builder::insert(
            fts_table.clone(),
            target_columns().collect(),
            ast_builder::values(vec![values]),
        );
        key.record(|key_columns| {
            ast_builder::values(vec![
                key_columns.iter().map(|column| qualified(&new, column)).collect(),
            ])
        })
        .into_iter()
        .chain([insert])
        .collect::<Vec<_>>()
    };
    let delete_old = || {
        let values = [string_literal("delete"), key.rowid_of(&old)]
            .into_iter()
            .chain(indexed_texts(columns, |column| qualified(&old, column)))
            .collect();
        let delete = ast_builder::insert(
            fts_table.clone(),
            core::iter::once(plain_name(fts_name)).chain(target_columns()).collect(),
            ast_builder::values(vec![values]),
        );
        core::iter::once(delete).chain(key.forget(&old)).collect::<Vec<_>>()
    };
    let trigger = |event: TriggerEvent, statements: Vec<Statement>| {
        ast_builder::trigger(
            in_database(database, &sync_trigger_name(fts_name, &event)),
            trigger_table.clone(),
            TriggerPeriod::After,
            event,
            false,
            None,
            statements,
        )
    };

    vec![
        trigger(TriggerEvent::Insert, insert_new()),
        trigger(TriggerEvent::Delete, delete_old()),
        trigger(TriggerEvent::Update(Vec::new()), [delete_old(), insert_new()].concat()),
    ]
}

/// Generate all FTS5 statements of the full-text index `index_name`: the keys
/// table of a mapped key, the virtual table, the sync triggers and the
/// backfill of the rows already present.
fn create_fts5_statements<DB: sql_traits::traits::DatabaseLike>(
    index_name: &str,
    table_name: &ObjectName,
    (configuration, columns): (Configuration, &[String]),
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Vec<Statement>, Error> {
    let base_name = table_name
        .0
        .last()
        .and_then(|p| p.as_ident())
        .map_or_else(|| "unknown".to_string(), |i| i.value.clone());

    // A temporary table created later must not take the name over.
    let written = options.written_schema().unwrap_or(schema);
    let reached = resolve_translation_table(written, table_name)?.map(stored_table_name);
    let table = match &reached {
        Some(name) => resolve_stored_table(schema, name)?,
        None => None,
    }
    .ok_or_else(|| {
        Error::forward_refusal(format!(
            "Could not find table '{base_name}' in schema for FTS5 index creation"
        ))
    })?;
    let database = fts_database(table, index_name, written);
    let key = FtsKey::of(table, schema, index_name)?.within(database);
    let fts_name = fts_table_name(index_name);
    if super::overlay::is_overlaid(table, options) {
        return Err(super::overlay::refusal(
            table.table_name(),
            "its full-text index would miss the rows the overlay holds",
        ));
    }
    let trigger_table_name = resolve_trigger_table_name(&base_name, table, schema, options)?;

    // The table's own name, qualified where a temporary one shadows it.
    let mut storage = normalize_declared_relation_name_for_sqlite(
        schema,
        &plain_name(table.table_name()),
        table.is_temporary(),
    )?;
    storage.0.pop();
    storage.0.push(ObjectNamePart::Identifier(quoted_ident(&trigger_table_name)));
    let fts_table = in_database(database, &fts_name);

    let mut statements: Vec<Statement> = key.create_keys_table().into_iter().collect();
    statements.push(create_fts5_virtual_table(
        fts_table.clone(),
        &trigger_table_name,
        &key,
        (configuration, columns),
    ));
    statements.extend(create_fts5_triggers(&storage, (database, &fts_name), &key, columns));

    let from_table = |projection: Vec<Expr>| {
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                ast_builder::select_items(projection),
                from_relation(plain_table_factor(storage.clone())),
                None,
            ))),
        )
    };
    statements.extend(key.record(|key_columns| {
        from_table(
            key_columns.iter().map(|column| Expr::Identifier(quoted_ident(column))).collect(),
        )
    }));
    let rowid = match &key {
        FtsKey::Rowid(column) => Expr::Identifier(quoted_ident(column)),
        FtsKey::Mapped { .. } => key.rowid_of(&quoted_ident(&trigger_table_name)),
    };
    let projection = core::iter::once(rowid)
        .chain(indexed_texts(columns, |column| Expr::Identifier(quoted_ident(column))))
        .collect();
    let target_columns = core::iter::once(plain_name("rowid"))
        .chain(columns.iter().map(|column| plain_name(column)))
        .collect();
    statements.push(ast_builder::insert(fts_table, target_columns, from_table(projection)));

    Ok(statements)
}

/// Inspects a GiST `CreateIndex` and, if every indexed column resolves to a
/// `geometry` or `geography` data type in `schema`, returns
/// `SELECT CreateSpatialIndex('tbl','col')` statements (one per column) for
/// SQLiteGIS to execute at runtime. Returns `Ok(None)` when no indexed column
/// is spatial so the caller can fall through to the FTS5 / error path.
///
/// Errors when:
/// - the GiST has a `WHERE` predicate (SQLiteGIS's `CreateSpatialIndex` doesn't
///   honor partial indexes).
/// - the GiST mixes spatial and non-spatial columns (silently dropping the
///   non-spatial side would change query semantics).
fn try_spatial_index_routing<DB: sql_traits::traits::DatabaseLike>(
    create_index: &CreateIndex,
    sqlite_table_name: &ObjectName,
    schema: &DB,
) -> Result<Option<Vec<Statement>>, Error> {
    let Some(spatial_columns) = postgis::classify_gist_spatial_columns(create_index, schema)?
    else {
        return Ok(None);
    };

    let table_name = last_ident_value_or_display(sqlite_table_name);
    let statements = spatial_columns
        .into_iter()
        .map(|column| {
            Statement::Query(Box::new(single_expr_query(
                simple_function_expr(
                    "CreateSpatialIndex",
                    vec![string_literal(&table_name), string_literal(&column)],
                    None,
                ),
                Vec::new(),
                None,
            )))
        })
        .collect();
    Ok(Some(statements))
}

/// One CREATE INDEX column, settled on the comparison key when it is an
/// interval, since the key's byte order is PostgreSQL's interval order.
fn translate_index_column<DB: sql_traits::traits::DatabaseLike>(
    column: &IndexColumn,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<IndexColumn, crate::errors::Error> {
    use crate::traits::translator::TranslatorWithContext;
    let mut translated = IndexColumn {
        column: column.column.translate_with_warnings(schema, options, emit)?,
        operator_class: None,
    };
    if crate::impls::expression_type::is_interval_typed(&column.column.expr, schema, options) {
        translated.column.expr =
            crate::impls::interval::keys::key_expr(&translated.column.expr, options)?;
    }
    Ok(translated)
}

/// Reports the PostgreSQL-only clauses the regular index path drops.
///
/// Each one is result-neutral, so the index still enforces what it enforced,
/// but D2 puts a result-neutral drop in the warn bucket rather than the silent
/// one. Only the clauses a `PostgreSqlDialect` parse can deliver are here:
/// `index_options` and `alter_options` belong to other dialects and never
/// arrive populated.
fn report_dropped_index_clauses(
    index: &CreateIndex,
    name: &ObjectName,
    emit: crate::warnings::WarningSink<'_>,
) {
    let location = || {
        crate::warnings::DowngradeLocation::Object(crate::warnings::DeclaredObject::Index {
            table: last_ident_value_or_display(&index.table_name),
            name: last_ident_value_or_display(name),
        })
    };
    if !index.include.is_empty() {
        let included = index.include.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        let key = index.columns.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        emit(crate::warnings::TranslationWarning::LossyDowngrade {
            construct: "index INCLUDE".to_string(),
            from: format!("({key}) INCLUDE ({included})"),
            to: format!("({key})"),
            location: location(),
            reason: "SQLite has no covering index, so a query PostgreSQL answers from the index \
                     alone, an index-only scan, visits the table here instead. An INCLUDE \
                     column is payload rather than key, so nothing about which rows the index \
                     accepts changes."
                .to_string(),
        });
    }

    if let Some(method) = &index.using {
        emit(crate::warnings::TranslationWarning::LossyDowngrade {
            construct: "index method".to_string(),
            from: format!("USING {method}"),
            to: "a SQLite b-tree index".to_string(),
            location: location(),
            reason: "SQLite builds one kind of index, so the emitted one serves whatever a \
                     b-tree serves. For hash and BRIN that loses nothing, since a b-tree \
                     answers equality and ranges alike, but a method chosen for a query shape \
                     a b-tree cannot serve no longer serves it."
                .to_string(),
        });
    }

    if index.concurrently {
        emit(crate::warnings::TranslationWarning::LossyDrop {
            construct: "CREATE INDEX CONCURRENTLY".to_string(),
            reason: "SQLite builds an index while holding a write lock and has no concurrent \
                     form. The resulting index is identical, so only the lock the build takes \
                     differs."
                .to_string(),
        });
    }

    if !index.with.is_empty() {
        let parameters = index.with.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
        emit(crate::warnings::TranslationWarning::LossyDrop {
            construct: "index storage parameters".to_string(),
            reason: format!(
                "SQLite has no storage parameters, so WITH ({parameters}) is dropped. These \
                 tune how PostgreSQL lays the index out on disk and say nothing about what it \
                 answers."
            ),
        });
    }

    // A class changes a UNIQUE index's rows only under a collation
    // `Expr::Collate` refuses.
    for column in &index.columns {
        if let Some(operator_class) = &column.operator_class {
            emit(crate::warnings::TranslationWarning::LossyDowngrade {
                construct: "index operator class".to_string(),
                from: format!("{} {operator_class}", column.column),
                to: column.column.to_string(),
                location: location(),
                reason: "SQLite has no operator classes, so the index serves fewer queries than \
                         the PostgreSQL one, notably the pattern matches a text pattern class \
                         exists for."
                    .to_string(),
            });
        }
    }
}

/// Translates a GIN or GiST full-text `index` into FTS5.
///
/// The FTS5 index holds every row, so a partial index's predicate is reported
/// as dropped.
fn translate_full_text_index<DB: sql_traits::traits::DatabaseLike>(
    index: &CreateIndex,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, Error> {
    let keys = index.columns.iter().map(|key| &key.column.expr);
    let (configuration, columns) =
        fts_index_columns(index.using.as_ref(), keys, schema).map_err(Error::forward_refusal)?;
    let name = index.name.as_ref().ok_or_else(|| {
        Error::forward_refusal(format!(
            "The full-text index on {} has no name to give its FTS5 table. Name the index.",
            index.table_name
        ))
    })?;
    let name = last_ident_value_or_display(name);
    let statements = create_fts5_statements(
        &name,
        &index.table_name,
        (configuration, &columns),
        schema,
        options,
    )?;
    if let Some(predicate) = &index.predicate {
        emit(crate::warnings::TranslationWarning::LossyDrop {
            construct: "partial full-text index predicate".to_string(),
            reason: format!(
                "The FTS5 index indexes every row, those outside WHERE {predicate} included. \
                 PostgreSQL's predicate only decides which rows its index stores, and `@@` \
                 matches every row either way, so only the size of the index differs."
            ),
        });
    }
    Ok(statements)
}

/// The SQLite table storing the rows of the table `name` names, which SQLite
/// calls `sqlite_name`.
fn indexed_storage<DB: sql_traits::traits::DatabaseLike>(
    name: &ObjectName,
    sqlite_name: ObjectName,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<ObjectName, Error> {
    Ok(match resolve_translation_table(schema, name)? {
        Some(table) if super::overlay::is_overlaid(table, options) => {
            append_suffix(&sqlite_name, &super::overlay::storage_suffix(table, schema, options)?)
        }
        _ if names_table_with_backing(schema, name, options)? => {
            append_suffix(&sqlite_name, options.get_rls_table_suffix())
        }
        _ => sqlite_name,
    })
}

impl crate::traits::translator::TranslatorWithContext for CreateIndex {
    type SQLiteEntry = Vec<Statement>;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        // An index expression and a partial index predicate name the indexed
        // table's own columns as they stand when the index is written.
        let written = options.written_schema().unwrap_or(schema);
        let indexed_source = resolve_translation_table(written, &self.table_name)?;
        let index_scope = crate::options::table_column_scope(indexed_source, written);
        let scoped = index_scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options);
        let sqlite_table_name =
            normalize_schema_qualified_object_name_for_sqlite(schema, &self.table_name)?;

        // PostGIS GiST on geometry/geography -> SQLiteGIS's CreateSpatialIndex.
        // Routed before the FTS5 path so spatial columns don't fall into the
        // tsvector-only analyzer below.
        if options.is_sqlitegis_enabled()
            && matches!(self.using, Some(IndexType::GiST))
            && let Some(spatial_stmts) =
                try_spatial_index_routing(self, &sqlite_table_name, schema)?
        {
            return Ok(spatial_stmts);
        }

        if matches!(self.using, Some(IndexType::GIN | IndexType::GiST)) {
            return translate_full_text_index(self, schema, options, emit);
        }

        // `Pg2Sqlite` names every index whose PostgreSQL name it can predict.
        let Some(name) = &self.name else {
            return Err(Error::forward_refusal(format!(
                "{self} cannot be translated without a name, because the name PostgreSQL gives \
                 this index cannot be predicted. Name the index."
            )));
        };
        report_dropped_index_clauses(self, name, emit);
        let backing_table = indexed_storage(&self.table_name, sqlite_table_name, schema, options)?;
        let definition_options = options.without_subqueries();
        let options = &definition_options;
        let mut columns = self
            .columns
            .iter()
            .map(|column| translate_index_column(column, schema, options, emit))
            .collect::<Result<Vec<_>, _>>()?;
        let mut predicate = self
            .predicate
            .as_ref()
            .map(|predicate| predicate.translate_with_warnings(schema, options, emit))
            .transpose()?;
        reject_runtime_role(&columns, &format_args!("The expression of index {name}"), options)?;
        reject_runtime_role(&predicate, &format_args!("The predicate of index {name}"), options)?;
        unqualify_own_columns(&mut columns, &self.table_name);
        unqualify_own_columns(&mut predicate, &self.table_name);

        // A column the acting role cannot read arrives NULL in every row the
        // server delivers, so a key where those NULLs collide would refuse the
        // second such row, unless its last part keeps that row apart.
        let withheld = super::withheld::Withheld::of_named(&self.table_name, schema, options)?;
        let unbound = |nulls_collide| {
            let keys = self.columns.iter().map(|key| &key.column.expr);
            Marker::of_key(keys, self.predicate.as_ref(), nulls_collide, &withheld, options)
        };
        let companion = if self.unique && self.nulls_distinct == Some(false) {
            companion_index(
                &last_ident_value_or_display(name),
                &backing_table,
                &columns,
                unbound(true).as_ref(),
                indexed_source,
                schema,
                predicate.clone(),
                self.if_not_exists,
            )?
        } else {
            None
        };
        if self.unique
            && let Some(end) = unbound(false)
        {
            columns.push(index_column(Expr::Identifier(end.ident())));
        }

        // Regular index - translate normally, explicitly dropping PG-only
        // fields (only, using, concurrently, include, nulls_distinct, with,
        // index_options, alter_options) that are not valid in SQLite.
        let mut statements = vec![Statement::CreateIndex(CreateIndex {
            name: Some(sqlite_unqualified_object_name(name)),
            only: false,
            table_name: backing_table,
            using: None,
            columns,
            unique: self.unique,
            concurrently: false,
            r#async: false,
            if_not_exists: self.if_not_exists,
            include: vec![],
            nulls_distinct: None,
            with: vec![],
            predicate,
            index_options: vec![],
            alter_options: vec![],
        })];
        statements.extend(companion);
        for statement in &mut statements {
            if let Statement::CreateIndex(index) = statement
                && index.table_name.0.len() > 1
                && let Some(name) = &mut index.name
            {
                name.0.insert(0, index.table_name.0[0].clone());
            }
        }
        Ok(statements)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{ast::Statement, dialect::PostgreSqlDialect, parser::Parser};

    use crate::prelude::{Pg2SqliteOptions, Translator};

    fn parse_create_index(sql: &str) -> sqlparser::ast::CreateIndex {
        let stmt =
            Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse").remove(0);
        let Statement::CreateIndex(create_index) = stmt else {
            panic!("expected create index");
        };
        create_index
    }

    #[test]
    fn fts_generation_handles_quoted_table_identifiers() {
        let schema_sql =
            r#"CREATE TABLE "Order Items" ("id" INTEGER PRIMARY KEY, "body text" TEXT);"#;
        let schema = ParserDB::from_statements(
            Parser::parse_sql(&PostgreSqlDialect {}, schema_sql).expect("schema SQL should parse"),
            "test".to_string(),
        )
        .expect("schema should build");

        let index = parse_create_index(
            r#"CREATE INDEX order_body_fts ON "Order Items" USING GIN (to_tsvector("body text"))"#,
        );
        let translated =
            index.translate(&schema, &Pg2SqliteOptions::default()).expect("index should translate");

        assert!(
            translated.iter().any(|stmt| stmt.to_string().contains("CREATE TRIGGER")),
            "expected generated FTS synchronization triggers"
        );
    }
}
