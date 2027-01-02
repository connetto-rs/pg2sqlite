//! What a batch's translation works out once and reads again, kept against
//! the schemas the translation holds alive.

use alloc::{
    collections::{BTreeMap, BTreeSet},
    rc::Rc,
};

use sql_traits::{
    errors::ReturnedValuesError,
    structs::{PolicyClause, ReturnedValue, RowStatement},
};
use sqlparser::ast::{CreateTrigger, Expr, Function, ObjectName};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    impls::{
        derived_writes::Chains,
        privileges::RoleTable,
        role_set::RoleSet,
        row_answers::RowAnswer,
        translator_impls::{
            HelperQueries,
            hidden_referenced_rows::{
                KeptKey, KeyIndex,
                body_statement_keys::{BoundKeys, Captures},
            },
            trigger_slots::TableKey,
            unfired::Unfired,
        },
    },
    options::TableTrigger,
    warnings::TranslationWarning,
};

/// The results a batch keeps, each read against a schema it names by
/// address, which only the schemas the caller holds alive between
/// [`Self::keep_for`] and [`Self::forget`] carry.
#[derive(Default, Clone)]
pub(crate) struct BatchCache {
    /// The addresses of the schemas results are kept for.
    schemas: Vec<usize>,
    /// The sets helper calls translate to.
    pub(crate) helper_queries: HelperQueries,
    /// Whether each table receives foreign key actions past its guards.
    pub(crate) key_action_receivers: KeyActionReceivers,
    /// What the bodies of each schema write.
    pub(crate) body_writes: KeptBodyWrites,
    /// The classes of the keys schemas bind bodies against.
    pub(crate) key_classes: KeyClasses,
    /// The captures each state of the replica keeps for body statements.
    pub(crate) body_captures: BodyCaptures,
    /// Why the replica leaves each trigger to the server, by its confined
    /// definer read proof.
    pub(crate) unconfined_definer_reads: UnconfinedDefinerReads,
    /// What each function's output parameters hold when it returns.
    pub(crate) returned_values: ReturnedValues,
    /// Whether a call to each helper never raises.
    pub(crate) never_raises: NeverRaises,
    /// What each trigger function does, read through the helpers it calls.
    pub(crate) chains: Chains,
    /// What each role holds on each table.
    pub(crate) role_tables: RoleTables,
    /// What row-level security applies to each table for each role.
    pub(crate) row_answers: RowAnswers,
    /// The policies that may hide each table's rows, for each role they are
    /// settled for.
    pub(crate) hiding_policies: RoleAnswers<Hiding>,
    /// The acting roles each table's policies may hide rows from, for each
    /// role they are settled for.
    pub(crate) missing_rows: RoleAnswers<Option<RoleSet>>,
    /// The message refusing each role what its policies on each table read.
    pub(crate) refused_policy_reads: RoleAnswers<Option<String>>,
    /// The conditions policies hold rows to, for each role they are settled
    /// for.
    pub(crate) policy_terms: PolicyTerms,
    /// The triggers the acting role never fires, by the address of the
    /// schema.
    pub(crate) unfired_triggers: BTreeMap<usize, Rc<Unfired>>,
    /// The column names of each schema's tables holding an ASCII capital, by
    /// the address of the schema.
    pub(crate) mixed_case_columns: BTreeMap<usize, Rc<BTreeSet<String>>>,
    /// The foreign keys each table declares.
    pub(crate) keys: KeptKeys,
    /// Where each schema's foreign keys sit among them.
    pub(crate) key_indexes: KeyIndexes,
    /// What calls reading no row expand to.
    pub(crate) expansions: KeptExpansions,
}

/// The role a call is made or a body runs as, by address.
#[derive(Clone, Copy, PartialEq)]
pub(crate) enum KeptOwner {
    /// A declared role.
    Declared(usize),
    /// The owner of a table whose owner is undeclared.
    Undeclared,
}

/// A call reading no row, with all its expansion reads.
#[derive(Clone, PartialEq)]
pub(crate) struct ExpansionKey {
    pub(crate) call: Function,
    pub(crate) caller: Option<KeptOwner>,
    /// The addresses of the functions whose bodies the call is expanded into,
    /// outermost first.
    pub(crate) expanding: Vec<usize>,
    /// Whether a call returning a set stays as written.
    pub(crate) keep_sets: bool,
    pub(crate) context: ExpansionContext,
}

/// What the expansion of a call reading no row reads of the context
/// translating it, a role, a schema and a function by its address.
#[derive(Clone, PartialEq)]
pub(crate) struct ExpansionContext {
    pub(crate) role_in_force: Option<String>,
    pub(crate) settled: bool,
    pub(crate) running_as: Option<KeptOwner>,
    pub(crate) firing_roles: Option<RoleSet>,
    pub(crate) tests_firing_roles: bool,
    /// Whether the expression holding the call is stored with its names
    /// already found.
    pub(crate) stored_expression: bool,
    /// The functions being translated in place of a call, innermost first.
    pub(crate) translating: Vec<usize>,
    pub(crate) written_schema: Option<usize>,
    pub(crate) schema_is_complete: bool,
    pub(crate) subqueries_allowed: bool,
    pub(crate) literal_casts_normalized: Option<bool>,
}

/// What a call expands to.
#[derive(Clone)]
pub(crate) struct KeptExpansion {
    /// `None` for a body reading relations.
    pub(crate) expression: Option<Expr>,
    /// Whether the expression leaves a call to a function whose body reads
    /// relations as written.
    pub(crate) left_reading: bool,
}

/// The expansions of the calls to each helper, by the addresses of the schema
/// and the helper.
#[derive(Default, Clone)]
pub(crate) struct KeptExpansions(BTreeMap<(usize, usize), Vec<(ExpansionKey, KeptExpansion)>>);

impl KeptExpansions {
    /// What is kept for the call `key` to the helper at `helper` against
    /// `schema`.
    pub(crate) fn of(
        &self,
        schema: usize,
        helper: usize,
        key: &ExpansionKey,
    ) -> Option<&KeptExpansion> {
        let kept = self.0.get(&(schema, helper))?;
        kept.iter().find_map(|(kept, expansion)| (kept == key).then_some(expansion))
    }

    /// Keeps `expansion` for the call `key` to the helper at `helper` against
    /// `schema`, which keeps none yet.
    pub(crate) fn keep(
        &mut self,
        schema: usize,
        helper: usize,
        key: ExpansionKey,
        expansion: KeptExpansion,
    ) {
        self.0.entry((schema, helper)).or_default().push((key, expansion));
    }
}

impl BatchCache {
    /// Keeps the results read against `schemas`, which the caller holds
    /// alive until it calls [`Self::forget`].
    pub(crate) fn keep_for<'s, DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        schemas: impl IntoIterator<Item = &'s DB>,
    ) {
        self.schemas.extend(schemas.into_iter().map(address));
    }

    /// Forgets every schema and result kept, before a schema kept for is
    /// freed.
    pub(crate) fn forget(&mut self) {
        *self = Self::default();
    }

    /// Whether results read against `schema` are kept.
    pub(crate) fn holds(&self, schema: usize) -> bool {
        self.schemas.contains(&schema)
    }
}

/// The class of the keys each schema bodies bind against binds, by the
/// schema's address, schemas binding equal keys sharing one.
#[derive(Default, Clone)]
pub(crate) struct KeyClasses {
    classes: BTreeMap<usize, usize>,
    /// The keys each class binds.
    bound: Vec<BoundKeys>,
}

impl KeyClasses {
    /// The class of the keys the schema at `written` binds, when known.
    pub(crate) fn class(&self, written: usize) -> Option<usize> {
        self.classes.get(&written).copied()
    }

    /// Gives the schema at `written` the class `class`, whose keys it binds.
    pub(crate) fn class_as(&mut self, written: usize, class: usize) {
        self.classes.insert(written, class);
    }

    /// Classes the schema at `written`, which binds `keys`.
    pub(crate) fn classify(&mut self, written: usize, keys: BoundKeys) -> usize {
        let class = self.bound.iter().position(|bound| *bound == keys).unwrap_or_else(|| {
            self.bound.push(keys);
            self.bound.len() - 1
        });
        self.classes.insert(written, class);
        class
    }
}

/// What each role holds on each table, by the addresses of the schema, the
/// table and the role.
#[derive(Default, Clone)]
pub(crate) struct RoleTables(BTreeMap<(usize, usize, usize), Rc<RoleTable>>);

impl RoleTables {
    /// What is kept for the role at `role` on the table at `table` against
    /// `schema`.
    pub(crate) fn of(&self, schema: usize, table: usize, role: usize) -> Option<&Rc<RoleTable>> {
        self.0.get(&(schema, table, role))
    }

    /// Keeps `held` for the role at `role` on the table at `table` against
    /// `schema`.
    pub(crate) fn keep(&mut self, schema: usize, table: usize, role: usize, held: Rc<RoleTable>) {
        self.0.insert((schema, table, role), held);
    }
}

/// The addresses of the schema, the table and the role a row-level security
/// answer is kept for, no role for a caller holding none.
type RowAnswerKey = (usize, usize, Option<usize>);

/// What row-level security applies to each table for each role, by statement
/// shape.
#[derive(Default, Clone)]
pub(crate) struct RowAnswers(BTreeMap<RowAnswerKey, Vec<(RowStatement, Rc<RowAnswer>)>>);

impl RowAnswers {
    /// What is kept for `statement` at `at`.
    pub(crate) fn of(&self, at: RowAnswerKey, statement: RowStatement) -> Option<Rc<RowAnswer>> {
        let (_, answer) = self.0.get(&at)?.iter().find(|(kept, _)| *kept == statement)?;
        Some(Rc::clone(answer))
    }

    /// Keeps `answer` for `statement` at `at`.
    pub(crate) fn keep(
        &mut self,
        at: RowAnswerKey,
        statement: RowStatement,
        answer: Rc<RowAnswer>,
    ) {
        self.0.entry(at).or_default().push((statement, answer));
    }
}

/// The policies that may hide a table's rows from the acting role, permissive
/// ones first, or `None` when the role reads every row.
pub(crate) type Hiding = Option<Rc<[String]>>;

/// The addresses of the schema and the table an answer is kept for.
type TableAt = (usize, usize);

/// An answer for each table, by the role in force it is settled for.
#[derive(Clone)]
pub(crate) struct RoleAnswers<T>(BTreeMap<TableAt, Vec<(Option<String>, T)>>);

impl<T> Default for RoleAnswers<T> {
    fn default() -> Self {
        Self(BTreeMap::new())
    }
}

impl<T> RoleAnswers<T> {
    /// What is kept for `role` at `at`.
    pub(crate) fn of(&self, at: TableAt, role: Option<&str>) -> Option<&T> {
        let (_, answer) = self.0.get(&at)?.iter().find(|(kept, _)| kept.as_deref() == role)?;
        Some(answer)
    }

    /// Keeps `answer` for `role` at `at`.
    pub(crate) fn keep(&mut self, at: TableAt, role: Option<&str>, answer: T) {
        self.0.entry(at).or_default().push((role.map(str::to_owned), answer));
    }
}

/// The addresses of the schema, the table and the policy a condition is kept
/// for.
pub(crate) type TermAt = (usize, usize, usize);

/// What the translation of one clause of a policy reads past its schema.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TermKey {
    pub(crate) clause: PolicyClause,
    /// The roles the policy binds.
    pub(crate) bound: RoleSet,
    /// The role in force, and whether the answer is for it alone.
    pub(crate) role: Option<String>,
    pub(crate) settled: bool,
    /// The address of the schema the statement was written against.
    pub(crate) written: Option<usize>,
    pub(crate) schema_is_complete: bool,
    pub(crate) subqueries_allowed: bool,
    pub(crate) literal_casts_normalized: bool,
}

/// A policy clause, each condition in it the role in force decides written as
/// its value.
#[derive(Clone)]
struct DecidedTerm {
    condition: Rc<Expr>,
    /// Whether it draws a value anew on each evaluation, once asked.
    redrawn: Option<bool>,
}

/// A policy clause as SQLite reads it, and the warnings translating it raised.
pub(crate) type TranslatedTerm = Rc<(Expr, Vec<TranslationWarning>)>;

/// The row a policy clause judges, the prefix naming it and what its columns
/// stand for.
#[derive(Clone, PartialEq)]
struct JudgedRow {
    prefix: Option<String>,
    substitutions: Vec<(String, Expr)>,
}

/// The conditions the policies of each table hold a row to.
#[derive(Default, Clone)]
pub(crate) struct PolicyTerms {
    decided: BTreeMap<TermAt, Vec<(TermKey, DecidedTerm)>>,
    translated: BTreeMap<TermAt, Vec<(TermKey, JudgedRow, TranslatedTerm)>>,
}

impl PolicyTerms {
    fn decided_at(&self, at: TermAt, key: &TermKey) -> Option<&DecidedTerm> {
        self.decided.get(&at)?.iter().find_map(|(kept, term)| (kept == key).then_some(term))
    }

    /// The condition kept for `key` at `at`, before its translation.
    pub(crate) fn decided(&self, at: TermAt, key: &TermKey) -> Option<Rc<Expr>> {
        self.decided_at(at, key).map(|term| Rc::clone(&term.condition))
    }

    /// Whether the condition kept for `key` at `at` draws a value anew, when
    /// known.
    pub(crate) fn redrawn(&self, at: TermAt, key: &TermKey) -> Option<bool> {
        self.decided_at(at, key)?.redrawn
    }

    /// Keeps `condition` for `key` at `at`.
    pub(crate) fn keep_decided(&mut self, at: TermAt, key: TermKey, condition: Rc<Expr>) {
        self.decided.entry(at).or_default().push((key, DecidedTerm { condition, redrawn: None }));
    }

    /// Keeps whether the condition kept for `key` at `at` draws a value anew.
    pub(crate) fn keep_redrawn(&mut self, at: TermAt, key: &TermKey, redrawn: bool) {
        let terms = self.decided.get_mut(&at).into_iter().flatten();
        for (_, term) in terms.filter(|(kept, _)| kept == key) {
            term.redrawn = Some(redrawn);
        }
    }

    /// The translation kept for `key` at `at` over the row `prefix` names,
    /// its columns standing for `substitutions`.
    pub(crate) fn translated(
        &self,
        at: TermAt,
        key: &TermKey,
        prefix: Option<&str>,
        substitutions: &[(String, Expr)],
    ) -> Option<TranslatedTerm> {
        self.translated.get(&at)?.iter().find_map(|(kept, row, term)| {
            (kept == key
                && row.prefix.as_deref() == prefix
                && row.substitutions.as_slice() == substitutions)
                .then(|| Rc::clone(term))
        })
    }

    /// Keeps `term` for `key` at `at` over the row `prefix` names, its
    /// columns standing for `substitutions`.
    pub(crate) fn keep_translated(
        &mut self,
        at: TermAt,
        key: TermKey,
        prefix: Option<&str>,
        substitutions: &[(String, Expr)],
        term: TranslatedTerm,
    ) {
        let row =
            JudgedRow { prefix: prefix.map(str::to_owned), substitutions: substitutions.to_vec() };
        self.translated.entry(at).or_default().push((key, row, term));
    }
}

/// The foreign keys each table declares, in declaration order, by the
/// addresses of the schema and the table.
#[derive(Default, Clone)]
pub(crate) struct KeptKeys(BTreeMap<(usize, usize), Rc<[Rc<KeptKey>]>>);

impl KeptKeys {
    /// What is kept for the table at `table` against `schema`.
    pub(crate) fn of(&self, schema: usize, table: usize) -> Option<&Rc<[Rc<KeptKey>]>> {
        self.0.get(&(schema, table))
    }

    /// Keeps `keys` for the table at `table` against `schema`.
    pub(crate) fn keep(&mut self, schema: usize, table: usize, keys: Rc<[Rc<KeptKey>]>) {
        self.0.insert((schema, table), keys);
    }
}

/// Where each schema's foreign keys sit among them, by the schema's address.
#[derive(Default, Clone)]
pub(crate) struct KeyIndexes(BTreeMap<usize, Rc<KeyIndex>>);

impl KeyIndexes {
    /// What is kept against `schema`.
    pub(crate) fn of(&self, schema: usize) -> Option<&Rc<KeyIndex>> {
        self.0.get(&schema)
    }

    /// Keeps `index` against `schema`.
    pub(crate) fn keep(&mut self, schema: usize, index: Rc<KeyIndex>) {
        self.0.insert(schema, index);
    }
}

/// Results by the address of the schema and the batch's triggers they were
/// worked out against.
#[derive(Default, Clone)]
pub(crate) struct KeptByTriggers<V>(Vec<(usize, Vec<Rc<TableTrigger>>, V)>);

impl<V> KeptByTriggers<V> {
    fn position(&self, schema: usize, triggers: &[Rc<TableTrigger>]) -> Option<usize> {
        self.0
            .iter()
            .position(|(address, kept, _)| *address == schema && kept.as_slice() == triggers)
    }

    /// What is kept against `schema` and `triggers`.
    pub(crate) fn of(&self, schema: usize, triggers: &[Rc<TableTrigger>]) -> Option<&V> {
        self.position(schema, triggers).map(|position| &self.0[position].2)
    }
}

/// Whether each table with invoker triggers receives foreign key actions past
/// its guards, `false` for a table without one, the triggers deciding whom an
/// action's triggers run as.
pub(crate) type KeyActionReceivers = KeptByTriggers<BTreeMap<TableKey, bool>>;

impl KeyActionReceivers {
    /// Keeps `learned` against `schema` and `triggers`, beside what is kept.
    pub(crate) fn extend(
        &mut self,
        schema: usize,
        triggers: &[Rc<TableTrigger>],
        learned: BTreeMap<TableKey, bool>,
    ) {
        match self.position(schema, triggers) {
            Some(position) => self.0[position].2.extend(learned),
            None => self.0.push((schema, triggers.to_vec(), learned)),
        }
    }
}

/// The tables, folded, a body writes, `None` for a body whose writes cannot
/// be read.
type Written = Option<BTreeSet<String>>;

/// What the bodies of a schema write.
#[derive(Default)]
pub(crate) struct BodyWrites {
    /// The table of each trigger of the batch running an invoker function,
    /// with what that function writes, and each updatable view with the
    /// relation a write to it reaches.
    pub(crate) fired: Vec<(String, Written)>,
    /// What each definer function writes, in the schema's order of them.
    pub(crate) definers: Vec<Written>,
}

/// What the bodies of each schema write.
pub(crate) type KeptBodyWrites = KeptByTriggers<Rc<BodyWrites>>;

impl KeptBodyWrites {
    /// Keeps `writes` against `schema` and `triggers`, which keep none yet.
    pub(crate) fn keep(
        &mut self,
        schema: usize,
        triggers: &[Rc<TableTrigger>],
        writes: Rc<BodyWrites>,
    ) {
        self.0.push((schema, triggers.to_vec(), writes));
    }
}

/// What the captures body statements keep read, by the addresses of the
/// schemas they read it from.
#[derive(Default, Clone)]
pub(crate) struct BodyCaptures {
    /// The tables live bodies write, by the replica's address and the
    /// functions, folded, its live triggers run.
    observed: BTreeMap<usize, BTreeMap<Vec<String>, Rc<BTreeSet<String>>>>,
    /// The tables each body writes, by the replica's address, the address of
    /// the function declaring it and its folded name.
    written_by: BTreeMap<BodyKey, Rc<BTreeSet<String>>>,
    /// Whether SQLite keeps no key into each table a key is bound to, by the
    /// replica's address, with the triggers the batch leaves.
    no_keys: BTreeMap<usize, Vec<NoKeys>>,
    /// The captures, by the replica's address and the [`KeyClasses`] class of
    /// the keys, with the tables live bodies write and the triggers the batch
    /// leaves.
    captures: BTreeMap<(usize, usize), Vec<KeptCaptures>>,
}

/// Captures with the tables live bodies write and the triggers the batch
/// leaves when they were decided.
type KeptCaptures = (Rc<BTreeSet<String>>, Vec<Rc<TableTrigger>>, Rc<Captures>);

/// Whether SQLite keeps no key into each target a key is bound to, with the
/// triggers the batch leaves when it was answered.
type NoKeys = (Vec<Rc<TableTrigger>>, BTreeMap<KeyTarget, bool>);

/// The table a key references, with the columns it names where they decide
/// whether SQLite keeps it.
pub(crate) type KeyTarget = (TableKey, Vec<String>);

/// A body, by the replica's address, the address of the function declaring
/// it when the replica has one, and its folded name.
pub(crate) type BodyKey = (usize, Option<usize>, String);

impl BodyCaptures {
    /// The tables live bodies running `functions` write in the replica at
    /// `replica`, when kept.
    pub(crate) fn observed(
        &self,
        replica: usize,
        functions: &[String],
    ) -> Option<Rc<BTreeSet<String>>> {
        self.observed.get(&replica)?.get(functions).cloned()
    }

    /// Keeps `observed` against the replica at `replica` and `functions`.
    pub(crate) fn keep_observed(
        &mut self,
        replica: usize,
        functions: Vec<String>,
        observed: Rc<BTreeSet<String>>,
    ) {
        self.observed.entry(replica).or_default().insert(functions, observed);
    }

    /// The tables the body `body` writes, when kept.
    pub(crate) fn written_by(&self, body: &BodyKey) -> Option<Rc<BTreeSet<String>>> {
        self.written_by.get(body).cloned()
    }

    /// Keeps the tables the body `body` writes.
    pub(crate) fn keep_written_by(&mut self, body: BodyKey, written: Rc<BTreeSet<String>>) {
        self.written_by.insert(body, written);
    }

    /// Whether SQLite keeps no key into `target` in the replica at `replica`
    /// with the batch leaving `batch`, when kept.
    pub(crate) fn no_key(
        &self,
        replica: usize,
        batch: &[Rc<TableTrigger>],
        target: &KeyTarget,
    ) -> Option<bool> {
        self.no_keys
            .get(&replica)?
            .iter()
            .find(|(kept, _)| kept.as_slice() == batch)?
            .1
            .get(target)
            .copied()
    }

    /// Keeps whether SQLite keeps no key into `target`.
    pub(crate) fn keep_no_key(
        &mut self,
        replica: usize,
        batch: &[Rc<TableTrigger>],
        target: KeyTarget,
        answer: bool,
    ) {
        let kept = self.no_keys.entry(replica).or_default();
        if let Some((_, tables)) = kept.iter_mut().find(|(kept, _)| kept.as_slice() == batch) {
            tables.insert(target, answer);
        } else {
            kept.push((batch.to_vec(), BTreeMap::from([(target, answer)])));
        }
    }

    /// The captures kept against `state`, the replica's address and the class
    /// of the keys, `observed` and `batch`.
    pub(crate) fn of(
        &self,
        state: (usize, usize),
        observed: &BTreeSet<String>,
        batch: &[Rc<TableTrigger>],
    ) -> Option<Rc<Captures>> {
        self.captures
            .get(&state)?
            .iter()
            .find(|(kept_observed, kept_batch, _)| {
                **kept_observed == *observed && kept_batch.as_slice() == batch
            })
            .map(|(_, _, captures)| Rc::clone(captures))
    }

    /// Keeps `captures` against `state`, `observed` and `batch`.
    pub(crate) fn keep(
        &mut self,
        state: (usize, usize),
        observed: Rc<BTreeSet<String>>,
        batch: &[Rc<TableTrigger>],
        captures: Rc<Captures>,
    ) {
        self.captures.entry(state).or_default().push((observed, batch.to_vec(), captures));
    }
}

/// Why each trigger's confined definer read proof leaves it to the server,
/// or `None` where the proof keeps it, by the address of the schema it was
/// proved against and the trigger, as written or by the address of the one
/// the schema stores, and by the acting role. Past those, the proof reads
/// only the deployment the batch's options name.
#[derive(Default, Clone)]
pub(crate) struct UnconfinedDefinerReads(BTreeMap<(usize, String), HeldReads>);

/// The reads [`UnconfinedDefinerReads`] keeps against one schema.
#[derive(Default, Clone)]
struct HeldReads {
    written: BTreeMap<CreateTrigger, Option<String>>,
    stored: BTreeMap<usize, Option<String>>,
}

/// A trigger as written, or one the schema stores.
pub(crate) enum HeldTrigger<'t, DB: sql_traits::traits::DatabaseLike> {
    /// A trigger as written.
    Written(&'t CreateTrigger),
    /// A trigger the schema stores.
    Stored(&'t DB::Trigger),
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for HeldTrigger<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for HeldTrigger<'_, DB> {}

impl UnconfinedDefinerReads {
    /// What is kept for `trigger` against `schema` acting as `role`.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: usize,
        role: &str,
        trigger: HeldTrigger<'_, DB>,
    ) -> Option<&Option<String>> {
        let held = self.0.get(&(schema, role.to_owned()))?;
        match trigger {
            HeldTrigger::Written(trigger) => held.written.get(trigger),
            HeldTrigger::Stored(trigger) => held.stored.get(&address(trigger)),
        }
    }

    /// Keeps `unconfined` for `trigger` against `schema` acting as `role`.
    pub(crate) fn keep<DB: sql_traits::traits::DatabaseLike>(
        &mut self,
        schema: usize,
        role: &str,
        trigger: HeldTrigger<'_, DB>,
        unconfined: Option<String>,
    ) {
        let held = self.0.entry((schema, role.to_owned())).or_default();
        match trigger {
            HeldTrigger::Written(trigger) => held.written.insert(trigger.clone(), unconfined),
            HeldTrigger::Stored(trigger) => held.stored.insert(address(trigger), unconfined),
        };
    }
}

/// What each function's output parameters hold when it returns, by the
/// address of the schema and of the function. Past them, the answer reads
/// only the deployment the batch's options name.
#[derive(Default, Clone)]
pub(crate) struct ReturnedValues(BTreeMap<(usize, usize), Rc<Returned>>);

/// What one function's output parameters hold when it returns.
pub(crate) type Returned = Result<Vec<ReturnedValue>, ReturnedValuesError>;

impl ReturnedValues {
    /// What is kept for the function at `function` against `schema`.
    pub(crate) fn of(&self, schema: usize, function: usize) -> Option<&Rc<Returned>> {
        self.0.get(&(schema, function))
    }

    /// Keeps `returned` for the function at `function` against `schema`.
    pub(crate) fn keep(&mut self, schema: usize, function: usize, returned: Rc<Returned>) {
        self.0.insert((schema, function), returned);
    }
}

/// Whether a call to each function never raises, by the address of the
/// schema and of the function, beside the name each call writes it by. Past
/// them, the answer reads only the deployment the batch's options name.
#[derive(Default, Clone)]
pub(crate) struct NeverRaises(BTreeMap<(usize, usize), Vec<(ObjectName, bool)>>);

impl NeverRaises {
    /// What is kept for a call to the function at `function`, written as
    /// `name`, against `schema`.
    pub(crate) fn of(&self, schema: usize, function: usize, name: &ObjectName) -> Option<bool> {
        self.0
            .get(&(schema, function))?
            .iter()
            .find_map(|(written, answer)| (written == name).then_some(*answer))
    }

    /// Keeps `answer` for a call to the function at `function`, written as
    /// `name`, against `schema`.
    pub(crate) fn keep(&mut self, schema: usize, function: usize, name: &ObjectName, answer: bool) {
        self.0.entry((schema, function)).or_default().push((name.clone(), answer));
    }
}

/// The address a kept result names `value` by.
pub(crate) fn address<T>(value: &T) -> usize {
    core::ptr::from_ref(value).addr()
}
