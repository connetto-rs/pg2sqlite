//! Re-emits each live trigger whose translation a later change to its table, a
//! relation or function its body reaches, its own function, or the attributes
//! or memberships of the owner a definer body runs as alters, since PostgreSQL
//! resolves a trigger body where it runs.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use sqlparser::ast::{
    AlterFunction, AlterFunctionOperation, AlterFunctionSignature, AlterRoleOperation, AlterTable,
    AlterTableOperation, CreateTrigger, DropTrigger, ObjectName, RoleOption, Statement,
    TriggerEvent,
};

use super::{
    definer::exempting_tables,
    generated_update::widens_update_of,
    hidden_referenced_rows::body_statement_keys::Captures,
    plpgsql::{BodyReach, ReadBodies, body_reach},
    trigger_slots::{TableKey, folded, renamed_owner, table_key},
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{batch_cache::address, trigger_function::trigger_function},
    options::{TableTrigger, written_table_trigger},
    warnings::TranslationWarning,
};

/// Translates a statement as the batch stands on one side of an event.
pub(crate) type Translate<'t> =
    dyn FnMut(&Statement, &mut dyn FnMut(TranslationWarning)) -> Result<Vec<Statement>, Error> + 't;

/// What [`body_reach`] answered on one schema for each function a trigger
/// runs.
struct Reached {
    /// The address of the schema, which the batch's snapshots hold alive.
    schema: usize,
    bodies: BTreeMap<ObjectName, Option<BodyReach>>,
}

/// What [`body_reach`] answered on the two schemas of the last event, the
/// one after an event often being the one before the next.
#[derive(Default)]
struct KeptReaches(Vec<Reached>);

impl KeptReaches {
    /// Keeps the answers on `schemas` alone, the addresses of an event's two.
    fn keep_for(&mut self, schemas: [usize; 2]) {
        self.0.retain(|reached| schemas.contains(&reached.schema));
        for schema in schemas {
            if !self.0.iter().any(|reached| reached.schema == schema) {
                self.0.push(Reached { schema, bodies: BTreeMap::new() });
            }
        }
    }

    /// The answers on the schema at `schema`, one of those kept for.
    fn on(&mut self, schema: usize) -> &mut BTreeMap<ObjectName, Option<BodyReach>> {
        let reached = self.0.iter_mut().find(|reached| reached.schema == schema);
        &mut reached.expect("the event's schemas are kept for").bodies
    }
}

/// One live trigger.
#[derive(Clone)]
struct Followed {
    /// The trigger as PostgreSQL holds it.
    create: CreateTrigger,
    /// Its last translation before slot merging.
    rendered: Vec<Statement>,
}

/// A live trigger whose translation an event changes.
pub(crate) struct Reemission {
    /// The `DROP TRIGGER` taking the trigger off before the event.
    pub(crate) drop: Statement,
    /// The SQLite triggers its last translation created.
    pub(crate) created: Vec<ObjectName>,
    /// The trigger as PostgreSQL holds it after the event.
    pub(crate) create: Statement,
    /// Its translation after the event, before slot merging.
    pub(crate) rendered: Vec<Statement>,
    /// What that translation reported.
    pub(crate) warnings: Vec<TranslationWarning>,
}

/// What an event changes that a trigger's translation reads.
#[derive(Default)]
struct Touched {
    /// The relations it creates or alters, folded.
    relations: BTreeSet<String>,
    /// The tables it creates or drops a trigger on, folded, which the
    /// translation of a trigger whose body writes one reads.
    trigger_tables: BTreeSet<String>,
    /// The table, folded, it gives a first or takes a last row-level
    /// `BEFORE UPDATE` trigger, which widens or narrows the `UPDATE OF` list of
    /// every trigger on it.
    widened: Option<String>,
    /// The functions it creates, replaces, or changes the attributes of,
    /// folded. A translation reads their owners from the batch's schema, which
    /// holds each function's last one.
    functions: BTreeSet<String>,
    /// Whether it changes a role's attributes or memberships, and so which
    /// tables' row-level security exempts it, which decides whether a
    /// `SECURITY DEFINER` body runs as its owner.
    exemptions: bool,
    /// Whether body statements start or stop checking captured keys, which
    /// every body writing a table reads.
    body_keys: bool,
}

/// Whether `alter` changes a table's row-level security or owner alone, which
/// a translation reads from the batch's schema, and so as the batch leaves
/// them.
pub(crate) fn alters_row_security_alone(alter: &AlterTable) -> bool {
    alter.operations.iter().all(alters_row_security)
}

/// Whether `operation` changes the row security or the owner of a table.
pub(crate) fn alters_row_security(operation: &AlterTableOperation) -> bool {
    matches!(
        operation,
        AlterTableOperation::EnableRowLevelSecurity
            | AlterTableOperation::DisableRowLevelSecurity
            | AlterTableOperation::ForceRowLevelSecurity
            | AlterTableOperation::NoForceRowLevelSecurity
            | AlterTableOperation::OwnerTo { .. }
    )
}

/// How an event changes the tables exempting one role.
struct ExemptionChange {
    /// Whether some table exempts the role on one side of the event only.
    somewhere: bool,
    /// The tables, folded, exempting the role on one side only.
    tables: BTreeSet<String>,
}

impl ExemptionChange {
    /// How an event changes the tables exempting the role stored as `owner`,
    /// from `before` to `after`.
    fn of<DB: sql_traits::traits::DatabaseLike>(
        owner: &str,
        (before, after): (&DB, &DB),
    ) -> Result<Self, Error> {
        let tables = |schema: &DB| {
            schema
                .role(owner)
                .map_or_else(|| Ok(BTreeSet::new()), |role| exempting_tables(role, schema))
        };
        let (before, after) = (tables(before)?, tables(after)?);
        Ok(Self {
            somewhere: before.is_empty() != after.is_empty(),
            tables: before.symmetric_difference(&after).cloned().collect(),
        })
    }
}

impl Touched {
    fn of(event: &Statement) -> Option<Self> {
        let folded_names = |names: &[&ObjectName]| names.iter().map(|name| folded(name)).collect();
        let touched = match event {
            Statement::AlterTable(alter) if !alters_row_security_alone(alter) => {
                Self { relations: folded_names(&[&alter.name]), ..Self::default() }
            }
            Statement::CreateTable(create) => {
                Self { relations: folded_names(&[&create.name]), ..Self::default() }
            }
            Statement::CreateView(view) => {
                Self { relations: folded_names(&[&view.name]), ..Self::default() }
            }
            Statement::CreateTrigger(trigger) => {
                Self { trigger_tables: folded_names(&[&trigger.table_name]), ..Self::default() }
            }
            Statement::DropTrigger(drop) => {
                Self {
                    trigger_tables: folded_names(&[drop.table_name.as_ref()?]),
                    ..Self::default()
                }
            }
            Statement::CreateFunction(function) => {
                Self { functions: folded_names(&[&function.name]), ..Self::default() }
            }
            Statement::AlterFunction(AlterFunction {
                signature: AlterFunctionSignature::Function(function),
                operation: AlterFunctionOperation::Actions { .. },
            }) => Self { functions: folded_names(&[&function.name]), ..Self::default() },
            Statement::AlterRole {
                operation: AlterRoleOperation::WithOptions { options }, ..
            } if options.iter().any(|option| {
                matches!(
                    option,
                    RoleOption::BypassRLS(_) | RoleOption::SuperUser(_) | RoleOption::Inherit(_)
                )
            }) =>
            {
                Self { exemptions: true, ..Self::default() }
            }
            Statement::GrantRole(_) | Statement::RevokeRole(_) => {
                Self { exemptions: true, ..Self::default() }
            }
            _ => return None,
        };
        Some(touched)
    }

    /// Whether `trigger`'s translation reads what this changes, its body read
    /// from `before` and from `after`, `bodies` holding what each body read
    /// before names, `kept` what each function reached on either schema
    /// and `owners` how this event changes the tables exempting each owner a
    /// definer body runs as.
    fn reaches<DB: sql_traits::traits::DatabaseLike>(
        &self,
        trigger: &CreateTrigger,
        (before, after): (&DB, &DB),
        (bodies, kept): (&mut ReadBodies, &mut KeptReaches),
        owners: &mut BTreeMap<String, ExemptionChange>,
    ) -> Result<bool, Error> {
        if self.body_keys {
            return Ok(true);
        }
        let table = folded(&trigger.table_name);
        let gated = trigger
            .events
            .iter()
            .any(|fired| matches!(fired, TriggerEvent::Update(columns) if !columns.is_empty()));
        if self.relations.contains(&table) || (gated && self.widened.as_ref() == Some(&table)) {
            return Ok(true);
        }
        let Some(exec_body) = &trigger.exec_body else { return Ok(false) };
        let function = &exec_body.func_desc.name;
        for schema in [before, after] {
            let reached = kept.on(address(schema));
            if !reached.contains_key(function) {
                let declared = trigger_function(schema, function)?;
                let reach = body_reach(function, declared, schema, bodies);
                reached.insert(function.clone(), reach);
            }
            let Some(Some(reach)) = reached.get(function) else { return Ok(true) };
            if !reach.relations.is_disjoint(&self.relations)
                || !reach.written.is_disjoint(&self.trigger_tables)
                || !reach.functions.is_disjoint(&self.functions)
            {
                return Ok(true);
            }
            if !self.exemptions {
                continue;
            }
            for owner in &reach.definers {
                if !owners.contains_key(owner) {
                    owners.insert(owner.clone(), ExemptionChange::of(owner, (before, after))?);
                }
                if owners.get(owner).is_some_and(|change| {
                    change.somewhere || !change.tables.is_disjoint(&reach.relations)
                }) {
                    return Ok(true);
                }
            }
        }
        Ok(false)
    }
}

/// The triggers live at the point of the batch being translated.
#[derive(Default)]
pub(crate) struct TriggerFollower {
    live: Vec<Followed>,
    bodies: ReadBodies,
    reaches: KeptReaches,
    /// Whether body statements checked captured keys when the live triggers
    /// were last translated.
    checked: Option<bool>,
}

/// What a [`TriggerFollower`] holds at one statement of the batch.
#[derive(Clone)]
pub(crate) struct LiveTriggers {
    live: Vec<Followed>,
    checked: Option<bool>,
}

impl TriggerFollower {
    /// The triggers live now, for [`Self::return_to`].
    pub(crate) fn live_triggers(&self) -> LiveTriggers {
        LiveTriggers { live: self.live.clone(), checked: self.checked }
    }

    /// Puts back the triggers live where a rollback returns to.
    pub(crate) fn return_to(&mut self, triggers: LiveTriggers) {
        self.live = triggers.live;
        self.checked = triggers.checked;
    }

    /// Whether body statements start or stop checking captured keys from
    /// `before`, unless the live triggers were translated since, to `after`,
    /// which they are then translated with. A body statement runs the same
    /// check whichever keys are captured, and slot merging records them.
    fn checks_move(&mut self, (before, after): (&Captures, &Captures)) -> bool {
        let after = !after.is_empty();
        self.checked.replace(after).unwrap_or(!before.is_empty()) != after
    }

    /// Whether no trigger is live.
    pub(crate) fn is_empty(&self) -> bool {
        self.live.is_empty()
    }

    /// Whether `statement` can change what a live trigger's translation reads.
    pub(crate) fn is_event(statement: &Statement) -> bool {
        Touched::of(statement).is_some()
    }

    /// Follows `source`, whose translation before slot merging is `rendered`.
    pub(crate) fn follow(&mut self, source: &Statement, rendered: &[Statement]) {
        match source {
            Statement::CreateTrigger(create) => {
                self.forget(&create.name, Some(&create.table_name));
                self.live.push(Followed { create: create.clone(), rendered: rendered.to_vec() });
            }
            Statement::DropTrigger(drop) => {
                self.forget(&drop.trigger_name, drop.table_name.as_ref());
            }
            _ => {}
        }
    }

    fn forget(&mut self, name: &ObjectName, table: Option<&ObjectName>) {
        let (name, table) = (folded(name), table.map(table_key));
        self.live.retain(|followed| !followed.is(&name, table.as_ref()));
    }

    /// The SQLite triggers the last translation of the live trigger `name`,
    /// on `table` when given, created.
    pub(crate) fn created(&self, name: &ObjectName, table: Option<&ObjectName>) -> Vec<ObjectName> {
        let (name, table) = (folded(name), table.map(table_key));
        self.live
            .iter()
            .find(|followed| followed.is(&name, table.as_ref()))
            .map_or_else(Vec::new, |followed| created_triggers(&followed.rendered))
    }

    /// The table, folded, whose row-level `BEFORE UPDATE` triggers `event`
    /// takes from none to some or back, `triggers` holding every table's
    /// triggers after it. A dropped or replaced trigger not followed counts
    /// as a row-level `BEFORE UPDATE` trigger.
    fn widened(&self, event: &Statement, triggers: &[Rc<TableTrigger>]) -> Option<String> {
        let (name, table, replaces) = match event {
            Statement::CreateTrigger(create) => {
                (&create.name, &create.table_name, create.or_replace)
            }
            Statement::DropTrigger(drop) => (&drop.trigger_name, drop.table_name.as_ref()?, true),
            _ => return None,
        };
        let (name, key) = (folded(name), table_key(table));
        let widening =
            |trigger: &&Rc<TableTrigger>| trigger.table == key && widens_update_of(trigger);
        let others = triggers.iter().filter(widening).any(|trigger| trigger.folded_name != name);
        let after = others || triggers.iter().any(|trigger| widening(&trigger));
        let previous = self.live.iter().find(|followed| followed.is(&name, Some(&key)));
        let before = match previous {
            Some(followed) => {
                Some(others || widens_update_of(&written_table_trigger(&followed.create)))
            }
            None => (!replaces).then_some(others),
        };
        (before != Some(after)).then_some(key.name)
    }

    /// The live triggers whose translation changes across `event`, from
    /// `before` to `after`, `triggers` holding every table's triggers after
    /// it.
    ///
    /// # Errors
    ///
    /// Returns the error a trigger's translation on either side returns.
    pub(crate) fn reemissions<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        event: &Statement,
        (before, after): (&DB, &DB),
        captures: (&Captures, &Captures),
        triggers: &[Rc<TableTrigger>],
        translate_after: &mut Translate<'_>,
    ) -> Result<Vec<Reemission>, Error> {
        let Some(mut touched) = Touched::of(event) else { return Ok(Vec::new()) };
        touched.body_keys = self.checks_move(captures);
        touched.widened = self.widened(event, triggers);
        let mut reemissions = Vec::new();
        self.reaches.keep_for([address(before), address(after)]);
        let mut owners = BTreeMap::new();
        for followed in &mut self.live {
            let replaced = match event {
                Statement::CreateTrigger(trigger) => {
                    followed.is(&folded(&trigger.name), Some(&table_key(&trigger.table_name)))
                }
                Statement::DropTrigger(drop) => {
                    followed.is(
                        &folded(&drop.trigger_name),
                        drop.table_name.as_ref().map(table_key).as_ref(),
                    )
                }
                _ => false,
            };
            if replaced {
                continue;
            }
            if !touched.reaches(
                &followed.create,
                (before, after),
                (&mut self.bodies, &mut self.reaches),
                &mut owners,
            )? {
                continue;
            }
            reemissions.extend(followed.reemission(translate_after)?);
        }
        Ok(reemissions)
    }

    /// The live triggers on `tables`, each of `flipped` by its table and
    /// folded name, or every live trigger when body statements start or stop
    /// checking `captures`, whose translation changes as those tables take a
    /// new replica shape.
    ///
    /// # Errors
    ///
    /// Returns the error a trigger's translation on either side returns.
    pub(crate) fn reshaped(
        &mut self,
        (tables, flipped): (&[ObjectName], &BTreeSet<&(TableKey, String)>),
        captures: (&Captures, &Captures),
        translate_after: &mut Translate<'_>,
    ) -> Result<Vec<Reemission>, Error> {
        let every = self.checks_move(captures);
        let tables: BTreeSet<TableKey> = tables.iter().map(table_key).collect();
        let mut reemissions = Vec::new();
        for followed in &mut self.live {
            let table = table_key(&followed.create.table_name);
            if every
                || tables.contains(&table)
                || flipped.contains(&(table, folded(&followed.create.name)))
            {
                reemissions.extend(followed.reemission(translate_after)?);
            }
        }
        Ok(reemissions)
    }
}

impl Followed {
    /// This trigger translated after an event, absent when that translation
    /// is its last one.
    fn reemission(
        &mut self,
        translate_after: &mut Translate<'_>,
    ) -> Result<Option<Reemission>, Error> {
        let create = Statement::CreateTrigger(self.create.clone());
        let mut warnings = Vec::new();
        let mut rendered = translate_after(&create, &mut |warning| warnings.push(warning))?;
        if let Some(owner) = self.rendered.iter().find_map(|statement| {
            match statement {
                Statement::CreateTrigger(trigger) => Some(trigger),
                _ => None,
            }
        }) {
            for statement in &mut rendered {
                if let Statement::CreateTrigger(trigger) = statement {
                    if trigger.name.0.len() == 1 && owner.name.0.len() > 1 {
                        trigger.name = renamed_owner(&owner.name, &trigger.name);
                    }
                    if trigger.table_name.0.len() == 1 && owner.table_name.0.len() > 1 {
                        trigger.table_name = renamed_owner(&owner.table_name, &trigger.table_name);
                    }
                }
            }
        }
        let last = core::mem::replace(&mut self.rendered, rendered.clone());
        if rendered == last {
            return Ok(None);
        }
        Ok(Some(Reemission {
            drop: Statement::DropTrigger(DropTrigger {
                if_exists: true,
                trigger_name: self.create.name.clone(),
                table_name: Some(self.create.table_name.clone()),
                option: None,
            }),
            created: created_triggers(&last),
            create,
            rendered,
            warnings,
        }))
    }

    /// Whether this is the trigger `name`, folded, on `table` when given.
    fn is(&self, name: &str, table: Option<&TableKey>) -> bool {
        folded(&self.create.name) == name
            && table.is_none_or(|table| *table == table_key(&self.create.table_name))
    }
}

/// The names of the SQLite triggers `rendered` creates.
fn created_triggers(rendered: &[Statement]) -> Vec<ObjectName> {
    rendered
        .iter()
        .filter_map(|statement| {
            match statement {
                Statement::CreateTrigger(part) => Some(part.name.clone()),
                _ => None,
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::Statement,
        dialect::PostgreSqlDialect,
        parser::{Parser, ParserError},
    };

    use super::{Captures, TriggerFollower};
    use crate::options::follow_table_triggers;

    const TRIGGERS: &str = "
        CREATE TABLE p (id INT PRIMARY KEY, status INT);
        CREATE TABLE log (id INT);
        CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN INSERT INTO log VALUES (NEW.id); RETURN NEW; END $$;
        CREATE TRIGGER gated AFTER UPDATE OF status ON p FOR EACH ROW EXECUTE FUNCTION f();
        CREATE TRIGGER plain AFTER UPDATE ON p FOR EACH ROW EXECUTE FUNCTION f();";

    fn parsed(sql: &str) -> Result<Vec<Statement>, ParserError> {
        Parser::parse_sql(&PostgreSqlDialect {}, sql)
    }

    /// How many live triggers `event` translates again after [`TRIGGERS`] and
    /// `batch`, whose triggers named in `stored` the follower never saw.
    fn retranslated(batch: &str, stored: &[&str], event: &str) -> usize {
        let batch = format!("{TRIGGERS}{batch}");
        let schema = ParserDB::parse(&PostgreSqlDialect {}, &batch).expect("the batch builds");
        let mut follower = TriggerFollower::default();
        let mut triggers = Vec::new();
        for statement in parsed(&batch).expect("the batch parses") {
            follow_table_triggers(&mut triggers, &statement);
            if let Statement::CreateTrigger(create) = &statement
                && !stored.contains(&create.name.to_string().as_str())
            {
                follower.follow(&statement, &[]);
            }
        }
        let event = &parsed(event).expect("the event parses")[0];
        follow_table_triggers(&mut triggers, event);
        let mut count = 0;
        follower
            .reemissions(
                event,
                (&schema, &schema),
                (&Captures::default(), &Captures::default()),
                &triggers,
                &mut |_, _| {
                    count += 1;
                    Ok(Vec::new())
                },
            )
            .expect("the event translates");
        count
    }

    /// An `UPDATE OF` trigger fires on every update once its table has a
    /// row-level `BEFORE UPDATE` trigger.
    #[test]
    fn only_the_first_or_last_before_update_trigger_translates_update_of_again() {
        let before = |name: &str| {
            format!("CREATE TRIGGER {name} BEFORE UPDATE ON p FOR EACH ROW EXECUTE FUNCTION f();")
        };
        let (first, second) = (before("first"), before("second"));
        let both = format!("{first}{second}");
        for (batch, stored, event, expected) in [
            (
                "",
                &[][..],
                "CREATE TRIGGER seed AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION f()",
                0,
            ),
            ("", &[], &*first, 1),
            (&*first, &[], &*second, 0),
            (&*both, &[], "DROP TRIGGER second ON p", 0),
            (&*first, &[], "DROP TRIGGER first ON p", 1),
            (&*first, &["first"], "DROP TRIGGER first ON p", 1),
            (
                &*first,
                &[],
                "CREATE OR REPLACE TRIGGER first AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION f()",
                1,
            ),
        ] {
            assert_eq!(retranslated(batch, stored, event), expected, "{batch} {event}");
        }
    }

    fn is_event(sql: &str) -> bool {
        let statements = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("one statement");
        TriggerFollower::is_event(&statements[0])
    }

    /// A translation reads a function's owner from the whole batch and the
    /// names of its body where the statement stands.
    #[test]
    fn only_the_attributes_of_a_function_translate_its_triggers_again() {
        assert!(!is_event("ALTER FUNCTION audit() OWNER TO auditor"));
        assert!(is_event("ALTER FUNCTION audit() SET search_path = 'log'"));
    }

    /// A translation reads row-level security and table owners from the whole
    /// batch and a table's columns where the statement stands.
    #[test]
    fn only_the_shape_of_a_table_translates_its_triggers_again() {
        for operation in [
            "ENABLE ROW LEVEL SECURITY",
            "DISABLE ROW LEVEL SECURITY",
            "FORCE ROW LEVEL SECURITY",
            "NO FORCE ROW LEVEL SECURITY",
            "OWNER TO auditor",
        ] {
            assert!(!is_event(&format!("ALTER TABLE entries {operation}")), "{operation}");
            let mixed = format!("ALTER TABLE entries {operation}, ADD COLUMN actor TEXT");
            assert!(is_event(&mixed), "{mixed}");
        }
    }
}
