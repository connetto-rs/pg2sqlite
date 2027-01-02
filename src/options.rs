//! Submodule defining a struct providing options for the translation.

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc};

use sql_traits::{
    structs::{
        ColumnBinding, ColumnDefinition, ColumnDefinitionScope, ColumnQueryScope, ColumnScope,
        Deployment, DerivedCollation, IdentifierCase,
    },
    traits::{DatabaseLike, TriggerLike},
};
use sqlparser::ast::{CreateTable, CreateTrigger, Expr, FunctionArg, ObjectName};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address,
        definition_answers::{Answers, DefinitionAnswers},
        expression_type::CallTypes,
        request_zone::{RequestZone, ZoneUnavailable},
        role_set::RoleSet,
        stored_triggers::StoredTriggers,
        translator_impls::{
            array::WholeRow,
            check_roles::CheckRoles,
            definer_helper::SharedSets,
            helper_answers::HelperSets,
            text_search::Configuration,
            trigger_row::{TriggerRow, TriggerRows},
            trigger_slots::{TableKey, table_key},
            withheld::Withheld,
        },
    },
    traits::{ArrayRepresentation, SessionVariableMapping, UuidRepresentation},
    warnings::DeclaredObject,
};

/// Tables whose storage lives in a database attached to the replica's
/// connection, set with [`Pg2SqliteOptions::with_attached_tables`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[cfg_attr(feature = "arbitrary", derive(arbitrary::Arbitrary))]
pub struct AttachedTables {
    schema: String,
    tables: Vec<String>,
    /// The listed tables a trigger derives writes into, which the
    /// translation of a batch reads off its triggers.
    #[cfg_attr(feature = "arbitrary", arbitrary(default))]
    overlaid: Vec<String>,
}

impl AttachedTables {
    /// The name the database is attached under, as in `ATTACH ... AS <schema>`.
    #[must_use]
    pub fn schema(&self) -> &str {
        &self.schema
    }

    /// The source names of the tables placed in the attached database.
    #[must_use]
    pub fn tables(&self) -> &[String] {
        &self.tables
    }

    /// Whether `table` is listed, comparing as SQLite compares names, without
    /// regard to ASCII case.
    #[must_use]
    pub fn contains(&self, table: &str) -> bool {
        self.tables.iter().any(|listed| listed.eq_ignore_ascii_case(table))
    }

    /// Whether a trigger derives writes into the listed `table`, so each
    /// connection keeps those writes in an overlay of its own.
    pub(crate) fn is_overlaid(&self, table: &str) -> bool {
        self.overlaid.iter().any(|overlaid| overlaid.eq_ignore_ascii_case(table))
    }

    /// Records the listed tables a trigger derives writes into.
    pub(crate) fn set_overlaid(&mut self, overlaid: Vec<String>) {
        self.overlaid = overlaid;
    }
}

/// Struct to hold options for the translation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Pg2SqliteOptions {
    /// Whether to drop check constraints containing unsupported functions.
    remove_unsupported_check_constraints: bool,
    /// The representation of UUIDs in `SQLite`.
    uuid_representation: Option<UuidRepresentation>,
    /// The name of the destination's random UUID generator, whose return type
    /// must match `uuid_representation`. `None` builds a version 4 UUID from
    /// SQLite's own functions. Set via `with_uuid_function_name`.
    uuid_function_name: Option<String>,
    /// The name of the destination's version 7 UUID generator. `None` means
    /// the destination has none, and `uuidv7()` is refused rather than
    /// answered with a random value. Set via `with_uuid_v7_function_name`.
    uuid_v7_function_name: Option<String>,
    /// Optional UDF name for converting text UUID literals to 16-byte
    /// BLOBs at INSERT/UPDATE time. `None` means "emit
    /// `unhex(replace(literal, '-', ''))` inline" (pure SQLite, no UDF
    /// setup). Set via `with_uuid_text_to_blob_function_name`.
    uuid_text_to_blob_function_name: Option<String>,
    /// Names of host-registered functions the destination SQLite provides,
    /// stored lower-cased because SQLite resolves function names without
    /// regard to case. A name here passes through instead of being refused as
    /// unrecognised. Set via `with_user_defined_functions`.
    user_defined_functions: Vec<String>,
    /// The representation of PostgreSQL arrays in `SQLite`. `None` rejects
    /// every array construct instead of downgrading it silently.
    array_representation: Option<ArrayRepresentation>,
    /// The suffix to append to table names when renaming them for RLS views.
    rls_table_suffix: String,
    /// The reserved marker used to name deny triggers for read-only non-RLS
    /// tables (`<table><marker>_insert` and so on).
    readonly_deny_trigger_suffix: String,
    /// The caller-registered function answering the role a connection acts
    /// as. Set via `with_runtime_role_function`.
    runtime_role_function: Option<String>,
    /// The acting role a translation serving every acting role settles for in
    /// the part it is on, `None` where that part serves them all.
    settled_role: Option<String>,
    /// The role the schema's statements run as, owning what they create.
    schema_owner_role: Option<String>,
    /// The SQLite functions answering the deployment's session settings.
    session_variables: Vec<SessionVariableMapping>,
    /// The roles and session settings the deployment's requests run with.
    deployment: Option<Deployment>,
    /// The name of the audit table for RLS validation monitoring.
    rls_audit_table_name: Option<String>,
    /// The caller-registered function that lifts row-level security and the
    /// generated privilege gates.
    rls_exemption_function: Option<String>,
    /// The caller-registered function marking the server's rows, which fire
    /// no translated trigger and skip the checks the server already ran.
    delivery_function: Option<String>,
    /// Whether to enable strict RLS validation (abort on violations).
    strict_rls_validation: bool,
    /// Whether a write denied by a policy `USING` clause raises instead of
    /// affecting zero rows as PostgreSQL does.
    strict_rls_write_deny: bool,
    /// Whether to enable SQLiteGIS-backed PostGIS translation (passthrough of
    /// `ST_*` scalar functions in SQLiteGIS's catalog).
    sqlitegis_enabled: bool,
    /// Whether the destination SQLite is declared to provide the math
    /// functions, which ship only under `SQLITE_ENABLE_MATH_FUNCTIONS`.
    math_functions_available: bool,
    /// Tables placed in an attached database. Set via `with_attached_tables`.
    attached_tables: Option<AttachedTables>,
    /// The function each write a trigger derives runs between calls of. Set
    /// via `with_server_derived_write_function`.
    server_derived_write_function: Option<String>,
    /// Whether the columns stored as text for a type PostgreSQL bounds go
    /// without the `CHECK` holding them to the text the translation writes.
    /// Set via `with_stored_text_checks_omitted`.
    stored_text_checks_omitted: bool,
    /// Whether every foreign key is left to the server, read for the
    /// translation's analysis and emitted nowhere. Set via
    /// `with_foreign_keys_omitted`.
    foreign_keys_omitted: bool,
    /// Whether every top-level write of rows is left to the server, read for
    /// the translation's analysis and emitted nowhere. Set via
    /// `with_seed_rows_omitted`.
    seed_rows_omitted: bool,
    /// The major version of the PostgreSQL server the replica stands in for.
    /// `None` refuses what answers differently across majors. Set via
    /// `with_postgres_major`.
    postgres_major: Option<u16>,
}

#[cfg(feature = "arbitrary")]
impl<'a> arbitrary::Arbitrary<'a> for Pg2SqliteOptions {
    /// Randomises user-facing configuration only.
    fn arbitrary(u: &mut arbitrary::Unstructured<'a>) -> arbitrary::Result<Self> {
        Ok(Self {
            remove_unsupported_check_constraints: bool::arbitrary(u)?,
            uuid_representation: Option::<UuidRepresentation>::arbitrary(u)?,
            uuid_function_name: Option::<String>::arbitrary(u)?,
            uuid_v7_function_name: Option::<String>::arbitrary(u)?,
            uuid_text_to_blob_function_name: Option::<String>::arbitrary(u)?,
            array_representation: Option::<ArrayRepresentation>::arbitrary(u)?,
            rls_table_suffix: String::arbitrary(u)?,
            readonly_deny_trigger_suffix: String::arbitrary(u)?,
            // Refused without a deployment.
            runtime_role_function: None,
            settled_role: None,
            schema_owner_role: Option::<String>::arbitrary(u)?,
            session_variables: Vec::<SessionVariableMapping>::arbitrary(u)?,
            deployment: None,
            rls_audit_table_name: Option::<String>::arbitrary(u)?,
            rls_exemption_function: Option::<String>::arbitrary(u)?,
            delivery_function: Option::<String>::arbitrary(u)?,
            strict_rls_validation: bool::arbitrary(u)?,
            strict_rls_write_deny: bool::arbitrary(u)?,
            sqlitegis_enabled: bool::arbitrary(u)?,
            math_functions_available: bool::arbitrary(u)?,
            user_defined_functions: Vec::<String>::arbitrary(u)?,
            attached_tables: Option::<AttachedTables>::arbitrary(u)?,
            server_derived_write_function: Option::<String>::arbitrary(u)?,
            stored_text_checks_omitted: bool::arbitrary(u)?,
            foreign_keys_omitted: bool::arbitrary(u)?,
            seed_rows_omitted: bool::arbitrary(u)?,
            postgres_major: Option::<u16>::arbitrary(u)?,
        })
    }
}

impl Default for Pg2SqliteOptions {
    fn default() -> Self {
        Self {
            remove_unsupported_check_constraints: false,
            uuid_representation: None,
            uuid_function_name: None,
            uuid_v7_function_name: None,
            uuid_text_to_blob_function_name: None,
            array_representation: None,
            rls_table_suffix: "_rls".to_string(),
            readonly_deny_trigger_suffix: "__readonly".to_string(),
            runtime_role_function: None,
            settled_role: None,
            schema_owner_role: None,
            session_variables: Vec::new(),
            deployment: None,
            rls_audit_table_name: None,
            rls_exemption_function: None,
            delivery_function: None,
            strict_rls_validation: false,
            strict_rls_write_deny: false,
            sqlitegis_enabled: false,
            math_functions_available: false,
            user_defined_functions: Vec::new(),
            attached_tables: None,
            server_derived_write_function: None,
            stored_text_checks_omitted: false,
            foreign_keys_omitted: false,
            seed_rows_omitted: false,
            postgres_major: None,
        }
    }
}

/// A GIN or GiST full-text index, which an FTS5 table stands for.
#[derive(Clone)]
pub(crate) struct FtsIndex {
    /// The table it is on, lowercased.
    table: String,
    /// Whether that table is temporary, and so may share its name with a
    /// permanent one.
    temporary: bool,
    name: String,
    configuration: Configuration,
    columns: Vec<String>,
    /// Whether the statements translated so far created it.
    created: bool,
}

impl FtsIndex {
    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    pub(crate) const fn configuration(&self) -> Configuration {
        self.configuration
    }

    /// The columns it holds.
    pub(crate) fn columns(&self) -> &[String] {
        &self.columns
    }

    /// Whether it holds `column`, in any letter case.
    pub(crate) fn holds(&self, column: &str) -> bool {
        self.columns.iter().any(|held| held.eq_ignore_ascii_case(column))
    }
}

/// Whether `name`, written against `schema`, reaches a temporary table.
pub(crate) fn names_temporary_table<DB: sql_traits::traits::DatabaseLike>(
    name: &sqlparser::ast::ObjectName,
    schema: &DB,
) -> bool {
    use sql_traits::traits::TableLike;

    // The translation of the statement reports a name that does not resolve.
    crate::impls::object_name::resolve_translation_table(schema, name)
        .is_ok_and(|table| table.is_some_and(TableLike::is_temporary))
}

/// The part of [`PrewalkCatalogs`] that follows the statements translated.
#[derive(Clone)]
pub(crate) struct FollowedCatalogs {
    table_triggers: Vec<Rc<TableTrigger>>,
    fts_indexes: Vec<FtsIndex>,
}

/// The script-wide facts a pass before translation collects, shared by every
/// [`TranslationContext`] derived for a query so a child costs no copying.
#[derive(Default, Clone)]
pub(crate) struct PrewalkCatalogs {
    spatial_indexes: Vec<(String, String)>,
    /// The full-text indexes, in the order declared.
    fts_indexes: Vec<FtsIndex>,
    declared_object_names: Vec<String>,
    trigger_function_names: Vec<String>,
    /// The names of the triggers of the batch the replica leaves to the server,
    /// each with the roles it does so for. One left for every role never
    /// reaches SQLite.
    left_out_triggers: Vec<(String, RoleSet)>,
    /// The triggers, by table and folded name, the acting role fires in no
    /// schema of the batch holding them.
    unfired_triggers: BTreeSet<(TableKey, String)>,
    /// The triggers, as [`Self::unfired_triggers`] keys them, the acting role
    /// fires in none of some schema of the batch holding them.
    ever_unfired_triggers: BTreeSet<(TableKey, String)>,
    /// The folded table and trigger names of the row triggers sharing a
    /// table, timing and event with another, whose `WHEN` moves into the body
    /// so the slot can run them as one SQLite trigger.
    shared_slot_triggers: alloc::collections::BTreeSet<(TableKey, String)>,
    /// The table identity, function name and event of every
    /// `BEFORE INSERT` or `BEFORE UPDATE` trigger, one entry per event, which
    /// the RLS backing-table update check reads to let the crate's own
    /// maintenance write through. Only those fields are kept, since holding
    /// whole trigger nodes here costs link-time drop glue out of proportion
    /// to what the check needs.
    before_row_trigger_fns: Vec<(
        TableKey,
        sqlparser::ast::ObjectName,
        crate::impls::translator_impls::reentry::MaintainedEvent,
    )>,
    /// The triggers each table carries after the statements translated so
    /// far, which a write left off the replica with its table reads to find
    /// one PostgreSQL fires for it.
    table_triggers: Vec<Rc<TableTrigger>>,
    /// The triggers each table carries once the batch's statements have run,
    /// which decide how a foreign key action writing the table runs and whom
    /// the triggers it fires run as, since SQLite fixes a key's actions with
    /// its table.
    batch_triggers: Vec<Rc<TableTrigger>>,
    /// The `BEFORE INSERT` triggers computed before their row is stored.
    insert_stamps: Vec<crate::impls::translator_impls::insert_stamp::InsertStamp>,
    /// Every trigger a schema of the batch holds, those of the schema it
    /// starts from and each version of one the batch creates, on the table
    /// it is created on.
    every_trigger: Vec<TableTrigger>,
    /// The deferred constraint triggers the translation unit creates.
    deferred_triggers: Vec<crate::impls::translator_impls::deferred_constraint::DeferredTrigger>,
    /// The request's zone, resolved the first time an operation needs it.
    request_zone: core::cell::OnceCell<Result<RequestZone, ZoneUnavailable>>,
    /// What the batch's translation works out once, kept for the schemas it
    /// holds alive, boxed so every context stays as small.
    batch_cache: Box<core::cell::RefCell<crate::impls::batch_cache::BatchCache>>,
    /// The helpers the translation calls as table-valued functions, in the
    /// order first called.
    helper_functions: core::cell::RefCell<Vec<crate::script::HelperFunction>>,
    body_tables: core::cell::RefCell<Vec<CreateTable>>,
    body_dispatchers: core::cell::RefCell<Vec<CreateTrigger>>,
}

/// A trigger on a table or a view.
///
/// The lists kept across a batch share each trigger, so comparing two of them
/// reads a trigger's fields only where they hold different ones.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct TableTrigger {
    /// The trigger's name as written.
    pub(crate) name: String,
    /// The name PostgreSQL stores, by which it orders a table's triggers.
    pub(crate) folded_name: String,
    /// The table's or view's identity.
    pub(crate) table: TableKey,
    /// The events the trigger fires on.
    pub(crate) events: Vec<sqlparser::ast::TriggerEvent>,
    pub(crate) period: Option<sqlparser::ast::TriggerPeriod>,
    pub(crate) row_level: bool,
    /// Whether PostgreSQL runs the trigger at commit.
    pub(crate) deferred: bool,
    /// The trigger's `WHEN` condition as written.
    pub(crate) condition: Option<sqlparser::ast::Expr>,
    /// The function the trigger runs.
    pub(crate) function: Option<sqlparser::ast::ObjectName>,
}

/// Why the replica leaves a trigger off.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LeftOut {
    /// A definer body it runs reads rows the acting role may not, so the
    /// server runs it and its writes arrive from there.
    ToServer,
    /// The acting role never fires it.
    Unfired,
}

enum TranslationScope<'a, DB: sql_traits::traits::DatabaseLike> {
    Query {
        scope: &'a ColumnScope<'a, 'a, DB>,
        pseudo_row: bool,
        original_query: Option<&'a sqlparser::ast::Query>,
        /// The set-returning JSON functions among the query's relations, whose
        /// alias a bare name may read as a whole row.
        whole_rows: &'a [WholeRow<'a>],
    },
    Definition {
        scope: ColumnDefinitionScope<'a, 'a, 'a, DB>,
        /// The expression defining the column being read, `None` for a scope
        /// entered for another reason.
        defining: Option<&'a Expr>,
    },
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for TranslationScope<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for TranslationScope<'_, DB> {}

/// A PL/pgSQL variable bound in the body being translated, with the
/// declaration a reference to it reads its type from.
#[derive(Debug, Clone)]
pub(crate) struct BoundVariable {
    name: String,
    declaration: Option<sqlparser::ast::ColumnDef>,
}

impl BoundVariable {
    /// The variable `name` declared as `data_type`, or without a declaration
    /// when its type is written as `%TYPE` or `%ROWTYPE`.
    pub(crate) fn new(name: String, data_type: Option<sqlparser::ast::DataType>) -> Self {
        let declaration = data_type.map(|data_type| {
            sqlparser::ast::ColumnDef {
                name: sqlparser::ast::Ident::new(name.clone()),
                data_type,
                options: Vec::new(),
            }
        });
        Self::declared(name, declaration)
    }

    /// The variable `name` whose references read `declaration`.
    pub(crate) const fn declared(
        name: String,
        declaration: Option<sqlparser::ast::ColumnDef>,
    ) -> Self {
        Self { name, declaration }
    }
}

/// The options a translation runs under, together with what it has learned
/// about the statements around the one it is translating.
///
/// Built from [`Pg2SqliteOptions`], which it dereferences to, so every setting
/// reads through it unchanged. Both directions carry it, because both resolve a
/// column reference against the relations in scope before reading a declared
/// type.
pub struct TranslationContext<'a, DB: sql_traits::traits::DatabaseLike> {
    options: Cow<'a, Pg2SqliteOptions>,
    catalogs: Cow<'a, PrewalkCatalogs>,
    /// The relations whose columns a reference in this context can name. A
    /// query attaches its own `FROM` clause and a definition attaches the table
    /// it belongs to, so a type-dependent rewrite reads the column it actually
    /// names rather than any column of that name in the schema. `None` means
    /// nothing is in scope, which refuses rather than guessing.
    scope: Option<TranslationScope<'a, DB>>,
    /// The context this one was derived from, whose scope answers a reference
    /// the inner one cannot. PostgreSQL resolves an outer reference in a
    /// correlated subquery against the enclosing query, and a trigger body
    /// reads the guarded table the same way, so resolution walks outward rather
    /// than stopping at the innermost `FROM`.
    outer: Option<&'a TranslationContext<'a, DB>>,
    /// The `WITH` clause of the query being translated, so a scope built for
    /// one arm of a set operation still reads a CTE reference as opaque rather
    /// than matching a base table of the same name.
    with: Option<&'a sqlparser::ast::With>,
    /// The PL/pgSQL variables bound in the body being translated. A variable
    /// is not a column, so a reference naming one reads the variable's
    /// declaration, or nothing for a variable without one, and is never
    /// resolved against the relations in scope.
    variables: &'a [BoundVariable],
    /// The types of the statement's parameters, `$1` first, as a call to a
    /// declared function types the parameters it passes.
    parameter_types: &'a [sqlparser::ast::DataType],
    /// Whether every relation available to the input is present in the schema.
    schema_is_complete: bool,
    subqueries_allowed: bool,
    literal_casts_normalized: Option<bool>,
    /// The columns of the table being created that some acting role may not
    /// read, whose checks bind the others.
    withheld: Option<&'a Withheld>,
    /// The roles that may write rows of the table being created, whom its
    /// checks judge.
    check_roles: Option<&'a CheckRoles>,
    /// The schema as the statement being translated was written, which names
    /// a wildcard's columns before a later column change.
    written_schema: Option<&'a DB>,
    /// The foreign keys and row identities currently installed in the replica.
    body_key_schema: Option<&'a DB>,
    /// The role the body being translated runs as, the owner of a `SECURITY
    /// DEFINER` trigger function, which PostgreSQL checks a call's privileges
    /// against in place of the acting role.
    running_as: Option<crate::impls::translator_impls::definer::ActionOwner<'a, DB>>,
    dispatcher_owner: Option<crate::impls::translator_impls::definer::DispatcherOwner<'a, DB>>,
    /// The innermost `LANGUAGE sql` function whose body is being translated
    /// in place of a call, linked to the ones enclosing it.
    inlined_body: Option<&'a InlinedBody<'a, DB>>,
    /// The table of the row trigger being translated and the rows its events
    /// give it, which `NEW` and `OLD` read whole.
    trigger_rows: Option<TriggerRows<'a, DB>>,
    trigger_catalog: Option<&'a [Rc<TableTrigger>]>,
    /// The roles the trigger being translated fires for, where some other
    /// never fires it or has it left to the server.
    firing_roles: Option<&'a RoleSet>,
    /// Whether the trigger being translated tests that it runs for
    /// [`Self::firing_roles`].
    tests_firing_roles: bool,
    /// The addresses of the `FROM` items of the query being translated that
    /// a row-locking clause covers, which PostgreSQL filters by the `UPDATE`
    /// policies as well. Only a node of that query matches one, so a context
    /// a subquery of an expression inherits matches nothing.
    locked: &'a [usize],
    /// Whether the query about to be translated sits in a locked `FROM` item,
    /// which locks every item of its own `FROM`.
    locks_whole_query: bool,
    /// The declaration whose expressions a warning names, `None` for a query.
    declaration: Option<Declaration<'a, DB>>,
    /// The relations the enclosing `INSERT` writes or the enclosing guard
    /// judges a row of.
    inserting_into: InsertingInto<'a>,
    /// What answers the sets of helper calls against the schemas the
    /// translation holds alive.
    helper_sets: Option<&'a dyn HelperSets<DB>>,
    /// The triggers of the schema the batch starts from.
    stored_triggers: Option<&'a StoredTriggers<'a, DB>>,
    /// Where the statement being reversed collects the type each placeholder
    /// position fixes, by the placeholder's source location.
    parameter_sink: Option<&'a ParameterSink>,
    /// Whether the translation answers for the role in force alone, where a
    /// runtime role function serves several.
    settled: bool,
    /// What the definitions of the columns `scope` reaches answer in this
    /// context.
    answers: Rc<DefinitionAnswers>,
    /// What the calls typed in this context return, where an evaluation
    /// keeps them.
    call_types: Option<&'a CallTypes>,
}

/// The types placeholder positions fix, each by the placeholder's source
/// location.
pub(crate) type ParameterSink =
    core::cell::RefCell<Vec<(sqlparser::tokenizer::Location, crate::reversed::ParameterType)>>;

/// A declaration whose expressions a translation reads.
pub(crate) enum Declaration<'a, DB: sql_traits::traits::DatabaseLike> {
    /// A statement, which names an object when it declares or alters one or
    /// writes a table or view, and the schema it was written against, which
    /// tells a written view from a table.
    Statement {
        /// The statement.
        statement: &'a sqlparser::ast::Statement,
        /// The schema it was written against.
        schema: &'a DB,
    },
    /// A row level security policy, whose expressions are translated under
    /// whichever statement builds its table's view and triggers.
    Policy(&'a DB::Policy),
    /// A function a client calls on the replica, by its name as written.
    Function(&'a str),
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: sql_traits::traits::DatabaseLike> Clone for Declaration<'_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Copy for Declaration<'_, DB> {}

impl<DB: sql_traits::traits::DatabaseLike> Declaration<'_, DB> {
    /// The object it declares or writes, `None` for a statement that names
    /// none.
    fn object(self) -> Option<DeclaredObject> {
        match self {
            Self::Statement { statement, schema } => {
                DeclaredObject::of_statement(statement, schema)
            }
            Self::Policy(policy) => Some(DeclaredObject::of_policy(policy)),
            Self::Function(name) => Some(DeclaredObject::Function { name: name.to_owned() }),
        }
    }
}

/// A `LANGUAGE sql` function whose body is being translated in place of a
/// call, linked to the function whose body holds that call, if any.
pub(crate) struct InlinedBody<'a, DB: sql_traits::traits::DatabaseLike> {
    pub(crate) function: &'a DB::Function,
    pub(crate) outer: Option<&'a InlinedBody<'a, DB>>,
}

impl<DB: sql_traits::traits::DatabaseLike> InlinedBody<'_, DB> {
    /// The functions being translated in place of a call, innermost first.
    pub(crate) fn chain(&self) -> impl Iterator<Item = &DB::Function> {
        core::iter::successors(Some(self), |body| body.outer).map(|body| body.function)
    }
}

/// The relations a statement writes while its helpers run, which a helper
/// function would read with the rows written so far.
#[derive(Clone, Copy, Default)]
struct InsertingInto<'a> {
    /// Their keys. A helper reading one is written in the statement.
    relations: &'a [String],
    /// Where a guard keeps the sets of such helpers.
    shared: Option<&'a SharedSets>,
}

/// The fields a derived [`TranslationContext`] copies from an existing one,
/// the options and catalogs borrowed rather than cloned.
struct ContextFields<'a, DB: sql_traits::traits::DatabaseLike> {
    options: Cow<'a, Pg2SqliteOptions>,
    catalogs: Cow<'a, PrewalkCatalogs>,
    with: Option<&'a sqlparser::ast::With>,
    variables: &'a [BoundVariable],
    parameter_types: &'a [sqlparser::ast::DataType],
    schema_is_complete: bool,
    subqueries_allowed: bool,
    literal_casts_normalized: Option<bool>,
    /// The columns of the table being created that some acting role may not
    /// read, whose checks bind the others.
    withheld: Option<&'a Withheld>,
    /// The roles that may write rows of the table being created, whom its
    /// checks judge.
    check_roles: Option<&'a CheckRoles>,
    written_schema: Option<&'a DB>,
    body_key_schema: Option<&'a DB>,
    running_as: Option<crate::impls::translator_impls::definer::ActionOwner<'a, DB>>,
    dispatcher_owner: Option<crate::impls::translator_impls::definer::DispatcherOwner<'a, DB>>,
    inlined_body: Option<&'a InlinedBody<'a, DB>>,
    trigger_rows: Option<TriggerRows<'a, DB>>,
    trigger_catalog: Option<&'a [Rc<TableTrigger>]>,
    firing_roles: Option<&'a RoleSet>,
    tests_firing_roles: bool,
    locked: &'a [usize],
    locks_whole_query: bool,
    declaration: Option<Declaration<'a, DB>>,
    inserting_into: InsertingInto<'a>,
    helper_sets: Option<&'a dyn HelperSets<DB>>,
    stored_triggers: Option<&'a StoredTriggers<'a, DB>>,
    parameter_sink: Option<&'a ParameterSink>,
    settled: bool,
    /// New for each derived context, since what it changes may change what a
    /// definition answers.
    answers: Rc<DefinitionAnswers>,
    /// `None` for each derived context, whose scope may type a call otherwise.
    call_types: Option<&'a CallTypes>,
}

impl<'a, DB: sql_traits::traits::DatabaseLike> ContextFields<'a, DB> {
    fn borrowed(context: &'a TranslationContext<'a, DB>) -> Self {
        Self {
            options: Cow::Borrowed(context.options.as_ref()),
            catalogs: Cow::Borrowed(context.catalogs.as_ref()),
            with: context.with,
            variables: context.variables,
            parameter_types: context.parameter_types,
            schema_is_complete: context.schema_is_complete,
            subqueries_allowed: context.subqueries_allowed,
            literal_casts_normalized: context.literal_casts_normalized,
            withheld: context.withheld,
            check_roles: context.check_roles,
            written_schema: context.written_schema,
            body_key_schema: context.body_key_schema,
            running_as: context.running_as,
            dispatcher_owner: context.dispatcher_owner,
            inlined_body: context.inlined_body,
            trigger_rows: context.trigger_rows,
            trigger_catalog: context.trigger_catalog,
            firing_roles: context.firing_roles,
            tests_firing_roles: context.tests_firing_roles,
            locked: context.locked,
            locks_whole_query: context.locks_whole_query,
            declaration: context.declaration,
            inserting_into: context.inserting_into,
            helper_sets: context.helper_sets,
            stored_triggers: context.stored_triggers,
            parameter_sink: context.parameter_sink,
            settled: context.settled,
            answers: Rc::default(),
            call_types: None,
        }
    }

    /// The context these fields complete, with the caller's `scope` and
    /// `outer`.
    fn into_context(
        self,
        scope: Option<TranslationScope<'a, DB>>,
        outer: Option<&'a TranslationContext<'a, DB>>,
    ) -> TranslationContext<'a, DB> {
        TranslationContext {
            options: self.options,
            catalogs: self.catalogs,
            scope,
            outer,
            with: self.with,
            variables: self.variables,
            parameter_types: self.parameter_types,
            schema_is_complete: self.schema_is_complete,
            subqueries_allowed: self.subqueries_allowed,
            literal_casts_normalized: self.literal_casts_normalized,
            withheld: self.withheld,
            check_roles: self.check_roles,
            written_schema: self.written_schema,
            body_key_schema: self.body_key_schema,
            running_as: self.running_as,
            dispatcher_owner: self.dispatcher_owner,
            inlined_body: self.inlined_body,
            trigger_rows: self.trigger_rows,
            trigger_catalog: self.trigger_catalog,
            firing_roles: self.firing_roles,
            tests_firing_roles: self.tests_firing_roles,
            locked: self.locked,
            locks_whole_query: self.locks_whole_query,
            declaration: self.declaration,
            inserting_into: self.inserting_into,
            helper_sets: self.helper_sets,
            stored_triggers: self.stored_triggers,
            parameter_sink: self.parameter_sink,
            settled: self.settled,
            answers: self.answers,
            call_types: self.call_types,
        }
    }
}

impl<'a, DB: sql_traits::traits::DatabaseLike> TranslationContext<'a, DB> {
    /// Builds a context that carries `options` and no scope, which is what a
    /// caller starting a translation has.
    #[must_use]
    pub fn new(options: &'a Pg2SqliteOptions) -> Self {
        Self {
            options: Cow::Borrowed(options),
            catalogs: Cow::Owned(PrewalkCatalogs::default()),
            scope: None,
            outer: None,
            with: None,
            variables: &[],
            parameter_types: &[],
            schema_is_complete: false,
            subqueries_allowed: true,
            literal_casts_normalized: None,
            withheld: None,
            check_roles: None,
            written_schema: None,
            body_key_schema: None,
            running_as: None,
            dispatcher_owner: None,
            inlined_body: None,
            trigger_rows: None,
            trigger_catalog: None,
            firing_roles: None,
            tests_firing_roles: false,
            locked: &[],
            locks_whole_query: false,
            declaration: None,
            inserting_into: InsertingInto::default(),
            helper_sets: None,
            stored_triggers: None,
            parameter_sink: None,
            settled: false,
            answers: Rc::default(),
            call_types: None,
        }
    }
    pub(crate) fn with_complete_schema(options: &'a Pg2SqliteOptions) -> Self {
        let mut context = Self::new(options);
        context.schema_is_complete = true;
        context
    }

    /// Whether literal cast normalization is disabled or complete.
    pub(crate) fn literal_casts_normalized(&self) -> bool {
        self.literal_casts_normalized.unwrap_or(true)
    }

    /// The same context normalizing expressions stored in the catalog.
    pub(crate) fn with_catalog_expression(&self) -> TranslationContext<'_, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.literal_casts_normalized = Some(false);
        fields.answers = Rc::clone(&self.answers);
        fields.into_context(self.scope, self.outer)
    }

    /// The same scope recording whether its current expression is normalized.
    pub(crate) fn with_literal_casts_normalized(
        &self,
        normalized: bool,
    ) -> TranslationContext<'_, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.literal_casts_normalized = self.literal_casts_normalized.map(|_| normalized);
        fields.answers = Rc::clone(&self.answers);
        fields.into_context(self.scope, self.outer)
    }

    /// The same context answering the sets of helper calls with `sets`.
    pub(crate) fn with_helper_sets(mut self, sets: Option<&'a dyn HelperSets<DB>>) -> Self {
        self.helper_sets = sets;
        self
    }

    /// The same context translating a batch that starts from the schema holding
    /// `triggers`.
    pub(crate) fn with_stored_triggers(
        mut self,
        triggers: Option<&'a StoredTriggers<'a, DB>>,
    ) -> Self {
        self.stored_triggers = triggers;
        self
    }

    /// What answers the sets of helper calls against the schemas the
    /// translation holds alive, where it has one.
    pub(crate) fn helper_sets(&self) -> Option<&'a dyn HelperSets<DB>> {
        self.helper_sets
    }

    /// The same context collecting placeholder types into `sink`.
    pub(crate) fn with_parameter_sink<'s>(
        &'s self,
        sink: &'s ParameterSink,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.parameter_sink = Some(sink);
        fields.into_context(self.scope, self.outer)
    }

    pub(crate) fn parameter_sink(&self) -> Option<&'a ParameterSink> {
        self.parameter_sink
    }

    /// The same context with `scope` attached, for translating the expressions
    /// of one query, one definition, or one naked expression a caller hands in.
    ///
    /// The script-wide catalogs are borrowed rather than copied, so a child is
    /// two pointers. Building one is the only way a scope enters translation,
    /// which is why forgetting to build one loses the scope rather than leaving
    /// an enclosing query's relations in place. A reference the attached scope
    /// cannot answer is tried against the enclosing one, as PostgreSQL resolves
    /// an outer reference.
    #[must_use]
    pub fn with_scope<'s>(
        &'s self,
        scope: &'s ColumnScope<'s, 's, DB>,
    ) -> TranslationContext<'s, DB> {
        self.query_scoped(scope, false, None, &[])
    }

    /// Retains original query identity alongside column resolution.
    pub(crate) fn with_query_scope<'s>(
        &'s self,
        scope: &'s ColumnScope<'s, 's, DB>,
        query: &'s sqlparser::ast::Query,
        whole_rows: &'s [WholeRow<'s>],
    ) -> TranslationContext<'s, DB> {
        self.query_scoped(scope, false, Some(query), whole_rows)
    }

    /// The same context with the scope of one `SELECT` whose relations
    /// include the set-returning JSON functions `whole_rows` describes.
    pub(crate) fn with_select_scope<'s>(
        &'s self,
        scope: &'s ColumnScope<'s, 's, DB>,
        whole_rows: &'s [WholeRow<'s>],
    ) -> TranslationContext<'s, DB> {
        self.query_scoped(scope, false, None, whole_rows)
    }

    pub(crate) fn with_pseudo_row_scope<'s>(
        &'s self,
        scope: &'s ColumnScope<'s, 's, DB>,
    ) -> TranslationContext<'s, DB> {
        self.query_scoped(scope, true, None, &[])
    }

    /// The same context inside a query whose columns `scope` resolves, with
    /// this context as the enclosing one.
    fn query_scoped<'s>(
        &'s self,
        scope: &'s ColumnScope<'s, 's, DB>,
        pseudo_row: bool,
        original_query: Option<&'s sqlparser::ast::Query>,
        whole_rows: &'s [WholeRow<'s>],
    ) -> TranslationContext<'s, DB> {
        ContextFields::borrowed(self).into_context(
            Some(TranslationScope::Query { scope, pseudo_row, original_query, whole_rows }),
            Some(self),
        )
    }

    pub(crate) fn with_definition_scope<'s>(
        &'s self,
        scope: ColumnDefinitionScope<'s, 's, 's, DB>,
    ) -> TranslationContext<'s, DB> {
        ContextFields::borrowed(self)
            .into_context(Some(TranslationScope::Definition { scope, defining: None }), Some(self))
    }

    /// The context a definition of a column this context's own scope reaches
    /// is read in, `scope` being the one it is declared in and `expression`
    /// the expression defining the column, if one does.
    ///
    /// It is the same whichever definition reads the column, so what
    /// [`Self::kept_answer`] keeps for `expression` holds for all of them.
    pub(crate) fn defining<'s>(
        &'s self,
        expression: Option<&'s Expr>,
        scope: ColumnDefinitionScope<'s, 's, 's, DB>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.answers = Rc::clone(&self.answers);
        let outer = match self.scope {
            Some(TranslationScope::Definition { .. }) => self.outer,
            Some(TranslationScope::Query { .. }) | None => Some(self),
        };
        fields
            .into_context(Some(TranslationScope::Definition { scope, defining: expression }), outer)
    }

    /// The same context reading the definitions of a scope built apart from
    /// its own.
    pub(crate) fn over_another_scope(&self) -> TranslationContext<'_, DB> {
        ContextFields::borrowed(self).into_context(None, Some(self))
    }

    /// The same context keeping what the calls it types return in
    /// `call_types`, which belong to its scope.
    pub(crate) fn with_call_types<'s>(
        &'s self,
        call_types: &'s CallTypes,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.answers = Rc::clone(&self.answers);
        fields.call_types = Some(call_types);
        fields.into_context(self.scope, self.outer)
    }

    /// Where this context keeps what the calls it types return, if it does.
    pub(crate) fn call_types(&self) -> Option<&'a CallTypes> {
        self.call_types
    }

    /// The same context keeping what definitions answer in `answers`, which
    /// belongs to the query this context's scope is built from.
    pub(crate) fn with_answers(mut self, answers: &Rc<DefinitionAnswers>) -> Self {
        self.answers = Rc::clone(answers);
        self
    }

    /// What `read` answers for `expression` against `schema`, kept among the
    /// answers `kind` picks when this context was derived by
    /// [`Self::defining`] to read `expression`.
    ///
    /// # Errors
    ///
    /// Returns the error `read` raises, which is not kept.
    pub(crate) fn kept_answer<T: Clone>(
        &self,
        expression: &Expr,
        schema: &DB,
        kind: impl FnOnce(&DefinitionAnswers) -> &Answers<T>,
        read: impl FnOnce() -> Result<T, Error>,
    ) -> Result<T, Error> {
        match self.scope {
            Some(TranslationScope::Definition { defining: Some(defining), .. })
                if core::ptr::eq(defining, expression) =>
            {
                kind(&self.answers).kept((address(schema), address(expression)), read)
            }
            _ => read(),
        }
    }

    /// The collation `read` derives against `schema` from `arguments`, which
    /// a call in the `FROM` clause of a scope this context's own one reaches
    /// writes.
    ///
    /// # Errors
    ///
    /// Returns the error `read` raises, which is not kept.
    pub(crate) fn kept_call_collation(
        &self,
        arguments: &[FunctionArg],
        schema: &DB,
        read: impl FnOnce() -> Result<DerivedCollation, Error>,
    ) -> Result<DerivedCollation, Error> {
        let at = (address(schema), arguments.as_ptr().addr());
        self.answers.call_collations.kept(at, read)
    }

    /// The same context for the body of a derived table that is not
    /// `LATERAL`, in the `FROM` clause of the query whose scope this context
    /// carries.
    ///
    /// PostgreSQL resolves that body against the queries enclosing the one
    /// holding it and never against that query's own `FROM` items, measured
    /// on 18.6, so the query's level is left out and the levels above it
    /// stay.
    ///
    /// When a row-locking clause covers `item`, the query of that body locks
    /// every item of its own `FROM`.
    pub(crate) fn derived_table_body(
        &self,
        item: &sqlparser::ast::TableFactor,
    ) -> TranslationContext<'_, DB> {
        debug_assert!(
            matches!(self.scope, Some(TranslationScope::Query { .. })),
            "a FROM item is translated under the scope of the query holding it"
        );
        let (scope, outer) = self.outer.map_or((None, None), |outer| (outer.scope, outer.outer));
        let mut fields = ContextFields::borrowed(self);
        fields.locks_whole_query = self.locks(item);
        fields.into_context(scope, outer)
    }

    /// The same context noting `with` as the enclosing query's CTE clause.
    pub(crate) fn with_cte_clause<'s>(
        &'s self,
        with: Option<&'s sqlparser::ast::With>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.with = with;
        fields.into_context(self.scope, self.outer)
    }

    /// A context inside a query of this one declaring the CTE clause `with`.
    pub(crate) fn enclosed_in_cte_clause<'s>(
        &'s self,
        with: &'s sqlparser::ast::With,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.with = Some(with);
        fields.into_context(None, Some(self))
    }

    /// The same context translating the expressions of `declaration`.
    pub(crate) fn with_declaration<'s>(
        &'s self,
        declaration: Declaration<'s, DB>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.declaration = Some(declaration);
        fields.literal_casts_normalized =
            matches!(declaration, Declaration::Policy(_)).then_some(false);
        fields.into_context(self.scope, self.outer)
    }

    /// Whether the expression being translated is stored with its names already
    /// found, as a policy, a default, a check, an index and a view are, and is
    /// no part of a trigger's body.
    pub(crate) fn is_stored_expression(&self) -> bool {
        use sqlparser::ast::Statement;
        match self.declaration {
            _ if self.trigger_rows.is_some() || !self.variables.is_empty() => false,
            Some(Declaration::Policy(_)) => true,
            Some(Declaration::Statement { statement, .. }) => {
                matches!(
                    statement,
                    Statement::CreateTable(_)
                        | Statement::AlterTable(_)
                        | Statement::CreateView(_)
                        | Statement::CreateIndex(_)
                )
            }
            Some(Declaration::Function(_)) | None => false,
        }
    }

    /// The object whose expressions are being translated, the function a
    /// client calls or the table or view written, `None` for a query.
    pub(crate) fn declared_object(&self) -> Option<DeclaredObject> {
        self.declaration.and_then(Declaration::object)
    }

    /// The same context translating a table, or a column added to one, whose
    /// checks over the columns `withheld` lists bind the roles reading them.
    pub(crate) fn with_withheld<'s>(
        &'s self,
        withheld: &'s Withheld,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.withheld = Some(withheld);
        fields.into_context(self.scope, self.outer)
    }

    /// The same context translating a table, or a column added to one, whose
    /// checks judge the writes of `roles`.
    pub(crate) fn with_check_roles<'s>(
        &'s self,
        roles: &'s CheckRoles,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.check_roles = Some(roles);
        fields.into_context(self.scope, self.outer)
    }

    /// The roles [`Self::with_check_roles`] set.
    pub(crate) const fn check_roles(&self) -> Option<&CheckRoles> {
        self.check_roles
    }

    /// The columns [`Self::with_withheld`] set.
    pub(crate) const fn withheld(&self) -> Option<&Withheld> {
        self.withheld
    }

    /// The same context noting the PL/pgSQL variables in scope.
    pub(crate) fn with_variables<'s>(
        &'s self,
        variables: &'s [BoundVariable],
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.variables = variables;
        fields.into_context(self.scope, self.outer)
    }

    /// The same context typing the statement's parameters, `$1` first.
    pub(crate) fn with_parameter_types<'s>(
        &'s self,
        parameter_types: &'s [sqlparser::ast::DataType],
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.parameter_types = parameter_types;
        fields.into_context(self.scope, self.outer)
    }

    /// The type of `value` when it is a parameter `$k` the context types.
    #[must_use]
    pub(crate) fn parameter_type(
        &self,
        value: &sqlparser::ast::Value,
    ) -> Option<&sqlparser::ast::DataType> {
        let sqlparser::ast::Value::Placeholder(placeholder) = value else { return None };
        let position: usize = placeholder.strip_prefix('$')?.parse().ok()?;
        self.parameter_types.get(position.checked_sub(1)?)
    }

    /// The same context noting `schema` as the one the statement was written
    /// against.
    pub(crate) fn with_written_schema<'s>(&'s self, schema: &'s DB) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.written_schema = Some(schema);
        fields.into_context(self.scope, self.outer)
    }

    /// The schema the statement being translated was written against.
    pub(crate) const fn written_schema(&self) -> Option<&DB> {
        self.written_schema
    }

    /// Uses `schema` for body-statement key events during a replica reshape.
    pub(crate) fn with_body_key_schema<'s>(&'s self, schema: &'s DB) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.body_key_schema = Some(schema);
        fields.into_context(self.scope, self.outer)
    }

    /// The currently installed keys, otherwise the statement's written schema.
    pub(crate) const fn body_key_schema(&self) -> Option<&DB> {
        match self.body_key_schema {
            Some(schema) => Some(schema),
            None => self.written_schema,
        }
    }

    /// The context the statement declaring a table translates in, which
    /// decides how the replica keeps the table's foreign keys. It holds none
    /// of the body, query or statement being translated, so the acting role
    /// stands in for the role a body runs as. The schemas, the trigger
    /// catalogs and the keys bodies bind against stay.
    pub(crate) fn declaring(&self) -> TranslationContext<'_, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.with = None;
        fields.variables = &[];
        fields.subqueries_allowed = true;
        fields.body_key_schema = self.body_key_schema();
        fields.running_as = None;
        fields.inlined_body = None;
        fields.trigger_rows = None;
        fields.firing_roles = None;
        fields.tests_firing_roles = false;
        fields.locked = &[];
        fields.locks_whole_query = false;
        fields.declaration = None;
        fields.inserting_into = InsertingInto::default();
        fields.settled = false;
        fields.into_context(None, None)
    }

    /// [`Self::declaring`] for the rows of a view written into the body being
    /// translated, which answers for the roles running that body alone.
    pub(crate) fn declaring_for_body(&self) -> TranslationContext<'_, DB> {
        let mut context = self.declaring();
        context.firing_roles = self.firing_roles;
        context.settled = self.settled;
        context
    }

    /// The same context settling role-dependent answers for `role`, or for the
    /// role in force when it is `None`.
    pub(crate) fn settled_for(&self, role: Option<&str>) -> TranslationContext<'_, DB> {
        let mut context = self.with_role_in_force(role);
        context.settled |= role.is_some();
        context
    }

    /// The same context with `role` in force, or the role in force already
    /// when it is `None`, still answering for every role served.
    pub(crate) fn with_role_in_force(&self, role: Option<&str>) -> TranslationContext<'_, DB> {
        let mut fields = ContextFields::borrowed(self);
        if let Some(role) = role.filter(|role| self.role_in_force() != Some(*role)) {
            fields.options = Cow::Owned(self.options.as_ref().clone().settled_as(role));
        }
        fields.into_context(self.scope, self.outer)
    }

    /// Whether the translation answers for the role in force alone, as
    /// [`Self::settled_for`] has it.
    pub(crate) const fn is_settled(&self) -> bool {
        self.settled
    }

    /// The role the body being translated runs as, when it runs as other than
    /// the acting role.
    pub(crate) const fn running_as(
        &self,
    ) -> Option<crate::impls::translator_impls::definer::ActionOwner<'a, DB>> {
        self.running_as
    }

    /// The same context translating a body that runs as `role` and detaches
    /// no dispatcher.
    pub(crate) fn with_running_as<'s>(
        &'s self,
        role: crate::impls::translator_impls::definer::ActionOwner<'s, DB>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.running_as = Some(role);
        fields.into_context(self.scope, self.outer)
    }

    /// Runs a body and its detached dispatchers under the same owner.
    pub(crate) fn with_dispatcher_owner<'s>(
        &'s self,
        owner: crate::impls::translator_impls::definer::DispatcherOwner<'s, DB>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.running_as = Some(match owner {
            crate::impls::translator_impls::definer::DispatcherOwner::Definer { owner, .. } => {
                crate::impls::translator_impls::definer::ActionOwner::Declared(owner)
            }
            crate::impls::translator_impls::definer::DispatcherOwner::Firing { owner, .. } => owner,
        });
        fields.dispatcher_owner = Some(owner);
        fields.into_context(self.scope, self.outer)
    }

    /// The owner rewrite for statements detached from the current body.
    pub(crate) const fn dispatcher_owner(
        &self,
    ) -> Option<crate::impls::translator_impls::definer::DispatcherOwner<'a, DB>> {
        self.dispatcher_owner
    }

    /// The same context translating `body` in place of a call, running as
    /// `running_as` when that is set.
    pub(crate) fn with_inlined_body<'s>(
        &'s self,
        body: &'s InlinedBody<'s, DB>,
        running_as: Option<crate::impls::translator_impls::definer::ActionOwner<'s, DB>>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.inlined_body = Some(body);
        if running_as.is_some() {
            fields.running_as = running_as;
        }
        fields.into_context(self.scope, self.outer)
    }

    /// The innermost function whose body is being translated in place of a
    /// call.
    pub(crate) const fn inlined_body(&self) -> Option<&InlinedBody<'_, DB>> {
        self.inlined_body
    }

    /// The context the set a helper call returns translates under. A function
    /// body sees none of the query calling it, so its scope, `WITH` clause,
    /// variables, trigger rows, trigger catalog, row locks and declaration
    /// stay out, and the set reads the schema as it stands. The table an
    /// enclosing `INSERT` writes stays in, since the body reads the
    /// statement's snapshot of it too. Boxed so the recursion through a
    /// helper's set holds no copy of it.
    pub(crate) fn helper_body(&self) -> Box<TranslationContext<'_, DB>> {
        Box::new(TranslationContext {
            options: Cow::Borrowed(self.options.as_ref()),
            catalogs: Cow::Borrowed(self.catalogs.as_ref()),
            scope: None,
            outer: None,
            with: None,
            variables: &[],
            parameter_types: &[],
            schema_is_complete: self.schema_is_complete,
            subqueries_allowed: self.subqueries_allowed,
            literal_casts_normalized: None,
            withheld: None,
            check_roles: None,
            written_schema: None,
            body_key_schema: self.body_key_schema,
            running_as: self.running_as,
            dispatcher_owner: self.dispatcher_owner,
            inlined_body: self.inlined_body,
            trigger_rows: None,
            trigger_catalog: None,
            firing_roles: self.firing_roles,
            tests_firing_roles: self.tests_firing_roles,
            locked: &[],
            locks_whole_query: false,
            declaration: None,
            inserting_into: self.inserting_into,
            helper_sets: self.helper_sets,
            stored_triggers: self.stored_triggers,
            parameter_sink: None,
            settled: self.settled,
            answers: Rc::default(),
            call_types: None,
        })
    }

    /// Whether no query, body or statement encloses what is translated next,
    /// so an expression reads the options, the schemas and the flags alone.
    pub(crate) fn stands_alone(&self) -> bool {
        self.scope.is_none()
            && self.outer.is_none()
            && self.with.is_none()
            && self.variables.is_empty()
            && self.parameter_types.is_empty()
            && self.withheld.is_none()
            && self.running_as.is_none()
            && self.dispatcher_owner.is_none()
            && self.inlined_body.is_none()
            && self.trigger_rows.is_none()
            && self.firing_roles.is_none()
            && self.locked.is_empty()
            && !self.locks_whole_query
            && self.inserting_into.relations.is_empty()
            && self.parameter_sink.is_none()
    }

    /// What the batch's translation worked out so far, kept for the schemas
    /// it holds alive.
    pub(crate) fn batch_cache(
        &self,
    ) -> &core::cell::RefCell<crate::impls::batch_cache::BatchCache> {
        &self.catalogs.batch_cache
    }

    /// The same context translating a row trigger whose table and events
    /// `rows` describes.
    pub(crate) fn with_trigger_rows<'s>(
        &'s self,
        rows: TriggerRows<'s, DB>,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.trigger_rows = Some(rows);
        fields.into_context(self.scope, self.outer)
    }

    /// The same context translating a query whose locking clauses cover the
    /// `FROM` items at `locked`.
    pub(crate) fn with_locked<'s>(&'s self, locked: &'s [usize]) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.locked = locked;
        fields.locks_whole_query = false;
        fields.answers = Rc::clone(&self.answers);
        fields.into_context(self.scope, self.outer)
    }

    /// Whether the query about to be translated sits in a locked `FROM` item.
    pub(crate) const fn locks_whole_query(&self) -> bool {
        self.locks_whole_query
    }

    /// Whether a row-locking clause covers `factor`.
    pub(crate) fn locks(&self, factor: &sqlparser::ast::TableFactor) -> bool {
        self.locked.contains(&core::ptr::from_ref(factor).addr())
    }

    /// The same context translating the source of an `INSERT` writing the
    /// relations whose keys are `relations`.
    pub(crate) fn with_inserting_into<'s>(
        &'s self,
        relations: &'s [String],
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.inserting_into = InsertingInto { relations, shared: None };
        fields.into_context(self.scope, self.outer)
    }

    /// The same context translating a guard judging a row the relations whose
    /// keys are `relations` already hold, whose `WITH` holds `shared`.
    pub(crate) fn with_judging<'s>(
        &'s self,
        relations: &'s [String],
        shared: &'s SharedSets,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.inserting_into = InsertingInto { relations, shared: Some(shared) };
        fields.into_context(self.scope, self.outer)
    }

    /// Whether `query`, the body of a helper, reads a relation the enclosing
    /// `INSERT` writes or the enclosing guard judges a row of, directly or
    /// through a helper it calls.
    pub(crate) fn reads_written(&self, query: &sqlparser::ast::Query) -> bool {
        let InsertingInto { relations, shared } = self.inserting_into;
        crate::impls::helper_functions::reads(&self.helper_functions(), query, relations)
            || shared.is_some_and(|shared| shared.is_read_by(query))
    }

    /// What the expansion of a call reading no row reads of this context,
    /// `None` for one whose expansions are not kept.
    pub(crate) fn expansion_context(&self) -> Option<crate::impls::batch_cache::ExpansionContext> {
        use crate::impls::{batch_cache::address, translator_impls::definer::ActionOwner};

        // Every field is named, so that a new one is kept or left out here.
        let Self {
            // The role in force is all that differs within a batch.
            options: _,
            // An expansion reads nothing of them that changes within a batch.
            catalogs: _,
            // A call reading no row names no relation, `WITH` item or trigger
            // row.
            scope: _,
            outer: _,
            with: _,
            locked: _,
            locks_whole_query: _,
            withheld: _,
            // Read where a table's checks are translated alone.
            check_roles: _,
            // Read by `is_stored_expression`.
            variables: _,
            trigger_rows: _,
            declaration: _,
            parameter_types,
            schema_is_complete,
            subqueries_allowed,
            literal_casts_normalized,
            written_schema,
            // Bodies expand to no key check.
            body_key_schema: _,
            running_as,
            // Rewrites the statements an expansion is written in.
            dispatcher_owner: _,
            inlined_body,
            trigger_catalog: _,
            firing_roles,
            tests_firing_roles,
            // Only a body reading relations reaches these.
            inserting_into: _,
            helper_sets: _,
            stored_triggers: _,
            parameter_sink,
            settled,
            answers: _,
            // Change how often a call is typed, never its type.
            call_types: _,
        } = self;
        (parameter_types.is_empty() && parameter_sink.is_none()).then(|| {
            crate::impls::batch_cache::ExpansionContext {
                role_in_force: self.role_in_force().map(str::to_owned),
                settled: *settled,
                running_as: running_as.map(ActionOwner::kept),
                firing_roles: firing_roles.cloned(),
                tests_firing_roles: *tests_firing_roles,
                stored_expression: self.is_stored_expression(),
                translating: inlined_body
                    .map_or_else(Vec::new, |body| body.chain().map(address).collect()),
                written_schema: written_schema.map(address),
                schema_is_complete: *schema_is_complete,
                subqueries_allowed: *subqueries_allowed,
                literal_casts_normalized: *literal_casts_normalized,
            }
        })
    }

    /// The helper sets the `WITH` of the enclosing guard holds, `None` outside
    /// a guard judging the stored row.
    pub(crate) const fn shared_sets(&self) -> Option<&'a SharedSets> {
        self.inserting_into.shared
    }

    /// The same context translating the part of a row trigger that fires for
    /// `events` alone.
    pub(crate) fn with_trigger_events<'s>(
        &'s self,
        events: &[sqlparser::ast::TriggerEvent],
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.trigger_rows = self.trigger_rows.map(|rows| rows.for_events(events));
        fields.into_context(self.scope, self.outer)
    }

    /// The rows of the row trigger being translated, if any.
    pub(crate) const fn trigger_rows(&self) -> Option<TriggerRows<'a, DB>> {
        self.trigger_rows
    }

    /// The whole trigger row `expr` reads, when it is a bare `NEW` or `OLD`
    /// inside a row trigger.
    pub(crate) fn trigger_row(&self, expr: &Expr) -> Option<TriggerRow<'a, DB>> {
        self.trigger_rows.and_then(|rows| rows.row(expr))
    }

    /// Restricts expression translation to a position that forbids subqueries.
    pub(crate) fn without_subqueries(&self) -> TranslationContext<'_, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.subqueries_allowed = false;
        fields.answers = Rc::clone(&self.answers);
        fields.into_context(self.scope, self.outer)
    }

    #[must_use]
    pub(crate) const fn allows_subqueries(&self) -> bool {
        self.subqueries_allowed
    }

    /// True when `name`, unquoted, is a PL/pgSQL variable rather than a
    /// column.
    #[must_use]
    pub(crate) fn is_variable(&self, name: &str) -> bool {
        self.variables.iter().any(|variable| variable.name.eq_ignore_ascii_case(name))
    }

    /// The declaration of the PL/pgSQL variable `name`, unquoted, or [`None`]
    /// when no variable of that name is bound or its type is not declared in
    /// a form this reads.
    #[must_use]
    pub(crate) fn variable_declaration(&self, name: &str) -> Option<&sqlparser::ast::ColumnDef> {
        self.variables
            .iter()
            .find(|variable| variable.name.eq_ignore_ascii_case(name))
            .and_then(|variable| variable.declaration.as_ref())
    }

    #[must_use]
    pub(crate) const fn schema_is_complete(&self) -> bool {
        self.schema_is_complete
    }

    /// The enclosing query's `WITH` clause, if it has one.
    #[must_use]
    pub(crate) fn cte_clause(&self) -> Option<&sqlparser::ast::With> {
        self.with
    }

    /// The `WITH` clauses of this context and the ones it was derived from,
    /// innermost first.
    pub(crate) fn cte_clauses(&self) -> impl Iterator<Item = &sqlparser::ast::With> {
        core::iter::successors(Some(self), |context| context.outer)
            .filter_map(|context| context.with)
    }

    /// The definition of the column `reference` reads in each scope it may
    /// resolve against, innermost first, with the context holding that scope.
    ///
    /// A bare name that reads the whole row of a one-column set-returning
    /// function resolves as that column, so a reader of its type sees the
    /// value the translation reads.
    pub(crate) fn column_definitions<'s>(
        &'s self,
        reference: &'s Expr,
        pseudo_row_reference: Option<&'s Expr>,
    ) -> impl Iterator<
        Item = (
            &'s TranslationContext<'s, DB>,
            Result<Option<ColumnDefinition<'s, 's, 's, DB>>, sql_traits::errors::LookupError>,
        ),
    > + 's {
        let whole_row = self.whole_row(reference).and_then(WholeRow::column_reference);
        let mut levels = self.levels();
        core::iter::from_fn(move || {
            let reference = whole_row.as_ref().unwrap_or(reference);
            levels.next().map(|(context, scope)| {
                (context, Self::resolve_at(scope, reference, pseudo_row_reference))
            })
        })
    }

    /// The binding of the column `reference` reads in the innermost scope
    /// exposing it, with how many scopes out of the innermost that scope
    /// stands, `None` where no scope binds it alone.
    pub(crate) fn column_binding(&self, reference: &Expr) -> Option<(usize, ColumnBinding<'_>)> {
        let whole_row = self.whole_row(reference).and_then(WholeRow::column_reference);
        let reference = whole_row.as_ref().unwrap_or(reference);
        for (level, (_, scope)) in self.levels().enumerate() {
            let binding = match scope {
                TranslationScope::Query { scope, .. } => scope.resolve_column_binding(reference),
                TranslationScope::Definition { scope, .. } => {
                    scope.resolve_column_binding(reference)
                }
            };
            if let Some((_, binding)) = binding.ok()? {
                return Some((level, binding));
            }
        }
        None
    }

    /// Whether a scope no further out than the one `level` scopes out of the
    /// innermost exposes the column `reference` names, once or more.
    pub(crate) fn exposes_within(&self, reference: &Expr, level: usize) -> bool {
        self.levels().take(level + 1).any(|(_, scope)| {
            let binding = match scope {
                TranslationScope::Query { scope, .. } => scope.resolve_column_binding(reference),
                TranslationScope::Definition { scope, .. } => {
                    scope.resolve_column_binding(reference)
                }
            };
            match binding {
                Ok(Some((_, binding))) => binding.relation().is_some() || binding.merge().is_some(),
                Ok(None) => false,
                Err(_) => true,
            }
        })
    }

    /// The scopes of this context and the ones it was derived from, innermost
    /// first, each with the context holding it.
    fn levels(
        &self,
    ) -> impl Iterator<Item = (&TranslationContext<'_, DB>, TranslationScope<'_, DB>)> {
        core::iter::successors(Some(self), |context| context.outer)
            .filter_map(|context| Some((context, context.scope?)))
    }

    fn resolve_at<'s>(
        scope: TranslationScope<'s, DB>,
        reference: &Expr,
        pseudo_row_reference: Option<&Expr>,
    ) -> Result<Option<ColumnDefinition<'s, 's, 's, DB>>, sql_traits::errors::LookupError> {
        match scope {
            TranslationScope::Query { scope, pseudo_row, .. } => {
                scope.resolve_column_definition(
                    pseudo_row_reference.filter(|_| pseudo_row).unwrap_or(reference),
                )
            }
            TranslationScope::Definition { scope, .. } => {
                scope.resolve_column_definition(reference)
            }
        }
    }

    /// The whole row a bare `reference` reads, when it names the relation of a
    /// set-returning JSON function and no column in scope answers it.
    ///
    /// PostgreSQL tries a bare name as a column at every level before it tries
    /// it as a relation, so a column of that name anywhere in scope wins,
    /// measured on 18.6. The innermost relation of that name then decides. An
    /// opaque relation answers every name and so decides nothing, and an
    /// ambiguous name is left to the refusal that reports it.
    pub(crate) fn whole_row(&self, reference: &Expr) -> Option<&WholeRow<'_>> {
        let Expr::Identifier(name) = reference else { return None };
        let named = |rows: &[WholeRow<'_>]| rows.iter().any(|row| row.is_named(name));
        let candidate = self.levels().any(|(_, scope)| {
            matches!(scope, TranslationScope::Query { whole_rows, .. } if named(whole_rows))
        });
        if !candidate || (name.quote_style.is_none() && self.is_variable(&name.value)) {
            return None;
        }
        for (_, scope) in self.levels() {
            match Self::resolve_at(scope, reference, None) {
                Ok(None | Some(ColumnDefinition::Opaque)) => {}
                Ok(Some(_)) | Err(_) => return None,
            }
        }
        let qualifier = ObjectName::from(vec![name.clone()]);
        self.levels().find_map(|(_, scope)| {
            let TranslationScope::Query { scope, whole_rows, .. } = scope else { return None };
            scope.resolve_relation_binding(&qualifier)?;
            Some(whole_rows.iter().find(|row| row.is_named(name)))
        })?
    }

    /// Borrows the recorded output scope for an original query node, with the
    /// context whose scope records it.
    pub(crate) fn query_scope<'s>(
        &'s self,
        query: &sqlparser::ast::Query,
    ) -> Option<(&'s TranslationContext<'s, DB>, ColumnQueryScope<'s, 's, 's, DB>)> {
        let mut context = Some(self);
        while let Some(current) = context {
            if let Some(TranslationScope::Query { scope, .. }) = current.scope
                && let Some(query_scope) = scope.scope_for_query(query)
            {
                return Some((current, query_scope));
            }
            context = current.outer;
        }
        None
    }

    /// Borrows the nearest original query enclosing an output inspection.
    pub(crate) fn original_query(&self) -> Option<&sqlparser::ast::Query> {
        let mut context = Some(self);
        while let Some(current) = context {
            if let Some(TranslationScope::Query { original_query: Some(query), .. }) = current.scope
            {
                return Some(query);
            }
            context = current.outer;
        }
        None
    }

    /// Records `(table, column)` as having a translated spatial index. Both
    /// are lowercased on insert so later lookups via
    /// [`Self::has_spatial_index`] can match the parser's case-folded
    /// identifiers without re-normalizing. Idempotent: duplicate entries
    /// are filtered out.
    pub(crate) fn add_spatial_index(
        &mut self,
        table: impl Into<String>,
        column: impl Into<String>,
    ) {
        let entry = (table.into().to_ascii_lowercase(), column.into().to_ascii_lowercase());
        if !self.catalogs.spatial_indexes.contains(&entry) {
            self.catalogs.to_mut().spatial_indexes.push(entry);
        }
    }

    /// Returns whether the given `(table, column)` pair was registered as a
    /// spatial index in the same translation unit. Case-insensitive on both
    /// inputs.
    #[must_use]
    pub(crate) fn has_spatial_index(&self, table: &str, column: &str) -> bool {
        let table = table.to_ascii_lowercase();
        let column = column.to_ascii_lowercase();
        self.catalogs.spatial_indexes.iter().any(|(t, c)| *t == table && *c == column)
    }

    /// Records the full-text index `name` over `columns` of `table`, a
    /// `temporary` one or not, `created` telling whether an earlier batch
    /// created it.
    pub(crate) fn add_fts_index(
        &mut self,
        (table, temporary): (&str, bool),
        name: &str,
        (configuration, columns): (Configuration, Vec<String>),
        created: bool,
    ) {
        self.catalogs.to_mut().fts_indexes.push(FtsIndex {
            table: table.to_ascii_lowercase(),
            temporary,
            name: name.to_owned(),
            configuration,
            columns,
            created,
        });
    }

    /// Forgets the full-text indexes `names` drop from `written`, the schema
    /// still holding them.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors reading an index's keys meets.
    pub(crate) fn forget_fts_indexes(
        &mut self,
        names: &[sqlparser::ast::ObjectName],
        written: &DB,
    ) -> Result<(), crate::errors::Error> {
        use sql_traits::traits::{IndexLike, TableIndexLike, TableLike};

        for name in names {
            let index =
                crate::impls::translator_impls::create_index::full_text_index_named(name, written)?;
            let Some((index, dropped)) = index.and_then(|index| Some((index, index.name()?)))
            else {
                continue;
            };
            let temporary = index.table(written).is_temporary();
            self.catalogs.to_mut().fts_indexes.retain(|index| {
                !(index.created && index.temporary == temporary && index.name == dropped)
            });
        }
        Ok(())
    }

    /// Follows the full-text index `statement` creates, which replaces an
    /// earlier one of its name. `written` is the schema it was written against.
    pub(crate) fn follow_fts_indexes(
        &mut self,
        statement: &sqlparser::ast::Statement,
        written: &DB,
    ) {
        let sqlparser::ast::Statement::CreateIndex(create) = statement else { return };
        let last_ident_value_or_display = crate::impls::object_name::last_ident_value_or_display;
        let Some(name) = create.name.as_ref().map(last_ident_value_or_display) else { return };
        let table = last_ident_value_or_display(&create.table_name);
        let temporary = names_temporary_table(&create.table_name, written);
        let is_named = |index: &FtsIndex| {
            index.name == name
                && index.temporary == temporary
                && index.table.eq_ignore_ascii_case(&table)
        };
        if !self.catalogs.fts_indexes.iter().any(|index| is_named(index) && !index.created) {
            return;
        }
        let indexes = &mut self.catalogs.to_mut().fts_indexes;
        indexes.retain(|index| !(is_named(index) && index.created));
        if let Some(index) = indexes.iter_mut().find(|index| is_named(index)) {
            index.created = true;
        }
    }

    /// The full-text indexes on `table`, in the order declared.
    pub(crate) fn fts_indexes<'c>(
        &'c self,
        table: &'c DB::Table,
    ) -> impl Iterator<Item = &'c FtsIndex> {
        use sql_traits::traits::TableLike;

        self.catalogs.fts_indexes.iter().filter(move |index| {
            index.temporary == table.is_temporary()
                && index.table.eq_ignore_ascii_case(table.table_name())
        })
    }

    /// The full-text index a search of `columns` of `table` in `configuration`
    /// reads, `None` when no single one holds them all. An index created by now
    /// goes first, then the one with the fewest columns, then the first
    /// declared.
    pub(crate) fn fts_index_over<'c>(
        &'c self,
        table: &'c DB::Table,
        columns: &[String],
        configuration: Configuration,
    ) -> Option<&'c FtsIndex> {
        self.fts_indexes(table)
            .filter(|index| index.configuration == configuration)
            .filter(|index| columns.iter().all(|column| index.holds(column)))
            .min_by_key(|index| (!index.created, index.columns.len()))
    }

    /// Records `name` as a declared SQLite object name, lowercased and
    /// idempotent so [`Self::has_declared_object_name`] matches
    /// case-insensitively as SQLite does.
    pub(crate) fn add_declared_object_name(&mut self, name: impl Into<String>) {
        let name = name.into().to_ascii_lowercase();
        if !self.catalogs.declared_object_names.contains(&name) {
            self.catalogs.to_mut().declared_object_names.push(name);
        }
    }

    /// Returns whether `name` collides with an object already declared in the
    /// translation unit. Case-insensitive, matching SQLite name resolution.
    #[must_use]
    pub(crate) fn has_declared_object_name(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        self.catalogs.declared_object_names.contains(&name)
    }

    /// Records `name` as a function executed by a trigger in the translation
    /// unit, lowercased and idempotent to match
    /// [`Self::has_trigger_function_name`].
    pub(crate) fn add_trigger_function_name(&mut self, name: impl Into<String>) {
        let name = name.into().to_ascii_lowercase();
        if !self.catalogs.trigger_function_names.contains(&name) {
            self.catalogs.to_mut().trigger_function_names.push(name);
        }
    }

    /// Returns whether a trigger in the translation unit executes `name`, in
    /// which case the function's body reaches the output inlined in that
    /// trigger and its definition is not lost.
    #[must_use]
    pub(crate) fn has_trigger_function_name(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        self.catalogs.trigger_function_names.contains(&name)
    }

    /// Records the row triggers sharing a slot with another, by folded table
    /// and trigger name.
    pub(crate) fn set_shared_slot_triggers(
        &mut self,
        triggers: alloc::collections::BTreeSet<(TableKey, String)>,
    ) {
        self.catalogs.to_mut().shared_slot_triggers = triggers;
    }

    /// Returns whether the row trigger keyed by folded `table` and `name`
    /// shares its table, timing and event with another.
    #[must_use]
    pub(crate) fn shares_trigger_slot(&self, key: &(TableKey, String)) -> bool {
        self.catalogs.shared_slot_triggers.contains(key)
    }

    /// Registers `name` as a trigger the replica leaves to the server for
    /// `roles`.
    pub(crate) fn add_left_out_trigger(&mut self, name: String, roles: RoleSet) {
        self.catalogs.to_mut().left_out_triggers.push((name, roles));
    }

    /// Whether the replica leaves a trigger named `name` to the server for
    /// roles `asked` accepts.
    fn leaves_for(&self, name: &str, asked: impl Fn(&RoleSet) -> bool) -> bool {
        self.catalogs.left_out_triggers.iter().any(|(left, roles)| left == name && asked(roles))
            || self.stored_triggers.is_some_and(|stored| stored.left(name).iter().any(&asked))
    }

    /// Whether the replica leaves the trigger `name` to the server for every
    /// role.
    fn leaves_to_server(&self, name: &str) -> bool {
        self.leaves_for(name, RoleSet::is_every)
    }

    /// Whether the replica leaves the trigger `name` to the server for the
    /// role in force, or for every role where none is, as where no trigger of
    /// its table [splits](Self::splits_trigger_of) them.
    pub(crate) fn leaves_to_server_in_force(&self, name: &str) -> bool {
        let position = self.position_in_force();
        self.leaves_for(name, |roles| {
            position.map_or_else(|| roles.is_every(), |position| roles.holds(position))
        })
    }

    /// Whether the replica leaves a trigger on the table `key` names to the
    /// server for some of the roles served and runs it for the others.
    pub(crate) fn splits_trigger_of(&self, key: &TableKey) -> bool {
        self.batch_triggers()
            .iter()
            .any(|trigger| trigger.table == *key && self.splits_trigger(&trigger.name))
    }

    /// Whether the replica leaves the trigger `name` to the server for some of
    /// the roles served and runs it for the others.
    pub(crate) fn splits_trigger(&self, name: &str) -> bool {
        !self.leaves_to_server(name) && self.leaves_for(name, |_| true)
    }

    /// The position of the role in force among the ones the translation
    /// serves, `None` where none is.
    pub(crate) fn position_in_force(&self) -> Option<usize> {
        let role = self.role_in_force()?;
        self.get_deployment()?.acting_roles().position(|acting| acting == role)
    }

    /// The same context translating a trigger that fires for `roles` alone,
    /// which it tests for when `tested`.
    pub(crate) fn firing_for<'s>(
        &'s self,
        roles: &'s RoleSet,
        tested: bool,
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.firing_roles = Some(roles);
        fields.tests_firing_roles = tested;
        fields.into_context(self.scope, self.outer)
    }

    pub(crate) const fn firing_roles(&self) -> Option<&'a RoleSet> {
        self.firing_roles
    }

    /// The roles the trigger being translated tests that it runs for.
    pub(crate) fn tested_firing_roles(&self) -> Option<&'a RoleSet> {
        self.firing_roles.filter(|_| self.tests_firing_roles)
    }

    /// Registers the triggers the acting role never fires, `always` those it
    /// fires in no schema of the batch holding them and `ever` those it fires
    /// in none of some schema, each by table and folded name.
    pub(crate) fn set_unfired_triggers(
        &mut self,
        always: BTreeSet<(TableKey, String)>,
        ever: BTreeSet<(TableKey, String)>,
    ) {
        let catalogs = self.catalogs.to_mut();
        catalogs.unfired_triggers = always;
        catalogs.ever_unfired_triggers = ever;
    }

    /// Returns whether the replica leaves the trigger `name`, the last part
    /// of its name as written, on `table` off, `folded` being the name
    /// PostgreSQL stores.
    #[must_use]
    pub(crate) fn is_left_out_trigger(&self, name: &str, table: &TableKey, folded: &str) -> bool {
        self.left_out_trigger(name, table, folded).is_some()
    }

    /// Whether the replica leaves off the trigger `trigger` creates, as
    /// [`Self::is_left_out_trigger`] reads it.
    #[must_use]
    pub(crate) fn leaves_out_trigger(&self, trigger: &impl TriggerLike) -> bool {
        let (table, folded) = crate::impls::translator_impls::trigger_slots::trigger_key(trigger);
        self.is_left_out_trigger(trigger.name(), &table, &folded)
    }

    /// Why the replica leaves the trigger `name` on `table` off, as
    /// [`Self::is_left_out_trigger`] reads its arguments, to the server where
    /// it does so for every role in any schema of the batch, and since the
    /// acting role never fires it where it fires it in no schema holding it.
    #[must_use]
    pub(crate) fn left_out_trigger(
        &self,
        name: &str,
        table: &TableKey,
        folded: &str,
    ) -> Option<LeftOut> {
        let catalogs = &self.catalogs;
        if self.leaves_to_server(name) {
            Some(LeftOut::ToServer)
        } else if catalogs.unfired_triggers.iter().any(|(on, held)| on == table && held == folded) {
            Some(LeftOut::Unfired)
        } else {
            None
        }
    }

    /// Whether the replica may lack the trigger `name` on `table`, or on any
    /// table when `None`, since it leaves it to the server or the acting role
    /// fires it in none of some schema of the batch.
    #[must_use]
    pub(crate) fn may_lack_trigger(
        &self,
        name: &sqlparser::ast::ObjectName,
        table: Option<&TableKey>,
    ) -> bool {
        let as_written = crate::impls::object_name::last_ident_value_or_display(name);
        let folded = crate::impls::translator_impls::trigger_slots::folded(name);
        self.leaves_to_server(&as_written)
            || self
                .catalogs
                .ever_unfired_triggers
                .iter()
                .any(|(on, held)| *held == folded && table.is_none_or(|table| on == table))
    }

    pub(crate) fn add_before_row_trigger_fn(
        &mut self,
        table_name: TableKey,
        fn_name: sqlparser::ast::ObjectName,
        event: crate::impls::translator_impls::reentry::MaintainedEvent,
    ) {
        self.catalogs.to_mut().before_row_trigger_fns.push((table_name, fn_name, event));
    }

    pub(crate) fn before_row_trigger_fns(
        &self,
    ) -> &[(
        TableKey,
        sqlparser::ast::ObjectName,
        crate::impls::translator_impls::reentry::MaintainedEvent,
    )] {
        &self.catalogs.before_row_trigger_fns
    }

    /// Follows the triggers `statement` creates or drops.
    pub(crate) fn follow_triggers(&mut self, statement: &sqlparser::ast::Statement) {
        follow_table_triggers(&mut self.catalogs.to_mut().table_triggers, statement);
    }

    /// What the statements translated so far leave, for [`Self::return_to`].
    pub(crate) fn followed(&self) -> FollowedCatalogs {
        FollowedCatalogs {
            table_triggers: self.catalogs.table_triggers.clone(),
            fts_indexes: self.catalogs.fts_indexes.clone(),
        }
    }

    /// Puts back what held where a rollback returns to.
    pub(crate) fn return_to(&mut self, followed: FollowedCatalogs) {
        let catalogs = self.catalogs.to_mut();
        catalogs.table_triggers = followed.table_triggers;
        catalogs.fts_indexes = followed.fts_indexes;
    }

    pub(crate) fn seed_table_triggers(&mut self, schema: Option<&DB>) -> Vec<Rc<TableTrigger>> {
        if let Some(schema) = schema {
            for trigger in schema.triggers() {
                register_table_trigger(
                    &mut self.catalogs.to_mut().table_triggers,
                    stored_table_trigger(trigger, schema),
                );
            }
        }
        self.catalogs.table_triggers.clone()
    }

    /// Records the triggers each table carries once `statements`, the batch,
    /// have run on top of `seeded`, those of the schema it starts from.
    pub(crate) fn settle_batch_triggers(
        &mut self,
        statements: &[sqlparser::ast::Statement],
        outline: &crate::history::transactions::Outline,
        seeded: &[Rc<TableTrigger>],
    ) {
        let mut triggers = seeded.to_vec();
        let mut checkpoints = crate::history::transactions::Checkpoints::new(outline);
        for (index, statement) in statements.iter().enumerate() {
            follow_table_triggers(&mut triggers, statement);
            checkpoints.follow(index, &mut triggers);
        }
        self.catalogs.to_mut().batch_triggers = checkpoints.finish(triggers);
    }

    /// Records every trigger of `seeded`, the schema the batch starts from,
    /// and each one `statements` create.
    pub(crate) fn record_every_trigger(
        &mut self,
        statements: &[sqlparser::ast::Statement],
        seeded: Option<&DB>,
    ) {
        let created = statements.iter().filter_map(|statement| {
            match statement {
                sqlparser::ast::Statement::CreateTrigger(trigger) => Some(trigger),
                _ => None,
            }
        });
        self.catalogs.to_mut().every_trigger = seeded
            .into_iter()
            .flat_map(|schema| {
                schema.triggers().map(|trigger| stored_table_trigger(trigger, schema))
            })
            .chain(created.map(written_table_trigger))
            .collect();
    }

    /// Every trigger a schema of the batch holds, as
    /// [`record_every_trigger`](Self::record_every_trigger) records them.
    pub(crate) fn every_trigger(&self) -> &[TableTrigger] {
        &self.catalogs.every_trigger
    }

    pub(crate) fn set_insert_stamps(
        &mut self,
        stamps: Vec<crate::impls::translator_impls::insert_stamp::InsertStamp>,
    ) {
        self.catalogs.to_mut().insert_stamps = stamps;
    }

    /// The stamps of `table`.
    pub(crate) fn insert_stamps_on<T: sql_traits::traits::TableLike>(
        &self,
        table: &T,
    ) -> impl Iterator<Item = &crate::impls::translator_impls::insert_stamp::InsertStamp> {
        let key = TableKey::from(table);
        self.catalogs.insert_stamps.iter().filter(move |stamp| stamp.is_on(&key))
    }

    /// The stamp `trigger`, one firing on `INSERT` alone, is computed as.
    pub(crate) fn insert_stamp(
        &self,
        trigger: &impl TriggerLike,
    ) -> Option<&crate::impls::translator_impls::insert_stamp::InsertStamp> {
        let (table, folded) = crate::impls::translator_impls::trigger_slots::trigger_key(trigger);
        self.catalogs.insert_stamps.iter().find(|stamp| stamp.is(&table, &folded))
    }

    /// The triggers each table carries once the batch has run.
    pub(crate) fn batch_triggers(&self) -> &[Rc<TableTrigger>] {
        &self.catalogs.batch_triggers
    }

    pub(crate) fn with_table_triggers<'s>(
        &'s self,
        triggers: &'s [Rc<TableTrigger>],
    ) -> TranslationContext<'s, DB> {
        let mut fields = ContextFields::borrowed(self);
        fields.trigger_catalog = Some(triggers);
        fields.into_context(self.scope, self.outer)
    }

    pub(crate) fn live_table_triggers(&self) -> &[Rc<TableTrigger>] {
        self.trigger_catalog.unwrap_or(&self.catalogs.table_triggers)
    }

    pub(crate) fn table_triggers<'s, T: sql_traits::traits::TableLike>(
        &'s self,
        table: &T,
    ) -> impl Iterator<Item = &'s TableTrigger> {
        let key = TableKey::from(table);
        self.live_table_triggers()
            .iter()
            .map(|trigger| &**trigger)
            .filter(move |trigger| trigger.table == key)
    }

    /// The triggers `table` carries that fire on an event `fires` accepts,
    /// among those the replica does not leave to the server. Those the
    /// acting role never fires count, since a write reaching the table fires
    /// them.
    pub(crate) fn triggers_firing(
        &self,
        table: TableKey,
        fires: impl Fn(&sqlparser::ast::TriggerEvent) -> bool,
    ) -> impl Iterator<Item = &TableTrigger> {
        self.catalogs.table_triggers.iter().map(|trigger| &**trigger).filter(move |trigger| {
            trigger.table == table
                && trigger.events.iter().any(&fires)
                && self.left_out_trigger(&trigger.name, &trigger.table, &trigger.folded_name)
                    != Some(LeftOut::ToServer)
        })
    }

    /// Whether an `INSTEAD OF` trigger on the view stored as `view` takes a
    /// write of an event `fires` accepts.
    pub(crate) fn instead_of_trigger_takes(
        &self,
        view: &str,
        fires: impl Fn(&sqlparser::ast::TriggerEvent) -> bool,
    ) -> bool {
        self.live_table_triggers().iter().any(|trigger| {
            trigger.period == Some(sqlparser::ast::TriggerPeriod::InsteadOf)
                && trigger.table.name == view
                && trigger.events.iter().any(&fires)
        })
    }

    pub(crate) fn add_deferred_trigger(
        &mut self,
        trigger: crate::impls::translator_impls::deferred_constraint::DeferredTrigger,
    ) {
        self.catalogs.to_mut().deferred_triggers.push(trigger);
    }

    /// The deferred constraint triggers the translation unit creates, whose
    /// queue every translated `COMMIT` drains first.
    pub(crate) fn deferred_triggers(
        &self,
    ) -> &[crate::impls::translator_impls::deferred_constraint::DeferredTrigger] {
        &self.catalogs.deferred_triggers
    }

    /// The request's zone, resolved against `schema` once per translation,
    /// or why it does not resolve.
    pub(crate) fn request_zone(&self, schema: &DB) -> Result<&RequestZone, &ZoneUnavailable> {
        self.catalogs
            .request_zone
            .get_or_init(|| crate::impls::request_zone::resolve(schema, self.options.as_ref()))
            .as_ref()
    }

    /// The name a call site reads `body` by, a function answering a call
    /// to `helper` with `parameters` under `columns`, recorded the first
    /// time a call needs it.
    ///
    /// The name is `<helper>_<hash>`, the hash that of the function's SQL,
    /// so every translation names the same function alike and a statement
    /// translated on its own registers no other function under a name the
    /// script uses.
    pub(crate) fn record_helper_function(
        &self,
        helper: &str,
        parameters: Vec<String>,
        columns: Vec<String>,
        body: sqlparser::ast::Query,
    ) -> String {
        use core::hash::Hasher as _;

        let body = sqlparser::ast::Statement::Query(Box::new(body));
        let mut hasher = crate::impls::helper_functions::Fnv1a::new();
        hasher.write(body.to_string().as_bytes());
        for name in parameters.iter().chain(&columns) {
            hasher.write(&[0]);
            hasher.write(name.as_bytes());
        }
        let name = format!("{helper}_{:016x}", hasher.finish());
        let mut functions = self.catalogs.helper_functions.borrow_mut();
        if !functions.iter().any(|function| function.name == name) {
            functions.push(crate::script::HelperFunction {
                name: name.clone(),
                parameters,
                columns,
                body,
            });
        }
        name
    }

    /// The helper functions recorded so far.
    pub(crate) fn helper_functions(
        &self,
    ) -> core::cell::Ref<'_, Vec<crate::script::HelperFunction>> {
        self.catalogs.helper_functions.borrow()
    }

    /// The helpers the translation calls as table-valued functions, taken
    /// out of the catalog once the translation is done.
    pub(crate) fn take_helper_functions(&self) -> Vec<crate::script::HelperFunction> {
        core::mem::take(&mut *self.catalogs.helper_functions.borrow_mut())
    }

    /// Records a generated body-input table once by name.
    pub(crate) fn record_body_table(&self, table: CreateTable) {
        let mut tables = self.catalogs.body_tables.borrow_mut();
        if !tables.iter().any(|recorded| recorded.name == table.name) {
            tables.push(table);
        }
    }

    /// The generated body-input tables in registration order.
    pub(crate) fn body_tables(&self) -> Vec<CreateTable> {
        self.catalogs.body_tables.borrow().clone()
    }

    /// Whether a relation is a registered procedural input table.
    pub(crate) fn has_body_table(&self, name: &ObjectName) -> bool {
        self.catalogs.body_tables.borrow().iter().any(|table| table.name == *name)
    }

    /// Records a generated iteration dispatcher once by name.
    pub(crate) fn record_body_dispatcher(&self, dispatcher: CreateTrigger) {
        let mut dispatchers = self.catalogs.body_dispatchers.borrow_mut();
        if !dispatchers.iter().any(|recorded| recorded.name == dispatcher.name) {
            dispatchers.push(dispatcher);
        }
    }

    /// The generated iteration dispatchers in registration order.
    pub(crate) fn body_dispatchers(&self) -> Vec<CreateTrigger> {
        self.catalogs.body_dispatchers.borrow().clone()
    }
}

#[cfg(test)]
impl TranslationContext<'static, sql_traits::structs::ParserDB> {
    pub(crate) fn from_owned(options: Pg2SqliteOptions) -> Self {
        TranslationContext {
            options: Cow::Owned(options),
            catalogs: Cow::Owned(PrewalkCatalogs::default()),
            scope: None,
            outer: None,
            with: None,
            variables: &[],
            parameter_types: &[],
            schema_is_complete: false,
            subqueries_allowed: true,
            literal_casts_normalized: None,
            withheld: None,
            check_roles: None,
            written_schema: None,
            body_key_schema: None,
            running_as: None,
            dispatcher_owner: None,
            inlined_body: None,
            trigger_rows: None,
            trigger_catalog: None,
            firing_roles: None,
            tests_firing_roles: false,
            locked: &[],
            locks_whole_query: false,
            declaration: None,
            inserting_into: InsertingInto::default(),
            helper_sets: None,
            stored_triggers: None,
            parameter_sink: None,
            settled: false,
            answers: Rc::default(),
            call_types: None,
        }
    }
}

impl<DB: sql_traits::traits::DatabaseLike> core::ops::Deref for TranslationContext<'_, DB> {
    type Target = Pg2SqliteOptions;

    fn deref(&self) -> &Self::Target {
        self.options.as_ref()
    }
}

/// Follows in `triggers` the triggers `statement` creates or drops.
pub(crate) fn follow_table_triggers(
    triggers: &mut Vec<Rc<TableTrigger>>,
    statement: &sqlparser::ast::Statement,
) {
    use sqlparser::ast::Statement;

    use crate::impls::object_name::last_ident_value_or_display;

    match statement {
        Statement::CreateTrigger(trigger) => {
            register_table_trigger(triggers, written_table_trigger(trigger));
        }
        Statement::DropTrigger(drop) => {
            let name = last_ident_value_or_display(&drop.trigger_name);
            let table = drop.table_name.as_ref().map(table_key);
            triggers.retain(|kept| {
                !kept.name.eq_ignore_ascii_case(&name)
                    || table.as_ref().is_some_and(|table| *table != kept.table)
            });
        }
        _ => {}
    }
}

/// Records `trigger` in `triggers`, in place of one of its name on its table.
fn register_table_trigger(triggers: &mut Vec<Rc<TableTrigger>>, registered: TableTrigger) {
    triggers.retain(|kept| {
        kept.table != registered.table || !kept.name.eq_ignore_ascii_case(&registered.name)
    });
    triggers.push(Rc::new(registered));
}

/// What `trigger` keeps of the trigger it creates.
pub(crate) fn written_table_trigger(trigger: &sqlparser::ast::CreateTrigger) -> TableTrigger {
    table_trigger(trigger, trigger.exec_body.as_ref().map(|body| body.func_desc.name.clone()))
}

/// What the stored `trigger` keeps of itself, its function named as the
/// catalog declares it.
pub(crate) fn stored_table_trigger<DB: sql_traits::traits::DatabaseLike>(
    trigger: &<DB as DatabaseLike>::Trigger,
    schema: &DB,
) -> TableTrigger {
    use sql_traits::traits::FunctionLike;

    let function = trigger
        .function(schema)
        .map(|function| crate::impls::object_name::target_object_name(&function.target_name()));
    table_trigger(trigger, function)
}

/// What `trigger`, which runs the function `function` names, keeps of the
/// trigger it creates.
fn table_trigger(trigger: &impl TriggerLike, function: Option<ObjectName>) -> TableTrigger {
    use crate::impls::translator_impls::trigger_slots::{folded_trigger_name, trigger_table_key};

    TableTrigger {
        folded_name: folded_trigger_name(trigger),
        name: trigger.name().to_owned(),
        table: trigger_table_key(trigger),
        events: trigger.events().to_vec(),
        period: trigger.timing(),
        row_level: crate::impls::translator_impls::transition_rows::runs_per_row(trigger),
        deferred: crate::impls::translator_impls::deferred_constraint::is_deferred(trigger),
        condition: trigger.condition().map(|condition| Expr::Nested(Box::new(condition.clone()))),
        function,
    }
}

/// The scope over one declared table's columns, `None` when the table does
/// not resolve.
#[must_use]
pub(crate) fn table_column_scope<'db, DB: sql_traits::traits::DatabaseLike>(
    table: Option<&'db <DB as DatabaseLike>::Table>,
    schema: &'db DB,
) -> Option<ColumnScope<'db, 'db, DB>> {
    table.map(|table| ColumnScope::for_table(table, schema, IdentifierCase::AsWritten))
}

/// The scope over the relations `query` reads.
pub(crate) fn query_column_scope<'db, DB: sql_traits::traits::DatabaseLike>(
    query: &'db sqlparser::ast::Query,
    schema: &'db DB,
) -> Result<ColumnScope<'db, 'db, DB>, sql_traits::errors::LookupError> {
    ColumnScope::from_query(query, schema, IdentifierCase::AsWritten)
}

impl Pg2SqliteOptions {
    #[must_use]
    /// Drops check constraints that call unsupported functions.
    pub fn with_remove_unsupported_check_constraints(mut self) -> Self {
        self.remove_unsupported_check_constraints = true;
        self
    }

    #[must_use]
    /// Returns whether unsupported check constraints are dropped.
    pub fn is_remove_unsupported_check_constraints_enabled(&self) -> bool {
        self.remove_unsupported_check_constraints
    }

    #[must_use]
    /// Sets how translated UUID columns are stored.
    pub fn with_uuid_representation(mut self, representation: UuidRepresentation) -> Self {
        self.uuid_representation = Some(representation);
        self
    }

    #[must_use]
    /// Returns the configured UUID storage representation.
    pub fn get_uuid_representation(&self) -> Option<UuidRepresentation> {
        self.uuid_representation
    }

    #[must_use]
    /// Sets the destination random UUID function, whose return type must match
    /// the storage representation.
    ///
    /// Without one, `gen_random_uuid()` becomes a version 4 UUID built from
    /// SQLite's `randomblob`, `random` and `hex`.
    pub fn with_uuid_function_name(mut self, name: impl Into<String>) -> Self {
        self.uuid_function_name = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured random UUID function name.
    pub fn get_uuid_function_name(&self) -> Option<&str> {
        self.uuid_function_name.as_deref()
    }

    #[must_use]
    /// Sets the destination version 7 UUID function.
    pub fn with_uuid_v7_function_name(mut self, name: impl Into<String>) -> Self {
        self.uuid_v7_function_name = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured version 7 UUID function name.
    pub fn get_uuid_v7_function_name(&self) -> Option<&str> {
        self.uuid_v7_function_name.as_deref()
    }

    #[must_use]
    /// Sets the function that converts UUID text to a 16 byte blob.
    pub fn with_uuid_text_to_blob_function_name(mut self, name: impl Into<String>) -> Self {
        self.uuid_text_to_blob_function_name = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured UUID text to blob function name.
    pub fn get_uuid_text_to_blob_function_name(&self) -> Option<&str> {
        self.uuid_text_to_blob_function_name.as_deref()
    }

    #[must_use]
    /// Sets how PostgreSQL arrays are represented in SQLite.
    pub fn with_array_representation(mut self, representation: ArrayRepresentation) -> Self {
        self.array_representation = Some(representation);
        self
    }

    #[must_use]
    /// Returns the configured array representation.
    pub fn get_array_representation(&self) -> Option<ArrayRepresentation> {
        self.array_representation
    }

    #[must_use]
    /// Sets the suffix of the backing table behind a view, which row-level
    /// security and the acting role's grants put there.
    pub fn with_rls_table_suffix(mut self, suffix: impl Into<String>) -> Self {
        self.rls_table_suffix = suffix.into();
        self
    }

    #[must_use]
    /// Returns the suffix of the backing table behind a view.
    pub fn get_rls_table_suffix(&self) -> &str {
        &self.rls_table_suffix
    }

    #[must_use]
    /// Sets the marker used in the names of the triggers denying a plain
    /// table's writes to the acting role.
    pub fn with_readonly_deny_trigger_suffix(mut self, suffix: impl Into<String>) -> Self {
        self.readonly_deny_trigger_suffix = suffix.into();
        self
    }

    #[must_use]
    /// Returns the marker used in the names of the triggers denying a plain
    /// table's writes to the acting role.
    pub fn get_readonly_deny_trigger_suffix(&self) -> &str {
        &self.readonly_deny_trigger_suffix
    }

    #[must_use]
    /// Names the SQLite function every connection registers to answer the
    /// role it acts as, so that one translation serves every acting role of
    /// the deployment passed with [`with_deployment`](Self::with_deployment).
    ///
    /// `current_user`, `current_role`, `user` and `current_setting('role')`
    /// read the function. A statement reading one of them fails when the
    /// function answers `NULL` or a role the deployment does not declare. In
    /// a body running as its owner, such as a `SECURITY DEFINER` function,
    /// the first three stay the owner's name. `current_setting('role')` is
    /// refused when the login role is an acting role, since a request may act
    /// as it without `SET ROLE`.
    ///
    /// The function takes no argument and answers text, the same on every
    /// call of a connection. SQLite refuses it in a view or a trigger under
    /// `PRAGMA trusted_schema = OFF` unless it is registered as innocuous.
    ///
    /// The acting roles share one time zone, so roles whose settings give
    /// them different ones are refused, whether or not a statement reads it.
    /// So is an index or a generated column calling the function, which
    /// SQLite computes alike for every connection.
    ///
    /// Where the policies binding the acting roles or their write privileges
    /// on a table differ, the policy or the refusal asks the function which
    /// role it holds. A table some acting role may not read in full takes one
    /// layout holding every column. A constraint over a column binds the
    /// roles reading it, and the record of refused statements the authorizer
    /// reads names the columns each role may not read, which without the
    /// authorizer read as stored, `NULL` in a delivered row.
    ///
    /// A call to a function the schema declares reads for each acting role what
    /// PostgreSQL answers it, and fails the statement for a role lacking a
    /// privilege the call takes. A function clients call is registered once
    /// for all of them. Two functions the roles call by one bare name are
    /// refused where their parameters or columns differ.
    ///
    /// The translation is refused where the acting roles need different SQL,
    /// as when a view reads with its owner's rights a table only some of them
    /// may read, and where a role reads a generated column without the columns
    /// it is computed from.
    pub fn with_runtime_role_function(mut self, name: impl Into<String>) -> Self {
        self.runtime_role_function = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the function answering the role a connection acts as.
    pub fn get_runtime_role_function(&self) -> Option<&str> {
        self.runtime_role_function.as_deref()
    }

    /// These options translating for the schema's owner, whom no grant or
    /// policy of an acting role binds.
    #[cfg(feature = "parity")]
    pub(crate) fn without_runtime_role_function(mut self) -> Self {
        self.runtime_role_function = None;
        self
    }

    /// These options settling, in a translation serving every acting role,
    /// for `role`.
    pub(crate) fn settled_as(mut self, role: &str) -> Self {
        self.settled_role = Some(role.to_owned());
        self
    }

    /// The role the translation settles role-dependent answers for, `None` in
    /// the parts serving every role.
    pub(crate) fn role_in_force(&self) -> Option<&str> {
        self.settled_role.as_deref()
    }

    #[must_use]
    /// Names the role the schema's statements run as, as a migration runs as
    /// one role no statement names. That role owns every table and view
    /// created before a `SET ROLE` moves away from it, so row-level security
    /// exempts it from those tables' policies and reads a plain view as it,
    /// and an `ALTER DEFAULT PRIVILEGES` without `FOR ROLE` gives its defaults
    /// to what it creates afterwards.
    pub fn with_schema_owner_role(mut self, role: impl Into<String>) -> Self {
        self.schema_owner_role = Some(role.into());
        self
    }

    #[must_use]
    /// Returns the role that ran the schema, if one is named.
    pub fn get_schema_owner_role(&self) -> Option<&str> {
        self.schema_owner_role.as_deref()
    }

    #[must_use]
    /// Pairs a session setting the deployment declares with the SQLite
    /// function the replica answers it with.
    pub fn with_session_variable(mut self, mapping: SessionVariableMapping) -> Self {
        self.session_variables.push(mapping);
        self
    }

    #[must_use]
    /// Returns the configured session variable mappings.
    pub fn get_session_variables(&self) -> &[SessionVariableMapping] {
        &self.session_variables
    }

    #[must_use]
    /// Returns the last mapping for `setting`, compared without case as
    /// PostgreSQL compares setting names.
    pub fn find_session_variable(&self, setting: &str) -> Option<&SessionVariableMapping> {
        self.session_variables.iter().rev().find(|m| m.setting.eq_ignore_ascii_case(setting))
    }

    #[must_use]
    /// Sets the deployment whose requests the translation serves.
    ///
    /// The deployment declares the login role `session_user` answers, the
    /// acting roles
    /// [`with_runtime_role_function`](Self::with_runtime_role_function)
    /// answers, and every session setting a statement reads: its type, how a
    /// set is packed, the fields of a JSON document and whether a request may
    /// leave it unset. A statement reading a setting or a role is refused
    /// without one. Its server zone, from
    /// [`Deployment::with_default_time_zone`], is the zone the session running
    /// the schema starts in, which reads a `timestamptz` literal of a policy.
    pub fn with_deployment(mut self, deployment: Deployment) -> Self {
        self.deployment = Some(deployment);
        self
    }

    #[must_use]
    /// Returns the deployment the translation serves.
    pub fn get_deployment(&self) -> Option<&Deployment> {
        self.deployment.as_ref()
    }

    #[must_use]
    /// Names the table recording each written row its table's view hides, and
    /// emits the monitor triggers filling it and a `_violations` view per
    /// table with row-level security. Without a name none of them is emitted.
    pub fn with_rls_audit_table_name(mut self, name: impl Into<String>) -> Self {
        self.rls_audit_table_name = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured RLS audit table name.
    pub fn get_rls_audit_table_name(&self) -> Option<&str> {
        self.rls_audit_table_name.as_deref()
    }

    #[must_use]
    /// Sets the boolean function marking a statement as one row-level
    /// security does not bind.
    ///
    /// While it answers true, row-level security binds neither the
    /// statement's writes nor its reads, as it binds neither for PostgreSQL's
    /// table owner. The generated write guards and grant gates let the write
    /// through, and a row-secured view shows every row of its backing table,
    /// still projecting only the columns the acting role may read. Triggers
    /// still fire and constraints still hold, which
    /// [`with_delivery_function`](Self::with_delivery_function) lifts.
    ///
    /// A translated write the acting role lacks a privilege for then
    /// translates, since the exemption lifts its refusal for a schema's seed
    /// rows, and only the SQLite authorizer
    /// `pg2sqlite_runtime::statement_refusals::Authorizer` refuses it before
    /// any row. A deployment installs it on each connection and removes it
    /// while the function answers true.
    pub fn with_rls_exemption_function(mut self, name: impl Into<String>) -> Self {
        self.rls_exemption_function = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured RLS exemption function name.
    pub fn get_rls_exemption_function(&self) -> Option<&str> {
        self.rls_exemption_function.as_deref()
    }

    #[must_use]
    /// Sets the boolean function marking a statement as one applying the
    /// server's rows.
    ///
    /// While it answers true, no `BEFORE` or `AFTER` trigger translated from a
    /// `CREATE TRIGGER` fires, constraint triggers and deferred ones included,
    /// as none fires where a PostgreSQL subscriber applies replicated rows
    /// with `session_replication_role = replica`, so a delivered row is stored
    /// as the server sent it. The checks the replica holds as triggers in
    /// place of the table's own let the row through too, as the server already
    /// judged it. Those are a `CHECK` reading the clock or a column the server
    /// fills, a `NOT NULL` or `CHECK` on a column the acting role cannot read,
    /// a view's `WITH CHECK OPTION`, and the refusals of a foreign key into
    /// rows a policy hides.
    ///
    /// Row-level security still binds the statement, so a deployment applying
    /// the server's rows answers true from
    /// [`with_rls_exemption_function`](Self::with_rls_exemption_function) as
    /// well, and both options may name the same function.
    pub fn with_delivery_function(mut self, name: impl Into<String>) -> Self {
        self.delivery_function = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the configured delivery function name.
    pub fn get_delivery_function(&self) -> Option<&str> {
        self.delivery_function.as_deref()
    }

    #[must_use]
    /// Makes RLS validation errors fatal and redirects supported returning
    /// inserts.
    pub fn with_strict_rls_validation(mut self) -> Self {
        self.strict_rls_validation = true;
        self
    }

    #[must_use]
    /// Returns whether strict RLS validation is enabled.
    pub fn is_strict_rls_validation(&self) -> bool {
        self.strict_rls_validation
    }

    #[must_use]
    /// Makes policy denied updates and deletes raise instead of affecting no
    /// rows.
    pub fn with_strict_rls_write_deny(mut self) -> Self {
        self.strict_rls_write_deny = true;
        self
    }

    #[must_use]
    /// Returns whether policy denied updates and deletes raise.
    pub fn is_strict_rls_write_deny(&self) -> bool {
        self.strict_rls_write_deny
    }

    #[must_use]
    /// Enables functions supplied by the SQLiteGIS extension.
    pub fn with_sqlitegis_enabled(mut self) -> Self {
        self.sqlitegis_enabled = true;
        self
    }

    #[must_use]
    /// Returns whether SQLiteGIS function translation is enabled.
    pub fn is_sqlitegis_enabled(&self) -> bool {
        self.sqlitegis_enabled
    }

    #[must_use]
    /// Declares that the destination provides the optional SQLite math
    /// functions.
    pub fn with_math_functions_available(mut self) -> Self {
        self.math_functions_available = true;
        self
    }

    #[must_use]
    /// Returns whether the destination provides SQLite math functions.
    pub fn is_math_functions_available(&self) -> bool {
        self.math_functions_available
    }

    #[must_use]
    /// Declares function names that the destination provides.
    ///
    /// A name covers the functions the schema holds under it in every schema,
    /// so a call written `public.f(..)` translates to `f(..)`.
    ///
    /// A declared function PostgreSQL holds in a language other than SQL and
    /// PL/pgSQL, such as `LANGUAGE c`, must neither read nor write a table nor
    /// run code of the schema, since the translation cannot read its body and
    /// keeps the triggers calling it on that ground.
    pub fn with_user_defined_functions<S: Into<String>>(
        mut self,
        names: impl IntoIterator<Item = S>,
    ) -> Self {
        self.user_defined_functions
            .extend(names.into_iter().map(|name| name.into().to_ascii_lowercase()));
        self
    }

    #[must_use]
    /// Returns whether the destination declares the function name.
    pub fn declares_user_defined_function(&self, name: &str) -> bool {
        let name = name.to_ascii_lowercase();
        self.user_defined_functions.contains(&name)
    }

    #[must_use]
    /// Places `tables` in `schema` and emits cross-database views and triggers
    /// as `TEMP`.
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default().with_attached_tables("shared", ["notes"]);
    /// let script = Pg2Sqlite::default()
    ///     .sql(
    ///         "CREATE TABLE owners (id INT PRIMARY KEY);
    ///          CREATE TABLE notes (id INT PRIMARY KEY, owner INT NOT NULL);
    ///          CREATE VIEW owned AS SELECT n.id FROM notes n JOIN owners o ON o.id = n.owner;",
    ///     )?
    ///     .translate_to_sql(&options)?;
    /// for statement in script.initialize(FreshFiles::Both)? {
    ///     println!("{statement}");
    /// }
    /// # Ok::<(), Error>(())
    /// ```
    pub fn with_attached_tables<S: Into<String>>(
        mut self,
        schema: impl Into<String>,
        tables: impl IntoIterator<Item = S>,
    ) -> Self {
        self.attached_tables = Some(AttachedTables {
            schema: schema.into(),
            tables: tables.into_iter().map(Into::into).collect(),
            overlaid: Vec::new(),
        });
        self
    }

    #[must_use]
    /// Returns the tables placed in an attached database, if any.
    pub fn get_attached_tables(&self) -> Option<&AttachedTables> {
        self.attached_tables.as_ref()
    }

    /// Records the attached tables a trigger derives writes into.
    pub(crate) fn set_overlaid_tables(&mut self, overlaid: Vec<String>) {
        if let Some(attached) = &mut self.attached_tables {
            attached.set_overlaid(overlaid);
        }
    }

    #[must_use]
    /// Marks the writes the server derives, for a replica that uploads the
    /// rows its transactions change to a PostgreSQL that runs its own
    /// triggers and cascades when it applies them.
    ///
    /// Each run of statements a `BEFORE` or `AFTER` trigger runs that write
    /// rows, directly or in a function it calls, runs between `SELECT name(1)`
    /// and `SELECT name(-1)`. The consumer registers `name` as a
    /// non-deterministic SQLite function, so SQLite calls it at each mark. The
    /// replica writes those rows, so its policies, checks and triggers judge
    /// later writes on the rows PostgreSQL's would. The server derives them
    /// again from the uploaded rows, so the consumer keeps them out of the
    /// upload. A consumer recording with a SQLite session suspends the
    /// recording while the arguments it was called with add up to more than
    /// zero. A statement that fails between the two calls never makes the
    /// second, so the consumer sets the sum back to zero once each statement
    /// ends. Rows written this way are not undone by inverting the uploaded
    /// changes, and the consumer drops them itself when the server refuses the
    /// upload. An `INSTEAD OF` trigger writes the view's own rows, which stay
    /// unmarked. A trigger SQLite cannot run is refused as without this
    /// option.
    ///
    /// The emitted triggers also call `name` with `0`, which answers how many
    /// runs are open and changes nothing. A table placed by
    /// [`with_attached_tables`](Self::with_attached_tables) that a trigger
    /// writes is shared by every connection attaching the database, so its
    /// rows live in `<table>_pg2sqlite_shared` in the attached database, and
    /// each connection keeps the rows it derives in
    /// `<table>_pg2sqlite_overlay` in its own `main`, with the table's
    /// columns and a `pg2sqlite_tombstone` flag set on a row it deleted. A
    /// `TEMP` view under the table's name reads the overlay over the shared
    /// rows. A write through it goes to the overlay while a run is open or
    /// the overlay holds the row's key, and to the shared rows otherwise, and
    /// the table's own triggers fire on both. The consumer lands another
    /// author's write on the shared rows by inserting its key into the
    /// connection's `TEMP` table `<table>_pg2sqlite_shared_write` for the
    /// write. Outside a run the view then shows the shared row at that key,
    /// and the write goes there under the table's policies and triggers. The
    /// [`translation
    /// manifest`](crate::pg2sqlite::Pg2Sqlite::translation_manifest)
    /// names the overlay and the shared-write table, and the consumer deletes
    /// the overlay rows by key once the server settles them. Unique keys
    /// other than the primary key are checked on the shared rows alone. A
    /// full-text or vector index on such a table, an `ON CONFLICT` write into
    /// it and a table without a primary key are refused, and a foreign key
    /// into or out of it is left to the server.
    ///
    /// A foreign key whose `ON DELETE` or `ON UPDATE` action is `CASCADE`,
    /// `SET NULL` or `SET DEFAULT` runs that action as triggers on the
    /// referenced table, each write between the same calls, so the checks the
    /// replica keeps read the rows PostgreSQL holds after its actions. A key
    /// whose actions lead back to its own trigger through other keys is
    /// refused, since SQLite fires a trigger once in a chain, and one that
    /// `ALTER TABLE` adds leaves its referencing check to the server, since
    /// SQLite adds no foreign key to an existing table.
    /// [`Pg2Sqlite::translate_with_report`](crate::pg2sqlite::Pg2Sqlite::translate_with_report)
    /// names each key and trigger the replica leaves to the server in a
    /// [`TranslationWarning::LeftToServer`](crate::warnings::TranslationWarning::LeftToServer),
    /// and each policy, `CHECK`, trigger, unique key or index and foreign key
    /// the replica keeps that reads what such a trigger or key action writes,
    /// which it judges on the rows as they were before that write until the
    /// server's rows arrive, in a
    /// [`TranslationWarning::ReadsLeftToServer`](crate::warnings::TranslationWarning::ReadsLeftToServer).
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default().with_server_derived_write_function("derived");
    /// let script = Pg2Sqlite::default()
    ///     .sql(
    ///         "CREATE TABLE notes (id INT PRIMARY KEY);
    ///          CREATE TABLE note_events (note INT NOT NULL);
    ///          CREATE FUNCTION log_note() RETURNS TRIGGER LANGUAGE plpgsql AS $$
    ///          BEGIN
    ///            INSERT INTO note_events VALUES (NEW.id);
    ///            RETURN NULL;
    ///          END $$;
    ///          CREATE TRIGGER notes_logged AFTER INSERT ON notes
    ///            FOR EACH ROW EXECUTE FUNCTION log_note();",
    ///     )?
    ///     .translate_to_sql(&options)?;
    /// let trigger = script.iter().find(|statement| statement.contains("CREATE TRIGGER")).unwrap();
    /// assert!(trigger.contains("derived(1)") && trigger.contains("derived(-1)"));
    /// # Ok::<(), Error>(())
    /// ```
    pub fn with_server_derived_write_function(mut self, name: impl Into<String>) -> Self {
        self.server_derived_write_function = Some(name.into());
        self
    }

    #[must_use]
    /// Returns the function the writes the server derives run between calls
    /// of.
    pub fn get_server_derived_write_function(&self) -> Option<&str> {
        self.server_derived_write_function.as_deref()
    }

    #[must_use]
    /// Leaves out the `CHECK` that holds each column stored as text for a
    /// type PostgreSQL bounds to the text the translation writes for it: a
    /// `uuid` under [`UuidRepresentation::Text`], a `date`, `time`, `timetz`,
    /// `timestamp` or `timestamptz`, and a `json` or `jsonb` document.
    ///
    /// Such a column then takes any text, so a bound parameter or a row
    /// applied directly may hold a value PostgreSQL refuses for the type,
    /// such as `not a uuid`, `yesterday-ish` or `{not json`, and a replica
    /// that uploads it has it refused by the server. Every other declared
    /// bound stays.
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default().with_stored_text_checks_omitted();
    /// let script = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE events (id BIGINT PRIMARY KEY, at TIMESTAMPTZ, doc JSON);")?
    ///     .translate_to_sql(&options)?;
    /// assert!(script.iter().all(|statement| !statement.contains("CHECK")));
    /// # Ok::<(), Error>(())
    /// ```
    pub fn with_stored_text_checks_omitted(mut self) -> Self {
        self.stored_text_checks_omitted = true;
        self
    }

    #[must_use]
    /// Returns whether the columns stored as text go without the `CHECK`
    /// holding them to the text the translation writes.
    pub fn is_stored_text_checks_omitted(&self) -> bool {
        self.stored_text_checks_omitted
    }

    #[must_use]
    /// Leaves every foreign key to the server, for a replica holding a
    /// partial copy of its rows, where a child may arrive without its parent
    /// and a SQLite key would refuse writes PostgreSQL accepted.
    ///
    /// The translation still reads each key the schema declares, which is
    /// what tells the arms of a helper's grant walk apart. The script then
    /// declares no foreign key, keeps no trigger standing in for the
    /// referenced side of one, and runs none of their `ON DELETE` or
    /// `ON UPDATE` actions, which the server runs when it applies the
    /// upload.
    ///
    /// [`Pg2Sqlite::translate_with_report`](crate::pg2sqlite::Pg2Sqlite::translate_with_report)
    /// names each one in a
    /// [`TranslationWarning::LeftToServer`](crate::warnings::TranslationWarning::LeftToServer).
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default().with_foreign_keys_omitted();
    /// let script = Pg2Sqlite::default()
    ///     .sql(
    ///         "CREATE TABLE folders (id INT PRIMARY KEY);
    ///          CREATE TABLE files (id INT PRIMARY KEY, folder INT REFERENCES folders (id));",
    ///     )?
    ///     .translate_to_sql(&options)?;
    /// assert!(script.iter().all(|statement| !statement.contains("REFERENCES")));
    /// # Ok::<(), Error>(())
    /// ```
    pub fn with_foreign_keys_omitted(mut self) -> Self {
        self.foreign_keys_omitted = true;
        self
    }

    #[must_use]
    /// Returns whether every foreign key is left to the server.
    pub fn is_foreign_keys_omitted(&self) -> bool {
        self.foreign_keys_omitted
    }

    #[must_use]
    /// Leaves every top-level write of rows to the server, for a replica
    /// receiving its rows from the server, where a seed the device ran would
    /// write rows the server already wrote, under keys the server never sees.
    ///
    /// The translation still reads each `INSERT`, `UPDATE`, `DELETE`,
    /// `MERGE`, `TRUNCATE` and `COPY ... FROM` the source runs outside a
    /// function body, and the script runs none of them. A write into `TEMP`
    /// tables and views alone stays, since the server sends none of their
    /// rows, and so do the statements of function and trigger bodies, which
    /// the replica's own writes run. A backfill leaves with the seeds, so a
    /// replica migrated in place keeps the rows it holds as they were, and a
    /// constraint the backfill prepared for refuses them.
    ///
    /// [`Pg2Sqlite::translate_with_report`](crate::pg2sqlite::Pg2Sqlite::translate_with_report)
    /// names each table such a write targets in a
    /// [`TranslationWarning::LeftToServer`](crate::warnings::TranslationWarning::LeftToServer).
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default().with_seed_rows_omitted();
    /// let script = Pg2Sqlite::default()
    ///     .sql(
    ///         "CREATE TABLE kinds (name TEXT PRIMARY KEY);
    ///          INSERT INTO kinds VALUES ('everyone');",
    ///     )?
    ///     .translate_to_sql(&options)?;
    /// assert!(script.iter().all(|statement| !statement.contains("everyone")));
    /// # Ok::<(), Error>(())
    /// ```
    pub fn with_seed_rows_omitted(mut self) -> Self {
        self.seed_rows_omitted = true;
        self
    }

    #[must_use]
    /// Returns whether every top-level write of rows is left to the server.
    pub fn is_seed_rows_omitted(&self) -> bool {
        self.seed_rows_omitted
    }

    #[must_use]
    /// Names the major version of the PostgreSQL server the replica stands
    /// in for, such as `18`.
    ///
    /// What the server answers differently across majors follows it, and a
    /// statement whose translation depends on the major is refused without
    /// it. A `RESTRICT` foreign key into rows a policy may hide from the
    /// acting role refuses a delete or rekey with `restrict_violation`
    /// (`23001`) from PostgreSQL 18 on, and with `foreign_key_violation`
    /// (`23503`) before it.
    pub fn with_postgres_major(mut self, major: u16) -> Self {
        self.postgres_major = Some(major);
        self
    }

    #[must_use]
    /// Returns the configured PostgreSQL major version.
    pub fn get_postgres_major(&self) -> Option<u16> {
        self.postgres_major
    }
}

/// Options acting as `role`, a deployment that logs in and acts as it alone.
#[cfg(all(test, feature = "std"))]
pub(crate) fn acting_as(role: &str) -> Pg2SqliteOptions {
    let deployment = Deployment::new(role, [role], []).expect("one acting role");
    Pg2SqliteOptions::default()
        .with_deployment(deployment)
        .with_runtime_role_function("acting_role")
        .settled_as(role)
}
