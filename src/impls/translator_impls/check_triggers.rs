//! Constraints the replica enforces with row triggers created with their
//! table, in place of the table's own `CHECK` or `NOT NULL`.
//!
//! A constraint leaves the table when SQLite cannot hold it there, as a check
//! reading the clock ([`clock_check`](super::clock_check)) or testing the keys
//! of a document ([`key_test`](super::key_test)), when a write made
//! as another role than the acting one meets a different condition
//! ([`writer_check`](super::writer_check)), when the replica
//! can judge it on some writes only, as a constraint reading a column that a
//! trigger left to the server fills on others ([`server_filled`]), or when
//! SQLite would judge it before a `BEFORE` trigger the replica runs after the
//! write fills a column it reads ([`replica_filled`](super::replica_filled)).
//! Each kind of write the constraint is enforced on gets a trigger aborting
//! with PostgreSQL's message, which yields to the delivery function when one
//! is configured, since PostgreSQL already judged a row the server wrote.
//! SQLite fires the most recently created trigger first, as
//! [`trigger_slots`](super::trigger_slots) measured, so triggers created with
//! the table run after every row trigger created later, as PostgreSQL checks
//! constraints after its `BEFORE` triggers.
//!
//! A constraint is judged by a `BEFORE` trigger on the row the statement
//! writes, and by an `AFTER` trigger on the row the table then holds when it
//! reads a filled column or when a row-security guard of the table judges that
//! row, which comes first. The `AFTER` trigger skips the filling triggers' own
//! writes, which [`reentry`](super::reentry) marks, so it judges each row
//! once, after the last of them.

use alloc::{borrow::Cow, collections::BTreeSet};
use core::ops::ControlFlow;

use sql_traits::{
    traits::{CheckConstraintLike, TableLike},
    utils::walk::walk_expressions_mut,
};
use sqlparser::ast::{
    BinaryOperator, CheckConstraint, ColumnOption, CreateTable, Cte, Expr, Ident, ObjectName,
    Statement, TableConstraint, TriggerEvent, TriggerPeriod, Value, With,
    helpers::attached_token::AttachedToken,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder,
        object_name::{
            last_ident_value_or_display, quoted_ident, reads_column, resolve_declared_table,
        },
        query_builder::{aliased_table_factor, from_relation, single_expr_query},
        role_arms::{self, Arm},
        role_set::{RoleSet, for_roles},
        translator_impls::{
            check_roles::{CheckRoles, Held},
            clock_check::{read_through_new, split_clock_checks},
            create_trigger::{translate_for_writers, translate_raising},
            definer::{action_owner, owners_reaching},
            hidden_referenced_rows::receives_key_updates,
            key_test::{split_key_checks, tests_keys},
            reentry::{marker_table, unmarked},
            replica_filled::Filled,
            rls::delivery_condition_expr,
            server_filled,
            trigger_slots::{TableKey, folded},
            writer_check::split_writer_checks,
        },
    },
    options::TranslationContext,
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

const VERB_INSERT: &str = "insert";
const VERB_UPDATE: &str = "update";

/// The alias of the table holding the judged row, which a condition reading
/// that table again does not reach by the table's own name.
const STORED: &str = "pg2sqlite_stored";

/// The writes of one kind a constraint is enforced on.
#[derive(PartialEq)]
pub(crate) enum Enforced {
    /// None of them.
    Never,
    /// Every one.
    Always,
    /// Those meeting the condition, which reads the written row through `NEW`
    /// and `OLD`.
    Where(Box<Expr>),
}

/// The row a constraint is judged on.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum Judged {
    /// The row the statement writes, before it is stored.
    Written,
    /// The row the table holds once the `BEFORE` triggers the replica runs
    /// after the write have filled it.
    Stored,
}

/// A constraint of the table enforced by triggers.
#[derive(PartialEq)]
pub(crate) struct TriggerConstraint {
    /// The constraint's name as PostgreSQL names it, which names its
    /// triggers.
    pub(crate) name: String,
    /// PostgreSQL's refusal of a row breaking the constraint.
    pub(crate) message: String,
    /// The condition a row breaking the constraint meets, reading it through
    /// `NEW`.
    pub(crate) broken: Expr,
    /// The columns the constraint reads.
    pub(crate) reads: Vec<Ident>,
    pub(crate) insert: Enforced,
    pub(crate) update: Enforced,
    pub(crate) judged: Judged,
    /// Whether the constraint is a `CHECK`, which PostgreSQL judges by name
    /// after every `NOT NULL` in column order.
    pub(crate) is_check: bool,
}

/// Where a constraint sits in its table's definition.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Slot {
    /// The option at `.1` of the column at `.0`.
    Column(usize, usize),
    /// The entry at `.0` of the constraint list.
    Table(usize),
}

/// The slots of the enforced checks of `create_table` that `taken` picks.
pub(crate) fn check_slots(
    create_table: &CreateTable,
    mut taken: impl FnMut(&CheckConstraint) -> bool,
) -> Vec<Slot> {
    let mut slots = Vec::new();
    let mut take = |slot: Slot, check: &CheckConstraint| {
        if check.enforced != Some(false) && taken(check) {
            slots.push(slot);
        }
    };
    for (column_index, column) in create_table.columns.iter().enumerate() {
        for (option_index, option) in column.options.iter().enumerate() {
            if let ColumnOption::Check(check) = &option.option {
                take(Slot::Column(column_index, option_index), check);
            }
        }
    }
    for (index, constraint) in create_table.constraints.iter().enumerate() {
        if let TableConstraint::Check(check) = constraint {
            take(Slot::Table(index), check);
        }
    }
    slots
}

/// `create_table` without the constraints at `slots`.
pub(crate) fn without(create_table: &CreateTable, mut slots: Vec<Slot>) -> CreateTable {
    let mut kept = create_table.clone();
    // Last first, so every earlier slot keeps its position.
    slots.sort_unstable();
    for slot in slots.into_iter().rev() {
        match slot {
            Slot::Column(column, option) => drop(kept.columns[column].options.remove(option)),
            Slot::Table(index) => drop(kept.constraints.remove(index)),
        }
    }
    kept
}

/// The table whose checks triggers judge.
pub(crate) struct CheckedTable<'a, 'o, DB: sql_traits::traits::DatabaseLike> {
    pub(crate) name: &'a ObjectName,
    pub(crate) columns: Vec<&'a Ident>,
    /// The table as `schema` declares it.
    pub(crate) declared: Option<&'a DB::Table>,
    /// The batch's schema, holding the triggers.
    pub(crate) schema: &'a DB,
    /// The schema the statement was written against, holding the checks.
    pub(crate) written: &'a DB,
    /// The table's scope.
    pub(crate) options: &'a TranslationContext<'o, DB>,
}

impl<DB: sql_traits::traits::DatabaseLike> CheckedTable<'_, '_, DB> {
    /// The columns `expression` reads.
    pub(crate) fn reads(&self, expression: &Expr) -> Vec<Ident> {
        self.columns
            .iter()
            .filter(|column| reads_column(expression, column))
            .map(|column| (*column).clone())
            .collect()
    }

    /// The check `expression` over the written row, read through `NEW`, as
    /// each role writing the table evaluates it, raising PostgreSQL's refusal
    /// for one it denies.
    ///
    /// # Errors
    ///
    /// Fails as the translation of `expression` does.
    pub(crate) fn condition(
        &self,
        expression: &Expr,
        emit: WarningSink<'_>,
    ) -> Result<Expr, Error> {
        let translate = |options: &TranslationContext<'_, DB>, emit: WarningSink<'_>| {
            self.translate(expression, options, emit)
        };
        let relation = (self.name, self.declared);
        let Some(roles) = self.roles()? else {
            return translate_raising(&translate, relation, self.schema, self.options, emit);
        };
        let judged = |options: &TranslationContext<'_, DB>, emit: WarningSink<'_>| {
            if options.running_as().is_some() {
                return translate(options, emit);
            }
            let judged = roles.judged(&translate, Held::InTrigger, options, emit)?;
            Ok(judged.unwrap_or_else(|| Expr::Value(Value::Boolean(true).into())))
        };
        translate_for_writers(&judged, relation, None, self.schema, self.options, emit)
    }

    /// The acting roles the checks of the table judge.
    ///
    /// # Errors
    ///
    /// Fails as [`CheckRoles::of`] does.
    pub(crate) fn roles(&self) -> Result<Option<CheckRoles>, Error> {
        self.declared
            .map(|table| CheckRoles::of(table, self.schema, self.options))
            .transpose()
            .map(Option::flatten)
    }

    /// `expression` as the role `options` names evaluates it.
    fn translate(
        &self,
        expression: &Expr,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Expr, Error> {
        let subquery_free;
        // A trigger takes the subquery a key test needs.
        let options = if tests_keys(expression) {
            options
        } else {
            subquery_free = options.without_subqueries();
            &subquery_free
        };
        let mut condition = sqlparser_expr_eval::minimal_parentheses(expression.clone())
            .translate_with_warnings(self.written, &options.with_catalog_expression(), emit)?;
        read_through_new(&mut condition, &self.columns);
        Ok(condition)
    }

    /// Whether a role other than the acting ones writes rows a check of the
    /// table judges, which a foreign key action deleting them does not.
    ///
    /// # Errors
    ///
    /// Fails as [`owners_reaching`] and [`receives_key_updates`] do.
    pub(crate) fn has_other_writers(&self) -> Result<bool, Error> {
        if !owners_reaching(&folded(self.name), self.schema, self.options)?.is_empty() {
            return Ok(true);
        }
        let Some(table) = self.declared else { return Ok(false) };
        Ok(receives_key_updates(table, self.schema, self.options)?
            && action_owner(table, self.schema, self.options)?.is_some())
    }

    /// The check `expression` over the written row as the table would hold it
    /// for the acting roles.
    fn in_table(&self, expression: &Expr) -> Result<Option<Expr>, Error> {
        let translate = |options: &TranslationContext<'_, DB>, emit: WarningSink<'_>| {
            self.translate(expression, options, emit)
        };
        match self.roles()? {
            Some(roles) => roles.judged(&translate, Held::InTable, self.options, &mut |_| {}),
            None => translate(self.options, &mut |_| {}).map(Some),
        }
    }

    /// Whether some role writing the table evaluates `expression` otherwise
    /// than the acting roles do. A check that does not translate stays for the
    /// table translation.
    pub(crate) fn differs_by_writer(&self, expression: &Expr) -> bool {
        self.condition(expression, &mut |_| {}).is_ok_and(|condition| {
            self.in_table(expression).map_or_else(
                |error| error.denial().is_some(),
                |acting| acting.as_ref() != Some(&condition),
            )
        })
    }
}

/// The verbs naming the triggers a constraint enforced on `insert` and on
/// `update` gets, with their events and the conditions besides the broken row
/// they fire under.
fn triggers<'e>(
    insert: &'e Enforced,
    update: &'e Enforced,
) -> impl Iterator<Item = (&'static str, TriggerEvent, Option<&'e Expr>)> {
    [
        (VERB_INSERT, TriggerEvent::Insert, insert),
        (VERB_UPDATE, TriggerEvent::Update(Vec::new()), update),
    ]
    .into_iter()
    .filter_map(|(verb, event, enforced)| {
        match enforced {
            Enforced::Never => None,
            Enforced::Always => Some((verb, event, None)),
            Enforced::Where(condition) => Some((verb, event, Some(condition.as_ref()))),
        }
    })
}

/// The constraints of one table enforced by triggers.
pub(crate) struct TriggerConstraints {
    /// The table's name as PostgreSQL reports it.
    relation: String,
    /// The table's marker table, holding the rows its filling triggers write.
    marker: ObjectName,
    identity: &'static str,
    /// Each constraint with the roles it holds, `None` for every role.
    constraints: Vec<HeldConstraint>,
}

/// A constraint with the roles it holds, `None` for every role.
type HeldConstraint = (Option<RoleSet>, TriggerConstraint);

/// Takes out of `create_table` the constraints the replica enforces with
/// triggers or leaves to the server, answering the definition the table is
/// created from and those constraints.
///
/// `schema`, the batch's, holds the functions of the triggers on the table,
/// and `written`, the schema the statement was written against, the table's
/// checks with the names PostgreSQL gives them. `options` is the table's
/// scope, which every check reads its columns from.
///
/// # Errors
///
/// Propagates a failed schema lookup, a trigger function whose body cannot be
/// read, a check that does not translate, and a check the schema holds no
/// name for that triggers enforce.
pub(crate) fn split<'t, DB: sql_traits::traits::DatabaseLike>(
    create_table: &'t CreateTable,
    after_policies: bool,
    (schema, written): (&DB, &DB),
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, TriggerConstraints), Error> {
    let stored = resolve_declared_table(written, written, create_table)?;
    let relation = stored.map_or_else(
        || last_ident_value_or_display(&create_table.name),
        |stored| stored.stored_table_name().into_owned(),
    );
    let (table, constraints) = if options.splits_trigger_of(&TableKey::from(create_table)) {
        split_per_role(
            create_table,
            after_policies,
            (stored, &relation),
            (schema, written),
            options,
            emit,
        )?
    } else {
        let (table, constraints) = split_alike(
            create_table,
            after_policies,
            (stored, &relation),
            (schema, written),
            options,
            emit,
        )?;
        (table, constraints.into_iter().map(|constraint| (None, constraint)).collect())
    };
    let marker = marker_table(&create_table.name);
    let identity =
        if constraints.iter().any(|(_, constraint)| matches!(constraint.judged, Judged::Stored)) {
            super::reentry::row_identity(&create_table.name, schema)?
        } else {
            "rowid"
        };
    Ok((table, TriggerConstraints { relation, marker, identity, constraints }))
}

/// [`split_alike`] for each role served, a constraint the roles judge alike
/// held once.
///
/// # Errors
///
/// Fails as [`split_alike`] does, and refuses roles leaving the table itself
/// different constraints.
fn split_per_role<'t, DB: sql_traits::traits::DatabaseLike>(
    create_table: &'t CreateTable,
    after_policies: bool,
    (stored, relation): (Option<&DB::Table>, &str),
    schemas: (&DB, &DB),
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, Vec<HeldConstraint>), Error> {
    let arms = role_arms::per_role(None, options, emit, |options, emit| {
        split_alike(create_table, after_policies, (stored, relation), schemas, options, emit)
    })?;
    let mut kept: Option<Cow<'t, CreateTable>> = None;
    let mut constraints: Vec<HeldConstraint> = Vec::new();
    for (roles, arm) in arms {
        let (table, enforced) = match arm {
            Arm::Answer(answer) => answer,
            Arm::Denied(_, message) => return Err(Error::forward_refusal(message)),
        };
        if kept.as_ref().is_some_and(|kept| *kept != table) {
            return Err(Error::forward_refusal(format!(
                "A trigger the replica runs for some acting roles and leaves to the server for \
                 others fills a column of {relation}, and the constraints reading it leave the \
                 table for some of those roles alone, while the roles share the table. Grant \
                 every acting role what the trigger reads."
            )));
        }
        kept = Some(table);
        for constraint in enforced {
            match constraints.iter_mut().find(|(_, held)| *held == constraint) {
                Some((held, _)) => *held = held.as_ref().map(|held| held.union(&roles)),
                None => constraints.push((Some(roles.clone()), constraint)),
            }
        }
    }
    Ok((kept.unwrap_or(Cow::Borrowed(create_table)), constraints))
}

/// The definition `create_table` is created from and the constraints
/// triggers enforce, as the role in force has them.
///
/// # Errors
///
/// Fails as [`split`] does.
fn split_alike<'t, DB: sql_traits::traits::DatabaseLike>(
    create_table: &'t CreateTable,
    after_policies: bool,
    (stored, relation): (Option<&DB::Table>, &str),
    (schema, written): (&DB, &DB),
    options: &TranslationContext<'_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    let checks = stored.map(|table| table.check_constraints(written)).transpose()?;
    let mut named = Vec::new();
    for check in checks.into_iter().flatten() {
        named.push((check.constraint_name(written)?, check));
    }
    // Name order, which PostgreSQL judges checks in, whatever order the catalog
    // lists them in.
    named.sort_by(|first, second| first.0.cmp(&second.0));
    let mut checks: Vec<_> = named.into_iter().map(|(_, check)| Some(check)).collect();
    let checked = CheckedTable {
        name: &create_table.name,
        columns: create_table.columns.iter().map(|column| &column.name).collect(),
        declared: resolve_declared_table(schema, written, create_table)?,
        schema,
        written,
        options,
    };
    super::domain_column::refuse_writer_checks(&create_table.columns, &checked)?;
    let (table, mut constraints) = server_filled::split(
        create_table,
        (stored, relation),
        &mut checks,
        &checked,
        schema,
        emit,
    )?;
    let (table, clock) =
        then(table, |table| split_clock_checks(table, (stored, &mut checks), &checked, emit))?;
    constraints.extend(clock);
    let (table, by_writer) =
        then(table, |table| split_writer_checks(table, (stored, &mut checks), &checked, emit))?;
    constraints.extend(by_writer);
    let (table, key_tests) =
        then(table, |table| split_key_checks(table, (stored, &mut checks), &checked, emit))?;
    constraints.extend(key_tests);
    let filled = Filled::of(create_table, after_policies, schema, options)?;
    for constraint in &mut constraints {
        if filled.judges_stored(&constraint.reads) {
            constraint.judged = Judged::Stored;
        }
    }
    let (table, stored_checks) =
        then(table, |table| filled.split(table, (stored, relation), &mut checks, &checked, emit))?;
    constraints.extend(stored_checks);
    Ok((table, constraints))
}

/// What `split` answers for `table`, the table still borrowed when `split`
/// takes nothing out of it.
fn then<'t>(
    table: Cow<'t, CreateTable>,
    split: impl for<'a> FnOnce(
        &'a CreateTable,
    ) -> Result<(Cow<'a, CreateTable>, Vec<TriggerConstraint>), Error>,
) -> Result<(Cow<'t, CreateTable>, Vec<TriggerConstraint>), Error> {
    match table {
        Cow::Borrowed(table) => split(table),
        Cow::Owned(table) => {
            let (split_table, constraints) = split(&table)?;
            let split_table = match split_table {
                Cow::Borrowed(_) => table,
                Cow::Owned(split_table) => split_table,
            };
            Ok((Cow::Owned(split_table), constraints))
        }
    }
}

/// The name of the trigger enforcing `constraint` of `relation` on `verb`.
fn trigger_name(relation: &str, constraint: &str, verb: &str) -> String {
    format!("{relation}_{constraint}_{verb}")
}

/// `left` and `right`, each nested.
pub(crate) fn and(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(Expr::Nested(Box::new(left))),
        op: BinaryOperator::And,
        right: Box::new(Expr::Nested(Box::new(right))),
    }
}

/// `broken`, which reads the written row through `NEW`, read from the row
/// `table` holds at the written row's `rowid`. A column is named through
/// [`STORED`] where `broken` reads another relation, whose columns a bare name
/// could reach. `broken` may read the `items`, whose `NEW` stays the written
/// row.
pub(crate) fn breaks_stored(
    table: &ObjectName,
    mut broken: Expr,
    items: Vec<Cte>,
    identity: &str,
) -> Expr {
    let nests = sql_traits::utils::walk::walk_expressions(&broken, |node| {
        if matches!(
            node,
            Expr::Subquery(_)
                | Expr::Exists { .. }
                | Expr::In { target: sqlparser::ast::InTarget::Subquery(_), .. }
        ) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .is_break();
    let _: ControlFlow<()> = walk_expressions_mut(&mut broken, |node| {
        if let Expr::CompoundIdentifier(parts) = node
            && let [row, column] = parts.as_mut_slice()
            && row.value.eq_ignore_ascii_case("NEW")
        {
            let column = core::mem::replace(column, Ident::new(""));
            *node = if nests {
                Expr::CompoundIdentifier(vec![Ident::new(STORED), column])
            } else {
                Expr::Identifier(column)
            };
        }
        ControlFlow::Continue(())
    });
    let at_row = Expr::BinaryOp {
        left: Box::new(Expr::Identifier(Ident::new(identity))),
        op: BinaryOperator::Eq,
        right: Box::new(Expr::CompoundIdentifier(vec![Ident::new("NEW"), Ident::new(identity)])),
    };
    let mut subquery = single_expr_query(
        Expr::Value(sqlparser::ast::Value::Number("1".to_owned(), false).into()),
        from_relation(aliased_table_factor(table.clone(), nests.then(|| Ident::new(STORED)))),
        Some(and(at_row, broken)),
    );
    if !items.is_empty() {
        subquery.with =
            Some(With { with_token: AttachedToken::empty(), recursive: false, cte_tables: items });
    }
    Expr::Exists { subquery: Box::new(subquery), negated: false }
}

impl TriggerConstraints {
    /// The name of a constraint judged on the stored row, `None` when every
    /// constraint is judged on the written one.
    pub(crate) fn judged_stored(&self) -> Option<&str> {
        self.constraints
            .iter()
            .find(|(_, constraint)| matches!(constraint.judged, Judged::Stored))
            .map(|(_, constraint)| constraint.name.as_str())
    }

    /// The triggers enforcing each constraint on the emitted `table`, created
    /// so that SQLite fires them in PostgreSQL's order, oldest first when
    /// `oldest_first` holds and newest first otherwise.
    pub(crate) fn into_triggers<DB: sql_traits::traits::DatabaseLike>(
        self,
        table: &ObjectName,
        oldest_first: bool,
        options: &TranslationContext<'_, DB>,
    ) -> Vec<Statement> {
        let Self { relation, marker, identity, mut constraints } = self;
        constraints.sort_by(|(_, first), (_, second)| {
            first
                .is_check
                .then_some(first.name.as_str())
                .cmp(&second.is_check.then_some(second.name.as_str()))
        });
        if !oldest_first {
            constraints.reverse();
        }
        let mut named = BTreeSet::new();
        constraints
            .into_iter()
            .flat_map(|(roles, constraint)| {
                let TriggerConstraint { name, message, broken, insert, update, judged, .. } =
                    constraint;
                // Roles judging one constraint differently each get triggers.
                let mut unique = name.clone();
                let mut count = 1;
                while !named.insert(unique.clone()) {
                    count += 1;
                    unique = format!("{name}_{count}");
                }
                let name = unique;
                let (period, broken) = match judged {
                    Judged::Written => (TriggerPeriod::Before, broken),
                    Judged::Stored => {
                        (
                            TriggerPeriod::After,
                            and(
                                unmarked(&marker, "NEW", identity),
                                breaks_stored(table, broken, Vec::new(), identity),
                            ),
                        )
                    }
                };
                triggers(&insert, &update)
                    .map(|(verb, event, condition)| {
                        let broken = condition.map_or_else(
                            || broken.clone(),
                            |condition| and(broken.clone(), condition.clone()),
                        );
                        let broken = match &roles {
                            Some(roles) => for_roles(roles, Some(broken), options),
                            None => Some(broken),
                        };
                        ast_builder::trigger(
                            ObjectName::from(vec![quoted_ident(&trigger_name(
                                &relation, &name, verb,
                            ))]),
                            table.clone(),
                            period,
                            event,
                            true,
                            delivery_condition_expr(broken, options),
                            vec![ast_builder::raise_statement("ABORT", Some(&message), None)],
                        )
                    })
                    .collect::<Vec<_>>()
            })
            .collect()
    }
}
