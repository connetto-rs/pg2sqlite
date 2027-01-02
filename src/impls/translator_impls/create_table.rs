//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `CreateTable` type.

use alloc::{borrow::Cow, collections::BTreeSet};

use sql_traits::{
    traits::{CheckConstraintLike, TableLike},
    utils::identifier_resolution::identifiers_match,
};
use sqlparser::ast::{
    CheckConstraint, ColumnDef, ColumnOption, ColumnOptionDef, CreateTable, CreateTableOptions,
    DataType, Expr, HiveDistributionStyle, NotNullConstraint, ObjectName, OnCommit,
    PrimaryKeyConstraint, SqliteTableOption, Statement, TableConstraint, WithData,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        ast_builder::blank_create_table,
        derived_writes::foreign_key_left_to_server,
        object_name::{
            normalize_declared_relation_name_for_sqlite, resolve_declared_table_in,
            unqualify_own_columns,
        },
        translator_impls::{
            check_roles::CheckRoles,
            column::{
                autoincrement_option, column_location, folded_primary_key, translate_column_def,
            },
            column_option::warn_no_inherit_dropped,
            hidden_referenced_rows::sqlite_actions,
            replica_filled::is_filled,
            supplied_key::{hold_placeholder, supplied_keys_of},
            trigger_slots::{TableKey, folded_ident},
        },
    },
    traits::translator::TranslatorWithContext,
    warnings::TranslationWarning,
};

/// Refuses two columns whose names differ only in ASCII case.
///
/// PostgreSQL keeps `a` and `"A"` apart, folding an unquoted name to lower
/// case and taking a quoted one as written. SQLite compares identifiers
/// case-insensitively for ASCII, so the emitted table answered `duplicate
/// column name: A` at apply, which the translation can see coming and say
/// plainly.
fn reject_case_colliding_columns(
    columns: &[sqlparser::ast::ColumnDef],
) -> Result<(), crate::errors::Error> {
    for (index, column) in columns.iter().enumerate() {
        if let Some(earlier) = columns[..index]
            .iter()
            .find(|earlier| earlier.name.value.eq_ignore_ascii_case(&column.name.value))
        {
            return Err(crate::errors::Error::forward_refusal(format!(
                "the columns {} and {} differ only in case, which PostgreSQL keeps apart and \
                 SQLite does not: it compares an identifier case-insensitively for ASCII \
                 letters, so the emitted table would answer `duplicate column name`. Rename one \
                 of them.",
                earlier.name, column.name
            )));
        }
    }
    Ok(())
}

/// A kind of PostgreSQL table SQLite has no form for, in the order the
/// translation checks them.
pub(crate) enum TableKind<'a> {
    /// `INHERITS (...)`, since SQLite has no table inheritance.
    Inheriting,
    /// `PARTITION OF`, since SQLite has no partitioned tables.
    Partition,
    /// `OF type`, a table taking its columns from the composite type.
    Typed(&'a dyn core::fmt::Display),
    /// `PARTITION BY`, a partitioned parent, which SQLite cannot express any
    /// more than the partitions it would carry.
    Partitioned,
}

impl TableKind<'_> {
    /// The refusal of the table `table_name` of this kind.
    pub(crate) fn refusal(&self, table_name: &dyn core::fmt::Display) -> crate::errors::Error {
        crate::errors::Error::forward_refusal(match self {
            Self::Inheriting => {
                format!(
                    "CREATE TABLE {table_name} ... INHERITS (...) cannot be translated to SQLite. \
                     SQLite has no table inheritance. Spell out the inherited columns explicitly."
                )
            }
            Self::Partition => {
                format!(
                    "CREATE TABLE {table_name} PARTITION OF ... cannot be translated to SQLite. \
                     SQLite has no partitioned tables."
                )
            }
            Self::Typed(of_type) => {
                format!(
                    "CREATE TABLE {table_name} OF {of_type} cannot be translated to SQLite. \
                     SQLite has no typed tables. Spell out the columns of {of_type} explicitly."
                )
            }
            Self::Partitioned => {
                format!(
                    "CREATE TABLE {table_name} ... PARTITION BY cannot be translated to SQLite. \
                     SQLite has no partitioned tables."
                )
            }
        })
    }
}

/// `table` with its checks moved after its other constraints in name order,
/// since PostgreSQL reports the first broken check by name and SQLite the
/// first as written. A check `written` names no PostgreSQL name for keeps
/// the table as written.
///
/// # Errors
///
/// Propagates a failed schema lookup.
fn checks_in_name_order<'t, DB: sql_traits::traits::DatabaseLike>(
    table: &'t CreateTable,
    written: &DB,
    options: &crate::options::TranslationContext<'_, DB>,
) -> Result<Cow<'t, CreateTable>, crate::errors::Error> {
    let column_checks = table.columns.iter().flat_map(|column| {
        column.options.iter().filter_map(|option| {
            match &option.option {
                ColumnOption::Check(check) => {
                    Some((check.name.as_ref().or(option.name.as_ref()), check))
                }
                _ => None,
            }
        })
    });
    let table_checks = table.constraints.iter().filter_map(|constraint| {
        match constraint {
            TableConstraint::Check(check) => Some((check.name.as_ref(), check)),
            _ => None,
        }
    });
    let written_checks: Vec<_> = column_checks.chain(table_checks).collect();
    if written_checks.len() < 2 {
        return Ok(Cow::Borrowed(table));
    }
    let stored = crate::impls::object_name::resolve_declared_table(written, written, table)?;
    let catalog_options = options.with_catalog_expression();
    let check_options = catalog_options.without_subqueries();
    let translated = |expression: &Expr| {
        sqlparser_expr_eval::minimal_parentheses(expression.clone())
            .translate_with_warnings(written, &check_options, &mut |_| {})
            .ok()
            .map(|condition| condition.to_string())
    };
    let stored_checks = stored.map(|stored| stored.check_constraints(written)).transpose()?;
    let mut held = Vec::new();
    for check in stored_checks.into_iter().flatten() {
        let name = check.constraint_name(written)?;
        held.push(name.map(|name| (name.into_owned(), translated(check.expression(written)))));
    }
    let mut names: Vec<Option<String>> = vec![None; written_checks.len()];
    // Explicit names first, so an unnamed check cannot take a named one's
    // entry.
    for (slot, (written_name, _)) in names.iter_mut().zip(&written_checks) {
        if let Some(written_name) = written_name {
            let folded = folded_ident(written_name);
            let position = held
                .iter()
                .position(|entry| entry.as_ref().is_some_and(|(name, _)| *name == folded));
            *slot = position.and_then(|position| held[position].take()).map(|(name, _)| name);
        }
    }
    for (slot, (written_name, check)) in names.iter_mut().zip(&written_checks) {
        if written_name.is_none() {
            let condition = translated(&check.expr);
            let position = held.iter().position(|entry| {
                entry.as_ref().is_some_and(|(_, held)| held.is_some() && *held == condition)
            });
            *slot = position.and_then(|position| held[position].take()).map(|(name, _)| name);
        }
    }
    let Some(mut ordered_checks) = names
        .into_iter()
        .zip(written_checks)
        .map(|(name, (written_name, check))| {
            name.map(|name| {
                (name, CheckConstraint { name: written_name.cloned(), ..check.clone() })
            })
        })
        .collect::<Option<Vec<_>>>()
    else {
        return Ok(Cow::Borrowed(table));
    };
    if ordered_checks.is_sorted_by(|first, second| first.0 <= second.0) {
        return Ok(Cow::Borrowed(table));
    }
    ordered_checks.sort_by(|first, second| first.0.cmp(&second.0));
    let mut ordered = table.clone();
    for column in &mut ordered.columns {
        column.options.retain(|option| !matches!(option.option, ColumnOption::Check(_)));
    }
    ordered.constraints.retain(|constraint| !matches!(constraint, TableConstraint::Check(_)));
    ordered
        .constraints
        .extend(ordered_checks.into_iter().map(|(_, check)| TableConstraint::Check(check)));
    Ok(Cow::Owned(ordered))
}

/// Refuses tables whose columns are all generated expressions.
pub(crate) fn reject_all_generated_columns(
    table: &CreateTable,
) -> Result<(), crate::errors::Error> {
    if !table.columns.is_empty()
        && table.columns.iter().all(|column| {
            column.options.iter().any(|option| {
                matches!(option.option, ColumnOption::Generated { generation_expr: Some(_), .. })
            })
        })
    {
        return Err(crate::errors::Error::forward_refusal(format!(
            "SQLite requires at least one non-generated column in table {}. Add a plain column.",
            table.name
        )));
    }
    Ok(())
}

impl crate::traits::translator::TranslatorWithContext for CreateTable {
    type SQLiteEntry = CreateTable;

    #[allow(clippy::too_many_lines)]
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &crate::options::TranslationContext<'_, DB>,
        emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        // A constraint check, a computed column and a default all name this
        // table's own columns, and there is no query around them, so the table
        // being defined is the scope every expression below resolves against.
        let written = options.written_schema().unwrap_or(schema);
        let table_scope = crate::options::table_column_scope(
            crate::impls::object_name::resolve_declared_table(written, written, self)?,
            written,
        );
        let scoped = table_scope.as_ref().map(|scope| options.with_scope(scope));
        let options = scoped.as_ref().unwrap_or(options);
        let ordered = checks_in_name_order(self, written, options)?;
        // LIKE t is the most dangerous unsupported clause: SQLite would parse
        // it as a column named LIKE of type t and silently create a
        // table with the wrong schema. Reject before emitting anything.
        if self.like.is_some() {
            let table_name = self.name.to_string();
            return Err(crate::errors::Error::forward_refusal(format!(
                "CREATE TABLE {table_name} (LIKE ...) cannot be translated to SQLite. \
                 SQLite would silently accept LIKE as a column name and create a table \
                 with a completely wrong schema. Spell out the columns explicitly instead."
            )));
        }

        let kind = [
            self.inherits.is_some().then_some(TableKind::Inheriting),
            self.partition_of.is_some().then_some(TableKind::Partition),
            self.of_type.as_ref().map(|of_type| TableKind::Typed(of_type)),
            self.partition_by.is_some().then_some(TableKind::Partitioned),
        ]
        .into_iter()
        .flatten()
        .next();
        if let Some(kind) = kind {
            return Err(kind.refusal(&self.name));
        }

        if self.columns.is_empty() && self.query.is_none() {
            return Err(crate::errors::Error::forward_refusal(
                "SQLite tables require at least one output column".to_string(),
            ));
        }

        reject_all_generated_columns(self)?;

        reject_foreign_create_table_modifiers(self)?;

        // GLOBAL and LOCAL are SQL-standard noise words PostgreSQL accepts and
        // ignores before TEMPORARY, measured on 16, so clearing them is
        // provably neutral. A bare GLOBAL without TEMPORARY is refused above,
        // since PostgreSQL rejects that spelling.
        if let Some(global) = self.global {
            emit(TranslationWarning::LossyDrop {
                construct: if global { "GLOBAL" } else { "LOCAL" }.to_string(),
                reason: "PostgreSQL accepts and ignores the word before TEMPORARY, and SQLite \
             has no spelling for it, so it was dropped and the table stays \
             temporary."
                    .to_string(),
            });
        }

        // ON COMMIT PRESERVE ROWS is PostgreSQL's own default for a temporary
        // table, and a SQLite temporary table keeps its rows across
        // transactions anyway, so clearing it changes nothing. The other two
        // dispositions empty or drop the table at commit, which SQLite cannot
        // express, and are refused before the batch is applied.
        if matches!(self.on_commit, Some(OnCommit::PreserveRows)) {
            emit(TranslationWarning::LossyDrop {
                construct: "ON COMMIT PRESERVE ROWS".to_string(),
                reason: "SQLite has no ON COMMIT clause. PRESERVE ROWS is what a SQLite \
             temporary table does anyway, so the clause was dropped."
                    .to_string(),
            });
        }

        // PostgreSQL storage parameters, WITH (fillfactor = 70) and friends,
        // tune the storage engine and never change results, so they are
        // dropped with a warning rather than carried into SQLite, which
        // rejects the clause outright. The other option spellings are foreign
        // and refused above.
        if let CreateTableOptions::With(_) = &self.table_options {
            emit(TranslationWarning::LossyDrop {
                construct: self.table_options.to_string(),
                reason: "PostgreSQL storage parameters tune the storage engine and do not \
             change results, and SQLite has no equivalent clause, so they were \
             dropped."
                    .to_string(),
            });
        }

        // WITH DATA on CREATE TABLE AS restates what both databases do by
        // default, so dropping the words changes nothing. WITH NO DATA would
        // change the table's contents and is refused above.
        if matches!(self.with_data, Some(WithData { data: true, statistics: None })) {
            emit(TranslationWarning::LossyDrop {
                construct: "WITH DATA".to_string(),
                reason: "CREATE TABLE AS populates the new table in both databases, so the \
             clause restates the default and was dropped."
                    .to_string(),
            });
        }

        // UNLOGGED is a durability hint with no SQLite equivalent. Drop it and
        // warn.
        if self.unlogged {
            emit(TranslationWarning::LossyDrop {
                construct: "UNLOGGED".to_string(),
                reason: "SQLite has no UNLOGGED durability setting so the modifier was dropped \
             and the table is created as a regular table."
                    .to_string(),
            });
        }

        // STRICT mode is only valid for regular CREATE TABLE, not CREATE TABLE
        // AS SELECT.
        let is_ctas = self.query.is_some();

        let query = match &self.query {
            Some(query) => {
                let written = options.written_schema().unwrap_or(schema);
                let pinned = super::view_outputs::pin_outputs(query, written)?;
                Some(Box::new(pinned.translate_with_warnings(schema, options, emit)?))
            }
            None => None,
        };

        // The primary key as the table constraints declare it, which a column
        // on its own cannot see and which decides whether it is SQLite's rowid
        // alias. A column that spells `PRIMARY KEY` inline is recognised by
        // `translate_column_def` itself.
        let table_primary_key: Vec<&PrimaryKeyConstraint> = self
            .constraints
            .iter()
            .filter_map(|constraint| {
                match constraint {
                    TableConstraint::PrimaryKey(primary_key) => Some(primary_key),
                    _ => None,
                }
            })
            .collect();
        // A table-level NOT NULL is the column's own requirement and lands on
        // the column, so it is kept out of the constraint list below.
        let table_not_nulls: Vec<&NotNullConstraint> = self
            .constraints
            .iter()
            .filter_map(|constraint| {
                match constraint {
                    TableConstraint::NotNull(not_null) => Some(not_null),
                    _ => None,
                }
            })
            .collect();
        // A key folded onto its identity column so it can carry
        // `AUTOINCREMENT` must not also stay a table constraint.
        let folded_key = self
            .columns
            .iter()
            .any(|column| folded_primary_key(column, &table_primary_key, schema).is_some());

        reject_case_colliding_columns(&self.columns)?;
        // `blank_create_table` names every field, so a field added upstream
        // fails to compile there, and every clause refused by the checks above
        // keeps its blank default.
        let mut created_table = blank_create_table(normalize_declared_relation_name_for_sqlite(
            schema,
            &self.name,
            self.temporary,
        )?);
        let check_roles = resolve_declared_table_in(schema, options, self)?
            .map(|table| CheckRoles::of(table, schema, options))
            .transpose()?
            .flatten();
        let checking = check_roles.as_ref().map(|roles| options.with_check_roles(roles));
        let options = checking.as_ref().unwrap_or(options);
        // The table definition itself, translated.
        created_table.columns = ordered
            .columns
            .iter()
            .map(|c| translate_column_def(c, &self.name, &table_primary_key, schema, options, emit))
            .collect::<Result<Vec<_>, _>>()?;
        for constraint in &ordered.constraints {
            match constraint {
                TableConstraint::NotNull(_) => {}
                TableConstraint::PrimaryKey(_) if folded_key => {}
                TableConstraint::ForeignKey(key)
                    if foreign_key_left_to_server(
                        &key.foreign_table,
                        key.referred_columns
                            .iter()
                            .map(|column| (column.value.as_str(), column.quote_style.is_some())),
                        (
                            key.name.as_ref().map(|name| name.value.as_str()),
                            key.columns.iter().map(|column| column.value.as_str()),
                        ),
                        &self.name,
                        schema,
                        options,
                        emit,
                    )? => {}
                _ => {
                    let native = match constraint {
                        TableConstraint::ForeignKey(key) => {
                            sqlite_actions(key, &key.columns, &self.name, schema, options)?
                                .map(TableConstraint::ForeignKey)
                        }
                        _ => None,
                    };
                    created_table.constraints.extend(
                        native
                            .as_ref()
                            .unwrap_or(constraint)
                            .translate_with_warnings(schema, options, emit)?,
                    );
                }
            }
        }
        apply_table_not_null(&mut created_table, &table_not_nulls, &self.name, emit)?;
        created_table.query = query;
        // SQLite STRICT mode enforces type checking (not valid on CTAS).
        // The source carries no table options, refused above.
        created_table.sqlite_table_options.options =
            if is_ctas { Vec::new() } else { vec![SqliteTableOption::Strict] };
        // Legal in both databases and carried through unchanged.
        created_table.temporary = self.is_temporary();
        created_table.if_not_exists = self.if_not_exists;

        let mut pk_column_names = BTreeSet::new();

        for constraint in &created_table.constraints {
            if let TableConstraint::PrimaryKey(pk_constraint) = constraint {
                for col in &pk_constraint.columns {
                    if let sqlparser::ast::Expr::Identifier(ident) = &col.column.expr {
                        pk_column_names.insert(ident.value.clone());
                    }
                }
            }
        }

        for col in &created_table.columns {
            for option in &col.options {
                if let ColumnOption::PrimaryKey(_) = &option.option {
                    pk_column_names.insert(col.name.value.clone());
                }
            }
        }

        for col in &mut created_table.columns {
            if pk_column_names.contains(&col.name.value)
                && !col.options.iter().any(|o| matches!(o.option, ColumnOption::NotNull))
            {
                col.options.push(ColumnOptionDef { name: None, option: ColumnOption::NotNull });
            }
        }

        // `INT` keeps a key a trigger assigns apart from the `rowid`, which the
        // trigger and what judges the row after it find the row by, and a key
        // with a default, which SQLite ignores on the `rowid`. A numbered key
        // has no other source than the `rowid`.
        let mut keys = created_table
            .columns
            .iter_mut()
            .filter(|column| pk_column_names.contains(&column.name.value));
        if let (Some(key), None) = (keys.next(), keys.next())
            && key.data_type == DataType::Integer(None)
            && !key.options.contains(&autoincrement_option())
            && (key.options.iter().any(|option| matches!(option.option, ColumnOption::Default(_)))
                || is_filled(&TableKey::from(self), &key.name, schema, options)?)
        {
            key.data_type = DataType::Int(None);
        }
        for key in supplied_keys_of(self, schema, options)? {
            let Some(column) = created_table
                .columns
                .iter_mut()
                .find(|column| column.name.value.eq_ignore_ascii_case(&key.column))
            else {
                continue;
            };
            match &key.placeholder {
                Some(placeholder) => hold_placeholder(column, placeholder),
                None => warn_key_required(column, &self.name, emit),
            }
        }

        unqualify_own_columns(&mut created_table.columns, &self.name);
        unqualify_own_columns(&mut created_table.constraints, &self.name);
        Ok(created_table)
    }
}

/// Warns that an insert has to write the key `column` of `table`, which a
/// `BEFORE` trigger supplies in PostgreSQL.
fn warn_key_required(
    column: &ColumnDef,
    table: &ObjectName,
    emit: crate::warnings::WarningSink<'_>,
) {
    emit(TranslationWarning::LossyDowngrade {
        construct: "PRIMARY KEY".to_string(),
        from: "a key a BEFORE trigger may supply".to_string(),
        to: "a key every INSERT writes".to_string(),
        location: column_location(column, table),
        reason: format!(
            "the replica runs the trigger once the row is written, and {} has no value outside \
             its PostgreSQL type to stand for a key not supplied yet, so an INSERT leaving it \
             out is refused.",
            column.name
        ),
    });
}

/// Carries the table-level `NOT NULL` constraints onto the columns they name.
///
/// SQLite's table-constraint grammar has no NOT NULL, and PostgreSQL 18
/// treats the clause as the column's own not-null requirement, so the column
/// keeps one NOT NULL carrying the constraint name when one is written. The
/// translation schema has already refused the spellings PostgreSQL refuses,
/// so a requirement names a declared column and agrees with the column's
/// own spelling on name and `NO INHERIT`, and the refusal stands only so a
/// matching change cannot drop the requirement in silence.
fn apply_table_not_null(
    created_table: &mut CreateTable,
    not_nulls: &[&NotNullConstraint],
    table_name: &ObjectName,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(), crate::errors::Error> {
    for not_null in not_nulls {
        let Some(column) = created_table.columns.iter_mut().find(|column| {
            identifiers_match(
                not_null.column.value.as_str(),
                not_null.column.quote_style.is_some(),
                column.name.value.as_str(),
                column.name.quote_style.is_some(),
            )
        }) else {
            return Err(crate::errors::Error::forward_refusal(format!(
                "CREATE TABLE {table_name} declares NOT NULL {} over a column the table does \
                 not declare. Name one of the table's declared columns.",
                not_null.column
            )));
        };
        warn_no_inherit_dropped("NOT NULL ... NO INHERIT", "NOT NULL", not_null.no_inherit, emit);
        // The schema build refused two different names over one column, so a
        // written name always agrees with the column's own spelling.
        match (
            column.options.iter_mut().find(|option| matches!(option.option, ColumnOption::NotNull)),
            not_null.name.as_ref(),
        ) {
            (Some(option), Some(name)) => option.name = Some(name.clone()),
            (Some(_), None) => {}
            (None, name) => {
                column
                    .options
                    .push(ColumnOptionDef { name: name.cloned(), option: ColumnOption::NotNull });
            }
        }
    }
    Ok(())
}

/// Refuses the `CREATE TABLE` modifiers that cannot reach SQLite, so
/// [`Translator::translate`](crate::traits::Translator::translate) can rebuild
/// the statement naming every field.
///
/// Two kinds land here. The foreign spellings are refused because PostgreSQL
/// rejects them, so a file carrying one is not the input this crate accepts.
/// Most cannot parse under the PostgreSQL dialect today, and all are named
/// anyway so a parser change cannot reopen the hole quietly. The rest are
/// valid PostgreSQL whose loss would change results: WITH NO DATA creates
/// the table empty, which SQLite cannot express.
///
/// GLOBAL and LOCAL before TEMPORARY, ON COMMIT PRESERVE ROWS, WITH storage
/// parameters, WITH DATA, and UNLOGGED never reach a refusal: each restates a
/// default or tunes storage without changing results, and the caller clears
/// it with a warning instead.
#[allow(clippy::too_many_lines)]
fn reject_foreign_create_table_modifiers(
    create_table: &CreateTable,
) -> Result<(), crate::errors::Error> {
    // The one refused clause whose text depends on the input.
    let sqlite_options_clause: String;
    let foreign = if create_table.global.is_some() && !create_table.temporary {
        // PostgreSQL only accepts GLOBAL and LOCAL immediately before
        // TEMPORARY, measured on 16.
        Some(if create_table.global == Some(true) {
            "GLOBAL without TEMPORARY"
        } else {
            "LOCAL without TEMPORARY"
        })
    } else if create_table.or_replace {
        // PostgreSQL replaces views and functions, never tables.
        Some("OR REPLACE, which is Snowflake")
    } else if create_table.external {
        Some("EXTERNAL, which is Hive")
    } else if create_table.dynamic {
        Some("DYNAMIC, which is Snowflake")
    } else if create_table.transient {
        Some("TRANSIENT, which is Snowflake")
    } else if create_table.volatile {
        Some("VOLATILE, which is Teradata")
    } else if create_table.iceberg {
        Some("ICEBERG, which is Snowflake")
    } else if create_table.snapshot {
        Some("SNAPSHOT, which is BigQuery")
    } else if matches!(create_table.hive_distribution, HiveDistributionStyle::PARTITIONED { .. }) {
        Some("PARTITIONED BY, which is Hive")
    } else if matches!(create_table.hive_distribution, HiveDistributionStyle::SKEWED { .. }) {
        Some("SKEWED BY, which is Hive")
    } else if create_table.hive_formats.is_some() {
        Some("ROW FORMAT, STORED AS, or LOCATION, which is Hive")
    } else if matches!(create_table.table_options, CreateTableOptions::Options(_)) {
        Some("OPTIONS(...), which is BigQuery")
    } else if matches!(create_table.table_options, CreateTableOptions::TableProperties(_)) {
        Some("TBLPROPERTIES, which is Hive")
    } else if matches!(create_table.table_options, CreateTableOptions::Plain(_)) {
        Some("a plain options list such as ENGINE, which is MySQL")
    } else if create_table.file_format.is_some() {
        Some("a STORED AS file format, which is Hive")
    } else if create_table.location.is_some() {
        Some("LOCATION, which is Hive")
    } else if create_table.clone.is_some() {
        Some("CLONE, which is Snowflake")
    } else if create_table.version.is_some() {
        Some("a table VERSION clause")
    } else if create_table.comment.is_some() {
        Some("an inline COMMENT, which is Hive")
    } else if create_table.on_cluster.is_some() {
        Some("ON CLUSTER, which is ClickHouse")
    } else if create_table.primary_key.is_some() {
        Some("a trailing PRIMARY KEY clause, which is ClickHouse")
    } else if create_table.order_by.is_some() {
        Some("a trailing ORDER BY clause, which is ClickHouse")
    } else if create_table.cluster_by.is_some() {
        Some("CLUSTER BY, which is BigQuery or Snowflake")
    } else if create_table.clustered_by.is_some() {
        Some("CLUSTERED BY, which is Hive")
    } else if create_table.copy_grants {
        Some("COPY GRANTS, which is Snowflake")
    } else if create_table.enable_schema_evolution.is_some() {
        Some("ENABLE_SCHEMA_EVOLUTION, which is Snowflake")
    } else if create_table.change_tracking.is_some() {
        Some("CHANGE_TRACKING, which is Snowflake")
    } else if create_table.data_retention_time_in_days.is_some() {
        Some("DATA_RETENTION_TIME_IN_DAYS, which is Snowflake")
    } else if create_table.max_data_extension_time_in_days.is_some() {
        Some("MAX_DATA_EXTENSION_TIME_IN_DAYS, which is Snowflake")
    } else if create_table.default_ddl_collation.is_some() {
        Some("DEFAULT_DDL_COLLATION, which is Snowflake")
    } else if create_table.with_aggregation_policy.is_some() {
        Some("WITH AGGREGATION POLICY, which is Snowflake")
    } else if create_table.with_row_access_policy.is_some() {
        Some("WITH ROW ACCESS POLICY, which is Snowflake")
    } else if create_table.with_storage_lifecycle_policy.is_some() {
        Some("WITH STORAGE LIFECYCLE POLICY, which is Snowflake")
    } else if create_table.with_tags.is_some() {
        Some("WITH TAG, which is Snowflake")
    } else if create_table.external_volume.is_some() {
        Some("EXTERNAL_VOLUME, which is Snowflake")
    } else if create_table.with_connection.is_some() {
        Some("WITH CONNECTION, which is BigQuery")
    } else if create_table.base_location.is_some() {
        Some("BASE_LOCATION, which is Snowflake")
    } else if create_table.catalog.is_some() {
        Some("CATALOG, which is Snowflake")
    } else if create_table.catalog_sync.is_some() {
        Some("CATALOG_SYNC, which is Snowflake")
    } else if create_table.storage_serialization_policy.is_some() {
        Some("STORAGE_SERIALIZATION_POLICY, which is Snowflake")
    } else if create_table.target_lag.is_some() {
        Some("TARGET_LAG, which is Snowflake")
    } else if create_table.warehouse.is_some() {
        Some("WAREHOUSE, which is Snowflake")
    } else if create_table.refresh_mode.is_some() {
        Some("REFRESH_MODE, which is Snowflake")
    } else if create_table.initialize.is_some() {
        Some("INITIALIZE, which is Snowflake")
    } else if create_table.require_user {
        Some("REQUIRE USER, which is Snowflake")
    } else if create_table.diststyle.is_some() {
        Some("DISTSTYLE, which is Redshift")
    } else if create_table.distkey.is_some() {
        Some("DISTKEY, which is Redshift")
    } else if create_table.sortkey.is_some() {
        Some("SORTKEY, which is Redshift")
    } else if create_table.backup.is_some() {
        Some("BACKUP, which is Redshift")
    } else if create_table.multiset == Some(true) {
        Some("MULTISET, which is Teradata")
    } else if create_table.multiset == Some(false) {
        Some("SET, which is Teradata")
    } else if create_table.fallback.is_some() {
        Some("FALLBACK, which is Teradata")
    } else if matches!(create_table.with_data, Some(WithData { statistics: Some(_), .. })) {
        Some("AND STATISTICS, which is Teradata")
    } else if !create_table.sqlite_table_options.options.is_empty() {
        let options = &create_table.sqlite_table_options.options;
        sqlite_options_clause = format!(
            "the SQLite table {} {}",
            if options.len() == 1 { "option" } else { "options" },
            options.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ")
        );
        Some(sqlite_options_clause.as_str())
    } else {
        None
    };

    if let Some(clause) = foreign {
        return Err(crate::errors::Error::forward_refusal(format!(
            "CREATE TABLE {} carries {clause}. PostgreSQL rejects that spelling, so a file \
             containing it is not the input this crate translates. Remove the clause.",
            create_table.name
        )));
    }

    if matches!(create_table.with_data, Some(WithData { data: false, .. })) {
        return Err(crate::errors::Error::forward_refusal(format!(
            "CREATE TABLE {} AS ... WITH NO DATA creates the table empty, and SQLite's CREATE \
             TABLE AS always populates it, so dropping the clause would change the table's \
             contents. Spell out the columns in a plain CREATE TABLE instead.",
            create_table.name
        )));
    }

    Ok(())
}

/// Refuses the first `CREATE TABLE` of `statements` whose `ON COMMIT DELETE
/// ROWS` or `ON COMMIT DROP` changes what a transaction leaves behind, which
/// SQLite cannot express.
///
/// # Errors
///
/// Returns the refusal naming the table and its clause.
pub(crate) fn reject_commit_dispositions(
    statements: &[Statement],
) -> Result<(), crate::errors::Error> {
    for statement in statements {
        let Statement::CreateTable(create_table) = statement else {
            continue;
        };
        match create_table.on_commit {
            Some(OnCommit::DeleteRows) => {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "CREATE TABLE {} ... ON COMMIT DELETE ROWS empties the table at every \
                     commit, and a SQLite temporary table always keeps its rows, so dropping \
                     the clause would change what a transaction leaves behind. Remove it and \
                     empty the table explicitly where needed.",
                    create_table.name
                )));
            }
            Some(OnCommit::Drop) => {
                return Err(crate::errors::Error::forward_refusal(format!(
                    "CREATE TABLE {} ... ON COMMIT DROP removes the table at commit, which \
                     SQLite cannot express, so dropping the clause would leave a table behind \
                     that PostgreSQL would have removed. Remove it and drop the table \
                     explicitly where needed.",
                    create_table.name
                )));
            }
            Some(OnCommit::PreserveRows) | None => {}
        }
    }
    Ok(())
}
