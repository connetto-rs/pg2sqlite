//! The columns of a backing table the acting role cannot read.
//!
//! A server holding to PostgreSQL's privileges sends a reader of part of a
//! table only the columns it may read, so the replica holds every other
//! column as NULL. The backing table therefore declares no `NOT NULL` on such
//! a column, no `CHECK` reading one and no `NULLS NOT DISTINCT` key over one.
//! The `BEFORE INSERT` trigger this module builds holds the rows the replica
//! writes itself to what the backing table no longer declares, judging the
//! default a withheld column takes. A `BEFORE UPDATE` trigger judges an
//! updated row against each such check only when the row holds every
//! withheld column the check reads, since a delivered row holds NULL there.
//! Both yield to the delivery function, which a replica storing the server's
//! rows raises, since the server already judged those rows.
//!
//! A key column stays as declared, since the replica finds a row by its key.
//! A foreign key referencing a withheld column is left to the server, since
//! the replica never holds the values it compares.

use alloc::borrow::Cow;

use sql_traits::traits::{CheckConstraintLike, ColumnLike, TableLike};
use sqlparser::ast::{
    BinaryOperator, ColumnDef, ColumnOption, CreateTable, Expr, Ident, NullsDistinctOption,
    ObjectName, Statement, TableConstraint, TriggerEvent, TriggerPeriod, UniqueConstraint,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        expr_helpers::{is_not_null, is_null},
        object_name::{
            declared_column_ident, quoted_ident, reads_column, resolve_key_parent,
            resolve_translation_table, same_identifier,
        },
        privileges::{RoleTable, has_backing_table},
        session_variable,
        translator_impls::{
            clock_check::read_through_new, rls::delivery_condition_expr, statement::negate,
        },
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The columns of one table the acting role cannot read, other than its key
/// columns.
pub(crate) struct Withheld(Vec<Ident>);

impl Withheld {
    /// The columns of `table` `grants` withholds.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        grants: &RoleTable,
    ) -> Result<Self, Error> {
        let key: Vec<Ident> =
            table.primary_key_columns(schema)?.map(declared_column_ident).collect();
        Ok(Self(
            table
                .columns(schema)?
                .filter(|column| !grants.reads(column.column_name()))
                .map(declared_column_ident)
                .filter(|column| !key.iter().any(|key| same_identifier(key, column)))
                .collect(),
        ))
    }

    /// The columns the acting role cannot read of the table `name` names,
    /// empty unless the table has a backing table.
    ///
    /// # Errors
    ///
    /// Refuses an acting role the deployment or the schema does not declare,
    /// and propagates a lookup failure.
    pub(crate) fn of_named<DB: sql_traits::traits::DatabaseLike>(
        name: &ObjectName,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        match resolve_translation_table(schema, name)? {
            Some(table) => Self::of_table(table, schema, options),
            None => Ok(Self(Vec::new())),
        }
    }

    /// The columns the acting role cannot read of `table`, empty unless the
    /// table has a backing table.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::of_named`] does.
    fn of_table<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        if session_variable::acting_role(schema, options)?.is_none()
            || !has_backing_table(table, schema, options)?
        {
            return Ok(Self(Vec::new()));
        }
        let grants = RoleTable::acting(table, schema, options)?;
        Self::of(table, schema, &grants)
    }

    pub(crate) const fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// The `columns` referenced in `target` that the acting role cannot read,
    /// in the order `columns` names them.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::of_named`] does.
    pub(crate) fn referenced_by<'name, DB: sql_traits::traits::DatabaseLike>(
        target: &ObjectName,
        columns: impl Iterator<Item = (&'name str, bool)>,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Ident>, Error> {
        // A key naming no columns references the primary key, which is never
        // withheld.
        let mut columns = columns.peekable();
        if columns.peek().is_none() {
            return Ok(Vec::new());
        }
        let Some(parent) = resolve_key_parent(schema, target)? else { return Ok(Vec::new()) };
        let withheld = Self::of_table(parent, schema, options)?;
        Ok(columns
            .filter_map(|(name, quoted)| {
                withheld
                    .0
                    .iter()
                    .find(|column| {
                        sql_traits::utils::identifier_resolution::identifiers_match(
                            &column.value,
                            column.quote_style.is_some(),
                            name,
                            quoted,
                        )
                    })
                    .map(|_| if quoted { Ident::with_quote('"', name) } else { Ident::new(name) })
            })
            .collect())
    }

    /// Whether `column` is withheld.
    pub(crate) fn holds(&self, column: &Ident) -> bool {
        self.0.iter().any(|withheld| same_identifier(withheld, column))
    }

    /// Whether `expr` reads a withheld column.
    pub(crate) fn read_by(&self, expr: &Expr) -> bool {
        self.0.iter().any(|column| reads_column(expr, column))
    }

    /// `create_table` without the `NOT NULL`s of the withheld columns, the
    /// checks reading one and the `NULLS NOT DISTINCT` of a key over one,
    /// which stays a plain key. A `NOT ENFORCED` check stays for the table
    /// translation to refuse.
    pub(crate) fn release<'t>(&self, create_table: &'t CreateTable) -> Cow<'t, CreateTable> {
        let columns: Vec<Cow<'_, ColumnDef>> =
            create_table.columns.iter().map(|column| self.release_column(column)).collect();
        let drops = |constraint: &TableConstraint| {
            match constraint {
                TableConstraint::NotNull(not_null) => self.holds(&not_null.column),
                TableConstraint::Check(check) => {
                    check.enforced != Some(false) && self.read_by(&check.expr)
                }
                _ => false,
            }
        };
        let relaxes = |unique: &UniqueConstraint| {
            unique.nulls_distinct == NullsDistinctOption::NotDistinct
                && unique.columns.iter().any(|key| self.read_by(&key.column.expr))
        };
        if columns.iter().all(|column| matches!(column, Cow::Borrowed(_)))
            && !create_table.constraints.iter().any(|constraint| {
                drops(constraint)
                    || matches!(constraint, TableConstraint::Unique(unique) if relaxes(unique))
            })
        {
            return Cow::Borrowed(create_table);
        }
        let mut released = create_table.clone();
        for (column, kept) in released.columns.iter_mut().zip(columns) {
            if let Cow::Owned(kept) = kept {
                *column = kept;
            }
        }
        released.constraints.retain(|constraint| !drops(constraint));
        for constraint in &mut released.constraints {
            if let TableConstraint::Unique(unique) = constraint
                && relaxes(unique)
            {
                unique.nulls_distinct = NullsDistinctOption::None;
            }
        }
        Cow::Owned(released)
    }

    /// `column` without its `NOT NULL` when it is withheld, and without the
    /// checks reading a withheld column.
    pub(crate) fn release_column<'c>(&self, column: &'c ColumnDef) -> Cow<'c, ColumnDef> {
        let withheld = self.holds(&column.name);
        let released = |option: &ColumnOption| {
            match option {
                ColumnOption::NotNull => withheld,
                ColumnOption::Check(check) => {
                    check.enforced != Some(false) && self.read_by(&check.expr)
                }
                _ => false,
            }
        };
        if !column.options.iter().any(|option| released(&option.option)) {
            return Cow::Borrowed(column);
        }
        let mut kept = column.clone();
        kept.options.retain(|option| !released(&option.option));
        Cow::Owned(kept)
    }

    /// The triggers on the backing table `backing` of `table` holding the
    /// rows the replica writes itself to what [`Self::release`] takes out of
    /// it, none when it takes nothing out.
    ///
    /// # Errors
    ///
    /// Refuses a check that does not translate, unless the options drop
    /// unsupported checks, and propagates a lookup failure.
    pub(crate) fn guards<DB: sql_traits::traits::DatabaseLike>(
        &self,
        table: &DB::Table,
        backing: &str,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Vec<Statement>, Error> {
        if self.is_empty() {
            return Ok(Vec::new());
        }
        let relation = table.stored_table_name();
        let columns: Vec<Ident> = table.columns(schema)?.map(declared_column_ident).collect();
        let column_refs: Vec<&Ident> = columns.iter().collect();
        let mut inserted = Vec::new();
        for column in table.columns(schema)? {
            let ident = declared_column_ident(column);
            let computed = column.generation_expression().is_some();
            if self.holds(&ident) && !column.is_nullable(schema)? && !computed {
                inserted.push(ast_builder::raise_statement(
                    "ABORT",
                    Some(&crate::write_guard::not_null_violation(column.column_name(), &relation)),
                    Some(is_null(new_column(ident))),
                ));
            }
        }

        let scope = crate::options::table_column_scope(Some(table), schema);
        let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
        let check_options = scoped.as_ref().unwrap_or(options).without_subqueries();
        let mut checks = Vec::new();
        for check in table.check_constraints(schema)? {
            let expression = check.expression(schema);
            if !check.is_enforced() || !self.read_by(expression) {
                continue;
            }
            let condition = match expression.translate_with_warnings(schema, &check_options, emit) {
                Ok(condition) => condition,
                Err(_) if options.is_remove_unsupported_check_constraints_enabled() => continue,
                Err(error) => return Err(error),
            };
            let name = check.constraint_name(schema)?.map(Cow::into_owned).unwrap_or_default();
            let held: Vec<Ident> =
                self.0.iter().filter(|column| reads_column(expression, column)).cloned().collect();
            checks.push((name, condition, held));
        }
        // PostgreSQL tests the checks in the order of their names.
        checks.sort_by(|left, right| left.0.cmp(&right.0));

        let mut updated = Vec::new();
        for (name, mut condition, held) in checks {
            read_through_new(&mut condition, &column_refs);
            let message = crate::write_guard::check_violation(&relation, &name);
            let violation = negate(condition);
            inserted.push(ast_builder::raise_statement(
                "ABORT",
                Some(&message),
                Some(violation.clone()),
            ));
            // A delivered row holds NULL in the withheld columns, so only a
            // row holding each one the check reads is judged on update.
            let judged = held.into_iter().rev().fold(violation, |judged, column| {
                Expr::BinaryOp {
                    left: Box::new(is_not_null(new_column(column))),
                    op: BinaryOperator::And,
                    right: Box::new(judged),
                }
            });
            updated.push(ast_builder::raise_statement("ABORT", Some(&message), Some(judged)));
        }

        let trigger = |verb: &str, event: TriggerEvent, body: Vec<Statement>| {
            (!body.is_empty()).then(|| {
                ast_builder::trigger(
                    ObjectName::from(vec![quoted_ident(&format!("{backing}_withheld_{verb}"))]),
                    ObjectName::from(vec![quoted_ident(backing)]),
                    TriggerPeriod::Before,
                    event,
                    true,
                    delivery_condition_expr(None, options),
                    body,
                )
            })
        };
        Ok(trigger("insert", TriggerEvent::Insert, inserted)
            .into_iter()
            .chain(trigger("update", TriggerEvent::Update(Vec::new()), updated))
            .collect())
    }
}

fn new_column(column: Ident) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new("NEW"), column])
}
