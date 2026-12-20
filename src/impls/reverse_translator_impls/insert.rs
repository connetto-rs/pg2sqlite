//! Implementation of the [`ReverseTranslator`] trait for the
//! `Insert` type.

use sql_traits::{
    errors::LookupError,
    structs::{ColumnScope, IdentifierCase, QueryOutput},
    traits::{ColumnLike, DatabaseLike, ForeignKeyLike, TableLike, TriggerLike},
};
use sqlparser::ast::{
    Assignment, AssignmentTarget, ConflictTarget, DoUpdate, Expr, Ident, Insert, ObjectName,
    ObjectNamePart, OnConflict, OnConflictAction, OnInsert, Query, ReferentialAction,
    SqliteOnConflict, TableObject,
};

use super::{
    helpers::Reverse,
    storage_shape::{reverse_written_assignment, reverse_written_value, written_column},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        object_name::{last_ident, resolve_translation_table},
        reverse_translator_impls::ident_quoting::{
            qualify_do_update_column_refs, refuse_sqlite_specific_names,
        },
        shared_helpers::{
            translate_conflict_predicate, translate_on_conflict_do_update, translate_returning,
        },
        translator_impls::{
            insert::{for_each_insert_position, insert_relation_query},
            view_writes::resolve_view,
        },
    },
    prelude::ReverseTranslator,
};

/// Refuses `INSERT OR REPLACE` on a table where SQLite's delete-then-insert is
/// observably different from the update PostgreSQL would run.
///
/// SQLite deletes the conflicting rows and inserts a new one, PostgreSQL
/// updates the row in place. Where nothing hangs off the delete the two agree,
/// and those keep translating. Three things hang off it, each measured on both
/// engines: a trigger of any kind fires on one side and not the other, a child
/// row is deleted or blanked on one side and untouched on the other, and a
/// second unique constraint lets SQLite delete two rows where PostgreSQL raises
/// a duplicate key.
fn reject_unfaithful_replace<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    table: &<DB as DatabaseLike>::Table,
) -> Result<(), Error> {
    let name = table.table_name();

    // Any kind, not just a delete trigger: SQLite fires the INSERT one and
    // PostgreSQL fires the UPDATE one, so the two agree only when there is
    // none.
    if let Some(trigger) = table.triggers(schema)?.next() {
        return Err(unfaithful_replace(
            name,
            &format!(
                "the trigger '{}' fires differently: SQLite deletes and inserts, so its INSERT \
                 triggers run, while PostgreSQL updates, so its UPDATE triggers run instead",
                trigger.name()
            ),
        ));
    }

    for other in schema.tables() {
        for foreign_key in other.foreign_keys(schema)? {
            let Some(action) = row_changing_delete_action(foreign_key, schema) else { continue };
            if foreign_key.referenced_table(schema)?.table_name() != name {
                continue;
            }
            return Err(unfaithful_replace(
                name,
                &format!(
                    "'{}' references it ON DELETE {action}, so SQLite's delete reaches those \
                     rows while PostgreSQL's update leaves them alone",
                    other.table_name()
                ),
            ));
        }
    }

    // The primary key counts as one, so a second is a second arbiter.
    if table.unique_indices(schema)?.count() > 1 {
        return Err(unfaithful_replace(
            name,
            "it carries more than one unique constraint, so SQLite resolves a conflict on any of \
             them, deleting every row that collides, while PostgreSQL can name only one arbiter \
             and raises a duplicate key on the others",
        ));
    }

    Ok(())
}

/// The `ON DELETE` actions that change a child row, spelled as written.
fn row_changing_delete_action<DB: sql_traits::traits::DatabaseLike>(
    foreign_key: &<DB as DatabaseLike>::ForeignKey,
    schema: &DB,
) -> Option<&'static str> {
    match foreign_key.on_delete(schema) {
        ReferentialAction::Cascade => Some("CASCADE"),
        ReferentialAction::SetNull => Some("SET NULL"),
        ReferentialAction::SetDefault => Some("SET DEFAULT"),
        ReferentialAction::NoAction | ReferentialAction::Restrict => None,
    }
}

fn unfaithful_replace(table: &str, because: &str) -> Error {
    Error::reverse_refusal(format!(
        "INSERT OR REPLACE INTO {table} cannot be reversed faithfully, because {because}. \
         SQLite's REPLACE deletes the conflicting rows and inserts a new one, which PostgreSQL \
         has no single statement for. Write the upsert by hand, or a DELETE followed by an \
         INSERT if the delete's effects are what you want."
    ))
}

/// Resolves the target table for reverse upsert reconstruction.
fn resolve_insert_table<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    table: &TableObject,
) -> Result<&'a <DB as DatabaseLike>::Table, Error> {
    let TableObject::TableName(table_name) = table else {
        return Err(Error::reverse_refusal(
            "INSERT OR REPLACE with table function is not supported".to_string(),
        ));
    };

    resolve_translation_table(schema, table_name)?
        .ok_or_else(|| Error::TableNotFoundInSchema { table_name: table_name.to_string() })
}

fn get_primary_key_columns<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    table: &<DB as DatabaseLike>::Table,
) -> Result<Vec<String>, LookupError> {
    Ok(table.primary_key_columns(schema)?.map(|c| c.column_name().to_string()).collect())
}

/// Resolve the INSERT column list.
///
/// SQLite allows `INSERT ... VALUES (...)` without an explicit column list.
/// For upsert reconstruction, we treat that form as "all table columns in
/// schema order".
fn resolve_insert_columns<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    table: &<DB as DatabaseLike>::Table,
    explicit_columns: &[Ident],
) -> Result<Vec<Ident>, LookupError> {
    if !explicit_columns.is_empty() {
        return Ok(explicit_columns.to_vec());
    }

    Ok(table.columns(schema)?.map(|column| Ident::new(column.column_name().to_string())).collect())
}

/// Build the `ON CONFLICT DO UPDATE SET` clause for an `INSERT OR REPLACE`.
///
/// `insert_columns` is the explicit column list (or all columns when none was
/// given). `all_table_columns` is every column in schema order: it drives the
/// SET clause so that omitted columns get `DEFAULT` rather than being silently
/// left at their old values. That mirrors SQLite's DELETE-then-INSERT semantics
/// where any column not named in the INSERT reverts to its column default.
///
/// # Errors
///
/// Returns `Error::MissingPrimaryKeyInUpsert` when the table has no primary key
/// or when the insert columns omit a primary key column.
fn build_upsert_on_conflict(
    table_name: &str,
    pk_columns: &[String],
    insert_columns: &[Ident],
    all_table_columns: &[String],
) -> Result<OnInsert, Error> {
    if pk_columns.is_empty() {
        return Err(Error::MissingPrimaryKeyInUpsert {
            table_name: table_name.to_string(),
            pk_columns: Vec::new(),
            insert_columns: insert_columns.iter().map(|c| c.value.clone()).collect(),
        });
    }

    let has_missing_pk = pk_columns
        .iter()
        .any(|pk| !insert_columns.iter().any(|ic| ic.value.eq_ignore_ascii_case(pk)));

    if has_missing_pk {
        return Err(Error::MissingPrimaryKeyInUpsert {
            table_name: table_name.to_string(),
            pk_columns: pk_columns.to_vec(),
            insert_columns: insert_columns.iter().map(|c| c.value.clone()).collect(),
        });
    }

    let conflict_target = ConflictTarget::Columns {
        columns: pk_columns.iter().map(|c| Ident::new(c.clone())).collect(),
        predicate: None,
    };

    // Iterate all non-PK columns in schema order. Named columns get
    // EXCLUDED.<col> so the incoming value wins. Omitted columns get DEFAULT
    // so they reset to the column default, matching SQLite's DELETE-then-INSERT
    // where the old value is gone and the new row uses defaults for any
    // unspecified column.
    let assignments: Vec<Assignment> = all_table_columns
        .iter()
        .filter(|col| !pk_columns.iter().any(|pk| pk.eq_ignore_ascii_case(col)))
        .map(|col| {
            let col_ident = Ident::new(col.clone());
            let is_named = insert_columns.iter().any(|ic| ic.value.eq_ignore_ascii_case(col));
            let value = if is_named {
                Expr::CompoundIdentifier(vec![Ident::new("EXCLUDED"), col_ident.clone()])
            } else {
                // Column was omitted from the INSERT list: SQLite's replace
                // deletes the old row, so the column gets its default (NULL
                // when there is none). PostgreSQL's DEFAULT keyword resolves
                // the same way inside ON CONFLICT DO UPDATE SET.
                Expr::Identifier(Ident::new("DEFAULT"))
            };
            Assignment {
                target: AssignmentTarget::ColumnName(ObjectName(vec![ObjectNamePart::Identifier(
                    col_ident,
                )])),
                value,
            }
        })
        .collect();

    // PK-only tables have no non-PK columns; DO NOTHING is safe because there
    // is nothing to reset and the row is already present with the right key.
    if assignments.is_empty() {
        return Ok(OnInsert::OnConflict(OnConflict {
            conflict_target: Some(conflict_target),
            action: OnConflictAction::DoNothing,
        }));
    }

    Ok(OnInsert::OnConflict(OnConflict {
        conflict_target: Some(conflict_target),
        action: OnConflictAction::DoUpdate(DoUpdate { assignments, selection: None }),
    }))
}

/// The relation `insert` writes, a table or a view, under the name the
/// statement exposes it by, with the query a scope over its columns is built
/// from.
fn written_relation<'i, DB: sql_traits::traits::DatabaseLike>(
    insert: &'i Insert,
    schema: &DB,
) -> Result<Option<(&'i Ident, Query)>, Error> {
    let TableObject::TableName(name) = &insert.table else { return Ok(None) };
    let Some(table_name) = last_ident(name) else { return Ok(None) };
    if resolve_translation_table(schema, name)?.is_none() && resolve_view(name, schema)?.is_none() {
        return Ok(None);
    }
    let exposed = insert.table_alias.as_ref().map_or(table_name, |alias| &alias.alias);
    Ok(Some((exposed, insert_relation_query(insert, name))))
}

/// The column each value of `insert`'s rows fills, in order, the columns
/// `query` selects from the written relation when the statement lists none.
fn written_columns<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    query: &Query,
    scope: &ColumnScope<'_, '_, DB>,
) -> Vec<Option<Ident>> {
    if !insert.columns.is_empty() {
        return insert.columns.iter().map(|column| last_ident(column).cloned()).collect();
    }
    scope
        .scope_for_query(query)
        .into_iter()
        .flat_map(|root| root.outputs())
        .map_while(|output| {
            match output {
                QueryOutput::Column { name, .. } => {
                    Some(name.map(|(name, quoted)| {
                        if quoted { Ident::with_quote('"', name) } else { Ident::new(name) }
                    }))
                }
                QueryOutput::Unexpanded { .. } => None,
            }
        })
        .collect()
}

/// Refuses `INSERT ... DEFAULT VALUES` when a `NOT NULL` column has no
/// declared default.
///
/// SQLite fills the primary key from its implicit rowid, which PostgreSQL has
/// no counterpart for, so the emitted statement would fail at the server with
/// a not-null violation.
fn refuse_default_values_without_defaults<DB: sql_traits::traits::DatabaseLike>(
    insert: &Insert,
    schema: &DB,
) -> Result<(), Error> {
    if insert.source.is_some() || !insert.columns.is_empty() || !insert.assignments.is_empty() {
        return Ok(());
    }
    let TableObject::TableName(name) = &insert.table else { return Ok(()) };
    let Ok(Some(target)) = resolve_translation_table(schema, name) else { return Ok(()) };
    let without_default = target.columns(schema).ok().and_then(|mut columns| {
        columns.find(|column| {
            column.is_nullable(schema).is_ok_and(|nullable| !nullable) && !column.has_default()
        })
    });
    match without_default {
        Some(column) => {
            Err(Error::reverse_refusal(format!(
                "INSERT DEFAULT VALUES into '{name}' requires a PostgreSQL default for every NOT \
             NULL column; column '{}' has none. SQLite fills the primary key from its implicit \
             rowid, which has no PostgreSQL equivalent. Use an explicit VALUES clause instead.",
                column.column_name()
            )))
        }
        None => Ok(()),
    }
}

impl ReverseTranslator for Insert {
    type PostgresEntry = Insert;

    #[allow(clippy::too_many_lines)]
    fn reverse_translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
    ) -> Result<Self::PostgresEntry, Error> {
        // Databricks SQL, parseable in every dialect since upstream #2403;
        // the rebuild below would silently drop the name-matched columns.
        if self.by_name {
            return Err(Error::reverse_refusal(
                "BY NAME is Databricks SQL, and neither SQLite nor PostgreSQL parses the clause. \
                 List the target columns and match the source to them by position.",
            ));
        }

        // Hive and Databricks; SQLite parses it only by dialect leniency,
        // and PostgreSQL has no OVERWRITE clause either.
        if self.overwrite {
            return Err(Error::reverse_refusal(
                "INSERT OVERWRITE is Hive and Databricks SQL, and neither PostgreSQL nor SQLite \
                 parses it. Truncate the table and insert, or stage and swap.",
            ));
        }

        // MySQL and Hive spelling; neither PostgreSQL nor SQLite parses the
        // keyword, and passing it through would emit a statement PG refuses.
        if self.has_table_keyword {
            return Err(Error::reverse_refusal(
                "INSERT INTO TABLE is MySQL and Hive SQL; PostgreSQL and SQLite both write \
                 INSERT INTO <table> without the keyword.",
            ));
        }

        // Refuse SQLite database qualifiers (main.t, temp.t) and system tables.
        if let TableObject::TableName(name) = &self.table {
            refuse_sqlite_specific_names(name)?;
        }

        refuse_default_values_without_defaults(self, schema)?;

        let written = written_relation(self, schema)?;
        let target_scope = written
            .as_ref()
            .map(|(_, query)| ColumnScope::from_query(query, schema, IdentifierCase::AsWritten))
            .transpose()?;
        let scoped = target_scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options);
        // Reverse translate the source (VALUES or SELECT)
        let source = self
            .source
            .as_ref()
            .map(|q| q.reverse_translate(schema, options))
            .transpose()?
            .map(Box::new);

        // Reverse translate partitioned expressions if present
        let partitioned = self
            .partitioned
            .as_ref()
            .map(|exprs| {
                exprs
                    .iter()
                    .map(|e| e.reverse_translate(schema, options))
                    .collect::<Result<Vec<_>, _>>()
            })
            .transpose()?;

        // Reverse translate RETURNING clause if present
        let returning = translate_returning::<Reverse, DB>(
            self.returning.as_deref(),
            schema,
            options,
            &mut |_| {},
        )?;

        // Reverse translate assignments if present
        let assignments = self
            .assignments
            .iter()
            .map(|assignment| {
                Ok(sqlparser::ast::Assignment {
                    target: assignment.target.clone(),
                    value: assignment.value.reverse_translate(schema, options)?,
                })
            })
            .collect::<Result<Vec<_>, Error>>()?;

        let table = match &self.table {
            TableObject::TableName(_) | TableObject::TableQuery(_) => self.table.clone(),
            // PostgreSQL inserts into a table or a view, never into a call, so
            // carrying the call across would emit a statement it refuses to
            // parse. Refused for the shape rather than for the callee, which is
            // what the `OR REPLACE` path already did once it resolved the
            // target.
            TableObject::TableFunction(func) => {
                return Err(Error::reverse_refusal(format!(
                    "INSERT into a table function is not supported: PostgreSQL inserts into a \
                     table or a view, and `{func}` is neither."
                )));
            }
        };

        let mut insert = Insert {
            insert_token: self.insert_token.clone(),
            optimizer_hints: self.optimizer_hints.clone(),
            or: None, // Will be set below based on conversion
            ignore: self.ignore,
            into: self.into,
            table,
            table_alias: self.table_alias.clone(),
            columns: self.columns.clone(),
            overwrite: false,
            source,
            assignments,
            partitioned,
            after_columns: self.after_columns.clone(),
            overriding: self.overriding,
            has_table_keyword: self.has_table_keyword,
            on: self.on.clone(),
            returning,
            output: self.output.clone(),
            replace_into: self.replace_into,
            by_name: false,
            priority: self.priority,
            insert_alias: self.insert_alias.clone(),
            settings: self.settings.clone(),
            format_clause: self.format_clause.clone(),
            multi_table_insert_type: self.multi_table_insert_type.clone(),
            multi_table_into_clauses: self.multi_table_into_clauses.clone(),
            multi_table_when_clauses: self.multi_table_when_clauses.clone(),
            multi_table_else_clause: self.multi_table_else_clause.clone(),
        };

        // Handle SQLite's INSERT OR IGNORE/REPLACE → PostgreSQL ON CONFLICT
        if let Some(or_clause) = &self.or {
            match or_clause {
                SqliteOnConflict::Ignore => {
                    // INSERT OR IGNORE → INSERT ... ON CONFLICT DO NOTHING
                    insert.on = Some(OnInsert::OnConflict(OnConflict {
                        conflict_target: None,
                        action: OnConflictAction::DoNothing,
                    }));
                }
                SqliteOnConflict::Replace => {
                    // INSERT OR REPLACE deletes the conflicting row and inserts
                    // a new one, so every column not named
                    // in the INSERT list reverts to its
                    // default. We must set those columns to DEFAULT in the DO
                    // UPDATE clause; DO NOTHING would
                    // silently preserve the old values.
                    //
                    // The update only stands in for the delete where nothing
                    // observes the delete, which is what the check enforces.
                    let resolved_table = resolve_insert_table(schema, &self.table)?;
                    reject_unfaithful_replace(schema, resolved_table)?;
                    let table_name = resolved_table.table_name().to_string();
                    let pk_columns = get_primary_key_columns(schema, resolved_table)?;
                    let column_idents: Vec<Ident> = self
                        .columns
                        .iter()
                        .filter_map(|c| {
                            c.0.last().and_then(sqlparser::ast::ObjectNamePart::as_ident).cloned()
                        })
                        .collect();
                    let insert_columns =
                        resolve_insert_columns(schema, resolved_table, &column_idents)?;
                    let all_table_columns: Vec<String> = resolved_table
                        .columns(schema)?
                        .map(|c| c.column_name().to_string())
                        .collect();
                    insert.on = Some(build_upsert_on_conflict(
                        &table_name,
                        &pk_columns,
                        &insert_columns,
                        &all_table_columns,
                    )?);
                }
                // INSERT OR FAIL and INSERT OR ABORT abort on conflict, which
                // is exactly what a plain PostgreSQL INSERT does, so the OR
                // clause is dropped and `insert.on` stays None. INSERT OR
                // ROLLBACK also aborts but additionally rolls back any
                // enclosing transaction, a behaviour that cannot be replicated
                // in PostgreSQL from within a single statement, yet the safest
                // translation is still a plain INSERT rather than a silent
                // mutation.
                SqliteOnConflict::Rollback | SqliteOnConflict::Abort | SqliteOnConflict::Fail => {}
            }
        }

        // Qualify bare DO UPDATE column refs so PostgreSQL resolves them to the
        // target row.
        if let Some(OnInsert::OnConflict(on_conflict)) = &self.on
            && let OnConflictAction::DoUpdate(do_update) = &on_conflict.action
        {
            let mut translated = translate_on_conflict_do_update::<Reverse, DB>(
                do_update,
                schema,
                options,
                &crate::impls::shared_helpers::ColumnRewrites::default(),
                &mut |_| {},
            )?;
            let mut conflict_target = on_conflict.conflict_target.clone();
            translate_conflict_predicate::<Reverse, DB>(
                &mut conflict_target,
                schema,
                options,
                &mut |_| {},
            )?;
            if let TableObject::TableName(target) = &self.table
                && let Some(target) = last_ident(target)
            {
                qualify_do_update_column_refs(&mut translated, &target.value);
            }
            insert.on = Some(OnInsert::OnConflict(OnConflict {
                conflict_target,
                action: OnConflictAction::DoUpdate(translated),
            }));
        }
        if let Some(OnInsert::OnConflict(OnConflict {
            conflict_target,
            action: OnConflictAction::DoNothing,
        })) = &mut insert.on
        {
            translate_conflict_predicate::<Reverse, DB>(
                conflict_target,
                schema,
                options,
                &mut |_| {},
            )?;
        }

        // Minor units back to decimals, storage wrappers back to the declared
        // type, each column read through the target as the statement exposes
        // it.
        if let (Some((relation, query)), Some(scope)) = (&written, &target_scope) {
            let columns = written_columns(self, query, scope);
            if let Some(source) = insert.source.as_deref_mut() {
                for_each_insert_position(source.body.as_mut(), &columns, &mut |column, value| {
                    let Some(column) = column else { return Ok(value) };
                    reverse_written_value(value, &written_column(relation, column), schema, options)
                })?;
            }
            if let Some(OnInsert::OnConflict(OnConflict {
                action: OnConflictAction::DoUpdate(do_update),
                ..
            })) = &mut insert.on
            {
                for assignment in &mut do_update.assignments {
                    reverse_written_assignment(assignment, relation, schema, options)?;
                }
            }
        }

        Ok(insert)
    }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::{structs::ParserDB, traits::TableLike};
    use sqlparser::{
        ast::{
            Assignment, AssignmentTarget, Ident, ObjectName, ObjectNamePart,
            ObjectNamePartFunction, TableObject,
        },
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use super::resolve_insert_table;
    use crate::{
        errors::Error,
        impls::test_fixtures::{empty_schema, parse_expr, parse_insert},
        prelude::{Pg2SqliteOptions, ReverseTranslator},
    };

    fn schema_from_sql(sql: &str) -> ParserDB {
        let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("sql should parse");
        ParserDB::from_statements(statements, "test".to_string()).expect("schema should build")
    }

    fn table_object(parts: &[&str]) -> TableObject {
        TableObject::TableName(ObjectName(
            parts
                .iter()
                .map(|part| ObjectNamePart::Identifier(Ident::new(*part)))
                .collect::<Vec<_>>(),
        ))
    }

    #[test]
    fn reverse_translate_insert_translates_assignment_values() {
        let mut insert = parse_insert("INSERT INTO users(id) VALUES (1)");
        insert.assignments = vec![Assignment {
            target: AssignmentTarget::ColumnName(ObjectName(vec![ObjectNamePart::Identifier(
                Ident::new("name"),
            )])),
            value: parse_expr("char(65)"),
        }];

        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let reversed =
            insert.reverse_translate(&schema, &options).expect("insert should reverse-translate");

        assert_eq!(reversed.assignments.len(), 1);
        assert_eq!(reversed.assignments[0].value.to_string(), "chr(65)");
    }

    #[test]
    fn reverse_do_nothing_translates_partial_index_predicate() {
        let schema = schema_from_sql("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)");
        let insert = parse_insert(
            "INSERT INTO users (id, name) VALUES (1, 'A') \
             ON CONFLICT (name) WHERE name = char(65) DO NOTHING",
        );
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let translated = insert.reverse_translate(&schema, &options).unwrap();
        assert_eq!(
            translated.to_string(),
            "INSERT INTO users (id, name) VALUES (1, 'A') \
             ON CONFLICT(name) WHERE name = chr(65) DO NOTHING"
        );
    }

    #[test]
    fn reverse_do_nothing_refuses_untranslatable_partial_index_predicate() {
        let schema = schema_from_sql("CREATE TABLE users (id INTEGER PRIMARY KEY, name TEXT)");
        let insert = parse_insert(
            "INSERT INTO users (id, name) VALUES (1, 'A') \
             ON CONFLICT (name) WHERE name = randomblob(1) DO NOTHING",
        );
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let error = insert.reverse_translate(&schema, &options).unwrap_err();
        assert!(error.to_string().contains("randomblob"));
    }

    /// Upstream sqlparser #2403 parses `BY NAME` for every dialect, so SQLite
    /// text carrying the Databricks clause reaches this direction; the rebuild
    /// would silently drop the name-matched columns.
    #[test]
    fn reverse_translate_rejects_databricks_by_name() {
        let mut insert = parse_insert("INSERT INTO users(id) SELECT 1");
        insert.by_name = true;

        let schema = empty_schema();
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let err = insert
            .reverse_translate(&schema, &options)
            .expect_err("BY NAME has no PostgreSQL form");

        assert!(err.to_string().contains("BY NAME"), "the refusal should name BY NAME: {err}");
    }

    /// Upstream sqlparser parses `INSERT OVERWRITE` under SQLiteDialect; the
    /// clause belongs to neither engine, and passing it through would emit a
    /// statement PostgreSQL refuses.
    #[test]
    fn reverse_translate_rejects_hive_insert_overwrite() {
        let schema = schema_from_sql("CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let mut insert = parse_insert("INSERT INTO t (id) SELECT 1");
        insert.overwrite = true;
        let err = insert
            .reverse_translate(&schema, &options)
            .expect_err("OVERWRITE belongs to neither engine");
        assert!(err.to_string().contains("OVERWRITE"), "{err}");
    }

    /// `INSERT INTO TABLE` parses under SQLiteDialect by leniency only; the
    /// rebuild would carry the keyword into PostgreSQL output it rejects.
    #[test]
    fn reverse_translate_refuses_table_keyword_before_target() {
        let schema = schema_from_sql("CREATE TABLE t (id INTEGER PRIMARY KEY);");
        let options = crate::options::TranslationContext::from_owned(Pg2SqliteOptions::default());
        let mut insert = parse_insert("INSERT INTO t (id) SELECT 1");
        insert.has_table_keyword = true;
        let err = insert
            .reverse_translate(&schema, &options)
            .expect_err("TABLE keyword is foreign to both engines");
        assert!(err.to_string().contains("INSERT INTO TABLE"), "{err}");
    }

    #[test]
    fn resolve_insert_table_accepts_unqualified_and_public_names() {
        let schema = schema_from_sql("CREATE TABLE users(id INT PRIMARY KEY);");

        let unqualified = resolve_insert_table(&schema, &table_object(&["users"]))
            .expect("unqualified table should resolve");

        assert_eq!(unqualified.table_name(), "users");

        let public_qualified = resolve_insert_table(&schema, &table_object(&["public", "users"]))
            .expect("public-qualified table should resolve");
        assert_eq!(public_qualified.table_name(), "users");
    }

    #[test]
    fn resolve_insert_table_rejects_unknown_non_public_schema_name() {
        let schema = schema_from_sql("CREATE TABLE users(id INT PRIMARY KEY);");

        let err = resolve_insert_table(&schema, &table_object(&["my_custom_app", "users"]))
            .expect_err("non-public schema should be rejected");
        assert!(matches!(err, Error::UnsupportedSchemaQualification { .. }));
        assert!(err.to_string().contains("does not resolve in the translation schema"));
    }

    #[test]
    fn resolve_insert_table_accepts_resolvable_non_public_schema_name() {
        let schema = schema_from_sql(
            "CREATE SCHEMA my_custom_app; CREATE TABLE my_custom_app.users(id INT PRIMARY KEY);",
        );

        let resolved = resolve_insert_table(&schema, &table_object(&["my_custom_app", "users"]))
            .expect("known schema-qualified table should resolve");
        assert_eq!(resolved.table_schema(), Some("my_custom_app"));
        assert_eq!(resolved.table_name(), "users");
    }

    #[test]
    fn resolve_insert_table_rejects_non_identifier_table_segment() {
        let schema = schema_from_sql("CREATE TABLE users(id INT PRIMARY KEY);");
        let table = TableObject::TableName(ObjectName(vec![ObjectNamePart::Function(
            ObjectNamePartFunction { name: Ident::new("remote"), args: vec![] },
        )]));

        let err = resolve_insert_table(&schema, &table)
            .expect_err("function-style segment should be rejected");
        assert!(matches!(err, Error::UnsupportedSchemaQualification { .. }));
        assert!(err.to_string().contains("table segment must be an identifier"));
    }
}
