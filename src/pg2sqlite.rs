//! Submodule defining the main translator struct.

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc, sync::Arc};
#[cfg(feature = "std")]
use std::path::PathBuf;

use sql_traits::{
    structs::{Deployment, ParserDB},
    utils::walk::walk_relations,
};
use sqlparser::{
    ast::{
        AlterFunction, AlterFunctionOperation, AlterTableOperation, CascadeOption, CreateIndex,
        CreateTrigger, DropBehavior, DropTrigger, Expr, Ident, IndexType, ObjectName,
        ObjectNamePart, ObjectType, ReferentialAction, Statement, TriggerEvent, Value,
        ValueWithSpan,
    },
    dialect::PostgreSqlDialect,
    parser::{Parser, ParserError},
    tokenizer::{Location, Token},
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    catalog::{Ingestion, local_ingestor},
    history,
    impls::{
        batch_cache::{KeyClasses, RoleIndependent, address},
        column_access,
        emitted_namespace::{Source, reject_name_collisions, sourced},
        object_name::{last_ident_value_or_display, stored_table_name},
        privileges::statement_refusals::Record,
        role_passes,
        transaction_blocks::Disposition,
        translator_impls::{
            body_storage,
            create_index::fts_index_columns,
            deferred_constraint, definer,
            helper_answers::Answerers,
            hidden_referenced_rows::{
                self,
                body_statement_keys::{BoundKeys, Captures, KeyChecks},
            },
            overlay::{self, OverlayMirrors},
            postgis,
            reentry::MarkerTables,
            rls::generate_rls_audit_table,
            statement::is_data_movement_statement,
            table_shape,
            trigger_follower::{Reemission, TriggerFollower},
            trigger_slots::{TriggerSlots, folded},
            truncation,
        },
    },
    options::{Declaration, Pg2SqliteOptions, TranslationContext},
    prelude::ReverseTranslator,
    reversed::ReversedStatement,
    script::{HelperFunction, Script},
    traits::translator::TranslatorWithContext,
};

/// Registers the GIN or GiST full-text index over `keys` of `table_name`, so
/// the `@@ to_tsquery` rewrite reads no FTS5 table left undeclared.
fn register_fts_index<'k, DB: crate::catalog::Catalog>(
    table_name: &str,
    method: Option<&IndexType>,
    keys: impl IntoIterator<Item = &'k Expr>,
    schema: &DB,
    context: &mut TranslationContext<'_, DB>,
) {
    if !matches!(method, Some(IndexType::GIN | IndexType::GiST)) {
        return;
    }
    for column in fts_index_columns(method, keys, schema).into_iter().flatten() {
        context.add_fts_index(table_name, column);
    }
}

/// Registers the full-text indexes `schema` holds from earlier batches.
///
/// # Errors
///
/// Returns the lookup errors reading an index's keys meets.
fn register_held_fts_indexes<DB: crate::catalog::Catalog>(
    schema: &DB,
    context: &mut TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    use sql_traits::traits::{IndexLike, TableIndexLike, TableLike};

    for index in schema.indexes() {
        let keys = index.keys(schema)?.map(|key| key.expression());
        let table_name = index.table(schema).table_name();
        register_fts_index(table_name, index.access_method(), keys, schema, context);
    }
    Ok(())
}

/// Registers a GiST index over `geometry`/`geography` columns in the
/// spatial-index catalog that drives query-time predicate rewriting.
///
/// A classification error is dropped on purpose: the per-statement translation
/// re-runs the same classifier and reports it with full context.
fn register_spatial_index<DB: crate::catalog::Catalog>(
    create_index: &CreateIndex,
    schema: &DB,
    context: &mut TranslationContext<'_, DB>,
) {
    if !matches!(create_index.using, Some(IndexType::GiST)) {
        return;
    }
    let Ok(Some(spatial_columns)) = postgis::classify_gist_spatial_columns(create_index, schema)
    else {
        return;
    };
    let table_name = last_ident_value_or_display(&create_index.table_name);
    for col in spatial_columns {
        context.add_spatial_index(&table_name, &col);
    }
}

/// Registers the deferred checks of the foreign keys into rows the acting
/// role may not read that each of `schemas` holds, so a commit drains them.
fn register_deferred_key_checks<'s, DB: crate::catalog::Catalog>(
    schemas: impl Iterator<Item = &'s DB>,
    context: &mut TranslationContext<'_, DB>,
) -> Result<(), crate::errors::Error> {
    for schema in schemas {
        let mut checks = Vec::new();
        for table in schema.tables() {
            checks.extend(hidden_referenced_rows::deferred_checks(table, schema, context)?);
        }
        for check in checks {
            if !context.deferred_triggers().contains(&check) {
                context.add_deferred_trigger(check);
            }
        }
    }
    Ok(())
}

/// Records on `options` the attached tables the triggers of `initial` and
/// of `statements`, read against the batch's schema, derive writes into.
///
/// # Errors
///
/// Fails as [`overlay::record_overlaid_tables`] does.
fn record_overlaid_tables<DB: crate::catalog::Catalog>(
    options: &mut Pg2SqliteOptions,
    initial: Option<&DB>,
    statements: &[Statement],
    snapshots: &Snapshots<DB>,
) -> Result<(), crate::errors::Error> {
    let declared = statements.iter().filter_map(|statement| {
        match statement {
            Statement::CreateTrigger(trigger) => Some((trigger, &*snapshots.schema)),
            _ => None,
        }
    });
    overlay::record_overlaid_tables(options, initial, declared)
}

/// Registers every trigger the replica leaves to the server, each read
/// against the batch's schema, an earlier batch's against the schema it
/// starts from, so no deferred check is queued for one, it shares no slot,
/// and a `DROP TRIGGER` of one drops nothing. A trigger whose reading fails
/// counts as kept, and its translation reports why.
fn register_left_out_triggers<DB: crate::catalog::Catalog>(
    statements: &[Statement],
    snapshots: &Snapshots<DB>,
    initial_schema: Option<&DB>,
    context: &mut TranslationContext<'_, DB>,
) {
    use sql_traits::traits::TriggerLike;

    use crate::impls::derived_writes::{left_to_server, written_trigger_function};

    let mut left_out = Vec::new();
    if let Some(schema) = initial_schema {
        for trigger in schema.triggers() {
            if let Ok(Some(left)) = left_to_server(
                crate::impls::batch_cache::HeldTrigger::Stored(trigger),
                || Ok(trigger.function(schema)),
                schema,
                context,
            ) {
                left_out.push((trigger.name().to_owned(), left.roles));
            }
        }
    }
    for statement in statements {
        if let Statement::CreateTrigger(trigger) = statement
            && let Ok(Some(left)) = left_to_server(
                crate::impls::batch_cache::HeldTrigger::Written(trigger),
                || written_trigger_function(trigger, &*snapshots.schema),
                &*snapshots.schema,
                context,
            )
        {
            left_out.push((last_ident_value_or_display(&trigger.name), left.roles));
        }
    }
    for (name, roles) in left_out {
        context.add_left_out_trigger(name, roles);
    }
}

/// Registers the triggers the acting role never fires, each read in every
/// schema holding it, the schema the batch starts from and the batch's, which
/// holds those live at its start and those it creates. One the role fires in
/// no such schema is left off for the whole batch, so no deferred check is
/// queued for one and it shares no slot, and a `DROP TRIGGER` of one the role
/// fires in none of some schema tolerates its absence. A schema whose reading
/// fails fires every trigger it holds.
fn register_unfired_triggers<DB: crate::catalog::Catalog>(
    statements: &[Statement],
    snapshots: &Snapshots<DB>,
    initial_schema: Option<&DB>,
    context: &mut TranslationContext<'_, DB>,
) {
    use crate::{
        impls::translator_impls::unfired::unfired,
        options::{TableTrigger, stored_table_trigger, written_table_trigger},
    };

    context.record_every_trigger(statements, initial_schema);
    let (mut ever, mut fired) = (BTreeSet::new(), BTreeSet::new());
    let mut read = |triggers: &[TableTrigger], schema: &DB| {
        if triggers.is_empty() {
            return;
        }
        let unfired = unfired(schema, context).ok();
        for trigger in triggers {
            let key = (trigger.table.clone(), trigger.folded_name.clone());
            if unfired.as_ref().is_some_and(|unfired| unfired.holds(&key.0, &key.1)) {
                ever.insert(key);
            } else {
                fired.insert(key);
            }
        }
    };
    let mut held: Vec<TableTrigger> = initial_schema
        .into_iter()
        .flat_map(|schema| schema.triggers().map(|trigger| stored_table_trigger(trigger, schema)))
        .collect();
    if let Some(schema) = initial_schema {
        read(&held, schema);
    }
    for statement in statements {
        if let Statement::CreateTrigger(trigger) = statement {
            held.push(written_table_trigger(trigger));
        }
    }
    read(&held, &snapshots.schema);
    let always = ever.difference(&fired).cloned().collect();
    context.set_unfired_triggers(always, ever);
}

fn populate_prewalk_catalogs<DB: crate::catalog::Catalog>(
    statements: &[Statement],
    snapshots: &Snapshots<DB>,
    initial_schema: Option<&DB>,
    context: &mut TranslationContext<'_, DB>,
) {
    use crate::impls::translator_impls::deferred_constraint::DeferredTrigger;

    // An earlier batch's triggers still queue deferred checks and inline their
    // functions. A trigger left to the server queues nothing on the replica.
    for trigger in initial_schema.into_iter().flat_map(|schema| schema.triggers()) {
        use sql_traits::traits::TriggerLike;

        if let Some(deferred) = DeferredTrigger::of(trigger)
            && !context.leaves_out_trigger(trigger)
        {
            context.add_deferred_trigger(deferred);
        }
        if let Some(function) = trigger.function_name() {
            context.add_trigger_function_name(function);
        }
    }
    for statement in statements {
        register_declared_object_name(statement, context);
        if let Statement::CreateIndex(create_index) = statement {
            register_fts_index(
                &last_ident_value_or_display(&create_index.table_name),
                create_index.using.as_ref(),
                create_index.columns.iter().map(|key| &key.column.expr),
                &*snapshots.schema,
                context,
            );
        }
        if let Statement::CreateTrigger(trigger) = statement {
            use sqlparser::ast::TriggerPeriod;

            use crate::impls::translator_impls::reentry::MaintainedEvent;
            if let Some(deferred) = DeferredTrigger::of(trigger)
                && !context.leaves_out_trigger(trigger)
            {
                context.add_deferred_trigger(deferred);
            }
            if matches!(trigger.period, Some(TriggerPeriod::Before))
                && let Some(exec_body) = &trigger.exec_body
            {
                let table_name =
                    crate::impls::translator_impls::trigger_slots::table_key(&trigger.table_name);
                for event in trigger.events.iter().filter_map(MaintainedEvent::after) {
                    context.add_before_row_trigger_fn(
                        table_name.clone(),
                        exec_body.func_desc.name.clone(),
                        event,
                    );
                }
            }
        }
    }
    let maintains = |trigger: &CreateTrigger| {
        matches!(trigger.period, Some(sqlparser::ast::TriggerPeriod::Before))
            && trigger
                .events
                .iter()
                .any(|event| matches!(event, TriggerEvent::Insert | TriggerEvent::Update(_)))
            && crate::impls::translator_impls::create_trigger::is_plain_row_trigger(
                trigger,
                &*snapshots.schema,
            )
            .is_ok_and(|plain| !plain)
    };
    // A trigger left to the server never fires on SQLite, so it shares no slot.
    let shared = crate::impls::translator_impls::trigger_slots::shared_slot_triggers(
        statements,
        |trigger| !context.leaves_out_trigger(trigger),
        maintains,
    );
    context.set_shared_slot_triggers(shared);
}

fn populate_spatial_index_catalog<DB: crate::catalog::Catalog>(
    statements: &[Statement],
    schema: &DB,
    context: &mut TranslationContext<'_, DB>,
) {
    if !context.is_sqlitegis_enabled() {
        return;
    }
    for statement in statements {
        if let Statement::CreateIndex(create_index) = statement {
            register_spatial_index(create_index, schema, context);
        }
    }
}

/// `PRAGMA case_sensitive_like = 1`, which makes SQLite's `LIKE` match
/// PostgreSQL's case-sensitive behaviour.
///
/// The value is written as a number rather than as `true`: SQLite takes both,
/// and `sqlparser`'s SQLite dialect answers `Expected: number or string or ?
/// placeholder, found: true` for the keyword, so the emitted statement could
/// not be read back by the same parser that produced it.
fn case_sensitive_like_pragma() -> Statement {
    pragma_on("case_sensitive_like")
}

/// `PRAGMA <name> = 1`.
fn pragma_on(name: &str) -> Statement {
    Statement::Pragma {
        name: ObjectName(vec![ObjectNamePart::Identifier(Ident::new(name))]),
        value: Some(ValueWithSpan {
            value: Value::Number(String::from("1"), false),
            span: sqlparser::tokenizer::Span::empty(),
        }),
        is_eq: true,
    }
}

/// The emitted support statements labelled for generated-name collision checks.
fn generated_prelude<'s, DB: crate::catalog::Catalog>(
    translated: &[Vec<Statement>],
    schemas: impl Iterator<Item = &'s DB>,
    options: &Pg2SqliteOptions,
    had_rls_tables: bool,
    context: &TranslationContext<'_, DB>,
) -> Result<Vec<(&'static str, Statement)>, crate::errors::Error> {
    let mut first_with_rls = false;
    if !had_rls_tables {
        for schema in schemas {
            if schema.has_rls_tables()? {
                first_with_rls = true;
                break;
            }
        }
    }
    let audit_table = first_with_rls
        .then(|| options.get_rls_audit_table_name())
        .flatten()
        .map(|name| ("the row-security audit table", generate_rls_audit_table(name)));
    let definer_stack = translated
        .iter()
        .flatten()
        .any(definer::uses_stack)
        .then(|| ("the definer owner stack", definer::stack_table()));
    let deferred_queue = (!context.deferred_triggers().is_empty())
        .then(deferred_constraint::queue_tables)
        .into_iter()
        .flatten()
        .map(|statement| ("the deferred constraint check queue", statement));
    let truncation_leftover = translated
        .iter()
        .flatten()
        .any(truncation::checks_every_trigger)
        .then(|| ("the leftover of a failed TRUNCATE", truncation::leftover_drop()));
    let mut prelude: Vec<_> = truncation_leftover
        .into_iter()
        .chain(audit_table)
        .chain(definer_stack)
        .chain(deferred_queue)
        .collect();
    if translated.iter().flatten().any(|statement| body_storage::uses_storage(statement, context)) {
        prelude.push(("the generated body storage", body_storage::table()));
        let mut referenced_inputs = BTreeSet::new();
        for statement in translated.iter().flatten() {
            let _ = walk_relations(statement, |name| {
                if let Some(ObjectNamePart::Identifier(identifier)) = name.0.last()
                    && identifier.value.starts_with("pg2sqlite_body_input_")
                {
                    referenced_inputs.insert(identifier.value.clone());
                }
                core::ops::ControlFlow::<()>::Continue(())
            });
        }
        prelude.extend(
            context
                .body_tables()
                .into_iter()
                .filter(|table| {
                    matches!(
                        table.name.0.last(),
                        Some(ObjectNamePart::Identifier(identifier))
                            if referenced_inputs.contains(&identifier.value)
                    )
                })
                .map(|table| ("a generated body input table", Statement::CreateTable(table))),
        );
    }
    Ok(prelude)
}

/// `PRAGMA foreign_keys = 1`, which is what makes SQLite enforce a foreign
/// key at all.
fn foreign_keys_pragma() -> Statement {
    pragma_on("foreign_keys")
}

/// `PRAGMA recursive_triggers = 1`, which makes SQLite fire a trigger for
/// the rows its own body writes.
fn recursive_triggers_pragma() -> Statement {
    pragma_on("recursive_triggers")
}

/// Quotes the reserved identifiers of `script`'s statements, the replay and
/// fresh-file forms among them, and puts in its setup the connection pragmas
/// they rely on.
fn finish_script(script: &mut Script, warnings: &mut Vec<crate::warnings::TranslationWarning>) {
    for statement in script
        .files
        .statements_mut()
        .chain(script.connection.iter_mut().flatten())
        .chain(script.functions.iter_mut().map(|function| &mut function.body))
        .chain(script.before_commit.iter_mut())
    {
        crate::impls::sqlite_precedence::group_operands(statement);
        crate::impls::sqlite_keywords::quote_reserved_identifiers(statement);
    }
    connection_pragmas(script, warnings);
}

/// Puts in `script`'s setup the connection pragmas its statements rely on.
fn connection_pragmas(
    script: &mut Script,
    warnings: &mut Vec<crate::warnings::TranslationWarning>,
) {
    // Connection state, so it governs every LIKE on the connection, including
    // hand-written ones.
    if !script.is_empty() {
        script.setup.push(case_sensitive_like_pragma());
    }
    if script.files.iter().any(statement_declares_foreign_key) {
        script.setup.insert(0, foreign_keys_pragma());
        warnings.push(foreign_key_pragma_warning());
    }
    // PostgreSQL fires a table's triggers for the rows a trigger body writes.
    if script
        .files
        .iter()
        .chain(script.connection.iter().flatten())
        .any(|statement| matches!(statement, Statement::CreateTrigger(_)))
    {
        script.setup.push(recursive_triggers_pragma());
    }
}

/// True when `statement` declares a foreign key, in a column's `REFERENCES`
/// clause or in a table constraint.
fn statement_declares_foreign_key(statement: &Statement) -> bool {
    let Statement::CreateTable(create_table) = statement else { return false };
    create_table
        .constraints
        .iter()
        .any(|constraint| matches!(constraint, sqlparser::ast::TableConstraint::ForeignKey(_)))
        || create_table.columns.iter().any(|column| {
            column.options.iter().any(|option| {
                matches!(option.option, sqlparser::ast::ColumnOption::ForeignKey { .. })
            })
        })
}

/// The warning a schema carrying a foreign key earns, since a connection that
/// skips the script's setup part leaves the key silently unenforced.
fn foreign_key_pragma_warning() -> crate::warnings::TranslationWarning {
    crate::warnings::TranslationWarning::LossyDowngrade {
        construct: "FOREIGN KEY".to_string(),
        from: "always enforced".to_string(),
        to: "enforced under PRAGMA foreign_keys".to_string(),
        location: crate::warnings::DowngradeLocation::Script,
        reason: "SQLite enforces a foreign key only while the connection carries PRAGMA \
                 foreign_keys = ON, which is off by default and is connection state rather than \
                 database state. The script's setup part sets it, and every connection that \
                 writes to the replica has to run that part, or the delete PostgreSQL refuses \
                 will leave an orphan row with no error."
            .to_string(),
    }
}

/// Registers names from the raw statement because translations can need a
/// declaration before sequential schema ingestion reaches it.
fn register_declared_object_name<DB: crate::catalog::Catalog>(
    statement: &Statement,
    context: &mut TranslationContext<'_, DB>,
) {
    let name = match statement {
        Statement::CreateTable(create_table) => Some(&create_table.name),
        Statement::CreateView(create_view) => Some(&create_view.name),
        Statement::CreateTrigger(create_trigger) => Some(&create_trigger.name),
        Statement::CreateIndex(create_index) => create_index.name.as_ref(),
        _ => None,
    };
    if let Some(name) = name {
        context.add_declared_object_name(last_ident_value_or_display(name));
    }

    if let Statement::CreateTrigger(create_trigger) = statement
        && let Some(exec_body) = &create_trigger.exec_body
    {
        context.add_trigger_function_name(last_ident_value_or_display(&exec_body.func_desc.name));
    }
}

/// Struct to translate between a `PostgreSQL` entry and a `SQLite` entry.
#[derive(Debug, Clone, Default)]
pub struct Pg2Sqlite {
    /// The set of `PostgreSQL` statements to be translated.
    pg_statements: Vec<Statement>,
    /// The text each of `pg_statements` was written as, at the same index.
    statement_texts: Vec<StatementText>,
}

/// Where a statement's text sits in the source text it was parsed from.
#[derive(Debug, Clone)]
struct StatementText {
    source: Arc<str>,
    start: usize,
    end: usize,
}

/// A statement of the batch together with the source text it was parsed
/// from, as [`Pg2Sqlite::source_statements`] yields it.
#[derive(Debug, Clone, Copy)]
pub struct SourceStatement<'a> {
    statement: &'a Statement,
    source: &'a str,
    start: usize,
    end: usize,
}

impl<'a> SourceStatement<'a> {
    /// The parsed statement.
    #[must_use]
    pub fn statement(&self) -> &'a Statement {
        self.statement
    }

    /// The statement as written, from its first token to its last, without
    /// the semicolon ending it.
    #[must_use]
    pub fn text(&self) -> &'a str {
        &self.source[self.start..self.end]
    }

    /// The whole text passed to the [`Pg2Sqlite::sql`] call that parsed the
    /// statement, which the line and column spans of its syntax tree count
    /// in.
    #[must_use]
    pub fn source(&self) -> &'a str {
        self.source
    }

    /// The byte offset of [`Self::text`] in [`Self::source`].
    #[must_use]
    pub fn offset(&self) -> usize {
        self.start
    }
}

/// Parses `sql` as PostgreSQL as [`Parser::parse_sql`] does, along with the
/// byte range of each statement's text in `sql`.
fn parse_with_ranges(sql: &str) -> Result<Vec<(Statement, usize, usize)>, ParserError> {
    let dialect = PostgreSqlDialect {};
    let mut parser = Parser::new(&dialect).try_with_sql(sql)?;
    let line_starts: Vec<usize> = core::iter::once(0)
        .chain(sql.match_indices('\n').map(|(newline, _)| newline + 1))
        .collect();
    let mut parsed = Vec::new();
    let mut expecting_statement_delimiter = false;
    loop {
        while parser.consume_token(&Token::SemiColon) {
            expecting_statement_delimiter = false;
        }
        let next = parser.peek_token_ref();
        if next.token == Token::EOF {
            break;
        }
        if expecting_statement_delimiter {
            return parser.expected_ref("end of statement", next);
        }
        let start = byte_offset(sql, &line_starts, next.span.start);
        let statement = parser.parse_statement()?;
        let end = byte_offset(sql, &line_starts, parser.get_current_token().span.end);
        parsed.push((statement, start, end));
        expecting_statement_delimiter = true;
    }
    Ok(parsed)
}

/// The byte offset in `text` of `location`, whose line counts from 1 among
/// the lines starting at `line_starts` and whose column counts characters
/// from 1.
fn byte_offset(text: &str, line_starts: &[usize], location: Location) -> usize {
    let index = |position: u64| usize::try_from(position.saturating_sub(1)).unwrap_or(usize::MAX);
    let Some(&line_start) = line_starts.get(index(location.line)) else { return text.len() };
    text[line_start..]
        .char_indices()
        .nth(index(location.column))
        .map_or(text.len(), |(offset, _)| line_start + offset)
}

const REASON_TABLE_EXISTS: &str = "a relation of that name already exists, where PostgreSQL answers `relation already exists, skipping` and \
     does nothing, so emitting nothing reproduces the server.";

/// The schemas the batch builds.
#[derive(Clone)]
struct Snapshots<DB: crate::catalog::Catalog> {
    /// The schema once every statement has run.
    schema: Rc<DB>,
    /// Snapshots taken before each column change, which bind the references
    /// written before that change.
    bindings: Vec<ColumnChange<DB>>,
    /// Snapshots taken before each `DROP INDEX`, which still hold its indexes.
    before_index_drops: Vec<(usize, Rc<DB>)>,
    /// Snapshots taken at each `CREATE TRIGGER`, which hold the function it
    /// runs and the names its body reaches where it fires, and after each
    /// `CREATE VIEW`, which hold the relations its query binds.
    declarations: Vec<(usize, Rc<DB>)>,
    /// The schemas on either side of each statement a live trigger's
    /// translation can depend on.
    events: Vec<EventSnapshots<DB>>,
    /// The schemas bodies bind their keys against on either side of each
    /// event, one shared snapshot for each run of snapshots binding equal
    /// keys.
    key_bindings: Vec<(Rc<DB>, Rc<DB>)>,
}

/// The schema `input` finishes as, the one `snapshots` holds unless
/// finishing rolls back a transaction left open.
fn finished_schema<I: Ingestion>(
    input: I,
    snapshots: &Snapshots<I::Catalog>,
) -> Result<Rc<I::Catalog>, crate::errors::Error> {
    Ok(input.finish()?.map_or_else(|| Rc::clone(&snapshots.schema), Rc::new))
}

/// The schemas before and after statement `index`.
#[derive(Clone)]
struct EventSnapshots<DB: crate::catalog::Catalog> {
    index: usize,
    before: Rc<DB>,
    after: Rc<DB>,
}

/// The snapshot of `snapshots` taken at statement `index`.
fn snapshot_at<DB: crate::catalog::Catalog>(
    snapshots: &[(usize, Rc<DB>)],
    index: usize,
) -> Option<&DB> {
    snapshots.iter().find(|(position, _)| *position == index).map(|(_, schema)| &**schema)
}

/// The snapshot of the state `input` holds, `current` keeping the one taken
/// since `input` last changed.
fn shared_snapshot<I: Ingestion>(
    input: &mut I,
    current: &mut Option<Rc<I::Catalog>>,
) -> Result<Rc<I::Catalog>, crate::errors::Error> {
    if let Some(snapshot) = current {
        return Ok(Rc::clone(snapshot));
    }
    let snapshot = Rc::new(input.snapshot()?);
    *current = Some(Rc::clone(&snapshot));
    Ok(snapshot)
}

/// A statement changing a table's columns, and the schema before it.
#[derive(Clone)]
struct ColumnChange<DB: crate::catalog::Catalog> {
    index: usize,
    before: Rc<DB>,
}

impl<DB: crate::catalog::Catalog> Snapshots<DB> {
    fn position<'s, 'c>(
        &'s self,
        index: usize,
        context: &'s TranslationContext<'c, DB>,
    ) -> Position<'s, 'c, DB> {
        Position { index, schema: &self.schema, binding: self.written(index), context }
    }

    /// Every schema the batch builds.
    fn schemas(&self) -> impl Iterator<Item = &DB> {
        self.held().map(|schema| &**schema)
    }

    /// The schemas [`Self::schemas`] reads, each shared.
    fn held(&self) -> impl Iterator<Item = &Rc<DB>> {
        core::iter::once(&self.schema)
            .chain(self.bindings.iter().map(|change| &change.before))
            .chain(self.before_index_drops.iter().map(|(_, schema)| schema))
            .chain(self.declarations.iter().map(|(_, schema)| schema))
            .chain(self.events.iter().flat_map(|event| [&event.before, &event.after]))
    }

    /// The schema a column reference in statement `index` binds against.
    fn binding(&self, index: usize) -> &DB {
        self.bindings
            .iter()
            .find(|change| change.index > index)
            .map_or(&*self.schema, |change| &*change.before)
    }

    /// The schema statement `index` was written against.
    fn written(&self, index: usize) -> &DB {
        snapshot_at(&self.before_index_drops, index)
            .or_else(|| snapshot_at(&self.declarations, index))
            .unwrap_or_else(|| self.binding(index))
    }

    /// The key declarations present before statement `index`.
    fn body_key_schema(&self, index: usize) -> &DB {
        match self.events.iter().position(|event| event.index >= index) {
            Some(position) => &self.key_bindings[position].0,
            None => {
                self.key_bindings.last().map_or_else(|| self.written(index), |(_, after)| after)
            }
        }
    }

    /// The key declarations present after statement `index`.
    fn body_key_schema_after(&self, index: usize) -> &DB {
        match self.events.iter().position(|event| event.index == index) {
            Some(position) => &self.key_bindings[position].1,
            None => self.body_key_schema(index),
        }
    }

    /// Settles [`Self::key_bindings`] once every event is known, reading the
    /// keys of a snapshot only past a statement of `statements`, the batch,
    /// that can change them, and classing in `classes` each snapshot that
    /// starts a run of equal keys.
    ///
    /// # Errors
    ///
    /// Fails when a snapshot cannot resolve a foreign key.
    fn settle_key_bindings(
        &mut self,
        statements: &[Statement],
        classes: &mut KeyClasses,
    ) -> Result<(), crate::errors::Error> {
        let mut settled: Vec<Rc<DB>> = Vec::with_capacity(2 * self.events.len());
        // The last settled snapshot with the class of its keys, and how many
        // statements of the batch the last snapshot holds.
        let mut bound: Option<(Rc<DB>, usize)> = None;
        let mut held = 0;
        let sides = self
            .events
            .iter()
            .flat_map(|event| [(event.index, &event.before), (event.index + 1, &event.after)]);
        for (holds, snapshot) in sides {
            let since = core::mem::replace(&mut held, holds);
            let shared = match bound.take() {
                Some(last) if statements[since..holds].iter().all(keeps_bound_keys) => last,
                last => {
                    let keys = BoundKeys::of(&**snapshot)?;
                    match last {
                        Some((last, class)) if *classes.bound(class) == keys => (last, class),
                        _ => (Rc::clone(snapshot), classes.classify(address(snapshot), keys)),
                    }
                }
            };
            settled.push(Rc::clone(&shared.0));
            bound = Some(shared);
        }
        let mut sides = settled.into_iter();
        self.key_bindings = core::iter::from_fn(|| Some((sides.next()?, sides.next()?))).collect();
        Ok(())
    }

    /// The schemas on either side of statement `index`, when live triggers can
    /// depend on it.
    fn event(&self, index: usize) -> Option<&EventSnapshots<DB>> {
        self.events.iter().find(|event| event.index == index)
    }
}

/// Whether applying `statement` leaves the foreign keys every schema binds
/// bodies against as they were, judged by its kind alone. Every kind not
/// named here, and every `CASCADE`, counts as changing them.
fn keeps_bound_keys(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTrigger(_)
        | Statement::CreateFunction(_)
        | Statement::CreatePolicy(_)
        | Statement::AlterPolicy(_)
        | Statement::CreateRole(_)
        | Statement::AlterRole { .. }
        | Statement::GrantRole(_)
        | Statement::Grant(_)
        | Statement::Comment { .. }
        | Statement::AlterFunction(AlterFunction {
            operation: AlterFunctionOperation::OwnerTo(_) | AlterFunctionOperation::Actions { .. },
            ..
        }) => true,
        Statement::DropTrigger(drop) => drop.option != Some(ReferentialAction::Cascade),
        Statement::DropPolicy(drop) => drop.drop_behavior != Some(DropBehavior::Cascade),
        Statement::Revoke(revoke) => revoke.cascade != Some(CascadeOption::Cascade),
        Statement::RevokeRole(revoke) => revoke.cascade != Some(CascadeOption::Cascade),
        Statement::AlterTable(alter_table) => {
            alter_table.operations.iter().all(|operation| {
                matches!(
                    operation,
                    AlterTableOperation::EnableRowLevelSecurity
                        | AlterTableOperation::DisableRowLevelSecurity
                        | AlterTableOperation::ForceRowLevelSecurity
                        | AlterTableOperation::NoForceRowLevelSecurity
                        | AlterTableOperation::OwnerTo { .. }
                )
            })
        }
        _ => false,
    }
}

/// The pass-through view standing for the table `create_table`, with the
/// columns the table holds once statement `at` of the batch has run, until
/// the relations and columns its final view reads exist.
fn pass_through_view<DB: crate::catalog::Catalog>(
    snapshots: &Snapshots<DB>,
    context: &TranslationContext<'_, DB>,
    at: usize,
    create_table: &sqlparser::ast::CreateTable,
) -> Result<Vec<Statement>, crate::errors::Error> {
    // No statement drops or renames a table, so every schema after its
    // creation holds it.
    let written = snapshots.binding(at);
    let table = crate::impls::object_name::resolve_declared_table(written, written, create_table)?
        .expect("the batch's schema holds every table it creates");
    // The final view's triggers forward the same defaults and already reported
    // what translating them warns about.
    crate::impls::translator_impls::rls::generate_pass_through_view_statements(
        table,
        written,
        &context.with_written_schema(written),
        &mut |_| {},
    )
}

struct PreparedSchema<'a, DB: crate::catalog::Catalog> {
    /// The statements as written, with each unnamed index given its name.
    sources: Cow<'a, [Statement]>,
    schema: Rc<DB>,
    options: Pg2SqliteOptions,
    snapshots: Snapshots<DB>,
    had_rls_tables: bool,
    initial_schema: Option<Rc<DB>>,
    complete: bool,
    dispositions: Vec<crate::impls::transaction_blocks::Disposition>,
}

impl<DB: crate::catalog::Catalog> PreparedSchema<'_, DB> {
    /// The translation context for this batch, borrowing `options`.
    fn context<'a>(&self, options: &'a Pg2SqliteOptions) -> TranslationContext<'a, DB> {
        if self.complete {
            TranslationContext::with_complete_schema(options)
        } else {
            TranslationContext::new(options)
        }
    }

    /// The schemas the batch builds, each shared.
    fn held(&self) -> Vec<Rc<DB>> {
        core::iter::once(&self.schema).chain(self.snapshots.held()).map(Rc::clone).collect()
    }

    /// This preparation under `options`, sharing its schemas.
    fn under(&self, options: Pg2SqliteOptions) -> Self {
        Self {
            sources: self.sources.clone(),
            schema: Rc::clone(&self.schema),
            options,
            snapshots: self.snapshots.clone(),
            had_rls_tables: self.had_rls_tables,
            initial_schema: self.initial_schema.clone(),
            complete: self.complete,
            dispositions: self.dispositions.clone(),
        }
    }
}

struct PreparedStatements<'a, DB: crate::catalog::Catalog> {
    sources: Cow<'a, [Statement]>,
    schema: Rc<DB>,
    /// The copy of the starting schema the statements were translated
    /// against, which results the batch cache keeps are read against.
    initial_schema: Option<Rc<DB>>,
    statements: Vec<Vec<Statement>>,
    /// Tables the translation adds before the source's statements.
    prelude: Vec<Statement>,
    warnings: Vec<crate::warnings::TranslationWarning>,
    dispositions: Vec<crate::impls::transaction_blocks::Disposition>,
    /// The functions the acting role may call, registered under their
    /// PostgreSQL names.
    client_functions: Vec<HelperFunction>,
}

/// A role and what the translation acting as it answers.
pub(crate) type RoleTranslation<'r> = (
    &'r str,
    Result<
        (crate::warnings::TranslationReport, crate::manifest::TranslationManifest),
        crate::errors::Error,
    >,
);

/// Each statement's emitted statements and the warnings the translation
/// raised.
type TranslatedUnits = (Vec<Vec<Statement>>, Vec<crate::warnings::TranslationWarning>);

#[derive(PartialEq)]
struct PreparedTranslation {
    script: Script,
    warnings: Vec<crate::warnings::TranslationWarning>,
}

/// A translated batch once its objects are placed, before the history forms
/// are built.
struct PlacedBatch<'b, 'c, DB: crate::catalog::Catalog> {
    /// The schema the batch leaves.
    schema: &'b DB,
    sources: &'b [Statement],
    /// The statements each of `sources` emits.
    statements: &'b [Vec<Statement>],
    prelude: &'b [Statement],
    placed: &'b crate::history::placement::Placed,
    context: &'b TranslationContext<'c, DB>,
}

/// Where in the batch a statement is translated.
struct Position<'s, 'c, DB: crate::catalog::Catalog> {
    index: usize,
    /// The batch's schema, which holds the replica's shape.
    schema: &'s DB,
    /// The schema the statement was written against.
    binding: &'s DB,
    context: &'s TranslationContext<'c, DB>,
}

#[expect(clippy::expl_impl_clone_on_copy, reason = "a derive would bound DB: Clone")]
impl<DB: crate::catalog::Catalog> Clone for Position<'_, '_, DB> {
    fn clone(&self) -> Self {
        *self
    }
}

impl<DB: crate::catalog::Catalog> Copy for Position<'_, '_, DB> {}

/// What the statements translated so far leave live.
#[derive(Default)]
struct Trackers {
    trigger_slots: TriggerSlots,
    marker_tables: MarkerTables,
    overlay_mirrors: OverlayMirrors,
    shape_triggers: Vec<Rc<crate::options::TableTrigger>>,
    key_checks: KeyChecks,
}

/// A reshape's statements, the schema the replica held before it with the
/// keys bodies bound against, the tables whose shape it changes, and the
/// captures body statements keep before and after it.
type Reshaped<'s, DB> =
    (Vec<Statement>, (&'s DB, &'s DB), Vec<ObjectName>, (Rc<Captures>, Rc<Captures>));

/// The physical shape and its written key metadata.
type ReplicaShape<'s, DB> = (&'s DB, &'s DB);

impl Trackers {
    /// Installs each shared slot in the last unit that contributed a key.
    fn finish_declarations<'s, 'c: 's, DB: crate::catalog::Catalog>(
        &mut self,
        translated: &mut [Vec<Statement>],
        dispatchers: &mut BTreeSet<ObjectName>,
        position: impl Fn(usize) -> Position<'s, 'c, DB>,
    ) -> Result<(), crate::errors::Error> {
        for (index, slots) in self.trigger_slots.take_pending() {
            let at = position(index);
            let written = at.context.with_written_schema(at.binding);
            let mut emitted = self.trigger_slots.rebuild_keys(slots, at.schema, &written)?;
            self.follow_generated(&mut emitted, at)?;
            body_storage::append_dispatchers(&mut emitted, at.context, dispatchers);
            translated[index].extend(emitted);
        }
        Ok(())
    }

    fn follow_generated<DB: crate::catalog::Catalog>(
        &mut self,
        emitted: &mut Vec<Statement>,
        at: Position<'_, '_, DB>,
    ) -> Result<(), crate::errors::Error> {
        self.overlay_mirrors.follow(emitted, at.schema, at.context)?;
        self.marker_tables.create_named(emitted);
        Ok(())
    }

    /// `statement` translated at `at`.
    fn translate<DB: crate::catalog::Catalog>(
        statement: &Statement,
        at: Position<'_, '_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, crate::errors::Error> {
        let written = at.context.with_written_schema(at.binding);
        let written =
            written.with_declaration(Declaration::Statement { statement, schema: at.binding });
        column_access::resolve_columns(statement, at.binding, &written)?
            .translated(statement.translate_with_warnings(at.schema, &written, emit), &written)
    }

    /// Updates generated objects for the captures moving between body-key
    /// states.
    fn reshape<'a, 's: 'a, DB: crate::catalog::Catalog>(
        &mut self,
        applied: &mut Option<ReplicaShape<'s, DB>>,
        (shape, binding): ReplicaShape<'s, DB>,
        boundary: &[Statement],
        at: Position<'a, '_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<Reshaped<'s, DB>>, crate::errors::Error> {
        let triggers_changed = self.shape_triggers != at.context.live_table_triggers();
        let previous_triggers = triggers_changed.then(|| {
            core::mem::replace(&mut self.shape_triggers, at.context.live_table_triggers().to_vec())
        });
        let binding_changed =
            applied.as_ref().is_some_and(|(_, held)| !core::ptr::eq(*held, binding));
        let Some((before, held_binding)) = applied.replace((shape, binding)).filter(|(held, _)| {
            triggers_changed || binding_changed || !core::ptr::eq(*held, shape)
        }) else {
            return Ok(None);
        };
        let at = Position { schema: shape, ..at };
        let before_context = at.context.with_table_triggers(
            previous_triggers.as_deref().unwrap_or(at.context.live_table_triggers()),
        );
        let held_context = before_context.with_body_key_schema(held_binding);
        let target_context = at.context.with_body_key_schema(binding);
        let held_captures = Captures::of(before, &held_context)?;
        let captures = Captures::of(shape, &target_context)?;
        let (mut reshaped, tables) = {
            table_shape::reshaped(
                (before, shape),
                held_captures.moved(&captures),
                boundary,
                &mut |statement, schema, side| {
                    let mut warnings = Vec::new();
                    let context = match side {
                        table_shape::ReplicaSide::Held => &held_context,
                        table_shape::ReplicaSide::Target => &target_context,
                    };
                    let translated = Self::translate(
                        statement,
                        Position { schema, binding: schema, context, ..at },
                        &mut |warning| warnings.push(warning),
                    )?;
                    Ok((translated, warnings))
                },
                emit,
            )?
        };
        self.trigger_slots.follow_emitted(
            &mut reshaped,
            shape,
            &at.context.with_written_schema(binding),
        )?;
        self.follow_generated(&mut reshaped, at)?;
        if let Some((drop, mut created)) = self.key_checks.follow(&captures)? {
            reshaped.insert(0, drop);
            reshaped.append(&mut created);
        }
        Ok(Some((reshaped, (before, held_binding), tables, (held_captures, captures))))
    }

    /// The statements taking each of `reemissions` off at `before`, every
    /// drop followed before any create, as the drops run first.
    fn drop_reemitted<DB: crate::catalog::Catalog>(
        &mut self,
        reemissions: &[Reemission],
        before: Position<'_, '_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, crate::errors::Error> {
        let mut statements = Vec::new();
        for reemission in reemissions {
            let mut dropped = Self::translate(&reemission.drop, before, &mut *emit)?;
            self.follow(&reemission.drop, &mut dropped, before, &reemission.created)?;
            statements.append(&mut dropped);
        }
        Ok(statements)
    }

    /// The statements creating each of `reemissions` again at `after`, with
    /// the warnings their translations reported sent to `emit`.
    fn create_reemitted<DB: crate::catalog::Catalog>(
        &mut self,
        reemissions: Vec<Reemission>,
        after: Position<'_, '_, DB>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, crate::errors::Error> {
        let mut statements = Vec::new();
        for reemission in reemissions {
            for warning in reemission.warnings {
                emit(warning);
            }
            let mut created = reemission.rendered;
            self.follow(&reemission.create, &mut created, after, &[])?;
            statements.append(&mut created);
        }
        Ok(statements)
    }

    /// Follows `emitted`, `statement`'s translation, dropping each of
    /// `superseded` it leaves alone.
    ///
    /// `superseded` names SQLite triggers `statement` takes off.
    fn follow<DB: crate::catalog::Catalog>(
        &mut self,
        statement: &Statement,
        emitted: &mut Vec<Statement>,
        at: Position<'_, '_, DB>,
        superseded: &[ObjectName],
    ) -> Result<(), crate::errors::Error> {
        let written = at.context.with_written_schema(at.binding);
        self.trigger_slots.apply(statement, at.index, emitted, at.schema, &written)?;
        let named: BTreeSet<String> = emitted
            .iter()
            .filter_map(|emitted| {
                match emitted {
                    Statement::CreateTrigger(create) => Some(folded(&create.name)),
                    Statement::DropTrigger(drop) => Some(folded(&drop.trigger_name)),
                    _ => None,
                }
            })
            .collect();
        let left: Vec<Statement> = superseded
            .iter()
            .filter(|name| !named.contains(&folded(name)))
            .map(|name| {
                Statement::DropTrigger(DropTrigger {
                    if_exists: true,
                    trigger_name: name.clone(),
                    table_name: None,
                    option: None,
                })
            })
            .collect();
        emitted.extend(left);
        self.overlay_mirrors.follow(emitted, at.schema, at.context)?;
        self.marker_tables.create_named(emitted);
        Ok(())
    }
}

/// Translates `statement` at `at`, re-emitting around it each live trigger
/// whose translation it changes.
///
/// `sides` are the positions before and after the statement, present when a
/// trigger can depend on it.
fn translate_followed<DB: crate::catalog::Catalog>(
    statement: &Statement,
    at: Position<'_, '_, DB>,
    sides: Option<(Position<'_, '_, DB>, Position<'_, '_, DB>)>,
    trackers: &mut Trackers,
    follower: &mut TriggerFollower,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let captures = |side: Position<'_, '_, DB>| {
        Captures::of(side.schema, &side.context.with_written_schema(side.binding))
    };
    // The check trigger follows the captures the triggers translated here read.
    let (reemissions, checked) = match sides {
        Some((before, after)) if !follower.is_empty() && TriggerFollower::is_event(statement) => {
            let checked = captures(after)?;
            let reemissions = follower.reemissions(
                statement,
                (before.binding, after.binding),
                (&*captures(before)?, &checked),
                &mut |source, sink| Trackers::translate(source, after, sink),
            )?;
            (reemissions, Some(checked))
        }
        _ => {
            let checked = match statement {
                Statement::CreateTrigger(_) => Some(captures(at)?),
                _ => None,
            };
            (Vec::new(), checked)
        }
    };
    let (key_checks_drop, mut key_checks_created) =
        match checked.map(|checked| trackers.key_checks.follow(&checked)).transpose()?.flatten() {
            Some((drop, created)) => (Some(drop), created),
            None => (None, Vec::new()),
        };
    let mut emitted: Vec<Statement> = key_checks_drop.into_iter().collect();
    if let Some((before, _)) = sides {
        emitted.append(&mut trackers.drop_reemitted(&reemissions, before, &mut *emit)?);
    }
    // A dropped or replaced trigger takes every SQLite trigger it created.
    let replaced = match statement {
        Statement::DropTrigger(drop) => Some((&drop.trigger_name, drop.table_name.as_ref())),
        Statement::CreateTrigger(create) if create.or_replace => {
            Some((&create.name, Some(&create.table_name)))
        }
        _ => None,
    };
    let superseded = match replaced {
        Some((name, table)) => follower.created(name, table),
        None => Vec::new(),
    };
    let mut own = Trackers::translate(statement, at, &mut *emit)?;
    let rendered =
        if matches!(statement, Statement::CreateTrigger(_)) { own.clone() } else { Vec::new() };
    trackers.follow(statement, &mut own, at, &superseded)?;
    follower.follow(statement, &rendered);
    emitted.append(&mut own);
    if let Some((_, after)) = sides {
        emitted.append(&mut trackers.create_reemitted(reemissions, after, emit)?);
    }
    emitted.append(&mut key_checks_created);
    Ok(emitted)
}

/// The statements moving the replica from the shape `applied` holds to
/// `shape`, as [`Trackers::reshape`] gives them, followed by each live
/// trigger on a table whose shape changes, re-emitted as that shape takes it.
///
/// `boundary` is what the statement being translated emitted.
fn reshape_followed<'a, 's: 'a, DB: crate::catalog::Catalog>(
    (trackers, follower): (&mut Trackers, &mut TriggerFollower),
    (applied, shape): (&mut Option<ReplicaShape<'s, DB>>, ReplicaShape<'s, DB>),
    boundary: &[Statement],
    at: Position<'a, '_, DB>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let Some((mut emitted, (held, held_binding), tables, captures)) =
        trackers.reshape(applied, shape, boundary, at, &mut *emit)?
    else {
        return Ok(Vec::new());
    };
    if follower.is_empty() {
        return Ok(emitted);
    }
    // A grant or revoke between the two shapes changes which triggers the
    // acting role fires, and so which the replica holds.
    let unfired = |schema| crate::impls::translator_impls::unfired::unfired(schema, at.context);
    let (unfired_before, unfired_after) = (unfired(held)?, unfired(shape.0)?);
    let flipped: BTreeSet<_> = unfired_before.flipped(&unfired_after).collect();
    if tables.is_empty() && flipped.is_empty() {
        return Ok(emitted);
    }
    let before_context = at.context.with_body_key_schema(held_binding);
    let after_context = at.context.with_body_key_schema(shape.1);
    let before = Position { schema: held, binding: held, context: &before_context, ..at };
    let after = Position { schema: shape.0, binding: shape.0, context: &after_context, ..at };
    let reemissions = follower.reshaped(
        (&tables, &flipped),
        (&captures.0, &captures.1),
        &mut |source, sink| Trackers::translate(source, after, sink),
    )?;
    let followed_names: BTreeSet<String> = reemissions
        .iter()
        .flat_map(|reemission| &reemission.rendered)
        .filter_map(|statement| {
            match statement {
                Statement::CreateTrigger(trigger) => Some(folded(&trigger.name)),
                _ => None,
            }
        })
        .collect();
    if !followed_names.is_empty() {
        emitted.retain(|statement| {
            !matches!(statement, Statement::CreateTrigger(trigger)
                if followed_names.contains(&folded(&trigger.name)))
        });
    }
    let mut before_changes = trackers.drop_reemitted(&reemissions, before, &mut *emit)?;
    emitted.append(&mut trackers.create_reemitted(reemissions, after, emit)?);
    if before_changes.is_empty() {
        return Ok(emitted);
    }
    before_changes.extend(emitted);
    Ok(before_changes)
}

/// The positions before and after a statement, as [`translate_followed`]
/// takes them.
type Sides<'a, 'c, DB> = Option<(Position<'a, 'c, DB>, Position<'a, 'c, DB>)>;

/// Translates `statement` at `at`, with the reshape moving the replica from
/// the shape `applied` holds to `shape`.
///
/// `sides` are as [`translate_followed`] takes them.
fn translate_shaped<'a, 's: 'a, DB: crate::catalog::Catalog>(
    (trackers, follower): (&mut Trackers, &mut TriggerFollower),
    (applied, (shape, binding)): (
        &mut Option<ReplicaShape<'s, DB>>,
        (ReplicaShape<'s, DB>, &'s DB),
    ),
    statement: &Statement,
    (at, sides): (Position<'a, '_, DB>, Sides<'a, '_, DB>),
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let mut emitted = Vec::new();
    if !matches!(statement, Statement::DropTrigger(_)) {
        emitted = reshape_followed((trackers, follower), (applied, shape), &[], at, &mut *emit)?;
    }
    let mut own = translate_followed(statement, at, sides, trackers, follower, &mut *emit)?;
    let reshaped =
        reshape_followed((trackers, follower), (applied, (shape.0, binding)), &own, at, emit)?;
    own.extend(reshaped);
    emitted.append(&mut own);
    Ok(emitted)
}

fn continues_declarations(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(table) => table.query.is_none(),
        Statement::Grant(_) | Statement::Revoke(_) => true,
        _ => false,
    }
}

impl Pg2Sqlite {
    /// Refuses the first `ALTER VIEW ... AS` of `statements`.
    fn reject_alter_view_as(statements: &[Statement]) -> Result<(), crate::errors::Error> {
        match statements.iter().find(|statement| {
            matches!(
                statement,
                Statement::AlterView(sqlparser::ast::AlterView {
                    operation: sqlparser::ast::AlterViewOperation::As { .. },
                    ..
                })
            )
        }) {
            Some(alter_view_as) => {
                Err(crate::impls::shared_helpers::alter_view_as_refusal(alter_view_as))
            }
            None => Ok(()),
        }
    }

    fn build_translation_schema(
        statements: Vec<Statement>,
    ) -> Result<ParserDB, crate::errors::Error> {
        let mut input = local_ingestor(None, None, None)?;
        for statement in statements {
            input = input.apply_statement(statement)?;
        }
        Ok(sql_traits::structs::ParserDBIngestor::finish(input))
    }

    pub(crate) fn schema_statement_is_ignored(statement: &Statement) -> bool {
        match statement {
            Statement::CreateTrigger(_) | Statement::DropTrigger(_) => true,
            Statement::Drop { object_type, .. } => {
                !matches!(object_type, ObjectType::Table | ObjectType::View | ObjectType::Index)
            }
            _ => false,
        }
    }

    /// Whether a statement changes a table's columns, which can change what a
    /// column reference written before it binds to. The batch keeps one
    /// snapshot for translation, so the history records one more before
    /// each such statement for binding references.
    fn changes_columns(statement: &Statement) -> bool {
        let Statement::AlterTable(alter_table) = statement else { return false };
        alter_table.operations.iter().any(|operation| {
            matches!(
                operation,
                AlterTableOperation::AddColumn { .. } | AlterTableOperation::AlterColumn { .. }
            )
        })
    }

    /// Whether a statement adds a foreign key to an existing table, which the
    /// history snapshots so the key reads as the last its table holds.
    fn adds_foreign_key(statement: &Statement) -> bool {
        matches!(statement, Statement::AlterTable(alter_table)
            if crate::impls::translator_impls::hidden_referenced_rows::keys_added_by(alter_table) > 0)
    }

    fn manifest_statement_needs_translation(statement: &Statement) -> bool {
        !matches!(
            statement,
            Statement::Query(_)
                | Statement::Insert(_)
                | Statement::Update(_)
                | Statement::Delete(_)
                | Statement::Merge(_)
                | Statement::Truncate(_)
                | Statement::Copy { .. }
        ) && !is_data_movement_statement(statement)
    }

    /// The PostgreSQL statements added so far.
    #[cfg(feature = "parity")]
    pub(crate) fn statements(&self) -> &[Statement] {
        &self.pg_statements
    }

    /// The PostgreSQL statements added so far, each with the source text it
    /// was parsed from.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// let translator =
    ///     Pg2Sqlite::default().sql("CREATE TABLE t (a INT); CREATE INDEX i ON t (a);")?;
    /// let texts: Vec<_> = translator.source_statements().map(|statement| statement.text()).collect();
    /// assert_eq!(texts, ["CREATE TABLE t (a INT)", "CREATE INDEX i ON t (a)"]);
    /// # Ok::<(), pg2sqlite::errors::Error>(())
    /// ```
    pub fn source_statements(&self) -> impl Iterator<Item = SourceStatement<'_>> {
        self.pg_statements.iter().zip(&self.statement_texts).map(|(statement, text)| {
            SourceStatement { statement, source: &text.source, start: text.start, end: text.end }
        })
    }

    /// Parses `sql` as PostgreSQL and appends the resulting statements, each
    /// keeping `sql` as the source text [`Self::source_statements`] yields.
    ///
    /// # Errors
    ///
    /// Returns an error if parsing fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// let translator = Pg2Sqlite::default().sql("CREATE TABLE t (a INT);").unwrap();
    /// ```
    pub fn sql(mut self, sql: &str) -> Result<Self, crate::errors::Error> {
        if sql.contains('\0') {
            return Err(crate::errors::Error::unsupported_source_syntax(
                "the source text carries a NUL byte. PostgreSQL's wire protocol sends query \
                 text as a NUL-terminated string, so a server could never read past that byte, \
                 and a NUL inside a quoted literal would truncate the statement there instead \
                 of ending the quote. Remove the byte from the source.",
            ));
        }
        let parsed = parse_with_ranges(sql).map_err(|source| {
            crate::errors::Error::from(crate::errors::SqlParseError::new(sql.to_owned(), source))
        })?;
        let source: Arc<str> = Arc::from(sql);
        self.pg_statements.reserve(parsed.len());
        self.statement_texts.reserve(parsed.len());
        for (statement, start, end) in parsed {
            self.pg_statements.push(statement);
            self.statement_texts.push(StatementText { source: Arc::clone(&source), start, end });
        }
        Ok(self)
    }

    /// Reads and parses a PostgreSQL SQL file, appending the statements.
    ///
    /// Only available with the `std` feature.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or parsed.
    #[cfg(feature = "std")]
    pub fn file<P: AsRef<std::path::Path>>(self, path: P) -> Result<Self, crate::errors::Error> {
        let path = path.as_ref();
        let content = std::fs::read_to_string(path)?;
        self.sql(&content)
    }

    /// Loads all `up.sql` migrations found recursively under `directory`.
    ///
    /// Only available with the `std` feature.
    ///
    /// # Errors
    ///
    /// Returns an error if any migration cannot be read or parsed.
    #[cfg(feature = "std")]
    pub fn ups<P: AsRef<std::path::Path>>(directory: P) -> Result<Self, crate::errors::Error> {
        let up_sql_paths = Self::sorted_up_sql_paths(directory.as_ref())?;
        Self::from_migration_paths(up_sql_paths)
    }

    /// Loads `up.sql` migrations under `directory`, stopping at and including
    /// `stop_at`.
    ///
    /// Only available with the `std` feature.
    ///
    /// # Errors
    ///
    /// Returns an error if any migration cannot be read, parsed, or if
    /// `stop_at` is not found.
    #[cfg(feature = "std")]
    pub fn ups_until<D: AsRef<std::path::Path>, S: AsRef<std::path::Path>>(
        directory: D,
        stop_at: S,
    ) -> Result<Self, crate::errors::Error> {
        let up_sql_paths = Self::sorted_up_sql_paths(directory.as_ref())?;
        let stop_index = Self::find_stop_migration_index(&up_sql_paths, stop_at.as_ref())?;
        Self::from_migration_paths(up_sql_paths.iter().take(stop_index + 1))
    }

    #[cfg(feature = "std")]
    fn sorted_up_sql_paths(
        directory: &std::path::Path,
    ) -> Result<Vec<PathBuf>, crate::errors::Error> {
        let mut up_sql_paths = Vec::new();
        Self::collect_up_sql_paths(directory, &mut up_sql_paths)?;
        up_sql_paths.sort();
        Ok(up_sql_paths)
    }

    #[cfg(feature = "std")]
    fn find_stop_migration_index(
        up_sql_paths: &[PathBuf],
        stop_at: &std::path::Path,
    ) -> Result<usize, crate::errors::Error> {
        let stop_at = std::fs::canonicalize(stop_at)?;

        for (index, path) in up_sql_paths.iter().enumerate() {
            if std::fs::canonicalize(path)? == stop_at {
                return Ok(index);
            }
        }

        Err(crate::errors::Error::MigrationNotFound { path: stop_at.display().to_string() })
    }

    #[cfg(feature = "std")]
    fn from_migration_paths<I, P>(paths: I) -> Result<Self, crate::errors::Error>
    where
        I: IntoIterator<Item = P>,
        P: AsRef<std::path::Path>,
    {
        let mut translator = Self::default();
        for path in paths {
            translator = translator.file(path)?;
        }
        Ok(translator)
    }

    #[cfg(feature = "std")]
    fn collect_up_sql_paths(
        directory: &std::path::Path,
        paths: &mut Vec<PathBuf>,
    ) -> Result<(), crate::errors::Error> {
        // We iterate recursively over the migrations directory. Symlinks
        // are skipped so a directory-symlink loop (or a copy alias) does
        // not surface the same `up.sql` twice, which sql-traits now
        // rejects with TableLookupConflict during schema build.
        for entry in std::fs::read_dir(directory)? {
            let entry = entry?;
            let file_type = entry.file_type()?;
            if file_type.is_symlink() {
                continue;
            }
            let path = entry.path();
            if file_type.is_file() {
                if let Some(file_name) = path.file_name()
                    && file_name == "up.sql"
                {
                    paths.push(path);
                }
            } else if file_type.is_dir() {
                Self::collect_up_sql_paths(&path, paths)?;
            }
        }
        Ok(())
    }

    /// What a local translation applies the batch's statements to, starting
    /// from `initial_schema` when one is given.
    pub(crate) fn local(
        initial_schema: Option<&ParserDB>,
    ) -> impl FnOnce(
        &Pg2SqliteOptions,
    ) -> Result<sql_traits::structs::ParserDBIngestor, crate::errors::Error>
    + '_ {
        move |options| {
            local_ingestor(
                initial_schema,
                options.get_schema_owner_role(),
                options.get_deployment().and_then(Deployment::default_time_zone),
            )
        }
    }

    /// The schemas the batch builds under `options` from `initial_schema`,
    /// applying its statements to what `open` answers, with the key classes
    /// they bind left in `shared`.
    fn prepare_schema<I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&I::Catalog>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
        shared: &mut RoleIndependent,
    ) -> Result<PreparedSchema<'_, I::Catalog>, crate::errors::Error> {
        let statements = &self.pg_statements;
        crate::impls::translator_impls::rls::ensure_usable_rls_table_suffix(options)?;
        crate::impls::session_variable::check_mappings(options)?;
        crate::impls::session_variable::check_runtime_role(options)?;
        crate::impls::refused_changes::reject_drops_and_renames(statements)?;
        crate::impls::translator_impls::create_table::reject_commit_dispositions(statements)?;
        crate::impls::translator_impls::create_trigger::reject_firing_changes(statements)?;
        if initial_schema.is_some() {
            crate::impls::refused_changes::reject_schema_changes(statements)?;
        }
        Self::reject_alter_view_as(statements)?;
        let mut dispositions = crate::impls::transaction_blocks::analyse(statements)?;

        let mut options = options.clone();
        let had_rls_tables = match initial_schema {
            Some(schema) => sql_traits::traits::DatabaseLike::has_rls_tables(schema)?,
            None => false,
        };
        let complete = initial_schema.is_some();
        let initial_namespace = initial_schema.cloned().map(Rc::new);
        let input = open(&options)?;
        // A batch over an existing schema creates no trigger and changes
        // nothing a trigger of that schema reads.
        let follows_triggers =
            statements.iter().any(|statement| matches!(statement, Statement::CreateTrigger(_)));
        let mut sources = Cow::Borrowed(statements.as_slice());
        let (input, mut snapshots) = Self::prepare_snapshots(
            self.source_statements(),
            (&mut sources, &mut dispositions),
            follows_triggers,
            input,
        )?;
        let schema = finished_schema(input, &snapshots)?;

        record_overlaid_tables(&mut options, initial_schema, &sources, &snapshots)?;
        snapshots.settle_key_bindings(statements, shared.key_classes())?;
        Ok(PreparedSchema {
            sources,
            schema,
            options,
            snapshots,
            had_rls_tables,
            complete,
            dispositions,
            initial_schema: initial_namespace,
        })
    }

    fn canonical_trigger_owner<DB: crate::catalog::Catalog>(
        schema: &DB,
        name: &ObjectName,
    ) -> Result<Option<ObjectName>, crate::errors::Error> {
        let Some(table) = crate::impls::object_name::resolve_translation_table(schema, name)?
        else {
            return Ok(None);
        };
        let mut owner = stored_table_name(table);
        if owner.0.len() == 1 {
            owner.0.insert(0, ObjectNamePart::Identifier(Ident::new("public")));
        }
        Ok(Some(owner))
    }

    fn canonical_trigger_event<'statement, DB: crate::catalog::Catalog>(
        statement: &'statement Statement,
        schema: &DB,
    ) -> Result<Cow<'statement, Statement>, crate::errors::Error> {
        let mut canonical = Cow::Borrowed(statement);
        match statement {
            Statement::CreateTrigger(trigger) => {
                if let Some(owner) = Self::canonical_trigger_owner(schema, &trigger.table_name)?
                    && owner != trigger.table_name
                    && let Statement::CreateTrigger(trigger) = canonical.to_mut()
                {
                    trigger.table_name = owner;
                }
            }
            Statement::DropTrigger(drop) => {
                if let Some(name) = &drop.table_name
                    && let Some(owner) = Self::canonical_trigger_owner(schema, name)?
                    && owner != *name
                    && let Statement::DropTrigger(drop) = canonical.to_mut()
                {
                    drop.table_name = Some(owner);
                }
            }
            _ => {}
        }
        Ok(canonical)
    }

    /// The snapshots the translation of `statements` reads, each applied to
    /// `input`, and the ingestor after them. `current` holds the snapshot of
    /// `input` taken since it last changed, which every snapshot of the same
    /// state shares. A `CREATE TABLE IF NOT EXISTS` naming a table `input`
    /// already holds becomes a no-op in `dispositions`.
    fn prepare_snapshots<'s, I: Ingestion>(
        statements: impl Iterator<Item = SourceStatement<'s>>,
        (sources, dispositions): (&mut Cow<'_, [Statement]>, &mut [Disposition]),
        follows_triggers: bool,
        mut input: I,
    ) -> Result<(I, Snapshots<I::Catalog>), crate::errors::Error> {
        let current = &mut None;
        let mut bindings = Vec::new();
        let mut before_index_drops = Vec::new();
        let mut declarations = Vec::new();
        let mut events = Vec::new();
        for (index, written) in statements.enumerate() {
            let statement = written.statement();
            if let Statement::CreateTable(create_table) = statement
                && create_table.if_not_exists
                && crate::impls::object_name::declared_name_is_taken(
                    &*shared_snapshot(&mut input, current)?,
                    create_table,
                )
            {
                dispositions[index] = Disposition::DropNoOp {
                    construct: "CREATE TABLE IF NOT EXISTS",
                    reason: REASON_TABLE_EXISTS,
                };
            }
            if let Statement::Drop { object_type: ObjectType::Type, names, cascade, .. } = statement
            {
                crate::impls::enum_type::drop_type(
                    names,
                    *cascade,
                    &*shared_snapshot(&mut input, current)?,
                )?;
            }
            if Self::changes_columns(statement)
                || Self::adds_foreign_key(statement)
                || matches!(
                    statement,
                    Statement::Set(_) | Statement::Commit { .. } | Statement::Rollback { .. }
                )
            {
                let before = shared_snapshot(&mut input, current)?;
                bindings.push(ColumnChange { index, before });
            }
            if matches!(statement, Statement::Drop { object_type: ObjectType::Index, .. }) {
                before_index_drops.push((index, shared_snapshot(&mut input, current)?));
            }
            if matches!(statement, Statement::CreateTrigger(_)) {
                declarations.push((index, shared_snapshot(&mut input, current)?));
            }
            let event_before = if follows_triggers && TriggerFollower::is_event(statement) {
                Some(shared_snapshot(&mut input, current)?)
            } else {
                None
            };
            if let Some(before) = event_before.as_ref()
                && let Cow::Owned(statement) = Self::canonical_trigger_event(statement, &**before)?
            {
                sources.to_mut()[index] = statement;
            }
            if I::applies(statement) {
                let (applied, index_name) = input.apply(written)?;
                input = applied;
                *current = None;
                if let Some(name) = index_name
                    && let Statement::CreateIndex(create_index) = &mut sources.to_mut()[index]
                {
                    create_index.name = Some(ObjectName(vec![ObjectNamePart::Identifier(name)]));
                }
                if crate::impls::translator_impls::hidden_referenced_rows::declares_keys(statement)
                    && let Some(bound) =
                        crate::impls::translator_impls::hidden_referenced_rows::bind_declared_keys(
                            &sources[index],
                            &*shared_snapshot(&mut input, current)?,
                        )?
                {
                    sources.to_mut()[index] = bound;
                }
                if matches!(statement, Statement::CreateView(_)) {
                    declarations.push((index, shared_snapshot(&mut input, current)?));
                }
            }
            if let Some(before) = event_before {
                let after = shared_snapshot(&mut input, current)?;
                events.push(EventSnapshots { index, before, after });
            }
        }
        let schema = shared_snapshot(&mut input, current)?;
        let snapshots = Snapshots {
            schema,
            bindings,
            before_index_drops,
            declarations,
            events,
            key_bindings: Vec::new(),
        };
        Ok((input, snapshots))
    }
}

/// The positions before and after statement `index`, when it is an event a
/// trigger can depend on, `at` being the statement's own position.
fn event_sides<'s, 'c, DB: crate::catalog::Catalog>(
    snapshots: &'s Snapshots<DB>,
    index: usize,
    at: Position<'s, 'c, DB>,
) -> Option<(Position<'s, 'c, DB>, Position<'s, 'c, DB>)> {
    let event = snapshots.event(index)?;
    Some((
        Position { binding: &event.before, ..at },
        Position { schema: &*snapshots.schema, binding: &event.after, ..at },
    ))
}

impl Pg2Sqlite {
    fn translate_prepared<'a, DB: crate::catalog::Catalog>(
        prepared: PreparedSchema<'a, DB>,
        context: &mut TranslationContext<'_, DB>,
        should_translate: impl FnMut(&Statement) -> bool,
    ) -> Result<PreparedStatements<'a, DB>, crate::errors::Error> {
        let PreparedSchema {
            sources,
            schema,
            options,
            snapshots,
            had_rls_tables,
            complete: _,
            dispositions,
            initial_schema,
        } = prepared;
        let statements = &*sources;
        let starting = initial_schema.as_deref();
        // The translation reads again what registering the triggers left to
        // the server proved against the same schemas. The schemas stay alive
        // in what this returns, so the caller forgets them.
        context
            .batch_cache()
            .borrow_mut()
            .keep_for(starting.into_iter().chain([&*schema]).chain(snapshots.schemas()));
        // `for_every_role` checks a runtime role function's roles once for all
        // passes, and a batch translated against a schema declares no column.
        if starting.is_none() && options.get_runtime_role_function().is_none() {
            crate::impls::translator_impls::withheld::check_generated_columns(&*schema, context)?;
        }
        register_left_out_triggers(statements, &snapshots, starting, context);
        register_unfired_triggers(statements, &snapshots, starting, context);
        if let Some(schema) = starting {
            register_held_fts_indexes(schema, context)?;
        }
        populate_prewalk_catalogs(statements, &snapshots, starting, context);
        register_deferred_key_checks(starting.into_iter().chain([&*snapshots.schema]), context)?;
        let (mut translated, mut warnings) = Self::translate_units(
            statements,
            &snapshots,
            &dispositions,
            starting,
            context,
            should_translate,
        )?;
        crate::impls::translator_impls::held_views::hold_forward_views(
            statements,
            &mut translated,
            options.get_rls_table_suffix(),
            |at, create_table| pass_through_view(&snapshots, context, at, create_table),
        )?;
        crate::impls::translator_impls::unfired_versions::leave_out(statements, &mut translated);
        let schemas = [&*schema, &*snapshots.schema].into_iter();
        let prelude = generated_prelude(&translated, schemas, &options, had_rls_tables, context)?;
        let client_functions =
            crate::impls::client_functions::client_functions(&*schema, context, &mut |warning| {
                warnings.push(warning);
            })?;

        let names: Vec<String> = {
            let functions = context.helper_functions();
            let reached = crate::impls::helper_functions::called(
                &functions,
                prelude
                    .iter()
                    .map(|(_, statement)| statement)
                    .chain(translated.iter().flatten())
                    .chain(client_functions.iter().map(|function| &function.body)),
            );
            functions
                .iter()
                .zip(reached)
                .filter(|(_, reached)| *reached)
                .map(|(function, _)| function.name.clone())
                .chain(client_functions.iter().map(|function| function.name.clone()))
                .collect()
        };
        let refusals_record =
            crate::impls::privileges::statement_refusals::table_for(&*schema, context)?;
        reject_name_collisions(
            starting,
            names,
            prelude
                .iter()
                .chain(&refusals_record)
                .map(|(label, statement)| (Source::Generated(label), statement))
                .chain(sourced(statements, &translated)),
        )?;

        Ok(PreparedStatements {
            sources,
            schema,
            initial_schema,
            statements: translated,
            prelude: prelude.into_iter().map(|(_, statement)| statement).collect(),
            warnings,
            dispositions,
            client_functions,
        })
    }

    /// Translates each statement of `statements` in order, over the schema
    /// `initial_schema` when given, answering its emitted statements and the
    /// warnings the translation raised.
    fn translate_units<DB: crate::catalog::Catalog>(
        statements: &[Statement],
        snapshots: &Snapshots<DB>,
        dispositions: &[Disposition],
        initial_schema: Option<&DB>,
        context: &mut TranslationContext<'_, DB>,
        mut should_translate: impl FnMut(&Statement) -> bool,
    ) -> Result<TranslatedUnits, crate::errors::Error> {
        let mut trackers = Trackers::default();
        let mut follower = TriggerFollower::default();
        let initial_triggers = context.seed_table_triggers(initial_schema);
        trackers.shape_triggers.clone_from(&initial_triggers);
        context.settle_batch_triggers(statements, &initial_triggers);

        let mut warnings = Vec::new();
        let mut translated = Vec::with_capacity(statements.len());
        let mut emitted_dispatchers = alloc::collections::BTreeSet::new();
        let mut applied = None;
        let shape = &*snapshots.schema;
        populate_spatial_index_catalog(statements, &*snapshots.schema, context);
        for (index, statement) in statements.iter().enumerate() {
            if !continues_declarations(statement) {
                trackers.finish_declarations(
                    &mut translated,
                    &mut emitted_dispatchers,
                    |index| snapshots.position(index, context),
                )?;
            }
            context.follow_triggers(statement);
            if !should_translate(statement) {
                translated.push(Vec::new());
                continue;
            }
            if let Some(left_out) = crate::impls::translator_impls::seed_rows::left_to_server(
                statement,
                snapshots.written(index),
                context,
            )? {
                warnings.extend(left_out);
                translated.push(Vec::new());
                continue;
            }
            let mut emit = |warning| warnings.push(warning);
            match dispositions[index] {
                Disposition::DropNoOp { construct, reason } => {
                    emit(crate::warnings::TranslationWarning::LossyDrop {
                        construct: construct.to_string(),
                        reason: reason.to_string(),
                    });
                    translated.push(Vec::new());
                }
                Disposition::Translate => {
                    let at = snapshots.position(index, context);
                    let sides = event_sides(snapshots, index, at);
                    let before = snapshots.body_key_schema(index);
                    let after = snapshots.body_key_schema_after(index);
                    let mut emitted = translate_shaped(
                        (&mut trackers, &mut follower),
                        (&mut applied, ((shape, before), after)),
                        statement,
                        (at, sides),
                        &mut emit,
                    )?;
                    crate::impls::translator_impls::body_storage::append_dispatchers(
                        &mut emitted,
                        context,
                        &mut emitted_dispatchers,
                    );
                    translated.push(emitted);
                }
            }
        }
        trackers.finish_declarations(&mut translated, &mut emitted_dispatchers, |index| {
            snapshots.position(index, context)
        })?;
        Ok((translated, warnings))
    }

    /// The translation of the batch under `options`, starting from
    /// `initial_schema`, with what `read` answers from the batch once placed.
    fn prepare_translation<R, I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&I::Catalog>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
        read: impl Fn(&PlacedBatch<'_, '_, I::Catalog>) -> Result<R, crate::errors::Error>,
    ) -> Result<(PreparedTranslation, R), crate::errors::Error>
    where
        R: PartialEq,
    {
        crate::impls::stack_headroom::on_deep_stack(|| {
            self.prepare_translation_here(options, initial_schema, open, read)
        })
    }

    /// The translation [`prepare_translation`](Self::prepare_translation)
    /// answers, run on the current stack.
    fn prepare_translation_here<R, I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&I::Catalog>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
        read: impl Fn(&PlacedBatch<'_, '_, I::Catalog>) -> Result<R, crate::errors::Error>,
    ) -> Result<(PreparedTranslation, R), crate::errors::Error>
    where
        R: PartialEq,
    {
        let mut shared = RoleIndependent::default();
        let prepared = self.prepare_schema(options, initial_schema, open, &mut shared)?;
        Self::for_every_role(
            prepared,
            &mut shared,
            |prepared, shared| Self::translate_schema(prepared, initial_schema, shared, &read),
            |(translation, _)| {
                let PreparedTranslation { script, warnings } = translation;
                script
                    .iter()
                    .chain(script.connection.iter().flatten())
                    .chain(script.functions.iter().map(|function| &function.body))
                    .map(ToString::to_string)
                    .chain(warnings.iter().map(ToString::to_string))
                    .collect()
            },
        )
    }

    /// What `pass` answers for the batch `prepared` holds, run once, or under
    /// a runtime role function once as each acting role, `lines` naming what
    /// an answer holds in order.
    ///
    /// # Errors
    ///
    /// Fails as `pass` does, and refuses acting roles whose answers differ.
    fn for_every_role<'a, T: PartialEq, DB: crate::catalog::Catalog>(
        prepared: PreparedSchema<'a, DB>,
        shared: &mut RoleIndependent,
        pass: impl Fn(PreparedSchema<'a, DB>, &mut RoleIndependent) -> Result<T, crate::errors::Error>,
        lines: impl Fn(&T) -> Vec<String>,
    ) -> Result<T, crate::errors::Error> {
        if prepared.options.get_runtime_role_function().is_none() {
            return pass(prepared, shared);
        }
        let options = &prepared.options;
        crate::impls::request_zone::check_shared(&*prepared.schema, options)?;
        let context = prepared.context(options);
        context.batch_cache().borrow_mut().adopt(core::mem::take(shared));
        context.batch_cache().borrow_mut().keep_for([&*prepared.schema]);
        let computed = crate::impls::translator_impls::withheld::check_generated_columns(
            &*prepared.schema,
            &context,
        );
        *shared = context.batch_cache().borrow_mut().take_role_independent();
        computed?;
        Self::for_each_role(
            &prepared,
            shared,
            options.get_deployment().into_iter().flat_map(Deployment::acting_roles),
            Pg2SqliteOptions::in_pass_as,
            pass,
            |answers| role_passes::agreeing(answers, lines),
        )
    }

    /// What `collect` answers from `pass` run over the batch `prepared` holds
    /// as each of `roles`, made as `collect` asks for it, `act_as` naming the
    /// role on the options and `shared` holding what one pass leaves the next.
    fn for_each_role<'a, 'r, T, R, DB: crate::catalog::Catalog>(
        prepared: &PreparedSchema<'a, DB>,
        shared: &mut RoleIndependent,
        roles: impl IntoIterator<Item = &'r str>,
        act_as: impl Fn(Pg2SqliteOptions, &str) -> Pg2SqliteOptions,
        pass: impl Fn(PreparedSchema<'a, DB>, &mut RoleIndependent) -> Result<T, crate::errors::Error>,
        collect: impl FnOnce(&mut dyn Iterator<Item = (&'r str, Result<T, crate::errors::Error>)>) -> R,
    ) -> R {
        collect(&mut roles.into_iter().map(|role| {
            (role, pass(prepared.under(act_as(prepared.options.clone(), role)), shared))
        }))
    }

    /// The translation of the batch `prepared` holds, starting from
    /// `initial_schema`, with what `read` answers from the batch once placed.
    /// The results `shared` holds from translating the same preparation
    /// under another acting role are read again, and those of this
    /// translation left in it.
    fn translate_schema<R, DB: crate::catalog::Catalog>(
        prepared: PreparedSchema<'_, DB>,
        initial_schema: Option<&DB>,
        shared: &mut RoleIndependent,
        read: impl FnOnce(&PlacedBatch<'_, '_, DB>) -> Result<R, crate::errors::Error>,
    ) -> Result<(PreparedTranslation, R), crate::errors::Error> {
        // The prepared options carry what the batch's triggers decide.
        let options = &prepared.options.clone();
        let held = prepared.held();
        let answerers = Answerers::of(&held, options);
        let mut context = prepared
            .context(options)
            .with_helper_sets(answerers.as_ref().map(|answerers| answerers as _));
        context.batch_cache().borrow_mut().adopt(core::mem::take(shared));
        let PreparedStatements {
            sources,
            schema,
            initial_schema: _translated_initial,
            mut statements,
            prelude,
            mut warnings,
            dispositions,
            client_functions,
        } = Self::translate_prepared(prepared, &mut context, |_| true)?;
        context
            .batch_cache()
            .borrow_mut()
            .keep_for(core::iter::once(&*schema).chain(initial_schema));
        // A batch translated against a schema changes none of its objects, so
        // it brings no construct or writer to report.
        let left_to_server = if initial_schema.is_some() {
            Ok(Vec::new())
        } else {
            crate::impls::derived_writes::reads_left_to_server(&*schema, &sources, &context)
        };
        let mut cache = context.batch_cache().borrow_mut();
        *shared = cache.take_role_independent();
        cache.forget();
        drop(cache);
        warnings.extend(left_to_server?);
        let record =
            Record::of(&*schema, &sources, &dispositions, initial_schema.is_some(), &context)?;
        let placed = crate::history::placement::place(
            &sources,
            &mut statements,
            &*schema,
            initial_schema,
            options,
        )?;
        let read = read(&PlacedBatch {
            schema: &schema,
            sources: &sources,
            statements: &statements,
            prelude: &prelude,
            placed: &placed,
            context: &context,
        })?;
        let units: Vec<crate::history::Unit<'_>> = sources
            .iter()
            .zip(&statements)
            .zip(&dispositions)
            .map(|((source, emitted), disposition)| {
                crate::history::Unit { source, emitted, disposition }
            })
            .collect();
        let connection = history::connection_program(&units, &context, &placed);
        let (main, attached) = history::fresh_forms(&units, &placed, initial_schema.is_some());
        drop(units);
        let functions = Self::reached_functions(
            context.take_helper_functions(),
            client_functions,
            prelude
                .iter()
                .chain(statements.iter().flatten())
                .chain(connection.iter().flatten())
                .chain(main.iter().flatten().flatten().flatten())
                .chain(attached.iter().flatten().flatten().flatten()),
        );
        let refusals = record.into_statements(&placed);
        let files = crate::initialization::InitializationPlan::new(
            prelude,
            placed.unit_files.into_iter().zip(statements),
            main,
            attached,
            refusals,
        );
        let before_commit = (!context.deferred_triggers().is_empty())
            .then(deferred_constraint::drain)
            .into_iter()
            .collect();
        let mut script = Script { setup: Vec::new(), files, connection, before_commit, functions };
        finish_script(&mut script, &mut warnings);
        Ok((PreparedTranslation { script, warnings }, read))
    }

    /// The helper functions of `translated` that `emitted` or a body of
    /// `exposed` calls, then `exposed`, the functions a client calls by
    /// their PostgreSQL names.
    fn reached_functions<'s>(
        mut translated: Vec<HelperFunction>,
        exposed: Vec<HelperFunction>,
        emitted: impl Iterator<Item = &'s Statement>,
    ) -> Vec<HelperFunction> {
        use crate::impls::helper_functions::called;
        let by_exposed = called(&translated, exposed.iter().map(|function| &function.body));
        let mut reached = called(&translated, emitted).into_iter().zip(by_exposed);
        translated.retain(|_| reached.next().is_some_and(|(emitted, exposed)| emitted || exposed));
        translated.extend(exposed);
        translated
    }

    /// Translates loaded PostgreSQL statements to SQLite.
    ///
    /// Bind parameters carry the PostgreSQL value; the emitted SQL performs any
    /// re-representation conversion. Reading a value back is the other
    /// direction, and
    /// [`translation_manifest`](Self::translation_manifest) answers what each
    /// column holds.
    ///
    /// The [`Script`] puts the connection pragmas in
    /// [`setup`](Script::setup), `PRAGMA case_sensitive_like = 1` whenever
    /// the script is not empty, `PRAGMA foreign_keys = 1` where the schema
    /// declares a foreign key and `PRAGMA recursive_triggers = 1` where the
    /// script creates a trigger. A pragma is connection state, so every
    /// connection to the replica has to run `setup`, or a delete PostgreSQL
    /// refuses will leave an orphan row with no error, a `LIKE` will match
    /// case the source database never would, and a row a trigger writes will
    /// skip the triggers PostgreSQL fires for it.
    ///
    /// Warnings about dropped or downgraded constructs are discarded on this
    /// path. Use [`translate_with_report`](Self::translate_with_report) to
    /// collect them alongside the statements.
    ///
    /// # Errors
    ///
    /// Returns an error if translation fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// # use pg2sqlite::options::Pg2SqliteOptions;
    /// let translator = Pg2Sqlite::default().sql("CREATE TABLE t (a INT);").unwrap();
    /// let script = translator.translate(&Pg2SqliteOptions::default()).unwrap();
    /// assert_eq!(script.files.len(), 1);
    /// ```
    pub fn translate(&self, options: &Pg2SqliteOptions) -> Result<Script, crate::errors::Error> {
        self.translate_over(options, Self::local(None))
    }

    /// The script the batch translates to under `options`, applying it to
    /// what `open` answers.
    pub(crate) fn translate_over<I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
    ) -> Result<Script, crate::errors::Error> {
        Ok(self.prepare_translation(options, None, open, |_| Ok(()))?.0.script)
    }

    /// The script and warnings the batch translates to under `options` from
    /// `initial_schema`, applying it to what `open` answers.
    pub(crate) fn translate_with_report_over<I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&I::Catalog>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
    ) -> Result<crate::warnings::TranslationReport, crate::errors::Error> {
        let (PreparedTranslation { script, warnings }, ()) =
            self.prepare_translation(options, initial_schema, open, |_| Ok(()))?;
        Ok(crate::warnings::TranslationReport { script, warnings })
    }

    /// What [`translate_with_manifest`](Self::translate_with_manifest)
    /// answers, applying the batch to what `open` answers.
    pub(crate) fn translate_with_manifest_over<I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
    ) -> Result<
        (crate::warnings::TranslationReport, crate::manifest::TranslationManifest),
        crate::errors::Error,
    > {
        let (PreparedTranslation { script, warnings }, manifest) =
            self.prepare_translation(options, None, open, Self::manifest)?;
        Ok((crate::warnings::TranslationReport { script, warnings }, manifest))
    }

    /// Translates loaded PostgreSQL statements using `schema` as the complete
    /// starting database state.
    ///
    /// The statements query and write rows only. A statement that may change
    /// an object of `schema` is refused, since a schema is translated as the
    /// one batch building it.
    ///
    /// The script applies the statements to existing database files through
    /// [`FreshFiles::Both`](crate::script::FreshFiles::Both) and refuses the
    /// other selections, since a fresh file would lack every object of
    /// `schema`.
    ///
    /// `schema` is a [`ParserDB`] or, with the `postgres` feature, the
    /// catalog `pg_diesel` read from a server, which translates with no
    /// connection and resolves names on the search path it was read under.
    ///
    /// # Errors
    ///
    /// Returns an error if a statement may change `schema`, if one sets the
    /// `search_path` over a catalog read from a server, or if translation
    /// fails.
    pub fn translate_with_schema<DB: crate::catalog::Catalog>(
        &self,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<Script, crate::errors::Error> {
        Ok(self.translate_with_report_and_schema(schema, options)?.script)
    }

    /// Translates the loaded PostgreSQL statements to SQLite and returns
    /// a [`TranslationReport`] containing both the script and any
    /// warnings collected during translation. Warnings flag constructs
    /// that have no SQLite equivalent and were dropped or downgraded.
    ///
    /// # Errors
    ///
    /// * If parsing or translation fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let report = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE t (a INT);")?
    ///     .translate_with_report(&Pg2SqliteOptions::default())?;
    /// assert_eq!(report.script.files.len(), 1);
    /// assert!(report.warnings.is_empty());
    /// # Ok::<(), Error>(())
    /// ```
    ///
    /// [`TranslationReport`]: crate::warnings::TranslationReport
    pub fn translate_with_report(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<crate::warnings::TranslationReport, crate::errors::Error> {
        self.translate_with_report_over(options, None, Self::local(None))
    }

    /// Translates the loaded PostgreSQL statements to SQLite and returns the
    /// [`TranslationReport`] of
    /// [`translate_with_report`](Self::translate_with_report) with the
    /// [`TranslationManifest`] of
    /// [`translation_manifest`](Self::translation_manifest), both from one
    /// pass over the batch.
    ///
    /// # Errors
    ///
    /// * If parsing or translation fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let (report, manifest) = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE t (a INT);")?
    ///     .translate_with_manifest(&Pg2SqliteOptions::default())?;
    /// assert_eq!(report.script.files.len(), 1);
    /// assert_eq!(manifest.tables[0].logical, "t");
    /// # Ok::<(), Error>(())
    /// ```
    ///
    /// [`TranslationReport`]: crate::warnings::TranslationReport
    /// [`TranslationManifest`]: crate::manifest::TranslationManifest
    pub fn translate_with_manifest(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<
        (crate::warnings::TranslationReport, crate::manifest::TranslationManifest),
        crate::errors::Error,
    > {
        self.translate_with_manifest_over(options, Self::local(None))
    }

    /// Translates the loaded PostgreSQL statements to SQLite once for each
    /// of `roles`, returning for each what
    /// [`translate_with_manifest`](Self::translate_with_manifest) returns
    /// under `options` acting as that role. The schemas the batch builds and
    /// what reads them without the acting role are worked out once.
    ///
    /// # Errors
    ///
    /// * The first error translating as each role in turn meets.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// # use sql_traits::structs::Deployment;
    /// let options = Pg2SqliteOptions::default()
    ///     .with_deployment(Deployment::new("reader", ["reader", "writer"], []).unwrap());
    /// let translations = Pg2Sqlite::default()
    ///     .sql("CREATE ROLE reader; CREATE ROLE writer; CREATE TABLE t (a INT);")?
    ///     .translate_with_manifest_as(&options, ["reader", "writer"])?;
    /// assert_eq!(translations.len(), 2);
    /// # Ok::<(), Error>(())
    /// ```
    pub fn translate_with_manifest_as<'r>(
        &self,
        options: &Pg2SqliteOptions,
        roles: impl IntoIterator<Item = &'r str>,
    ) -> Result<
        Vec<(crate::warnings::TranslationReport, crate::manifest::TranslationManifest)>,
        crate::errors::Error,
    > {
        self.translate_with_manifest_as_over(options, roles, Self::local(None))
    }

    /// What [`translate_with_manifest_as`](Self::translate_with_manifest_as)
    /// answers, applying the batch to what `open` answers.
    pub(crate) fn translate_with_manifest_as_over<'r, I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        roles: impl IntoIterator<Item = &'r str>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
    ) -> Result<
        Vec<(crate::warnings::TranslationReport, crate::manifest::TranslationManifest)>,
        crate::errors::Error,
    > {
        self.translate_each_role_over(options, roles, open, |_, translations| {
            translations.map(|(_, translation)| translation).collect()
        })
    }

    /// What `collect` answers from the catalog the batch ends at and the
    /// translation acting as each of `roles`, made as `collect` asks for it,
    /// applying the batch once to what `open` answers.
    pub(crate) fn translate_each_role_over<'r, T, I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        roles: impl IntoIterator<Item = &'r str>,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
        collect: impl FnOnce(
            &Rc<I::Catalog>,
            &mut dyn Iterator<Item = RoleTranslation<'r>>,
        ) -> Result<T, crate::errors::Error>,
    ) -> Result<T, crate::errors::Error> {
        let mut roles = roles.into_iter().peekable();
        if let (Some(function), Some(role)) = (options.get_runtime_role_function(), roles.peek()) {
            return Err(crate::impls::session_variable::runtime_role_beside(function, role));
        }
        crate::impls::stack_headroom::on_deep_stack(|| {
            let mut shared = RoleIndependent::default();
            let prepared = self.prepare_schema(options, None, open, &mut shared)?;
            Self::for_each_role(
                &prepared,
                &mut shared,
                roles,
                |options, role| options.with_acting_role(role),
                |prepared, shared| {
                    let (PreparedTranslation { script, warnings }, manifest) =
                        Self::translate_schema(prepared, None, shared, Self::manifest)?;
                    Ok((crate::warnings::TranslationReport { script, warnings }, manifest))
                },
                |translations| collect(&prepared.schema, translations),
            )
        })
    }

    /// Translates against a complete starting `schema` and returns the script
    /// with its warnings.
    ///
    /// # Errors
    ///
    /// Returns an error if schema ingestion or translation fails.
    pub fn translate_with_report_and_schema<DB: crate::catalog::Catalog>(
        &self,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<crate::warnings::TranslationReport, crate::errors::Error> {
        schema.translate_batch(self, options)
    }

    /// Translates to a [`Script`] of SQL strings.
    ///
    /// Bind parameters carry the PostgreSQL value; the emitted SQL performs any
    /// re-representation conversion. Reading a value back is the other
    /// direction, and
    /// [`translation_manifest`](Self::translation_manifest) answers what each
    /// column holds.
    ///
    /// Equivalent to `translate()` followed by mapping each statement to its
    /// `to_string()` representation.
    ///
    /// # Errors
    ///
    /// * If parsing or translation fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let script = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE t (a INT);")?
    ///     .translate_to_sql(&Pg2SqliteOptions::default())?;
    /// assert_eq!(script.setup, ["PRAGMA case_sensitive_like = 1"]);
    /// assert_eq!(
    ///     script.files.iter().map(String::as_str).collect::<Vec<_>>(),
    ///     ["CREATE TABLE t (a INTEGER CHECK (a BETWEEN -2147483648 AND 2147483647)) STRICT"]
    /// );
    /// # Ok::<(), Error>(())
    /// ```
    pub fn translate_to_sql(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<Script<String>, crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            Ok(self.translate(options)?.map(|statement| statement.to_string()))
        })
    }

    /// Translates against a complete starting `schema` and returns SQL strings.
    ///
    /// # Errors
    ///
    /// Returns an error if schema ingestion or translation fails.
    pub fn translate_to_sql_with_schema<DB: crate::catalog::Catalog>(
        &self,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<Script<String>, crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            Ok(self.translate_with_schema(schema, options)?.map(|statement| statement.to_string()))
        })
    }

    /// Builds a [`ParserDB`] schema from the loaded PostgreSQL statements,
    /// reusable for multiple reverse translation operations.
    ///
    /// # Errors
    ///
    /// Returns an error if schema construction fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// let translator =
    ///     Pg2Sqlite::default().sql("CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);").unwrap();
    /// let schema = translator.build_schema().unwrap();
    /// ```
    pub fn build_schema(&self) -> Result<ParserDB, crate::errors::Error> {
        Self::build_translation_schema(self.pg_statements.clone())
    }

    /// The tables the translation under `options` emits: one
    /// [`TableManifestEntry`](crate::manifest::TableManifestEntry) per
    /// source table, mapping its logical name to the physical table, one
    /// [`ViewManifestEntry`](crate::manifest::ViewManifestEntry) per view, and
    /// one [`HelperTable`](crate::manifest::HelperTable) per table the
    /// translation adds for itself. Tables and views list what each acting
    /// role `options` translate for holds on them. `options` naming one acting
    /// role omit the source tables the role cannot SELECT.
    ///
    /// # Errors
    ///
    /// Returns an error if schema construction fails.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::{pg2sqlite::Pg2Sqlite, options::Pg2SqliteOptions, manifest::WrapperKind, traits::UuidRepresentation};
    /// let options =
    ///     Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Text);
    /// let manifest = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);")
    ///     .unwrap()
    ///     .translation_manifest(&options)
    ///     .unwrap();
    /// assert_eq!(manifest.tables[0].logical, "users");
    /// assert_eq!(manifest.tables[0].wrapper, WrapperKind::Plain);
    /// assert!(manifest.helpers.is_empty());
    /// ```
    ///
    /// A `NUMERIC(p, s)` column stores minor units, so reading it back gives
    /// 1999 where PostgreSQL gave 19.99. The manifest publishes what the
    /// stored value is and the consumer turns it back:
    ///
    /// ```
    /// # use pg2sqlite::{pg2sqlite::Pg2Sqlite, options::Pg2SqliteOptions, manifest::ColumnStorage};
    /// let manifest = Pg2Sqlite::default()
    ///     .sql("CREATE TABLE prices (id INT PRIMARY KEY, amount NUMERIC(10, 2));")
    ///     .unwrap()
    ///     .translation_manifest(&Pg2SqliteOptions::default())
    ///     .unwrap();
    /// let amount = manifest.tables[0].columns.iter().find(|c| c.name == "amount").unwrap();
    /// let ColumnStorage::MinorUnits { scale } = amount.storage else {
    ///     panic!("a scaled column publishes its scale");
    /// };
    /// assert_eq!(scale, 2);
    ///
    /// let stored = 1999_i64;
    /// let divisor = 10_i64.pow(scale);
    /// assert_eq!(format!("{}.{:02}", stored / divisor, stored % divisor), "19.99");
    /// ```
    ///
    /// A `BEFORE` trigger assigning `NEW` makes the translation keep a marker
    /// table beside the table, which a write to the table writes too:
    ///
    /// ```
    /// # use pg2sqlite::{pg2sqlite::Pg2Sqlite, options::Pg2SqliteOptions, manifest::HelperKind};
    /// let manifest = Pg2Sqlite::default()
    ///     .sql(
    ///         "CREATE TABLE effects (id INT PRIMARY KEY, stamp TEXT);
    ///          CREATE FUNCTION stamp() RETURNS TRIGGER LANGUAGE plpgsql AS $$
    ///          BEGIN NEW.stamp := 'stamped'; RETURN NEW; END $$;
    ///          CREATE TRIGGER effects_stamp BEFORE INSERT ON effects
    ///          FOR EACH ROW EXECUTE FUNCTION stamp();",
    ///     )
    ///     .unwrap()
    ///     .translation_manifest(&Pg2SqliteOptions::default())
    ///     .unwrap();
    /// assert_eq!(manifest.helpers[0].name, "effects_pg2sqlite_reentries");
    /// assert_eq!(manifest.helpers[0].kind, HelperKind::ReentryMarker);
    /// ```
    pub fn translation_manifest(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            self.translation_manifest_here(options, Self::local(None))
        })
    }

    /// The manifest [`translation_manifest`](Self::translation_manifest)
    /// answers, applying the batch to what `open` answers, built on the
    /// current stack.
    pub(crate) fn translation_manifest_here<I: Ingestion>(
        &self,
        options: &Pg2SqliteOptions,
        open: impl FnOnce(&Pg2SqliteOptions) -> Result<I, crate::errors::Error>,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        let mut shared = RoleIndependent::default();
        let prepared = self.prepare_schema(options, None, open, &mut shared)?;
        Self::for_every_role(prepared, &mut shared, Self::manifest_of, |manifest| {
            manifest
                .tables
                .iter()
                .map(|table| format!("{table:?}"))
                .chain(manifest.views.iter().map(|view| format!("{view:?}")))
                .chain(manifest.helpers.iter().map(|helper| format!("{helper:?}")))
                .collect()
        })
    }

    /// The manifest of the batch `prepared` holds, reading again the results
    /// `shared` holds and leaving those of this translation in it.
    fn manifest_of<DB: crate::catalog::Catalog>(
        prepared: PreparedSchema<'_, DB>,
        shared: &mut RoleIndependent,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        let recorded = prepared.options.clone();
        let mut context = prepared.context(&recorded);
        context.batch_cache().borrow_mut().adopt(core::mem::take(shared));
        let PreparedStatements { sources, schema, mut statements, prelude, .. } =
            Self::translate_prepared(
                prepared,
                &mut context,
                Self::manifest_statement_needs_translation,
            )?;
        *shared = context.batch_cache().borrow_mut().take_role_independent();
        context.batch_cache().borrow_mut().forget();
        let placed =
            crate::history::placement::place(&sources, &mut statements, &*schema, None, &context)?;
        Self::manifest(&PlacedBatch {
            schema: &*schema,
            sources: &sources,
            statements: &statements,
            prelude: &prelude,
            placed: &placed,
            context: &context,
        })
    }

    /// The tables `batch` stores the source's rows in and the tables it adds
    /// for its own bookkeeping.
    fn manifest<DB: crate::catalog::Catalog>(
        batch: &PlacedBatch<'_, '_, DB>,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        use sql_traits::traits::{ColumnLike, TableLike};

        use crate::{
            impls::translator_impls::rls::resolve_trigger_table_name,
            manifest::{ColumnManifestEntry, TableManifestEntry, TranslationManifest, WrapperKind},
        };

        let PlacedBatch { schema, sources, statements, prelude, placed, context } = *batch;
        let options: &Pg2SqliteOptions = context;
        let role = crate::impls::session_variable::acting_role(schema, options)?;

        let mut entries = Vec::new();
        for table in schema.tables() {
            let grants = match role {
                Some(_) => {
                    Some(crate::impls::privileges::RoleTable::acting(table, schema, context)?)
                }
                None => None,
            };
            if options.get_runtime_role_function().is_none()
                && grants.as_ref().is_some_and(|grants| !grants.reads_any())
            {
                continue;
            }

            let logical = table.table_name().to_string();
            let physical = resolve_trigger_table_name(&logical, table, schema, context)?;
            let wrapper = if table.has_row_level_security(schema)? {
                WrapperKind::RlsView
            } else {
                match &grants {
                    Some(grants) if grants.needs_view() => WrapperKind::PrivilegeView,
                    Some(grants) if grants.is_read_only() => WrapperKind::ReadOnly,
                    Some(grants) if !grants.writes_everything() => WrapperKind::Gated,
                    _ => WrapperKind::Plain,
                }
            };

            // Every column is listed, in declaration order, with the ones a
            // reader can decode from the emitted type alone reporting
            // `Direct`.
            let columns = table
                .columns(schema)?
                .map(|column| {
                    Ok(ColumnManifestEntry {
                        name: column.column_name().to_string(),
                        storage: crate::impls::shared_helpers::column_storage(
                            column.data_type(schema),
                            schema,
                            options,
                        )?,
                    })
                })
                .collect::<Result<Vec<_>, crate::errors::Error>>()?;

            let (overlay, shared_write) =
                if crate::impls::translator_impls::overlay::is_overlaid(table, options) {
                    let rows =
                        crate::impls::translator_impls::overlay::rows_name(table, schema, context)?;
                    (
                        Some(crate::impls::translator_impls::overlay::overlay_name(&rows)),
                        Some(crate::impls::translator_impls::overlay::shared_write_name(&rows)),
                    )
                } else {
                    (None, None)
                };
            entries.push(TableManifestEntry {
                logical_placement: placed.home(&logical),
                physical_placement: placed.home(&physical),
                logical,
                physical,
                overlay,
                shared_write,
                wrapper,
                columns,
                markers: crate::impls::translator_impls::unbound_rows::markers(
                    table, schema, context,
                )?
                .into_iter()
                .map(crate::impls::translator_impls::unbound_rows::Marker::into_name)
                .collect(),
                permissions: crate::impls::privileges::RoleTable::permissions(
                    table, schema, context,
                )?,
            });
        }

        let (view_tables, views) = crate::impls::translator_impls::view_table::manifest_entries(
            schema,
            options,
            |name| placed.home(name),
        )?;
        entries.extend(view_tables);

        let helpers = crate::impls::helper_tables::listed(
            core::iter::once(prelude)
                .chain(statements.iter().map(Vec::as_slice))
                .zip(core::iter::once(None).chain(sources.iter().map(Some))),
            &entries,
            schema,
            context,
        )?;
        Ok(TranslationManifest { tables: entries, views, helpers })
    }

    /// Reverse translates a single SQLite DML statement to PostgreSQL, with
    /// the type each of its parameters takes.
    ///
    /// Carries the same case-sensitive-matching requirement as
    /// [`Pg2Sqlite::reverse_sql`], which states it in full: the statement must
    /// have run on a connection carrying `PRAGMA case_sensitive_like = true`,
    /// or a plain `LIKE` handed back here matches fewer rows in PostgreSQL
    /// than it did in SQLite.
    ///
    /// # Errors
    ///
    /// Returns [`crate::errors::Error::UnsupportedReverseStatement`] for
    /// non-DML statements or [`crate::errors::Error::RlsTableDetected`] for
    /// RLS backing table references.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::{ColumnStorage, Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};
    /// # use sqlparser::{ast::DataType, dialect::SQLiteDialect, parser::Parser};
    /// let translator =
    ///     Pg2Sqlite::default().sql("CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);").unwrap();
    /// let schema = translator.build_schema().unwrap();
    /// let options = Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob);
    ///
    /// let sqlite_stmt = Parser::parse_sql(&SQLiteDialect {}, "SELECT name FROM users WHERE id = ?")
    ///     .unwrap()
    ///     .pop()
    ///     .unwrap();
    /// let reversed = translator.reverse_translate(&sqlite_stmt, &schema, &options).unwrap();
    /// assert_eq!(reversed.statement.to_string(), "SELECT name FROM users WHERE id = $1");
    /// assert_eq!(reversed.parameters[&1].data_type, DataType::Uuid);
    /// assert_eq!(reversed.parameters[&1].storage, ColumnStorage::UuidBlob);
    /// ```
    pub fn reverse_translate<DB: crate::catalog::Catalog>(
        &self,
        sqlite_stmt: &Statement,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<ReversedStatement, crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            let context = TranslationContext::new(options);
            sqlite_stmt.reverse_translate(schema, &context)
        })
    }

    /// Parses SQLite SQL and reverse translates all statements to PostgreSQL.
    ///
    /// Identifiers are re-quoted to PostgreSQL double quotes (SQLite also
    /// accepts backtick and bracket quoting). Only the quote style changes: the
    /// identifier text is preserved verbatim, so a mixed-case SQLite identifier
    /// becomes a case-sensitive PostgreSQL identifier with the same spelling,
    /// which lines up only under a shared schema.
    ///
    /// # The caller's side of the bargain: case-sensitive matching
    ///
    /// The SQL given here must have run on a connection carrying `PRAGMA
    /// case_sensitive_like = true`. SQLite's `LIKE` ignores letter case unless
    /// a connection says otherwise, PostgreSQL's never does, and a plain `LIKE`
    /// is handed back as a plain `LIKE`, so without that setting the
    /// PostgreSQL statement matches fewer rows than the SQLite one did.
    ///
    /// Forward translation writes that pragma into every script it emits, as
    /// part of declaring the emitted dialect, but a pragma is connection state
    /// rather than anything held in the database file. An application that
    /// opens the replica later therefore has to set it, and nothing here can
    /// tell whether it did.
    ///
    /// Handing back `ILIKE` instead would not be the safer default. SQLite
    /// folds the ASCII letters only, so `'Ä' LIKE 'ä'` is false where
    /// PostgreSQL's `ILIKE` is true, which trades one wrong answer for another
    /// and adds a divergence outside ASCII.
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// # use pg2sqlite::options::Pg2SqliteOptions;
    /// # let translator =
    /// #     Pg2Sqlite::default().sql("CREATE TABLE t (id INT PRIMARY KEY, s TEXT);").unwrap();
    /// # let schema = translator.build_schema().unwrap();
    /// let pg = translator
    ///     .reverse_sql("SELECT s FROM t WHERE s LIKE 'a%'", &schema, &Pg2SqliteOptions::default())
    ///     .unwrap();
    /// assert_eq!(pg[0].to_string(), "SELECT s FROM t WHERE s LIKE 'a%'");
    /// ```
    ///
    /// # A zone-free timestamp gains a zone
    ///
    /// SQLite's one-argument `datetime(x)` converts to UTC when the value
    /// carries an offset and otherwise only tidies the printed form. It comes
    /// back as `x AT TIME ZONE 'UTC'`, which is exact for the first case and,
    /// for the second, right about the clock reading while turning a plain
    /// timestamp into a zone-aware one: SQLite answers `2026-08-08 15:04:05`
    /// where PostgreSQL answers `2026-08-08 15:04:05+00`.
    ///
    /// Splitting on the column's declared type would fix that and break the
    /// other side, since forward translation emits this same call for `AT TIME
    /// ZONE 'UTC'` over either kind of operand, so no single reversal is right
    /// about both.
    ///
    /// # Errors
    ///
    /// Returns [`crate::errors::Error::SqlParse`] if parsing fails,
    /// [`crate::errors::Error::UnsupportedReverseStatement`] for non-DML
    /// statements, or [`crate::errors::Error::RlsTableDetected`] for RLS
    /// backing table references.
    /// Refuses SQLite's `IN table` and `IN table_function(...)` shorthand.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::pg2sqlite::Pg2Sqlite;
    /// # use pg2sqlite::options::Pg2SqliteOptions;
    /// let translator =
    ///     Pg2Sqlite::default().sql("CREATE TABLE users (id UUID PRIMARY KEY, name TEXT);").unwrap();
    /// let schema = translator.build_schema().unwrap();
    /// let options = Pg2SqliteOptions::default();
    ///
    /// let pg_stmts = translator
    ///     .reverse_sql(
    ///         "SELECT * FROM users; INSERT INTO users VALUES ('abc', 'test');",
    ///         &schema,
    ///         &options,
    ///     )
    ///     .unwrap();
    /// assert_eq!(pg_stmts.len(), 2);
    /// ```
    pub fn reverse_sql<DB: crate::catalog::Catalog>(
        &self,
        sqlite_sql: &str,
        schema: &DB,
        options: &Pg2SqliteOptions,
    ) -> Result<Vec<ReversedStatement>, crate::errors::Error> {
        let stmts =
            sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SQLiteDialect {}, sqlite_sql)
                .map_err(|source| {
                    crate::errors::Error::from(crate::errors::SqlParseError::new(
                        sqlite_sql.to_owned(),
                        source,
                    ))
                })?;

        stmts.iter().map(|stmt| self.reverse_translate(stmt, schema, options)).collect()
    }
}
