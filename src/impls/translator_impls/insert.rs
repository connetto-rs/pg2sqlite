//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `Insert` type.

use pg2sqlite_runtime::write_guard::{permission_denied, sequence_permission_denied};
use sql_traits::{
    structs::{ColumnScope, IdentifierCase, QueryOutput},
    traits::{ColumnLike, DatabaseLike, IndexLike, TableIndexLike, TableLike, UniqueIndexLike},
};
use sqlparser::ast::{
    AssignmentTarget, Expr, Ident, Insert, ObjectName, Query, SelectItem, SetExpr, TableObject,
    TableWithJoins,
};

use super::helpers::Forward;
use crate::impls::{
    object_name::{
        COLUMN_LOOKUP_CASE, declared_column_ident, last_ident, last_ident_value_or_display,
        normalize_schema_qualified_object_name_for_sqlite, quoted_ident, resolve_translation_table,
    },
    privileges::{RoleTable, columns_read},
    role_set::{Refusals, RoleSet, refusing_limit},
    shared_helpers::{
        ColumnReferences, ColumnRewrites, carries_default_keyword, declares_always_identity,
        extract_columns_from_expr, is_default_keyword, is_generated_expression_column,
        reject_generated_key_assignment, substituted_assignment_default,
        translate_conflict_predicate, translate_on_conflict_do_update, without_generated_defaults,
    },
    translator_impls::{
        create_trigger::maintained_value,
        rls,
        unbound_rows::{Marker, markers},
        withheld::Withheld,
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
type ParserTable<DB> = <DB as DatabaseLike>::Table;

struct ResolvedInsertTarget<'schema, DB: sql_traits::traits::DatabaseLike> {
    table: Option<&'schema ParserTable<DB>>,
    error: Option<crate::errors::Error>,
}

impl<'schema, DB: sql_traits::traits::DatabaseLike> ResolvedInsertTarget<'schema, DB> {
    fn new(table: &TableObject, schema: &'schema DB) -> Self {
        let TableObject::TableName(name) = table else {
            return Self { table: None, error: None };
        };
        match resolve_translation_table(schema, name) {
            Ok(table) => Self { table, error: None },
            Err(error) => Self { table: None, error: Some(error) },
        }
    }

    fn optional(&self) -> Option<&'schema ParserTable<DB>> {
        self.table
    }

    fn required(
        &mut self,
        missing: impl FnOnce() -> crate::errors::Error,
    ) -> Result<&'schema ParserTable<DB>, crate::errors::Error> {
        if let Some(error) = self.error.take() {
            return Err(error);
        }
        self.table.ok_or_else(missing)
    }
}

/// The relation `insert` writes under the name it gives it, as the query a
/// scope over its columns is built from.
pub(crate) fn insert_relation_query(insert: &Insert, name: &ObjectName) -> Query {
    let relation = crate::impls::query_builder::aliased_table_factor(
        name.clone(),
        insert.table_alias.as_ref().map(|alias| alias.alias.clone()),
    );
    crate::impls::shared_helpers::relations_scope_query(vec![TableWithJoins {
        relation,
        joins: vec![],
    }])
}

/// Builds the relation whose columns an insert target alias names.
fn insert_target_scope_query<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    schema: &DB,
) -> Result<Option<Query>, crate::errors::Error> {
    if let TableObject::TableName(name) = &insert.table
        && last_ident(name).is_some()
        && resolve_translation_table(schema, name)?.is_some()
    {
        return Ok(Some(insert_relation_query(insert, name)));
    }
    Ok(None)
}

/// Refuses the `INSERT` clauses the parser reads that belong to neither
/// PostgreSQL nor SQLite.
fn refuse_foreign_spellings(insert: &Insert) -> Result<(), crate::errors::Error> {
    // Databricks SQL the parser reads in every dialect. Translating it would
    // silently turn name-matched columns into positional ones.
    if insert.by_name {
        return Err(crate::errors::Error::forward_refusal(
            "BY NAME is Databricks SQL, and neither PostgreSQL nor SQLite parses the clause. \
             List the target columns and match the source to them by position.",
        ));
    }

    // Hive and Databricks. PostgreSQL answers a syntax error at `OVERWRITE`,
    // and carrying the flag would emit it into SQLite too.
    if insert.overwrite {
        return Err(crate::errors::Error::forward_refusal(
            "INSERT OVERWRITE is Hive and Databricks SQL, and neither PostgreSQL nor SQLite \
             parses it. Truncate the table and insert, or stage into a new table and swap.",
        ));
    }

    // MySQL and Hive spelling. PostgreSQL answers a syntax error at the
    // keyword, so refusing here beats emitting SQL neither engine runs.
    if insert.has_table_keyword {
        return Err(crate::errors::Error::forward_refusal(
            "INSERT INTO TABLE is MySQL and Hive SQL; PostgreSQL and SQLite both write \
             INSERT INTO <table> without the keyword.",
        ));
    }
    Ok(())
}

impl crate::traits::translator::TranslatorWithContext for Insert {
    type SQLiteEntry = Insert;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        refuse_foreign_spellings(self)?;

        // A write to an automatically updatable view is PostgreSQL's write to
        // the relation the view reads.
        if let Some(landed) = super::view_writes::land_insert(self, schema, options)? {
            return landed.translate_with_warnings(schema, options, emit);
        }

        // Replace DEFAULT with the column's declared default BEFORE translating
        // the source, for two reasons. The substituted expression is PostgreSQL
        // SQL and gets translated by the same path as a written-out value
        // rather than needing its own call. And once no INSERT can carry the
        // keyword any further, `translate_values_rows` can refuse a DEFAULT
        // reaching it from anywhere else, which is the only other place the
        // parser accepts one.
        // The statement's target is the relation an unqualified column names,
        // and a query inside the statement attaches its own scope over this
        // one, so an outer reference still resolves.
        let target_query = insert_target_scope_query(self, schema)?;
        let written = options.written_schema().unwrap_or(schema);
        let target_scope = match target_query.as_ref() {
            Some(query) => Some(crate::options::query_column_scope(query, written)?),
            None => None,
        };
        let scoped = target_scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options);
        reject_explicit_identity_values(self, schema)?;
        let mut prepared = self.clone();
        name_implied_columns(&mut prepared, schema, options)?;
        drop_generated_defaults(&mut prepared, schema)?;
        draw_owner_defaults(&mut prepared, schema, options)?;
        substitute_default_values(&mut prepared, schema, options, emit)?;
        assign_insert_values(&mut prepared, schema, options)?;

        // A helper the source calls whose body reads the written table is
        // written in place, so SQLite copies the source before writing a row.
        let written = match &prepared.table {
            TableObject::TableName(name) => {
                Some(crate::impls::emitted_namespace::key(
                    &normalize_schema_qualified_object_name_for_sqlite(schema, name)?,
                ))
            }
            TableObject::TableFunction(_) | TableObject::TableQuery(_) => None,
        };
        let writing = options.with_inserting_into(written.as_slice());
        let source_options = &writing;
        let source = prepared
            .source
            .as_ref()
            .map(|q| q.translate_with_warnings(schema, source_options, emit))
            .transpose()?
            .map(Box::new);
        let mut insert = Insert { source, ..prepared };
        let (mut target, refused) =
            rewrite_rls_view_insert(self, &mut insert, schema, options, emit)?;
        if let (Some(items), Some(table)) = (&self.returning, target.optional()) {
            refuse_returned_supplied_key(items, (self, &insert), table, schema, options)?;
        }
        let returning_target = match (&insert.table, &insert.table_alias) {
            (TableObject::TableName(name), Some(alias)) => Some((&alias.alias, name)),
            _ => None,
        };

        let target_relation = target_query
            .as_ref()
            .and_then(|query| query.body.as_select())
            .and_then(|select| select.from.first())
            .map(|target| &target.relation);
        let returning = crate::impls::returning_scope::translate_target_returning::<Forward, DB>(
            &crate::impls::returning_rows::ReturningRows::insert(self),
            insert.returning.as_deref(),
            (returning_target, "INSERT"),
            schema,
            options,
            emit,
        )?;
        insert.returning = crate::impls::returning_scope::scope_returning_to_target(
            returning,
            target_relation,
            &[],
            schema,
            options.schema_is_complete(),
            "INSERT",
        )?;
        if let Some(table) = target.optional() {
            return_assigned_values(self, &mut insert, table, schema, options, emit)?;
        }

        let rewrites = target.optional().map_or_else(ColumnRewrites::default, |table| {
            ColumnRewrites::of_table(table, schema, options)
        });
        // One pass for all column-type conversions: literals and parameters.
        apply_column_type_conversions(&mut insert, target.optional(), schema, options)?;

        // An overlaid table's writes go through the view merging its overlay,
        // which SQLite refuses as an upsert target.
        if let (Some(_), Some(table)) = (&self.on, target.optional())
            && super::overlay::is_overlaid(table, options)
        {
            return Err(super::overlay::refusal(
                table.table_name(),
                "an `ON CONFLICT` write cannot target the view merging its overlay",
            ));
        }
        translate_on_insert(self, &mut insert, &mut target, &rewrites, schema, options, emit)?;

        if matches!(insert.on, Some(sqlparser::ast::OnInsert::OnConflict(_))) {
            disambiguate_upsert_source(&mut insert);
        }
        refuse_roles(&mut insert, &refused, options)?;

        // SQLite has no schemas, and a qualified name on a write inside a
        // trigger body is a parse error at CREATE TRIGGER, so the emitted
        // target carries the object part alone. This runs last because every
        // lookup above resolves the name the schema declared.
        if let TableObject::TableName(name) = &insert.table {
            insert.table = TableObject::TableName(
                normalize_schema_qualified_object_name_for_sqlite(schema, name)?,
            );
        }

        Ok(insert)
    }
}

/// Lists the columns an `INSERT` without a column list fills when its rows
/// hold fewer values than the table has columns, on the server or with the
/// markers ([`markers`]) of its backing table. PostgreSQL fills the first
/// ones in declared order and gives the rest their defaults, where SQLite
/// refuses the statement. Both widths are read in the schema the statement was
/// written against. A source whose width rests on a wildcard over a relation
/// of unknown columns is left as written.
///
/// # Errors
///
/// Returns an error when the schema cannot list the table's columns or build
/// the source's scope.
fn name_implied_columns<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if !insert.columns.is_empty() {
        return Ok(());
    }
    let Some(source) = insert.source.as_deref() else { return Ok(()) };
    let written = options.written_schema().unwrap_or(schema);
    let Some(table) = ResolvedInsertTarget::new(&insert.table, written).optional() else {
        return Ok(());
    };
    let width = match row_width(&source.body) {
        Some(width) => width,
        None => {
            match wildcard_width(source, written, options)? {
                Some(width) => width,
                None => return Ok(()),
            }
        }
    };
    let marked = match ResolvedInsertTarget::new(&insert.table, schema).optional() {
        Some(table) => !markers(table, schema, options)?.is_empty(),
        None => false,
    };
    if marked || width < table.columns(written)?.count() {
        insert.columns = table
            .columns(written)?
            .take(width)
            .map(|column| ObjectName::from(vec![declared_column_ident(column)]))
            .collect();
    }
    Ok(())
}

/// Leaves out of a `VALUES` insert each generated column every row writes
/// `DEFAULT` into, naming the columns that remain.
///
/// PostgreSQL takes only `DEFAULT` for a generated column and computes it from
/// its expression, where SQLite refuses a value written for one and leaves it
/// out of the columns an insert without a list fills. A generated column some
/// row writes a value into stays, for SQLite to refuse as PostgreSQL does. A
/// single row left with no column inserts its defaults alone.
///
/// # Errors
///
/// Returns an error when the schema cannot list the table's columns, or when
/// several rows are left with no column, which SQLite has no spelling for.
fn drop_generated_defaults<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    schema: &DB,
) -> Result<(), crate::errors::Error> {
    if !carries_default(insert) {
        return Ok(());
    }
    let TableObject::TableName(table_name) = &insert.table else { return Ok(()) };
    let Some(table) = resolve_translation_table(schema, table_name)? else { return Ok(()) };
    let Some(SetExpr::Values(values)) = insert.source.as_deref().map(|source| source.body.as_ref())
    else {
        return Ok(());
    };
    let columns: Vec<ObjectName> = if insert.columns.is_empty() {
        table
            .columns(schema)?
            .map(|column| ObjectName::from(vec![declared_column_ident(column)]))
            .collect()
    } else {
        insert.columns.clone()
    };
    let mut dropped = Vec::new();
    for (index, column) in columns.iter().enumerate() {
        if values.rows.iter().all(|row| row.content.get(index).is_some_and(is_default_keyword))
            && is_generated_expression_column(column, table, schema)?
        {
            dropped.push(index);
        }
    }
    if dropped.is_empty() {
        return Ok(());
    }

    if dropped.len() == columns.len() {
        if values.rows.len() > 1 || insert.on.is_some() {
            return Err(crate::errors::Error::forward_refusal(format!(
                "this INSERT INTO {table_name} writes DEFAULT into generated columns alone, which \
                 SQLite refuses a value for, and SQLite inserts a row of defaults only as DEFAULT \
                 VALUES, one row per statement and without an ON CONFLICT clause. Write one \
                 INSERT INTO {table_name} DEFAULT VALUES per row."
            )));
        }
        insert.columns.clear();
        insert.source = None;
        return Ok(());
    }

    let keep = |index: &usize| dropped.binary_search(index).is_err();
    insert.columns = columns
        .into_iter()
        .enumerate()
        .filter_map(|(index, column)| keep(&index).then_some(column))
        .collect();
    let Some(SetExpr::Values(values)) =
        insert.source.as_deref_mut().map(|source| source.body.as_mut())
    else {
        return Ok(());
    };
    for row in &mut values.rows {
        let mut index = 0;
        row.content.retain(|_| {
            let kept = keep(&index);
            index += 1;
            kept
        });
    }
    Ok(())
}

/// How many columns each row of `source` holds, with every wildcard counted
/// over the relations it reads, a `WITH` clause around the statement
/// included, or `None` when a wildcard reads a relation of unknown columns.
///
/// # Errors
///
/// Returns an error when the source's scope cannot be built.
fn wildcard_width<DB: sql_traits::traits::DatabaseLike>(
    source: &Query,
    written: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<usize>, crate::errors::Error> {
    let with_statement_ctes;
    let source = match (&source.with, options.cte_clause()) {
        (None, Some(with)) => {
            with_statement_ctes = Query { with: Some(with.clone()), ..source.clone() };
            &with_statement_ctes
        }
        _ => source,
    };
    let scope = ColumnScope::from_query(source, written, IdentifierCase::AsWritten)?;
    Ok(scope.scope_for_query(source).and_then(|scope| {
        let mut outputs = scope.outputs();
        let width = outputs.len();
        outputs.all(|output| matches!(output, QueryOutput::Column { .. })).then_some(width)
    }))
}

/// Resolves the target row and incoming row of a conflict update.
fn conflict_update_scope_query(insert: &Insert) -> Query {
    let TableObject::TableName(name) = &insert.table else {
        return crate::impls::shared_helpers::relations_scope_query(Vec::new());
    };
    let target = crate::impls::query_builder::aliased_table_factor(
        name.clone(),
        insert.table_alias.as_ref().map(|table_alias| table_alias.alias.clone()),
    );
    let excluded = crate::impls::query_builder::aliased_table_factor(
        name.clone(),
        Some(Ident::new("excluded")),
    );
    crate::impls::shared_helpers::relations_scope_query(
        [target, excluded]
            .into_iter()
            .map(|relation| TableWithJoins { relation, joins: Vec::new() })
            .collect(),
    )
}

/// Translates the `ON CONFLICT` clause onto `insert`, refusing every other
/// `ON` clause.
fn translate_on_insert<DB: sql_traits::traits::DatabaseLike>(
    original: &Insert,
    insert: &mut Insert,
    target: &mut ResolvedInsertTarget<'_, DB>,
    rewrites: &ColumnRewrites<DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
) -> Result<(), crate::errors::Error> {
    let Some(on_insert) = insert.on.take() else {
        return Ok(());
    };
    let sqlparser::ast::OnInsert::OnConflict(on_conflict) = on_insert else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "Unsupported ON INSERT clause: {on_insert:?}"
        )));
    };
    let conflict_target = resolve_conflict_target(
        on_conflict.conflict_target.as_ref(),
        &insert.table,
        target,
        schema,
        options,
    )?;
    let mut conflict_target =
        rewrite_conflict_interval_columns(conflict_target, target, schema, options)?;
    translate_conflict_predicate::<Forward, DB>(&mut conflict_target, schema, options, emit)?;
    match &on_conflict.action {
        sqlparser::ast::OnConflictAction::DoNothing => {
            // Unlike `INSERT OR IGNORE`, this keeps CHECK and NOT NULL errors.
            insert.on = Some(sqlparser::ast::OnInsert::OnConflict(sqlparser::ast::OnConflict {
                conflict_target,
                action: sqlparser::ast::OnConflictAction::DoNothing,
            }));
        }
        sqlparser::ast::OnConflictAction::DoUpdate(do_update) => {
            let scope_query = conflict_update_scope_query(original);
            // Resolve against the logical target's schema as written.
            let written = options.written_schema().unwrap_or(schema);
            let scope = crate::options::query_column_scope(&scope_query, written)?;
            let scoped = options.with_scope(&scope);
            let options = &scoped;
            if let Some(table) = target.optional() {
                for assignment in &do_update.assignments {
                    reject_generated_key_assignment(
                        &assignment.target,
                        &assignment.value,
                        table,
                        schema,
                    )?;
                }
            }
            // PostgreSQL writes the declared default for a DO UPDATE DEFAULT.
            let substituted = substitute_do_update_defaults(
                do_update,
                &insert.table,
                target,
                schema,
                options,
                emit,
            )?;
            let do_update = substituted.as_ref().unwrap_or(do_update);
            insert.on = Some(sqlparser::ast::OnInsert::OnConflict(sqlparser::ast::OnConflict {
                conflict_target,
                action: sqlparser::ast::OnConflictAction::DoUpdate(
                    translate_on_conflict_do_update::<Forward, DB>(
                        do_update, schema, options, rewrites, emit,
                    )?,
                ),
            }));
        }
    }
    Ok(())
}

/// Gives a bare `SELECT` source the `WHERE` clause SQLite needs to tell an
/// upsert clause apart from the tail of the select.
///
/// This is the spelling SQLite's grammar requires, not a way around it: the
/// ambiguity is in SQLite's own parser, and its documentation states that a
/// select feeding an upsert must carry a `WHERE` even when the condition is
/// trivial. Without one, `INSERT INTO t (a) SELECT a FROM u ON CONFLICT (a)
/// DO NOTHING` answers `near "DO": syntax error`. Measured on 3.46.0, a
/// source ending in `WHERE`, `GROUP BY`, `ORDER BY` or `LIMIT`, a set
/// operation, and a `VALUES` list all parse unaided, so only the bare form is
/// touched, and `WHERE true` selects every row it is added to.
fn disambiguate_upsert_source(insert: &mut Insert) {
    let Some(source) = insert.source.as_deref_mut() else { return };
    let SetExpr::Select(select) = source.body.as_mut() else { return };
    if select.selection.is_some() {
        return;
    }
    select.selection = Some(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
        value: sqlparser::ast::Value::Boolean(true),
        span: sqlparser::tokenizer::Span::empty(),
    }));
}

/// Resolves a conflict target to the form SQLite spells it, routing the
/// named form and the predicate form to their own lookups. The target ends in
/// its key's [`Marker`] when the key has one.
fn resolve_conflict_target<DB: sql_traits::traits::DatabaseLike>(
    conflict_target: Option<&sqlparser::ast::ConflictTarget>,
    table: &TableObject,
    target: &mut ResolvedInsertTarget<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<sqlparser::ast::ConflictTarget>, crate::errors::Error> {
    let mut resolved = match conflict_target {
        Some(sqlparser::ast::ConflictTarget::OnConstraint(constraint)) => {
            resolve_on_constraint(constraint, table, target, schema)?
        }
        Some(sqlparser::ast::ConflictTarget::Columns { columns, predicate: Some(predicate) }) => {
            resolve_arbiter_predicate(columns, predicate, table, target, schema, options)?
        }
        other => other.cloned(),
    };
    if let Some(sqlparser::ast::ConflictTarget::Columns { columns, predicate }) = &mut resolved
        && let Some(table) = target.optional()
    {
        let withheld = Withheld::of_table(table, schema, options)?;
        if !withheld.is_empty() {
            let keys: Vec<Expr> = columns.iter().cloned().map(Expr::Identifier).collect();
            let end = Marker::of_key(keys.iter(), predicate.as_ref(), false, &withheld, options);
            columns.extend(end.map(|end| end.ident()));
        }
    }
    Ok(resolved)
}

/// Resolves `ON CONFLICT ON CONSTRAINT <name>` to the column list SQLite
/// needs.
///
/// SQLite's conflict target is a column list, so the named form has to be
/// looked up rather than passed through, which emitted `near "ON": syntax
/// error`. Dropping the target is not an alternative: it changes which
/// conflicts the statement catches, and `DO UPDATE` with no target does not
/// parse in SQLite either.
///
/// A constraint that cannot be resolved is an error, because guessing a
/// different target would silently upsert on the wrong conflict.
fn resolve_on_constraint<DB: sql_traits::traits::DatabaseLike>(
    constraint: &sqlparser::ast::ObjectName,
    table: &TableObject,
    target: &mut ResolvedInsertTarget<'_, DB>,
    schema: &DB,
) -> Result<Option<sqlparser::ast::ConflictTarget>, crate::errors::Error> {
    let wanted = last_ident_value_or_display(constraint);
    let TableObject::TableName(table_name) = table else {
        return Err(unresolvable_constraint(&wanted, &table.to_string()));
    };
    let resolved_table =
        target.required(|| unresolvable_constraint(&wanted, &table_name.to_string()))?;

    for unique_index in resolved_table.unique_indices(schema)? {
        let columns: Vec<String> =
            unique_index.columns(schema)?.map(|column| column.column_name().to_owned()).collect();
        if columns.is_empty() {
            continue;
        }

        let declared = unique_index.name();
        let generated = postgres_constraint_name(
            resolved_table.table_name(),
            &columns,
            unique_index.is_primary_key(schema)?,
        );

        if declared.is_some_and(|name| name.eq_ignore_ascii_case(&wanted))
            || generated.eq_ignore_ascii_case(&wanted)
        {
            return Ok(Some(sqlparser::ast::ConflictTarget::Columns {
                columns: columns.into_iter().map(sqlparser::ast::Ident::new).collect(),
                predicate: None,
            }));
        }
    }

    Err(unresolvable_constraint(&wanted, &table_name.to_string()))
}

/// The conflict target's interval columns rewritten to the comparison key,
/// since the companion unique index the DDL moves the constraint onto is the
/// arbiter SQLite matches.
fn rewrite_conflict_interval_columns<DB: sql_traits::traits::DatabaseLike>(
    conflict_target: Option<sqlparser::ast::ConflictTarget>,
    target: &ResolvedInsertTarget<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<sqlparser::ast::ConflictTarget>, crate::errors::Error> {
    let Some(sqlparser::ast::ConflictTarget::Columns { columns, predicate }) = conflict_target
    else {
        return Ok(conflict_target);
    };
    let Some(table) = target.optional() else {
        return Ok(Some(sqlparser::ast::ConflictTarget::Columns { columns, predicate }));
    };
    let without = options.without_subqueries();
    let result: Result<Vec<sqlparser::ast::Ident>, crate::errors::Error> = columns
        .iter()
        .map(|column| {
            let is_interval =
                table.column(&column.value, schema, COLUMN_LOOKUP_CASE)?.is_some_and(|found| {
                    crate::impls::interval::is_interval_data_type(
                        crate::impls::type_kind::column_type(found, schema),
                        schema,
                    )
                });
            if !is_interval {
                return Ok(column.clone());
            }
            let key = crate::impls::interval::keys::key_expr(
                &sqlparser::ast::Expr::Identifier(column.clone()),
                &without,
            )?;
            Ok(sqlparser::ast::Ident {
                value: key.to_string(),
                quote_style: None,
                span: column.span,
            })
        })
        .collect();
    let columns = result?;
    Ok(Some(sqlparser::ast::ConflictTarget::Columns { columns, predicate }))
}

/// Replaces a conflict target predicate with the predicate of the partial
/// unique index it picks as the arbiter.
///
/// PostgreSQL picks every unique index on the columns whose predicate the
/// target predicate implies, while SQLite compares the two expressions
/// structurally. Implication is read as conjunct containment, so the emitted
/// predicate is the index's own and SQLite picks the same index.
fn resolve_arbiter_predicate<DB: sql_traits::traits::DatabaseLike>(
    columns: &[sqlparser::ast::Ident],
    predicate: &sqlparser::ast::Expr,
    table: &TableObject,
    target: &mut ResolvedInsertTarget<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<sqlparser::ast::ConflictTarget>, crate::errors::Error> {
    let unresolvable = || unresolvable_arbiter(columns, predicate, table);
    let resolved_table = target.required(unresolvable)?;
    let scope = sql_traits::structs::ColumnScope::for_table(
        resolved_table,
        schema,
        sql_traits::structs::IdentifierCase::AsWritten,
    );
    let scoped = options.with_pseudo_row_scope(&scope);
    let normalize = |expression: &sqlparser::ast::Expr| {
        crate::impls::scope_context::bare_literals(
            expression.clone(),
            Some(&sqlparser::ast::DataType::Boolean),
            schema,
            &scoped,
        )
        .map(sqlparser_expr_eval::minimal_parentheses)
    };
    let normalized = normalize(predicate)?;
    let written = conjuncts(&normalized);
    let mut arbiter = None;
    for index in resolved_table.indices(schema)? {
        let Some(index_predicate) = index.predicate() else { continue };
        if !index.is_unique() {
            continue;
        }
        let mut count = 0;
        let same_columns = index.keys(schema)?.all(|indexed| {
            count += 1;
            matches!(indexed.expression(), sqlparser::ast::Expr::Identifier(name)
                if columns.iter().any(|column| column.value.eq_ignore_ascii_case(&name.value)))
        }) && count == columns.len();
        if same_columns {
            let index_predicate = normalize(index_predicate)?;
            if conjuncts(&index_predicate).iter().all(|term| written.contains(term))
                && arbiter.replace(index_predicate).is_some()
            {
                return Err(unresolvable());
            }
        }
    }
    match arbiter {
        Some(index_predicate) => {
            Ok(Some(sqlparser::ast::ConflictTarget::Columns {
                columns: columns.to_vec(),
                predicate: Some(index_predicate),
            }))
        }
        _ => Err(unresolvable()),
    }
}

/// The `AND` terms of `expr`, with parentheses removed.
pub(super) fn conjuncts(expr: &sqlparser::ast::Expr) -> Vec<&sqlparser::ast::Expr> {
    match expr {
        sqlparser::ast::Expr::Nested(inner) => conjuncts(inner),
        sqlparser::ast::Expr::BinaryOp { left, op: sqlparser::ast::BinaryOperator::And, right } => {
            let mut terms = conjuncts(left);
            terms.extend(conjuncts(right));
            terms
        }
        other => vec![other],
    }
}

fn unresolvable_arbiter(
    columns: &[sqlparser::ast::Ident],
    predicate: &sqlparser::ast::Expr,
    table: &TableObject,
) -> crate::errors::Error {
    let columns: Vec<String> = columns.iter().map(ToString::to_string).collect();
    crate::errors::Error::forward_refusal(format!(
        "ON CONFLICT ({}) WHERE {predicate} cannot be translated because {table} has no single \
         partial unique index on those columns whose predicate terms all appear in it, and SQLite \
         accepts a conflict target predicate only when it is identical to the index predicate. \
         Write the index predicate itself as the conflict target predicate.",
        columns.join(", ")
    ))
}

/// The name PostgreSQL gives an unnamed constraint, verified against
/// PostgreSQL 16 by reading `pg_constraint`: `<table>_pkey` for a primary key,
/// and `<table>_<column>_key` for a unique constraint with every column joined
/// by an underscore.
pub(crate) fn postgres_constraint_name(
    table: &str,
    columns: &[String],
    is_primary_key: bool,
) -> String {
    if is_primary_key {
        return format!("{table}_pkey");
    }
    format!("{table}_{}_key", columns.join("_"))
}

fn unresolvable_constraint(constraint: &str, table: &str) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "ON CONFLICT ON CONSTRAINT {constraint} cannot be translated because {table} declares no \
         unique constraint of that name, and SQLite's conflict target is a column list. Name the \
         conflicting columns instead, as ON CONFLICT (col, ...)."
    ))
}

/// Substitutes declared defaults into a DO UPDATE assignment list, or answers
/// `None` when no assignment carries the `DEFAULT` keyword.
///
/// PostgreSQL accepts the keyword there and stores the declared default,
/// measured on PostgreSQL 16. The substitution happens before the shared
/// translator runs, so the raw PostgreSQL default flows through the ordinary
/// translate and finish pipeline like any written value.
fn substitute_do_update_defaults<DB: sql_traits::traits::DatabaseLike>(
    do_update: &sqlparser::ast::DoUpdate,
    table_object: &TableObject,
    target: &mut ResolvedInsertTarget<'_, DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<sqlparser::ast::DoUpdate>, crate::errors::Error> {
    if !do_update.assignments.iter().any(|a| carries_default_keyword(&a.value)) {
        return Ok(None);
    }
    let TableObject::TableName(table_name) = table_object else {
        return Err(default_without_a_named_table(table_object));
    };
    let table = target.required(|| unknown_default_table(table_name))?;

    let assignments = without_generated_defaults(&do_update.assignments, table, schema, options)?
        .iter()
        .map(|a| {
            let substituted =
                substituted_assignment_default(&a.target, &a.value, table, schema, options, emit)?;
            Ok(sqlparser::ast::Assignment {
                target: a.target.clone(),
                value: substituted.unwrap_or_else(|| a.value.clone()),
            })
        })
        .collect::<Result<Vec<_>, crate::errors::Error>>()?;

    Ok(Some(sqlparser::ast::DoUpdate { assignments, selection: do_update.selection.clone() }))
}

/// The target column names of `insert`, in the order its values are written.
///
/// The explicit column list when there is one, otherwise the table's declared
/// order, which is what PostgreSQL fills an omitted list from. Comparison
/// against these names is case-insensitive at every caller, to match
/// PostgreSQL's identifier folding.
pub(crate) fn insert_column_names<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    table: &ParserTable<DB>,
    schema: &DB,
) -> Result<Vec<String>, crate::errors::Error> {
    if insert.columns.is_empty() {
        Ok(table.columns(schema)?.map(|column| column.column_name().to_owned()).collect())
    } else {
        Ok(insert.columns.iter().filter_map(|n| last_ident(n).map(|i| i.value.clone())).collect())
    }
}

/// Refuses a value written for a `GENERATED ALWAYS AS IDENTITY` column.
///
/// PostgreSQL answers `cannot insert a non-DEFAULT value into column` unless
/// the statement says `OVERRIDING SYSTEM VALUE`. The emitted schema cannot
/// enforce that for itself: in a `BEFORE INSERT` trigger SQLite has not
/// assigned the rowid yet and `NEW.id` reads the same whether the caller
/// supplied a value or left the key alone, so the statement is refused where
/// it is translated. `DEFAULT` is how PostgreSQL asks for the generated
/// value and is accepted.
fn reject_explicit_identity_values<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    schema: &DB,
) -> Result<(), crate::errors::Error> {
    let TableObject::TableName(table_name) = &insert.table else { return Ok(()) };
    let Some(table) = resolve_translation_table(schema, table_name)? else { return Ok(()) };
    let always_generated: Vec<String> = table
        .columns(schema)?
        .filter(|column| declares_always_identity(*column, schema))
        .map(|column| column.column_name().to_owned())
        .collect();
    if always_generated.is_empty() {
        return Ok(());
    }

    let column_names = insert_column_names(insert, table, schema)?;
    let Some(source) = insert.source.as_deref() else { return Ok(()) };
    let SetExpr::Values(values) = source.body.as_ref() else {
        return reject_generated_always_source(&always_generated, &column_names);
    };
    for row in &values.rows {
        for (index, value) in row.content.iter().enumerate() {
            let Some(name) = column_names.get(index) else { continue };
            if !always_generated.iter().any(|always| always.eq_ignore_ascii_case(name))
                || is_default_keyword(value)
            {
                continue;
            }
            return Err(crate::errors::Error::forward_refusal(format!(
                "cannot insert the value {value} into column {name}, which is GENERATED ALWAYS \
                 AS IDENTITY: PostgreSQL takes only DEFAULT there, and SQLite cannot tell a \
                 supplied key from an omitted one at write time, so the refusal is made here. \
                 Write DEFAULT, leave the column out of the insert, or declare the column \
                 GENERATED BY DEFAULT AS IDENTITY."
            )));
        }
    }
    Ok(())
}

/// Refuses an `INSERT ... SELECT` that writes a `GENERATED ALWAYS` column,
/// where the value is not a literal this can inspect.
fn reject_generated_always_source(
    always_generated: &[String],
    column_names: &[String],
) -> Result<(), crate::errors::Error> {
    let Some(named) = column_names
        .iter()
        .find(|name| always_generated.iter().any(|always| always.eq_ignore_ascii_case(name)))
    else {
        return Ok(());
    };
    Err(crate::errors::Error::forward_refusal(format!(
        "column {named} is GENERATED ALWAYS AS IDENTITY and this insert supplies it from a \
         query, which PostgreSQL refuses without OVERRIDING SYSTEM VALUE. Leave the column out \
         of the insert, or declare it GENERATED BY DEFAULT AS IDENTITY."
    )))
}

/// Writes into `insert`, of a body running as another role than the acting
/// ones, each default it leaves to the table that its owner reads differently.
/// PostgreSQL evaluates a default as the role inserting the row, and the
/// table's own `DEFAULT` reads the acting role.
///
/// # Errors
///
/// Propagates a failed lookup, and refuses a source of unknown shape.
fn draw_owner_defaults<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    if options.running_as().is_none() || (insert.source.is_some() && insert.columns.is_empty()) {
        return Ok(());
    }
    let Some(table) = ResolvedInsertTarget::new(&insert.table, schema).optional() else {
        return Ok(());
    };
    let rewrites = ColumnRewrites::of_table(table, schema, options);
    let declaring = options.declaring();
    let listed = insert.columns.len();
    let mut defaults = Vec::new();
    for column in table.columns(schema)? {
        let name = column.column_name();
        if column.is_serial(schema)
            || insert.columns[..listed]
                .iter()
                .filter_map(last_ident)
                .any(|written| written.value.eq_ignore_ascii_case(name))
        {
            continue;
        }
        let Some(default) = super::column::bare_default(column, schema, options)? else { continue };
        if matches!(default, Expr::Value(_)) {
            continue;
        }
        let default = sqlparser_expr_eval::minimal_parentheses(default);
        let read = |options: &crate::options::TranslationContext<'_, DB>| {
            maintained_value(&rewrites, name, &default, schema, options, &mut |_| {})
        };
        if matches!((read(options), read(&declaring)), (Ok(owned), Ok(acting)) if owned == acting) {
            continue;
        }
        insert.columns.push(ObjectName::from(vec![declared_column_ident(column)]));
        defaults.push(default);
    }
    if defaults.is_empty() {
        return Ok(());
    }
    if let Some(source) = insert.source.as_deref_mut() {
        return extend_rows(&mut source.body, &defaults);
    }
    insert.source = Some(Box::new(crate::impls::ast_builder::values(vec![defaults])));
    Ok(())
}

/// Ends each row `body` answers with `values`.
///
/// # Errors
///
/// Refuses a body that is neither rows, a `SELECT` nor made of them.
#[cfg_attr(feature = "std", recursive::recursive)]
fn extend_rows(body: &mut SetExpr, values: &[Expr]) -> Result<(), crate::errors::Error> {
    match body {
        SetExpr::Values(rows) => {
            for row in &mut rows.rows {
                row.content.extend_from_slice(values);
            }
            Ok(())
        }
        SetExpr::Select(select) => {
            select.projection.extend(values.iter().cloned().map(SelectItem::UnnamedExpr));
            Ok(())
        }
        SetExpr::Query(query) => extend_rows(&mut query.body, values),
        SetExpr::SetOperation { left, right, .. } => {
            extend_rows(left, values)?;
            extend_rows(right, values)
        }
        _ => {
            Err(crate::errors::Error::forward_refusal(format!(
                "A SECURITY DEFINER body inserts the rows of {body} and leaves out a column whose \
                 default reads the role, which PostgreSQL evaluates as the function's owner. \
                 Insert them with a SELECT."
            )))
        }
    }
}

/// Replaces every `DEFAULT` in a `VALUES` row with the column's declared
/// default, since SQLite accepts the keyword only in `INSERT INTO t DEFAULT
/// VALUES` and rejects it inside a row with `near "DEFAULT": syntax error`.
///
/// Three outcomes per column, and the middle one is the case worth stating.
/// A declared default is translated and substituted. A column with no declared
/// default takes `NULL`, which is what PostgreSQL inserts too, and which for a
/// generated primary key is exactly right: PostgreSQL takes the next sequence
/// value while SQLite assigns the rowid, both from the same statement, verified
/// to yield 1 and 2 for two defaulted rows. A `NOT NULL` column with no
/// declared default is refused, because the insert could then only ever fail.
///
/// Unlike the vector and UUID walkers beside it this one reports rather than
/// returning quietly, since a `DEFAULT` left in place cannot execute. It
/// therefore checks for one FIRST: an insert carrying none must not be made to
/// resolve its target, which for a function-style table object cannot be
/// resolved at all.
fn substitute_default_values<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(), crate::errors::Error> {
    if !carries_default(insert) {
        return Ok(());
    }

    let TableObject::TableName(table_name) = &insert.table else {
        return Err(default_without_a_named_table(&insert.table));
    };
    let Some(table) = resolve_translation_table(schema, table_name)? else {
        return Err(unknown_default_table(table_name));
    };

    let column_names = insert_column_names(insert, table, schema)?;

    let Some(source) = insert.source.as_deref_mut() else { return Ok(()) };
    let SetExpr::Values(values) = source.body.as_mut() else { return Ok(()) };

    for row in &mut values.rows {
        for (index, expr) in row.content.iter_mut().enumerate() {
            if !is_default_keyword(expr) {
                continue;
            }
            let column_name = column_names
                .get(index)
                .ok_or_else(|| default_without_a_column(table_name, index))?;
            *expr = default_expr_for_column(table, column_name, schema, options, emit)?;
        }
    }

    Ok(())
}

/// The expression a `DEFAULT` in a `VALUES` row stands for.
pub(crate) fn default_expr_for_column<DB: sql_traits::traits::DatabaseLike>(
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    column_name: &str,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<sqlparser::ast::Expr, crate::errors::Error> {
    let Some(column) = table.column(column_name, schema, COLUMN_LOOKUP_CASE)? else {
        return Err(unknown_default_column(table.table_name(), column_name));
    };

    // The raw default goes untranslated, through the caller's expression path.
    if !column.is_serial(schema)
        && let Some(expression) = super::column::bare_default(column, schema, options)?
    {
        return Ok(expression);
    }

    if column.is_nullable(schema)?
        || is_generated_primary_key(table, column_name, schema, options, emit)?
    {
        return Ok(sqlparser::ast::Expr::Value(sqlparser::ast::ValueWithSpan {
            value: sqlparser::ast::Value::Null,
            span: sqlparser::tokenizer::Span::empty(),
        }));
    }

    Err(crate::errors::Error::forward_refusal(format!(
        "DEFAULT was written for {}.{column_name}, which declares no default and is NOT NULL, so \
         there is nothing to insert and the statement could only fail. Give the column a DEFAULT, \
         or write the value out.",
        table.table_name()
    )))
}

/// True when `column_name` is the whole primary key and holds an integer, which
/// SQLite translates to a rowid alias. Inserting `NULL` there assigns the next
/// rowid, so a PostgreSQL `SERIAL PRIMARY KEY` keeps generating values through
/// the same statement.
fn is_generated_primary_key<DB: sql_traits::traits::DatabaseLike>(
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    column_name: &str,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    _emit: crate::warnings::WarningSink<'_>,
) -> Result<bool, crate::errors::Error> {
    let mut primary_key = table.primary_key_columns(schema)?;
    let Some(only) = primary_key.next() else { return Ok(false) };
    if primary_key.next().is_some() || !only.column_name().eq_ignore_ascii_case(column_name) {
        return Ok(false);
    }

    // Ask the data type translator rather than enumerating PostgreSQL
    // spellings: `SERIAL` reaches here as `DataType::Custom("serial")` and
    // only the translator knows it becomes `INTEGER`, which is what makes
    // the column a rowid alias.
    Ok(matches!(
        crate::impls::translator_impls::data_type::translate_data_type(
            crate::impls::type_kind::column_type(only, schema),
            schema,
            options
        )?,
        sqlparser::ast::DataType::Int(_)
            | sqlparser::ast::DataType::Integer(_)
            | sqlparser::ast::DataType::BigInt(_)
            | sqlparser::ast::DataType::SmallInt(_)
    ))
}

fn default_without_a_column(
    table: &sqlparser::ast::ObjectName,
    index: usize,
) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "DEFAULT appears at position {} of a VALUES row for {table}, which names no column there, \
         so there is no default to substitute.",
        index + 1
    ))
}

/// True when any `VALUES` row of `insert` carries the bare `DEFAULT` keyword.
///
/// Checked before anything else so an insert that never mentions it is not made
/// to resolve its target, which a function-style table object cannot do.
fn carries_default(insert: &Insert) -> bool {
    let Some(source) = insert.source.as_deref() else { return false };
    let SetExpr::Values(values) = source.body.as_ref() else { return false };
    values.rows.iter().any(|row| row.content.iter().any(is_default_keyword))
}

fn default_without_a_named_table(table: &TableObject) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "DEFAULT was written in a VALUES row for {table}, which is not a named table, so there are \
         no column defaults to resolve."
    ))
}

fn unknown_default_table(table: &sqlparser::ast::ObjectName) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "DEFAULT was written in a VALUES row for {table}, which the translation schema does not \
         declare, so its column defaults cannot be resolved."
    ))
}

fn unknown_default_column(table: &str, column_name: &str) -> crate::errors::Error {
    crate::errors::Error::forward_refusal(format!(
        "DEFAULT was written for {table}.{column_name}, which the translation schema does not \
         declare, so its default cannot be resolved."
    ))
}

/// Applies PostgreSQL's assignment rules to every source value before
/// translation. An untyped `ARRAY[...]` PostgreSQL refuses is refused, and the
/// assignment cast is written out wherever a value's zone differs from its
/// temporal target column's.
///
/// A projection names the columns of its own `FROM`, so its zone is read in
/// that scope, which borrows a copy of the source because the walk rewrites it.
fn assign_insert_values<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    let TableObject::TableName(table_name) = &insert.table else { return Ok(()) };
    // The later passes own the refusals for a target that does not resolve.
    let Ok(Some(table)) = resolve_translation_table(schema, table_name) else { return Ok(()) };
    let rewrites = ColumnRewrites::of_table(table, schema, options);
    let Ok(column_names) = insert_column_names(insert, table, schema) else { return Ok(()) };
    let Some(source) = insert.source.as_deref_mut() else { return Ok(()) };
    let scope_query = (!matches!(source.body.as_ref(), SetExpr::Values(_))).then(|| source.clone());
    let substitute = scope_query.as_ref().and_then(crate::impls::shared_helpers::scope_query_for);
    let scope = scope_query.as_ref().and_then(|query| {
        sql_traits::structs::ColumnScope::from_query(
            substitute.as_ref().unwrap_or(query),
            options.written_schema().unwrap_or(schema),
            sql_traits::structs::IdentifierCase::AsWritten,
        )
        .ok()
    });
    let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
    let context = scoped.as_ref().unwrap_or(options);
    for_each_insert_position(source.body.as_mut(), &column_names, &mut |column, expr| {
        rewrites.reject_untyped_array(column, &expr, schema)?;
        Ok(rewrites.column_cast(column, &expr, schema, context)?.unwrap_or(expr))
    })
}

/// Applies every column-type conversion at every INSERT source position.
///
/// Builds a name → DataType map and calls `convert_value_for_column_type` per
/// position, covering NUMERIC scaling, UUID-blob/text, vector, and array
/// refusal for both literals and bound parameters.
fn apply_column_type_conversions<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    table: Option<&ParserTable<DB>>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    let Some(table) = table else { return Ok(()) };
    let column_names = insert_column_names(insert, table, schema)?;
    let Some(source) = insert.source.as_deref_mut() else { return Ok(()) };
    let col_types: Vec<(&str, &DB::DataType)> = table
        .columns(schema)?
        .map(|column| (column.column_name(), crate::impls::type_kind::column_type(column, schema)))
        .collect();
    for_each_insert_position(source.body.as_mut(), &column_names, &mut |col_name, expr| {
        if let Some((_, data_type)) =
            col_types.iter().find(|(name, _)| name.eq_ignore_ascii_case(col_name))
        {
            crate::impls::shared_helpers::convert_value_for_column_type(
                *data_type,
                expr,
                schema,
                options,
                Some(crate::impls::shared_helpers::ZoneSite { schema, options }),
            )
        } else {
            Ok(expr)
        }
    })
}

/// Applies `f` to the value at every column position in a
/// `VALUES`/`SELECT`/set-operation source, with the column it fills.
///
/// Wildcards and multi-column aliases are skipped (unmappable). All three
/// column-typed rewrites share this walk so they cover exactly the same source
/// shapes.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn for_each_insert_position<Column>(
    body: &mut SetExpr,
    column_names: &[Column],
    f: &mut impl FnMut(
        &Column,
        sqlparser::ast::Expr,
    ) -> Result<sqlparser::ast::Expr, crate::errors::Error>,
) -> Result<(), crate::errors::Error> {
    match body {
        SetExpr::Values(values) => {
            for row in &mut values.rows {
                for (column, expr) in column_names.iter().zip(row.content.iter_mut()) {
                    let taken = core::mem::replace(
                        expr,
                        sqlparser::ast::Expr::Identifier(sqlparser::ast::Ident::new(
                            "__placeholder",
                        )),
                    );
                    *expr = f(column, taken)?;
                }
            }
        }
        SetExpr::Select(select) => {
            // A wildcard expands to an unknown count and Spark's
            // `expr AS (a, b)` expands one item to several columns, so
            // neither projection list can be mapped positionally.
            if select.projection.iter().any(|item| {
                matches!(
                    item,
                    SelectItem::Wildcard(_)
                        | SelectItem::QualifiedWildcard(..)
                        | SelectItem::ExprWithAliases { .. }
                )
            }) {
                return Ok(());
            }
            for (column, item) in column_names.iter().zip(select.projection.iter_mut()) {
                match item {
                    SelectItem::UnnamedExpr(expr) | SelectItem::ExprWithAlias { expr, .. } => {
                        let taken = core::mem::replace(
                            expr,
                            sqlparser::ast::Expr::Identifier(sqlparser::ast::Ident::new(
                                "__placeholder",
                            )),
                        );
                        *expr = f(column, taken)?;
                    }
                    SelectItem::Wildcard(_)
                    | SelectItem::QualifiedWildcard(..)
                    | SelectItem::ExprWithAliases { .. } => {}
                }
            }
        }
        SetExpr::Query(query) => {
            for_each_insert_position(query.body.as_mut(), column_names, f)?;
        }
        SetExpr::SetOperation { left, right, .. } => {
            for_each_insert_position(left, column_names, f)?;
            for_each_insert_position(right, column_names, f)?;
        }
        _ => {}
    }
    Ok(())
}

/// Sends an insert on a policy-bearing view that SQLite cannot run there, one
/// with `RETURNING` or `ON CONFLICT`, to the backing table, or a targetless
/// `ON CONFLICT DO NOTHING` to the view skipping conflicts, under strict
/// validation, whose backing guards keep the policies, and refuses it
/// otherwise. Returns the refusals the insert sent to the backing table has to
/// make for some of the roles the translation serves. `source` is the insert
/// as written.
fn rewrite_rls_view_insert<'schema, DB: sql_traits::traits::DatabaseLike>(
    source: &Insert,
    insert: &mut Insert,
    schema: &'schema DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(ResolvedInsertTarget<'schema, DB>, Refusals), crate::errors::Error> {
    let target = ResolvedInsertTarget::new(&insert.table, schema);
    // INSERT OR IGNORE / OR REPLACE use insert.or, not insert.on; they are
    // accepted by SQLite on a view and must not be redirected here.
    let has_on_conflict = matches!(&insert.on, Some(sqlparser::ast::OnInsert::OnConflict(_)));
    let returning = insert.returning.clone();

    if returning.is_none() && !has_on_conflict {
        return Ok((target, Vec::new()));
    }

    let (TableObject::TableName(table_name), Some(table)) =
        (&insert.table.clone(), target.optional())
    else {
        return Ok((target, Vec::new()));
    };
    let Some(last) = last_ident(table_name) else { return Ok((target, Vec::new())) };
    // A definer body writes the backing table of a table exempting its owner,
    // and SQLite takes `RETURNING` and `ON CONFLICT` there.
    let past_the_view = options.running_as().is_some_and(|owner| {
        owner.declared().is_none_or(|role| super::definer::exempts(table, role, schema))
    });
    if past_the_view || !matches!(rls::table_has_backing(&last.value, schema, options), Ok(true)) {
        return Ok((target, Vec::new()));
    }

    if !options.is_strict_rls_validation() {
        // RETURNING: refuse when a database-filled column would come back NULL
        // from the view row.
        if let Some(items) = &returning
            && let Some(column) =
                database_filled_column(items, (source, insert), table, schema, options, emit)?
        {
            return Err(crate::errors::Error::forward_refusal(format!(
                "RETURNING reads {column} back from a view over {}, and a view row holds only what \
             the caller wrote, so a column the database fills in would come back NULL. Call \
             `with_strict_rls_validation()`, which sends a RETURNING insert straight at the \
             backing table, or write {column} out in the insert.",
                last.value
            )));
        }
        // ON CONFLICT: refuse, because no backing-table guard is emitted in
        // default mode and a redirect would write past the policy.
        if has_on_conflict {
            return Err(crate::errors::Error::forward_refusal(format!(
                "ON CONFLICT against {}, a policy-bearing table, cannot be forwarded to its view \
             because SQLite does not support UPSERT on a view. Call \
             `with_strict_rls_validation()` to redirect the insert to the backing table.",
                last.value
            )));
        }
        return Ok((target, Vec::new()));
    }

    // PostgreSQL holds no SELECT policy to a targetless DO NOTHING, which the
    // backing guard would.
    if let Some(sqlparser::ast::OnInsert::OnConflict(conflict)) = &insert.on
        && conflict.conflict_target.is_none()
        && matches!(conflict.action, sqlparser::ast::OnConflictAction::DoNothing)
        && returning.is_none()
        && rls::marks_forwarding(table, schema, options)?
    {
        insert.on = None;
        insert.table = TableObject::TableName(ObjectName::from(vec![quoted_ident(
            &rls::conflict_skipping_view(table.table_name()),
        )]));
        return Ok((target, Vec::new()));
    }

    // The backing guards keep the policies, and the view's grant checks run
    // here.
    let backing = backing_table_name(table_name, options);
    let mut refused = gate_backing_redirect(insert, table, schema, options)?;
    if options.get_runtime_role_function().is_some() {
        refused.extend(unread_columns(source, table, schema, options)?);
    }
    insert.table = TableObject::TableName(backing);
    Ok((target, refused))
}

/// The refusal of the roles that may not read a column of `table` that
/// `insert` reads, which the authorizer meets on the view alone.
///
/// # Errors
///
/// Refuses an insert no role may run, with PostgreSQL's message, and
/// propagates a lookup failure.
fn unread_columns<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    table: &ParserTable<DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Option<(RoleSet, String)>, crate::errors::Error> {
    let grants = RoleTable::acting(table, schema, options)?;
    let refused = columns_read(insert, table, schema)?
        .iter()
        .map(|column| grants.select_refused_on(column))
        .reduce(|refused, column| refused.union(&column));
    let Some(refused) = refused.filter(|refused| !refused.is_none()) else { return Ok(None) };
    let message = permission_denied(table.table_name());
    if refused.is_every() {
        return Err(crate::errors::Error::forward_refusal(message));
    }
    Ok(Some((refused, message)))
}

/// Has `insert`, a translated one, fail for the roles `refused` names, before
/// its source gives a row.
///
/// # Errors
///
/// Refuses an insert of `DEFAULT VALUES`, whose source takes no `LIMIT`.
fn refuse_roles(
    insert: &mut Insert,
    refused: &Refusals,
    options: &crate::options::Pg2SqliteOptions,
) -> Result<(), crate::errors::Error> {
    if refused.is_empty() {
        return Ok(());
    }
    let Some(source) = insert.source.as_deref_mut() else {
        return Err(crate::errors::Error::forward_refusal(format!(
            "INSERT INTO {} DEFAULT VALUES goes straight to the backing table under strict \
             validation, and the acting roles hold different privileges there, which SQLite \
             cannot check in a statement without a source. Name the columns and write DEFAULT \
             for each.",
            insert.table
        )));
    };
    if matches!(*source.body, SetExpr::Values(_)) {
        let rows = core::mem::replace(source, crate::impls::ast_builder::values(Vec::new()));
        *source.body = crate::impls::shared_helpers::select_over(Box::new(rows));
    }
    source.limit_clause = refusing_limit(refused, source.limit_clause.take(), options);
    Ok(())
}

/// Holds an insert redirected past the view to what the view allows, the
/// table's columns written as the acting role may insert and upsert them,
/// with a `RETURNING *` narrowed to them.
///
/// # Errors
///
/// Refuses a column the table does not declare, with SQLite's message, and a
/// column or command no role holds the privilege for, with PostgreSQL's. The
/// refusals holding for some roles alone are returned.
fn gate_backing_redirect<DB: sql_traits::traits::DatabaseLike>(
    insert: &mut Insert,
    table: &ParserTable<DB>,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Refusals, crate::errors::Error> {
    let grants = RoleTable::acting(table, schema, options)?;
    let table_name = table.table_name();
    let denied = || crate::errors::Error::forward_refusal(permission_denied(table_name));
    let undeclared = |column: &str| {
        crate::errors::Error::forward_refusal(format!(
            "table {table_name} has no column named {column}"
        ))
    };
    let mut refused = grants.insert_refused();
    if refused.is_every() {
        return Err(denied());
    }
    let declared: Vec<String> = grants.column_names().map(str::to_owned).collect();
    let narrowed = !markers(table, schema, options)?.is_empty();
    let items_of = |names: &[String]| -> Vec<SelectItem> {
        names
            .iter()
            .map(|name| SelectItem::UnnamedExpr(Expr::Identifier(quoted_ident(name))))
            .collect()
    };

    // A bare insert fills the columns in order, as many as its rows hold.
    let targets: Vec<String> = if insert.columns.is_empty() {
        let width = insert.source.as_deref().map_or(Some(0), |source| row_width(&source.body));
        declared.iter().take(width.unwrap_or(declared.len())).cloned().collect()
    } else {
        insert.columns.iter().map(last_ident_value_or_display).collect()
    };
    for name in &targets {
        if !grants.declares(name) {
            return Err(undeclared(name));
        }
        refused = refused.union(&grants.insert_refused_on(name));
        if refused.is_every() {
            return Err(denied());
        }
    }
    if insert.columns.is_empty() && narrowed {
        insert.columns =
            targets.iter().map(|name| ObjectName::from(vec![quoted_ident(name)])).collect();
    }

    if let Some(sqlparser::ast::OnInsert::OnConflict(conflict)) = &insert.on
        && let sqlparser::ast::OnConflictAction::DoUpdate(update) = &conflict.action
    {
        for assignment in &update.assignments {
            let targets = match &assignment.target {
                AssignmentTarget::ColumnName(name) => vec![name],
                AssignmentTarget::Tuple(names) => names.iter().collect(),
            };
            for target in targets {
                let name = last_ident_value_or_display(target);
                if !grants.declares(&name) {
                    return Err(undeclared(&name));
                }
                refused = refused.union(&grants.update_refused_on(&name));
                if refused.is_every() {
                    return Err(denied());
                }
            }
        }
    }

    let mut refusals = undrawn_defaults(insert, &targets, &grants)?;
    if !refused.is_none() {
        refusals.insert(0, (refused, permission_denied(table_name)));
    }

    if let Some(items) = &mut insert.returning {
        let mut narrowed_items = Vec::with_capacity(items.len());
        for item in items.drain(..) {
            match &item {
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) if narrowed => {
                    narrowed_items.extend(items_of(&declared));
                }
                SelectItem::UnnamedExpr(expr)
                | SelectItem::ExprWithAlias { expr, .. }
                | SelectItem::ExprWithAliases { expr, .. } => {
                    if let ColumnReferences::Complete(columns) = extract_columns_from_expr(expr)
                        && let Some(column) = columns.iter().find(|column| !grants.declares(column))
                    {
                        return Err(crate::errors::Error::forward_refusal(format!(
                            "no such column: {column}"
                        )));
                    }
                    narrowed_items.push(item);
                }
                SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                    narrowed_items.push(item);
                }
            }
        }
        *items = narrowed_items;
    }
    Ok(refusals)
}

/// Refuses an insert drawing a default from a sequence the acting role may
/// not advance, or returns that refusal for the roles it holds for. It draws
/// one by leaving its column out of `targets` or writing `DEFAULT` or
/// `NULL` into it, which the rowid alias the key becomes fills in alike.
///
/// PostgreSQL draws a default as it builds each row, past every privilege
/// check. An `INSERT ... SELECT` leaving the column out is refused whatever it
/// selects, where PostgreSQL draws nothing for a query returning no row.
fn undrawn_defaults(
    insert: &Insert,
    targets: &[String],
    grants: &RoleTable,
) -> Result<Refusals, crate::errors::Error> {
    let mut refusals = Vec::new();
    let values = match insert.source.as_deref().map(|source| source.body.as_ref()) {
        Some(SetExpr::Values(values)) => Some(values),
        _ => None,
    };
    for (column, sequence, refused) in grants.undrawn_defaults() {
        let written = targets
            .iter()
            .position(|name| name.eq_ignore_ascii_case(column))
            .is_some_and(|index| {
                values.is_none_or(|values| {
                    !values
                        .rows
                        .iter()
                        .any(|row| row.content.get(index).is_some_and(is_drawn_value))
                })
            });
        if written {
            continue;
        }
        let message = sequence_permission_denied(sequence);
        if refused.is_every() {
            return Err(crate::errors::Error::forward_refusal(message));
        }
        refusals.push((refused.clone(), message));
    }
    Ok(refusals)
}

/// Whether `value` leaves a rowid alias to fill itself in, the `DEFAULT`
/// keyword or the `NULL` [`default_expr_for_column`] writes in its place.
fn is_drawn_value(value: &Expr) -> bool {
    is_default_keyword(value)
        || matches!(
            value,
            Expr::Value(sqlparser::ast::ValueWithSpan { value: sqlparser::ast::Value::Null, .. })
        )
}

/// How many columns each row of `body` holds, `None` when a wildcard leaves it
/// to the relations it reads.
#[cfg_attr(feature = "std", recursive::recursive)]
pub(crate) fn row_width(body: &SetExpr) -> Option<usize> {
    match body {
        SetExpr::Values(values) => Some(values.rows.first().map_or(0, |row| row.content.len())),
        SetExpr::Select(select)
            if !select.projection.iter().any(|item| {
                matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..))
            }) =>
        {
            Some(select.projection.len())
        }
        SetExpr::SetOperation { left, .. } => row_width(left),
        SetExpr::Query(query) => row_width(&query.body),
        _ => None,
    }
}

/// `table_name` with its last part renamed to the RLS backing table.
pub(crate) fn backing_table_name<DB: sql_traits::traits::DatabaseLike>(
    table_name: &sqlparser::ast::ObjectName,
    options: &crate::options::TranslationContext<'_, DB>,
) -> sqlparser::ast::ObjectName {
    let mut parts = table_name.0.clone();
    if let Some(last) = parts.last_mut()
        && let Some(ident) = last.as_ident()
    {
        let backing = format!("{}{}", ident.value, options.get_rls_table_suffix());
        *last = sqlparser::ast::ObjectNamePart::Identifier(sqlparser::ast::Ident::new(backing));
    }
    sqlparser::ast::ObjectName(parts)
}

/// Whether `written`, an insert as written, gives `column` a value in every
/// row. `named` is the same insert with the columns an omitted list fills
/// named. A `NULL` literal counts as none, since the view's trigger puts the
/// column's default in its place.
///
/// # Errors
///
/// Propagates a schema lookup failure.
fn writes_every_row<DB: sql_traits::traits::DatabaseLike>(
    (written, named): (&Insert, &Insert),
    column: &str,
    table: &ParserTable<DB>,
    schema: &DB,
) -> Result<bool, crate::errors::Error> {
    let position = |insert: &Insert| -> Result<Option<usize>, crate::errors::Error> {
        Ok(insert_column_names(insert, table, schema)?
            .iter()
            .position(|name| name.eq_ignore_ascii_case(column)))
    };
    let Some(source) = written.source.as_deref() else { return Ok(false) };
    let SetExpr::Values(values) = source.body.as_ref() else {
        return Ok(position(named)?.is_some());
    };
    Ok(position(written)?.is_some_and(|index| {
        values
            .rows
            .iter()
            .all(|row| row.content.get(index).is_some_and(|value| !is_drawn_value(value)))
    }))
}

/// The first returned column whose value the database supplies rather than the
/// caller: a generated column, or one with a declared default or the integer
/// primary key SQLite assigns, unless the insert writes it in every row
/// ([`writes_every_row`]). Those are exactly the columns a view cannot answer
/// for.
///
/// # Errors
///
/// Propagates a schema lookup failure.
fn database_filled_column<DB: sql_traits::traits::DatabaseLike>(
    returning: &[SelectItem],
    inserts: (&Insert, &Insert),
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Option<String>, crate::errors::Error> {
    for name in returned_columns(returning, table, schema)? {
        let Some(column) = table.column(&name, schema, COLUMN_LOOKUP_CASE)? else {
            continue;
        };
        let filled = column.generation_expression().is_some()
            || ((crate::impls::type_kind::column_default(column, schema).is_some()
                || is_generated_primary_key(table, &name, schema, options, emit)?)
                && !writes_every_row(inserts, &name, table, schema)?);
        if filled {
            return Ok(Some(name));
        }
    }

    Ok(None)
}

/// Has `insert`, the translated insert of `source` into `table`, return each
/// column a trigger assigns as the value it assigns.
///
/// # Errors
///
/// Fails as [`answer_insert`](super::returned_fills::answer_insert) does.
fn return_assigned_values<DB: sql_traits::traits::DatabaseLike>(
    source: &Insert,
    insert: &mut Insert,
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(), crate::errors::Error> {
    let Some(items) = insert.returning.take() else { return Ok(()) };
    let updates = matches!(&source.on, Some(sqlparser::ast::OnInsert::OnConflict(conflict))
        if matches!(conflict.action, sqlparser::ast::OnConflictAction::DoUpdate(_)));
    let mut left_out = |read: &[SelectItem]| {
        Ok(returns_view_row(table, schema, options)?
            && database_filled_column(read, (source, insert), table, schema, options, emit)?
                .is_some())
    };
    let items = super::returned_fills::answer_insert(
        items,
        table,
        updates,
        &mut left_out,
        schema,
        options,
    )?;
    insert.returning = Some(items);
    Ok(())
}

/// Whether an insert into `table` returns the row of a view, which holds only
/// what the insert wrote.
///
/// # Errors
///
/// Fails as [`has_backing_table`](crate::impls::privileges::has_backing_table)
/// does.
fn returns_view_row<DB: sql_traits::traits::DatabaseLike>(
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<bool, crate::errors::Error> {
    Ok(super::overlay::is_overlaid(table, options)
        || !options.is_strict_rls_validation()
            && options.running_as().is_none()
            && crate::impls::privileges::has_backing_table(table, schema, options)?)
}

/// Refuses an insert returning a key a `BEFORE` trigger supplies, since SQLite
/// answers `RETURNING` before the trigger's write of the row.
///
/// # Errors
///
/// Returns that refusal, and propagates a schema lookup failure.
fn refuse_returned_supplied_key<DB: sql_traits::traits::DatabaseLike>(
    returning: &[SelectItem],
    inserts: (&Insert, &Insert),
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    let supplied = super::supplied_key::supplied_keys(table, schema, options)?;
    if supplied.is_empty() {
        return Ok(());
    }
    let returned = returned_columns(returning, table, schema)?;
    for key in supplied {
        if returned.iter().any(|name| name.eq_ignore_ascii_case(&key.column))
            && !writes_every_row(inserts, &key.column, table, schema)?
        {
            return Err(crate::errors::Error::forward_refusal(format!(
                "RETURNING reads {}, which a BEFORE trigger of {} supplies where the insert leaves \
                 it out. The replica runs the trigger once the row is written, and SQLite answers \
                 RETURNING before that. Write the key in the insert, or read the row back with a \
                 query.",
                key.column,
                table.table_name()
            )));
        }
    }
    Ok(())
}

/// The columns of `table` the items of `returning` read, by the names they are
/// written under.
///
/// # Errors
///
/// Propagates a schema lookup failure.
fn returned_columns<DB: sql_traits::traits::DatabaseLike>(
    returning: &[SelectItem],
    table: &<DB as sql_traits::traits::DatabaseLike>::Table,
    schema: &DB,
) -> Result<Vec<String>, crate::errors::Error> {
    let every_column = || -> Result<Vec<String>, crate::errors::Error> {
        Ok(table.columns(schema)?.map(|column| column.column_name().to_owned()).collect())
    };

    let mut named = Vec::new();
    for item in returning {
        match item {
            SelectItem::UnnamedExpr(expr)
            | SelectItem::ExprWithAlias { expr, .. }
            | SelectItem::ExprWithAliases { expr, .. } => {
                match extract_columns_from_expr(expr) {
                    ColumnReferences::Complete(columns) => named.extend(columns),
                    ColumnReferences::Unknown => named.extend(every_column()?),
                }
            }
            SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..) => {
                named.extend(every_column()?);
            }
        }
    }
    Ok(named)
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use crate::{
        impls::test_fixtures::{empty_schema, parse_insert},
        prelude::{Pg2SqliteOptions, Translator},
    };

    /// Upstream sqlparser #2403 parses `BY NAME` for every dialect; it is
    /// Databricks SQL, and dropping the flag would silently turn the
    /// name-matched source columns into positional ones.
    #[test]
    fn translate_rejects_databricks_by_name() {
        let mut insert = parse_insert("INSERT INTO users(id) SELECT 1");
        insert.by_name = true;

        let schema = empty_schema();
        let options = Pg2SqliteOptions::default();
        let err = insert.translate(&schema, &options).expect_err("BY NAME has no SQLite form");

        assert!(err.to_string().contains("BY NAME"), "the refusal should name BY NAME: {err}");
    }
}
