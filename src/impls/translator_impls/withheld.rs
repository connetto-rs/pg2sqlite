//! The columns of a backing table the acting role cannot read.
//!
//! A server holding to PostgreSQL's privileges sends a reader of part of a
//! table only the columns it may read, so the replica holds every other
//! column as NULL. The backing table therefore declares no `NOT NULL` on such
//! a column, no `CHECK` reading one and no `NULLS NOT DISTINCT` key over one,
//! which under a runtime role function binds the roles reading the column as
//! [`unbound_rows`](super::unbound_rows) describes.
//! The `BEFORE INSERT` trigger this module builds holds the rows the replica
//! writes itself to what the backing table no longer declares, judging the
//! default a withheld column takes. A `BEFORE UPDATE` trigger judges an
//! updated row against each such check only when the row holds every
//! withheld column the check reads, since a delivered row holds NULL there.
//! Both yield to the delivery function, which a replica storing the server's
//! rows raises, since the server already judged those rows.
//!
//! A unique key over a withheld generated column computed from another withheld
//! column leaves the table too, and [`Withheld::computed_keys`] declares it as
//! an index that refuses no row, since SQLite computes one value for every
//! delivered row.
//!
//! A key column stays as declared, since the replica finds a row by its key.
//! A foreign key referencing columns no acting role reads together is left to
//! the server, since the replica never holds the values it compares.

use alloc::borrow::Cow;

use sql_traits::traits::{
    CheckConstraintLike, ColumnLike, IndexLike, RoleLike, TableIndexLike, TableLike,
};
use sqlparser::ast::{
    BinaryOperator, ColumnDef, ColumnOption, CreateIndex, CreateTable, Expr, Ident,
    NullsDistinctOption, ObjectName, Statement, TableConstraint, TriggerEvent, TriggerPeriod,
    UniqueConstraint, Value,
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
        role_set::{RoleSet, role_case},
        session_variable,
        translator_impls::{
            clock_check::read_through_new, nulls_not_distinct::index_column,
            rls::delivery_condition_expr, statement::negate,
        },
    },
    options::{Pg2SqliteOptions, TranslationContext},
    traits::translator::TranslatorWithContext,
    warnings::WarningSink,
};

/// The columns of one table some acting role cannot read, other than its key
/// columns.
pub(crate) struct Withheld(Vec<WithheldColumn>);

struct WithheldColumn {
    ident: Ident,
    /// The roles that may not read it.
    refused: RoleSet,
    /// Whether SQLite computes it from another withheld column, which a
    /// delivered row holds as `NULL`.
    computed: bool,
}

/// A check the backing table does not hold for every acting role.
struct JudgedCheck<'w> {
    name: String,
    /// Its translated condition.
    condition: Expr,
    /// The withheld columns it reads.
    held: Vec<&'w Ident>,
    /// The roles that may not read one of them.
    refused: RoleSet,
}

/// `condition`, the translation of the check `source`, binding every role
/// but the ones that cannot read a column it reads, whose delivered rows hold
/// `NULL` there.
pub(crate) fn binding_readers<DB: sql_traits::traits::DatabaseLike>(
    source: &Expr,
    condition: Expr,
    options: &TranslationContext<'_, DB>,
) -> Expr {
    match options.withheld().and_then(|withheld| withheld.refused_reading(source)) {
        Some(refused) => role_case(&refused, true, condition, options),
        None => condition,
    }
}

/// Refuses a generated column SQLite would compute from an input an acting
/// role the replica serves cannot read. A row delivered to that role holds
/// `NULL` in the input, so the column would come out wrong where the role
/// reads it. Under a runtime role function it is refused too where a unique
/// key holds it, in which such rows could collide.
///
/// # Errors
///
/// Names the column, its inputs and the grant that lifts the refusal, and
/// propagates a lookup failure.
pub(crate) fn check_generated_columns<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error> {
    let roles = session_variable::served_roles(schema, options)?;
    if roles.is_empty() {
        return Ok(());
    }
    let refuses_keyed = options.get_runtime_role_function().is_some();
    for table in schema.tables() {
        for column in table.columns(schema)? {
            let Some(expression) = column.generation_expression() else { continue };
            let generated = declared_column_ident(column);
            let key: Vec<Ident> =
                table.primary_key_columns(schema)?.map(declared_column_ident).collect();
            let is_key = |ident: &Ident| key.iter().any(|key| same_identifier(key, ident));
            let keyed =
                refuses_keyed && (is_key(&generated) || in_unique_key(&generated, table, schema)?);
            for &role in &roles {
                let grants = RoleTable::kept(table, role, schema, options)?;
                if !grants.reads_any() || !(keyed || grants.reads(column.column_name())) {
                    continue;
                }
                let inputs: Vec<String> = table
                    .columns(schema)?
                    .filter(|input| !grants.reads(input.column_name()))
                    .map(declared_column_ident)
                    .filter(|input| !is_key(input) && reads_column(expression, input))
                    .map(|input| input.to_string())
                    .collect();
                if !inputs.is_empty() {
                    let (role, table) = (role.name(), table.table_name());
                    let inputs = inputs.join(", ");
                    return Err(Error::forward_refusal(format!(
                        "SQLite computes the generated column {generated} of {table} from \
                         {inputs}, which the acting role '{role}' may not read, so a row delivered \
                         to it holds NULL there and a wrong {generated}. Add GRANT SELECT \
                         ({inputs}) ON {table} TO {role}."
                    )));
                }
            }
        }
    }
    Ok(())
}

/// Whether a unique key of `table` holds `column` as it is stored.
fn in_unique_key<DB: sql_traits::traits::DatabaseLike>(
    column: &Ident,
    table: &DB::Table,
    schema: &DB,
) -> Result<bool, Error> {
    let holds = |key: &Expr| matches!(key, Expr::Identifier(key) if same_identifier(key, column));
    for unique in table.unique_indices(schema)? {
        if unique.keys(schema)?.any(|key| holds(key.expression())) {
            return Ok(true);
        }
    }
    for index in table.indices(schema)?.filter(|index| index.is_unique()) {
        if index.keys(schema)?.any(|key| holds(key.expression())) {
            return Ok(true);
        }
    }
    Ok(false)
}

impl Withheld {
    /// The columns of `table` `grants` withholds from some role.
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
        let mut withheld = Self(
            table
                .columns(schema)?
                .map(|column| {
                    WithheldColumn {
                        ident: declared_column_ident(column),
                        refused: grants.select_refused_on(column.column_name()),
                        computed: false,
                    }
                })
                .filter(|column| {
                    !column.refused.is_none()
                        && !key.iter().any(|key| same_identifier(key, &column.ident))
                })
                .collect(),
        );
        let computed: Vec<Ident> = table
            .columns(schema)?
            .filter(|column| {
                column
                    .generation_expression()
                    .is_some_and(|expression| withheld.read_by(expression))
            })
            .map(declared_column_ident)
            .collect();
        for held in &mut withheld.0 {
            held.computed = computed.iter().any(|column| same_identifier(column, &held.ident));
        }
        Ok(withheld)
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
    pub(crate) fn of_table<DB: sql_traits::traits::DatabaseLike>(
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        if session_variable::first_served(schema, options)?.is_none()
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

    /// The `columns` referenced in `target` that some acting role cannot read,
    /// in the order `columns` names them, empty when a role reads them all.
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
        let mut referenced = Vec::new();
        let refused = withheld.refused_among(columns.inspect(|(name, quoted)| {
            if withheld.named(name, *quoted).is_some() {
                referenced.push(crate::impls::object_name::written_ident(name, *quoted));
            }
        }));
        if refused.is_some_and(|refused| !refused.is_every()) {
            referenced.clear();
        }
        Ok(referenced)
    }

    /// The withheld column a reference spells `name`.
    fn named(&self, name: &str, quoted: bool) -> Option<&WithheldColumn> {
        self.0.iter().find(|column| {
            sql_traits::utils::identifier_resolution::identifiers_match(
                &column.ident.value,
                column.ident.quote_style.is_some(),
                name,
                quoted,
            )
        })
    }

    /// The roles that cannot read one of `columns`, `None` when every role
    /// reads each.
    pub(crate) fn refused_among<'name>(
        &self,
        columns: impl Iterator<Item = (&'name str, bool)>,
    ) -> Option<RoleSet> {
        columns
            .filter_map(|(name, quoted)| self.named(name, quoted))
            .map(|column| column.refused.clone())
            .reduce(|refused, column| refused.union(&column))
    }

    /// Whether `column` is withheld.
    pub(crate) fn holds(&self, column: &Ident) -> bool {
        self.0.iter().any(|withheld| same_identifier(&withheld.ident, column))
    }

    /// Whether SQLite computes `column`, a withheld one, from another withheld
    /// column.
    pub(crate) fn computes(&self, column: &Ident) -> bool {
        self.0.iter().any(|held| held.computed && same_identifier(&held.ident, column))
    }

    /// The `UNIQUE` constraints [`Self::release`] takes out of `create_table`,
    /// the declaration of `table`, as the unique indexes PostgreSQL holds them
    /// in.
    ///
    /// # Errors
    ///
    /// Propagates a lookup failure.
    pub(crate) fn computed_keys<DB: sql_traits::traits::DatabaseLike>(
        &self,
        create_table: &CreateTable,
        table: &DB::Table,
        schema: &DB,
    ) -> Result<Vec<CreateIndex>, Error> {
        let mut keys = Vec::new();
        if !self.0.iter().any(|column| column.computed) {
            return Ok(keys);
        }
        for key in table.unique_indices(schema)? {
            let columns: Vec<Ident> = key.columns(schema)?.map(declared_column_ident).collect();
            if !columns.iter().any(|column| self.computes(column)) {
                continue;
            }
            keys.push(CreateIndex {
                name: key
                    .constraint_name(schema)?
                    .map(|name| ObjectName::from(vec![quoted_ident(&name)])),
                only: false,
                table_name: create_table.name.clone(),
                using: None,
                columns: columns
                    .into_iter()
                    .map(|column| index_column(Expr::Identifier(column)))
                    .collect(),
                unique: true,
                concurrently: false,
                r#async: false,
                if_not_exists: create_table.if_not_exists,
                include: key.include_columns(schema)?.map(declared_column_ident).collect(),
                nulls_distinct: (!key.nulls_distinct()).then_some(false),
                with: Vec::new(),
                predicate: None,
                index_options: Vec::new(),
                alter_options: Vec::new(),
            });
        }
        Ok(keys)
    }

    /// The roles that cannot read a column `expr` reads, `None` when every
    /// role reads each.
    pub(crate) fn refused_reading(&self, expr: &Expr) -> Option<RoleSet> {
        self.0.iter().filter(|column| reads_column(expr, &column.ident)).fold(
            None,
            |refused: Option<RoleSet>, column| {
                Some(match refused {
                    Some(refused) => refused.union(&column.refused),
                    None => column.refused.none_of().union(&column.refused),
                })
            },
        )
    }

    /// Whether `expr` reads a withheld column.
    pub(crate) fn read_by(&self, expr: &Expr) -> bool {
        self.0.iter().any(|column| reads_column(expr, &column.ident))
    }

    /// `create_table` without the `NOT NULL`s of the withheld columns, the
    /// checks reading one, the keys [`Self::computed_keys`] declares and the
    /// `NULLS NOT DISTINCT` of any other key over one, which stays a plain
    /// key. Under a runtime role function the checks and the key stay,
    /// [`binding_readers`] and [`unbound_rows`](super::unbound_rows) narrowing
    /// them to the roles they bind.
    pub(crate) fn release<'t>(
        &self,
        create_table: &'t CreateTable,
        options: &Pg2SqliteOptions,
    ) -> Cow<'t, CreateTable> {
        let keeps_constraints = options.get_runtime_role_function().is_some();
        let columns: Vec<Cow<'_, ColumnDef>> = create_table
            .columns
            .iter()
            .map(|column| self.release_column(column, options))
            .collect();
        let drops = |constraint: &TableConstraint| {
            match constraint {
                TableConstraint::NotNull(not_null) => self.holds(&not_null.column),
                TableConstraint::Check(check) => {
                    !keeps_constraints && check.enforced != Some(false) && self.read_by(&check.expr)
                }
                // A deferrable key stays for its refusal.
                TableConstraint::Unique(unique) => {
                    unique.characteristics.is_none()
                        && unique.columns.iter().any(|key| {
                            matches!(&key.column.expr, Expr::Identifier(column)
                                if self.computes(column))
                        })
                }
                _ => false,
            }
        };
        let relaxes = |unique: &UniqueConstraint| {
            !keeps_constraints
                && unique.nulls_distinct == NullsDistinctOption::NotDistinct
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

    /// `column` without its `NOT NULL` when it is withheld, without a key
    /// [`Self::computed_keys`] declares, and without the checks reading a
    /// withheld column, which stay as [`Self::release`] keeps them.
    pub(crate) fn release_column<'c>(
        &self,
        column: &'c ColumnDef,
        options: &Pg2SqliteOptions,
    ) -> Cow<'c, ColumnDef> {
        let keeps_checks = options.get_runtime_role_function().is_some();
        let withheld = self.holds(&column.name);
        let released = |option: &ColumnOption| {
            match option {
                ColumnOption::NotNull => withheld,
                ColumnOption::Check(check) => {
                    !keeps_checks && check.enforced != Some(false) && self.read_by(&check.expr)
                }
                // A deferrable key stays for its refusal.
                ColumnOption::Unique(unique) => {
                    unique.characteristics.is_none() && self.computes(&column.name)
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

    /// The enforced checks of `table` reading a withheld column, in the order
    /// PostgreSQL tests them, which is that of their names.
    fn checks<DB: sql_traits::traits::DatabaseLike>(
        &self,
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Vec<JudgedCheck<'_>>, Error> {
        let scope = crate::options::table_column_scope(Some(table), schema);
        let scoped = scope.as_ref().map(|scope| options.with_scope(scope));
        let subquery_free = scoped.as_ref().unwrap_or(options).without_subqueries();
        let check_options = subquery_free.with_catalog_expression();
        let mut checks = Vec::new();
        for check in table.check_constraints(schema)? {
            let expression = check.expression(schema);
            if !check.is_enforced() {
                continue;
            }
            let Some(refused) = self.refused_reading(expression) else { continue };
            let condition = match expression.translate_with_warnings(schema, &check_options, emit) {
                Ok(condition) => condition,
                Err(_) if options.is_remove_unsupported_check_constraints_enabled() => continue,
                Err(error) => return Err(error),
            };
            checks.push(JudgedCheck {
                name: check.constraint_name(schema)?.map(Cow::into_owned).unwrap_or_default(),
                condition,
                held: self
                    .0
                    .iter()
                    .map(|column| &column.ident)
                    .filter(|column| reads_column(expression, column))
                    .collect(),
                refused,
            });
        }
        checks.sort_by(|left, right| left.name.cmp(&right.name));
        Ok(checks)
    }

    /// The triggers on the backing table `backing` of `table` holding the
    /// rows the replica writes itself to what [`Self::release`] takes out of
    /// it, none when it takes nothing out. A `NOT NULL` binds the roles
    /// reading its column on every write, a delivered one included, tested
    /// once in the trigger's `WHEN` where every column has the same readers.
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
        let runtime_role = options.get_runtime_role_function().is_some();
        // `violation` where the connection acts as one of `refused`.
        let for_refused = |refused: &RoleSet, violation: Expr| {
            if runtime_role {
                all_of(role_case(refused, true, boolean(false), options), violation)
            } else {
                violation
            }
        };
        let mut inserted = Vec::new();
        let mut held_not_null = Vec::new();
        for column in table.columns(schema)? {
            let ident = declared_column_ident(column);
            let Some(withheld) =
                self.0.iter().find(|withheld| same_identifier(&withheld.ident, &ident))
            else {
                continue;
            };
            if column.is_nullable(schema)? {
                continue;
            }
            let message = crate::write_guard::not_null_violation(column.column_name(), &relation);
            let missing = is_null(new_column(ident));
            if column.generation_expression().is_none() {
                let violation = for_refused(&withheld.refused, missing.clone());
                inserted.push(ast_builder::raise_statement(
                    "ABORT",
                    Some(&message),
                    Some(violation),
                ));
            }
            if runtime_role {
                held_not_null.push((&withheld.refused, message, missing));
            }
        }
        let readers = |refused| role_case(refused, false, boolean(true), options);
        let shared = held_not_null
            .first()
            .map(|(refused, ..)| *refused)
            .filter(|shared| held_not_null.iter().all(|(refused, ..)| refused == shared));
        let held_not_null: Vec<Statement> = held_not_null
            .into_iter()
            .map(|(refused, message, missing)| {
                let violation =
                    if shared.is_some() { missing } else { all_of(readers(refused), missing) };
                ast_builder::raise_statement("ABORT", Some(&message), Some(violation))
            })
            .collect();
        let bound = shared.map(readers);

        let mut updated = Vec::new();
        for JudgedCheck { name, mut condition, held, refused } in
            self.checks(table, schema, options, emit)?
        {
            read_through_new(&mut condition, &column_refs);
            let message = crate::write_guard::check_violation(&relation, &name);
            let violation = for_refused(&refused, negate(condition));
            inserted.push(ast_builder::raise_statement(
                "ABORT",
                Some(&message),
                Some(violation.clone()),
            ));
            // A delivered row holds NULL in the withheld columns, so only a
            // row holding each one the check reads is judged on update.
            let judged = held.into_iter().rev().fold(violation, |judged, column| {
                Expr::BinaryOp {
                    left: Box::new(is_not_null(new_column(column.clone()))),
                    op: BinaryOperator::And,
                    right: Box::new(judged),
                }
            });
            updated.push(ast_builder::raise_statement("ABORT", Some(&message), Some(judged)));
        }

        let trigger =
            |verb: &str, event: TriggerEvent, when: Option<Expr>, body: Vec<Statement>| {
                (!body.is_empty()).then(|| {
                    ast_builder::trigger(
                        ObjectName::from(vec![quoted_ident(&format!("{backing}_withheld_{verb}"))]),
                        ObjectName::from(vec![quoted_ident(backing)]),
                        TriggerPeriod::Before,
                        event,
                        true,
                        when,
                        body,
                    )
                })
            };
        let undelivered = || delivery_condition_expr(None, options);
        let update = || TriggerEvent::Update(Vec::new());
        Ok([
            trigger("insert", TriggerEvent::Insert, undelivered(), inserted),
            trigger("update", update(), undelivered(), updated),
            trigger("not_null_insert", TriggerEvent::Insert, bound.clone(), held_not_null.clone()),
            trigger("not_null_update", update(), bound, held_not_null),
        ]
        .into_iter()
        .flatten()
        .collect())
    }
}

fn boolean(value: bool) -> Expr {
    Expr::Value(Value::Boolean(value).into())
}

/// `left AND (right)`.
fn all_of(left: Expr, right: Expr) -> Expr {
    Expr::BinaryOp {
        left: Box::new(left),
        op: BinaryOperator::And,
        right: Box::new(Expr::Nested(Box::new(right))),
    }
}

fn new_column(column: Ident) -> Expr {
    Expr::CompoundIdentifier(vec![Ident::new("NEW"), column])
}
