//! Submodule defining the main translator struct.

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc, sync::Arc};
#[cfg(feature = "std")]
use std::path::PathBuf;

#[cfg(feature = "git")]
use git2::Repository;
use sql_traits::{
    structs::{AccessResolution, Deployment, ParseOptions, ParserDB, ParserDBIngestor},
    utils::walk::walk_relations,
};
use sqlparser::{
    ast::{
        AlterFunction, AlterFunctionOperation, AlterTableOperation, CascadeOption, CreateIndex,
        CreateTrigger, DropBehavior, DropTrigger, Ident, IndexType, ObjectName, ObjectNamePart,
        ObjectType, ReferentialAction, RenameTableNameKind, Statement, TriggerEvent, Value,
        ValueWithSpan,
    },
    dialect::PostgreSqlDialect,
    parser::{Parser, ParserError},
    tokenizer::{Location, Token},
};
#[cfg(feature = "git")]
use tempfile::TempDir;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    history,
    impls::{
        batch_cache::{KeyClasses, RoleIndependent, address},
        column_access,
        emitted_namespace::{Source, reject_name_collisions, sourced},
        object_name::last_ident_value_or_display,
        privileges::statement_refusals::Record,
        transaction_blocks::Disposition,
        translator_impls::{
            body_storage,
            create_index::{FtsTranslation, analyze_fts_index},
            deferred_constraint, definer,
            drop_column_rebuild::{LiveAttachments, StatementHistory},
            helper_answers::Answerers,
            hidden_referenced_rows::{
                self,
                body_statement_keys::{BoundKeys, Captures},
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

/// Registers a GIN / GiST FTS index so the `@@ to_tsquery` rewrite can gate on
/// a declared index. Without the catalog the rewrite referenced an undeclared
/// `<table>_fts` virtual table, causing a runtime error.
fn register_fts_index(
    create_index: &CreateIndex,
    schema: &ParserDB,
    context: &mut TranslationContext<'_>,
) {
    if !matches!(
        create_index.using,
        Some(sqlparser::ast::IndexType::GIN | sqlparser::ast::IndexType::GiST)
    ) {
        return;
    }
    let FtsTranslation::Fts5 { columns, .. } = analyze_fts_index(create_index, schema) else {
        return;
    };
    let table_name = last_ident_value_or_display(&create_index.table_name);
    for col in columns {
        context.add_fts_index(&table_name, &col);
    }
}

/// Registers a GiST index over `geometry`/`geography` columns in the
/// spatial-index catalog that drives query-time predicate rewriting.
///
/// A classification error is dropped on purpose: the per-statement translation
/// re-runs the same classifier and reports it with full context.
fn register_spatial_index(
    create_index: &CreateIndex,
    schema: &ParserDB,
    context: &mut TranslationContext<'_>,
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
fn register_deferred_key_checks<'s>(
    schemas: impl Iterator<Item = &'s ParserDB>,
    context: &mut TranslationContext<'_>,
) -> Result<(), crate::errors::Error> {
    use sql_traits::traits::DatabaseLike;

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
/// of `statements`, each read against the schema of its epoch, derive writes
/// into.
///
/// # Errors
///
/// Fails as [`overlay::record_overlaid_tables`] does.
fn record_overlaid_tables(
    options: &mut Pg2SqliteOptions,
    initial: Option<&ParserDB>,
    statements: &[Statement],
    epochs: &[PreparedEpoch],
) -> Result<(), crate::errors::Error> {
    let declared = epochs.iter().flat_map(|epoch| {
        statements[epoch.start..epoch.end].iter().filter_map(|statement| {
            match statement {
                Statement::CreateTrigger(trigger) => Some((trigger, &*epoch.schema)),
                _ => None,
            }
        })
    });
    overlay::record_overlaid_tables(options, initial, declared)
}

/// Registers, for each epoch, the tables the acting role reads in none of its
/// statements but in a later epoch, by the names the epoch's schema holds
/// them under. A rename ending an epoch is followed back to the name before
/// it, and a table a drop ends is another table than a later one of its name.
/// Such a table stays on the replica from its creation, so the rows written
/// before the role reads it are there when it does.
///
/// # Errors
///
/// Refuses an acting role the deployment or an epoch's schema holding tables
/// does not declare, and propagates a lookup failure.
fn register_pending_tables(
    statements: &[Statement],
    epochs: &[PreparedEpoch],
    context: &mut TranslationContext<'_>,
) -> Result<(), crate::errors::Error> {
    use sql_traits::traits::DatabaseLike;

    use crate::impls::{privileges::RoleTable, translator_impls::drop_column_rebuild::fold};

    let mut pending = Vec::new();
    let mut later = BTreeSet::new();
    for epoch in epochs.iter().rev() {
        if epoch.schema_end < epoch.end {
            table_shape::Touched::by(core::slice::from_ref(&statements[epoch.schema_end]))
                .follow_back(&mut later);
        }
        let schema = &*epoch.schema;
        let mut tables = schema.tables().filter(|table| !table.temporary).peekable();
        if tables.peek().is_none() {
            continue;
        }
        let Some(role) = crate::impls::session_variable::acting_role(schema, context)? else {
            return Ok(());
        };
        let mut read = Vec::new();
        let mut unread = BTreeSet::new();
        for table in tables {
            let name = fold(&table.name);
            if RoleTable::of(table, Some(role), schema)?.reads_any() {
                read.push(name);
            } else if later.contains(&name) {
                unread.insert(name);
            }
        }
        later.extend(read);
        if !unread.is_empty() {
            pending.push((Rc::clone(&epoch.schema), unread));
        }
    }
    context.set_pending_tables(pending);
    Ok(())
}

/// Registers every trigger the replica leaves to the server, each read
/// against the schema of its own epoch, an earlier batch's against the
/// schema it starts from, so no deferred check is queued for one, it shares
/// no slot, and a `DROP TRIGGER` of one drops nothing. A trigger whose
/// reading fails counts as kept, and its translation reports why.
fn register_left_out_triggers(
    statements: &[Statement],
    epochs: &[PreparedEpoch],
    initial_schema: Option<&ParserDB>,
    context: &mut TranslationContext<'_>,
) {
    use sql_traits::traits::DatabaseLike;

    use crate::impls::derived_writes::definer_hidden_read;

    let mut left_out = Vec::new();
    if let Some(schema) = initial_schema {
        for trigger in schema.triggers() {
            if let Ok(Some(_)) = definer_hidden_read(trigger, schema, context) {
                left_out.push(last_ident_value_or_display(&trigger.name));
            }
        }
    }
    for epoch in epochs {
        for statement in &statements[epoch.start..epoch.end] {
            if let Statement::CreateTrigger(trigger) = statement
                && let Ok(Some(_)) = definer_hidden_read(trigger, &epoch.schema, context)
            {
                left_out.push(last_ident_value_or_display(&trigger.name));
            }
        }
    }
    for name in left_out {
        context.add_left_out_trigger_name(&name);
    }
}

/// Registers the triggers the acting role never fires, each read in every
/// schema holding it, the schema the batch starts from and each epoch's,
/// which holds those live at its start and those it creates. One the role
/// fires in no such schema is left off for the whole batch, so no deferred
/// check is queued for one and it shares no slot, and a `DROP TRIGGER` of
/// one the role fires in none of some schema tolerates its absence. A schema
/// whose reading fails fires every trigger it holds.
fn register_unfired_triggers(
    statements: &[Statement],
    epochs: &[PreparedEpoch],
    initial_schema: Option<&ParserDB>,
    context: &mut TranslationContext<'_>,
) {
    use sql_traits::traits::DatabaseLike;

    use crate::{
        impls::translator_impls::unfired::unfired,
        options::{TableTrigger, follow_table_triggers, table_trigger},
    };

    context.record_every_trigger(statements, initial_schema);
    let (mut ever, mut fired) = (BTreeSet::new(), BTreeSet::new());
    let mut read = |triggers: &[TableTrigger], schema: &ParserDB| {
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
    let mut live: Vec<TableTrigger> =
        initial_schema.into_iter().flat_map(ParserDB::triggers).map(table_trigger).collect();
    if let Some(schema) = initial_schema {
        read(&live, schema);
    }
    for epoch in epochs {
        let mut held = live.clone();
        for statement in &statements[epoch.start..epoch.end] {
            follow_table_triggers(&mut live, statement);
            if let Statement::CreateTrigger(trigger) = statement {
                held.push(table_trigger(trigger));
            }
        }
        read(&held, &epoch.schema);
    }
    let always = ever.difference(&fired).cloned().collect();
    context.set_unfired_triggers(always, ever);
}

fn populate_prewalk_catalogs(
    statements: &[Statement],
    epochs: &[PreparedEpoch],
    initial_schema: Option<&ParserDB>,
    context: &mut TranslationContext<'_>,
) {
    use crate::impls::translator_impls::deferred_constraint::DeferredTrigger;

    // An earlier batch's triggers still queue deferred checks and inline their
    // functions. A trigger left to the server queues nothing on the replica.
    for trigger in initial_schema.into_iter().flat_map(|schema| {
        use sql_traits::traits::DatabaseLike;
        schema.triggers()
    }) {
        if let Some(deferred) = DeferredTrigger::of(trigger)
            && !context.leaves_out_trigger(trigger)
        {
            context.add_deferred_trigger(deferred);
        }
        if let Some(exec_body) = &trigger.exec_body {
            context
                .add_trigger_function_name(last_ident_value_or_display(&exec_body.func_desc.name));
        }
    }
    for epoch in epochs {
        for statement in &statements[epoch.start..epoch.end] {
            if let Statement::CreateIndex(create_index) = statement {
                register_fts_index(create_index, &epoch.schema, context);
            }
        }
    }
    for statement in statements {
        register_declared_object_name(statement, context);
        context.carry_trigger_functions(statement);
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
    let initial_triggers = initial_schema.into_iter().flat_map(|schema| {
        use sql_traits::traits::DatabaseLike;
        schema.triggers()
    });
    let maintains = |trigger: &CreateTrigger, schema: &ParserDB| {
        matches!(trigger.period, Some(sqlparser::ast::TriggerPeriod::Before))
            && trigger
                .events
                .iter()
                .any(|event| matches!(event, TriggerEvent::Insert | TriggerEvent::Update(_)))
            && crate::impls::translator_impls::create_trigger::is_plain_row_trigger(trigger, schema)
                .is_ok_and(|plain| !plain)
    };
    let maintainers: Vec<&CreateTrigger> = initial_schema
        .into_iter()
        .flat_map(|schema| {
            use sql_traits::traits::DatabaseLike;
            schema.triggers().filter(move |trigger| maintains(trigger, schema))
        })
        .chain(epochs.iter().flat_map(|epoch| {
            statements[epoch.start..epoch.end].iter().filter_map(|statement| {
                match statement {
                    Statement::CreateTrigger(trigger) if maintains(trigger, &epoch.schema) => {
                        Some(trigger)
                    }
                    _ => None,
                }
            })
        }))
        .collect();
    // A trigger left to the server never fires on SQLite, so it shares no slot.
    let shared = crate::impls::translator_impls::trigger_slots::shared_slot_triggers(
        initial_triggers,
        statements,
        |trigger| !context.leaves_out_trigger(trigger),
        |trigger| maintainers.iter().any(|maintainer| core::ptr::eq(*maintainer, trigger)),
    );
    context.set_shared_slot_triggers(shared);
}

fn populate_spatial_index_catalog(
    statements: &[Statement],
    schema: &ParserDB,
    context: &mut TranslationContext<'_>,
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
fn generated_prelude<'s>(
    translated: &[Vec<Statement>],
    schemas: impl Iterator<Item = &'s ParserDB>,
    options: &Pg2SqliteOptions,
    had_rls_tables: bool,
    context: &TranslationContext<'_>,
) -> Result<Vec<(&'static str, Statement)>, crate::errors::Error> {
    use sql_traits::traits::DatabaseLike;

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
/// rebinding forms among them, and puts in its setup the connection pragmas
/// they rely on.
fn finish_script(script: &mut Script, warnings: &mut Vec<crate::warnings::TranslationWarning>) {
    for statement in script
        .files
        .statements_mut()
        .chain(script.connection.iter_mut().flatten())
        .chain(script.functions.iter_mut().map(|function| &mut function.body))
    {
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
fn register_declared_object_name(statement: &Statement, context: &mut TranslationContext<'_>) {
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
    /// The helper functions the statements the database holds may call.
    starting_functions: Vec<HelperFunction>,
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

#[derive(Clone)]
struct PreparedEpoch {
    start: usize,
    /// The end of the statements `schema` holds, short of `end` by the
    /// statement ending the epoch.
    schema_end: usize,
    end: usize,
    schema: Rc<ParserDB>,
    /// Snapshots taken before each column change inside the epoch, which bind
    /// the references written before that change.
    bindings: Vec<ColumnChange>,
    /// Snapshots taken before each `DROP INDEX`, which still hold its indexes.
    before_index_drops: Vec<(usize, Rc<ParserDB>)>,
    /// Snapshots taken at each `CREATE TRIGGER`, which hold the function it
    /// runs and the names its body reaches where it fires, and after each
    /// `CREATE VIEW`, which hold the relations its query binds.
    declaration_snapshots: Vec<(usize, Rc<ParserDB>)>,
    /// The schemas on either side of each statement a live trigger's
    /// translation can depend on.
    events: Vec<EventSnapshots>,
    /// The schemas bodies bind their keys against on either side of each
    /// event, one shared snapshot for each run of snapshots binding equal
    /// keys.
    key_bindings: Vec<(Rc<ParserDB>, Rc<ParserDB>)>,
}

/// The schema `input` finishes as, the last of `epochs` where that one ends
/// the batch and finishing rolls back no transaction left open.
fn finished_schema(input: ParserDBIngestor, epochs: &[PreparedEpoch]) -> Rc<ParserDB> {
    match epochs.last() {
        Some(last) if last.schema_end == last.end && !input.rolls_back_on_finish() => {
            Rc::clone(&last.schema)
        }
        _ => Rc::new(input.finish()),
    }
}

/// The schemas before and after statement `index`.
#[derive(Clone)]
struct EventSnapshots {
    index: usize,
    before: Rc<ParserDB>,
    after: Rc<ParserDB>,
}

/// The snapshot of `snapshots` taken at statement `index`.
fn snapshot_at(snapshots: &[(usize, Rc<ParserDB>)], index: usize) -> Option<&ParserDB> {
    snapshots.iter().find(|(position, _)| *position == index).map(|(_, schema)| &**schema)
}

/// The snapshot of the state `input` holds, `current` keeping the one taken
/// since `input` last changed.
fn shared_snapshot(input: &ParserDBIngestor, current: &mut Option<Rc<ParserDB>>) -> Rc<ParserDB> {
    Rc::clone(current.get_or_insert_with(|| Rc::new(input.snapshot())))
}

/// A statement changing a table's columns, and the schema before it.
#[derive(Clone)]
struct ColumnChange {
    index: usize,
    before: Rc<ParserDB>,
    /// Whether the statement drops a column, so it was written against the
    /// schema still holding the column and what hangs off it.
    drops: bool,
}

impl ColumnChange {
    /// Records `statement`, at `index` of the batch, against the schema
    /// before it.
    fn new(index: usize, statement: &Statement, before: Rc<ParserDB>) -> Self {
        let drops = matches!(statement, Statement::AlterTable(alter_table) if alter_table
            .operations
            .iter()
            .any(|operation| matches!(operation, AlterTableOperation::DropColumn { .. })));
        Self { index, before, drops }
    }
}

impl PreparedEpoch {
    fn position<'s, 'c>(
        &'s self,
        index: usize,
        context: &'s TranslationContext<'c>,
        outline: &history::transactions::Outline,
    ) -> Position<'s, 'c> {
        Position {
            index,
            schema: &self.schema,
            binding: self.written(index),
            context,
            in_transaction: outline.in_transaction(index),
        }
    }

    /// Every schema the epoch holds.
    fn schemas(&self) -> impl Iterator<Item = &ParserDB> {
        self.held().map(|schema| &**schema)
    }

    /// The schemas [`Self::schemas`] reads, each shared.
    fn held(&self) -> impl Iterator<Item = &Rc<ParserDB>> {
        core::iter::once(&self.schema)
            .chain(self.bindings.iter().map(|change| &change.before))
            .chain(self.before_index_drops.iter().map(|(_, schema)| schema))
            .chain(self.declaration_snapshots.iter().map(|(_, schema)| schema))
            .chain(self.events.iter().flat_map(|event| [&event.before, &event.after]))
    }

    /// The schema a column reference in statement `index` binds against.
    fn binding(&self, index: usize) -> &ParserDB {
        self.bindings
            .iter()
            .find(|change| change.index > index)
            .map_or(&*self.schema, |change| &*change.before)
    }

    /// The schema statement `index` was written against.
    fn written(&self, index: usize) -> &ParserDB {
        if let Some(schema) = snapshot_at(&self.before_index_drops, index)
            .or_else(|| snapshot_at(&self.declaration_snapshots, index))
        {
            return schema;
        }
        self.bindings
            .iter()
            .find(|change| change.drops && change.index == index)
            .map_or_else(|| self.binding(index), |change| &*change.before)
    }

    /// The key declarations present before statement `index`.
    fn body_key_schema(&self, index: usize) -> &ParserDB {
        match self.events.iter().position(|event| event.index >= index) {
            Some(position) => &self.key_bindings[position].0,
            None => {
                self.key_bindings.last().map_or_else(|| self.written(index), |(_, after)| after)
            }
        }
    }

    /// The key declarations present after statement `index`.
    fn body_key_schema_after(&self, index: usize) -> &ParserDB {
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
        let mut settled: Vec<Rc<ParserDB>> = Vec::with_capacity(2 * self.events.len());
        // The last settled snapshot with the class of its keys, and how many
        // statements of the batch the last snapshot holds.
        let mut bound: Option<(Rc<ParserDB>, usize)> = None;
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
                    let keys = BoundKeys::of(snapshot)?;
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
    fn event(&self, index: usize) -> Option<&EventSnapshots> {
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

/// The pass-through view standing for the table `create_table`, statement
/// `index` of the batch, with the columns the table holds once statement `at`
/// of its epoch has run, until the relations and columns its final view reads
/// exist.
fn pass_through_view(
    epochs: &[PreparedEpoch],
    context: &TranslationContext<'_>,
    (index, at): (usize, usize),
    create_table: &sqlparser::ast::CreateTable,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let epoch =
        epochs.iter().find(|epoch| epoch.end > index).expect("the epochs cover every statement");
    // A statement that drops or renames a table ends its epoch, so every
    // schema of the epoch creating a table still holds it.
    let written = epoch.binding(at);
    let table = crate::impls::object_name::resolve_declared_table(written, create_table)?
        .expect("the epoch creating a table holds it");
    // The final view's triggers forward the same defaults and already reported
    // what translating them warns about.
    crate::impls::translator_impls::rls::generate_pass_through_view_statements(
        table,
        written,
        &context.with_written_schema(written),
        &mut |_| {},
    )
}

struct PreparedSchema<'a> {
    /// The statements as written, with each unnamed index given its name.
    sources: Cow<'a, [Statement]>,
    schema: Result<Rc<ParserDB>, crate::errors::Error>,
    options: Pg2SqliteOptions,
    epochs: Vec<PreparedEpoch>,
    had_rls_tables: bool,
    initial_schema: Option<ParserDB>,
    complete: bool,
    dispositions: Vec<crate::impls::transaction_blocks::Disposition>,
}

impl PreparedSchema<'_> {
    /// The translation context for this batch, borrowing `options`.
    fn context<'a>(&self, options: &'a Pg2SqliteOptions) -> TranslationContext<'a> {
        if self.complete {
            TranslationContext::with_complete_schema(options)
        } else {
            TranslationContext::new(options)
        }
    }

    /// The schemas the batch builds, each shared.
    fn held(&self) -> Vec<Rc<ParserDB>> {
        self.schema
            .iter()
            .chain(self.epochs.iter().flat_map(PreparedEpoch::held))
            .map(Rc::clone)
            .collect()
    }

    /// This preparation acting as `role`, sharing its schemas, or `None`
    /// when the batch did not ingest.
    fn acting_as(&self, role: &str) -> Option<Self> {
        let schema = self.schema.as_ref().ok()?;
        Some(Self {
            sources: self.sources.clone(),
            schema: Ok(Rc::clone(schema)),
            options: self.options.clone().with_acting_role(role),
            epochs: self.epochs.clone(),
            had_rls_tables: self.had_rls_tables,
            initial_schema: self.initial_schema.clone(),
            complete: self.complete,
            dispositions: self.dispositions.clone(),
        })
    }
}

struct PreparedStatements<'a> {
    sources: Cow<'a, [Statement]>,
    schema: Rc<ParserDB>,
    /// The copy of the starting schema the statements were translated
    /// against, which results the batch cache keeps are read against.
    initial_schema: Option<ParserDB>,
    statements: Vec<Vec<Statement>>,
    /// Whether each statement's emitted triggers were rebuilt from other
    /// statements' triggers sharing their slots, or drop SQLite triggers an
    /// earlier statement's translation created.
    rebuilt_triggers: Vec<bool>,
    /// Whether a view held back until the relations it reads exist moved out
    /// of or into each statement's emitted statements.
    held_views: Vec<bool>,
    /// Tables the translation adds before the source's statements.
    prelude: Vec<Statement>,
    warnings: Vec<crate::warnings::TranslationWarning>,
    epochs: Vec<PreparedEpoch>,
    dispositions: Vec<crate::impls::transaction_blocks::Disposition>,
    /// The functions the acting role may call, registered under their
    /// PostgreSQL names.
    client_functions: Vec<HelperFunction>,
}

/// Each statement's emitted statements, whether its triggers were rebuilt from
/// others sharing their slots, and the warnings the translation raised.
type TranslatedUnits = (Vec<Vec<Statement>>, Vec<bool>, Vec<crate::warnings::TranslationWarning>);

struct PreparedTranslation {
    script: Script,
    warnings: Vec<crate::warnings::TranslationWarning>,
}

/// A translated batch once its objects are placed, before the history forms
/// are built.
struct PlacedBatch<'b, 'c> {
    /// The schema the batch leaves.
    schema: &'b ParserDB,
    sources: &'b [Statement],
    /// The statements each of `sources` emits.
    statements: &'b [Vec<Statement>],
    prelude: &'b [Statement],
    placed: &'b crate::history::placement::Placed,
    context: &'b TranslationContext<'c>,
}

/// Where in the batch a statement is translated.
#[derive(Clone, Copy)]
struct Position<'s, 'c> {
    index: usize,
    /// The epoch's schema, which holds the replica's shape.
    schema: &'s ParserDB,
    /// The schema the statement was written against.
    binding: &'s ParserDB,
    context: &'s TranslationContext<'c>,
    in_transaction: bool,
}

/// What the statements translated so far leave live.
struct Trackers {
    trigger_slots: TriggerSlots,
    marker_tables: MarkerTables,
    attachments: LiveAttachments,
    overlay_mirrors: OverlayMirrors,
    shape_triggers: Vec<crate::options::TableTrigger>,
}

/// A reshape's statements, the schema the replica held before it with the
/// keys bodies bound against, the tables whose shape it changes, and the
/// captures body statements keep before and after it.
type Reshaped<'s> =
    (Vec<Statement>, (&'s ParserDB, &'s ParserDB), Vec<ObjectName>, (Rc<Captures>, Rc<Captures>));

/// The physical shape, its statement boundary, and its written key metadata.
type ReplicaShape<'s> = (&'s ParserDB, usize, &'s ParserDB);

impl Trackers {
    fn seeded(
        initial: Option<&ParserDB>,
        context: &TranslationContext<'_>,
    ) -> Result<Self, crate::errors::Error> {
        Ok(Self {
            trigger_slots: TriggerSlots::seeded(initial)?,
            marker_tables: MarkerTables::seeded(initial, context.is_strict_rls_validation())?,
            attachments: LiveAttachments::seeded(initial, context)?,
            overlay_mirrors: OverlayMirrors::default(),
            shape_triggers: Vec::new(),
        })
    }

    /// Installs each shared slot in the last unit that contributed a key.
    fn finish_declarations<'s, 'c: 's>(
        &mut self,
        translated: &mut [Vec<Statement>],
        dispatchers: &mut BTreeSet<ObjectName>,
        position: impl Fn(usize) -> Position<'s, 'c>,
    ) -> Result<(), crate::errors::Error> {
        for (index, slots) in self.trigger_slots.take_pending() {
            let at = position(index);
            let written = at.context.with_written_schema(at.binding);
            let written = written.with_history(StatementHistory {
                attachments: &self.attachments,
                in_transaction: at.in_transaction,
            });
            let mut emitted = self.trigger_slots.rebuild_keys(slots, at.schema, &written)?;
            self.follow_generated(&mut emitted, at)?;
            body_storage::append_dispatchers(&mut emitted, at.context, dispatchers);
            translated[index].extend(emitted);
        }
        Ok(())
    }

    fn follow_generated(
        &mut self,
        emitted: &mut Vec<Statement>,
        at: Position<'_, '_>,
    ) -> Result<(), crate::errors::Error> {
        self.overlay_mirrors.follow(emitted, at.schema, at.context)?;
        self.marker_tables.create_named(emitted);
        self.attachments.follow_emitted(emitted);
        Ok(())
    }

    /// `statement` translated at `at`.
    fn translate(
        &self,
        statement: &Statement,
        at: Position<'_, '_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, crate::errors::Error> {
        let written = at.context.with_written_schema(at.binding);
        let written = written.with_history(StatementHistory {
            attachments: &self.attachments,
            in_transaction: at.in_transaction,
        });
        let written =
            written.with_declaration(Declaration::Statement { statement, schema: at.binding });
        column_access::resolve_columns(statement, at.binding, &written)?
            .translated(statement.translate_with_warnings(at.schema, &written, emit), &written)
    }

    /// The statements moving the replica from the shape `applied` holds to
    /// `shape`, for the tables the statements of `statements` separating the
    /// two reach, followed, with the schema `applied` held and the tables
    /// whose shape changes, `applied` then holding `shape`. A shape is a
    /// schema with the end of the statements it holds. `boundary` is what the
    /// statement ending the epoch emitted. `seeded` holds the triggers of the
    /// schema the batch starts from, which the tables of that schema
    /// translate with. Absent when `applied` already holds `shape`.
    fn reshape<'a, 's: 'a>(
        &mut self,
        applied: &mut Option<ReplicaShape<'s>>,
        (shape, shape_end, binding): ReplicaShape<'s>,
        (statements, boundary): (&[Statement], &[Statement]),
        (at, seeded): (Position<'a, '_>, Option<&[crate::options::TableTrigger]>),
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<Reshaped<'s>>, crate::errors::Error> {
        let triggers_changed = self.shape_triggers != at.context.live_table_triggers();
        let previous_triggers = triggers_changed.then(|| {
            core::mem::replace(&mut self.shape_triggers, at.context.live_table_triggers().to_vec())
        });
        let binding_changed =
            applied.as_ref().is_some_and(|(_, _, held)| !core::ptr::eq(*held, binding));
        let Some((before, held_end, held_binding)) =
            applied.replace((shape, shape_end, binding)).filter(|(held, _, _)| {
                triggers_changed || binding_changed || !core::ptr::eq(*held, shape)
            })
        else {
            return Ok(None);
        };
        let at = Position { schema: shape, ..at };
        let before_context = at.context.with_table_triggers(
            previous_triggers.as_deref().unwrap_or(at.context.live_table_triggers()),
        );
        let seeded_context = seeded
            .filter(|_| held_end == 0)
            .map(|triggers| before_context.with_batch_triggers(triggers));
        let held_context =
            seeded_context.as_ref().unwrap_or(&before_context).with_body_key_schema(held_binding);
        let target_context = at.context.with_body_key_schema(binding);
        let held_captures = Captures::of(before, &held_context)?;
        let captures = Captures::of(shape, &target_context)?;
        let mut touched = table_shape::Touched::by(&statements[held_end..shape_end]);
        touched.captures_moved(held_captures.moved(&captures));
        let (mut reshaped, tables) = {
            let written = at.context.with_history(StatementHistory {
                attachments: &self.attachments,
                in_transaction: at.in_transaction,
            });
            table_shape::reshaped(
                (before, shape),
                &touched,
                boundary,
                &written,
                &mut |statement, schema, side| {
                    let mut warnings = Vec::new();
                    let context = match side {
                        table_shape::ReplicaSide::Held => &held_context,
                        table_shape::ReplicaSide::Target => &target_context,
                    };
                    let translated = self.translate(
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
        Ok(Some((reshaped, (before, held_binding), tables, (held_captures, captures))))
    }

    /// The statements taking each of `reemissions` off at `before`, every
    /// drop followed before any create, as the drops run first.
    fn drop_reemitted(
        &mut self,
        reemissions: &[Reemission],
        before: Position<'_, '_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Vec<Statement>, crate::errors::Error> {
        let mut statements = Vec::new();
        for reemission in reemissions {
            let mut dropped = self.translate(&reemission.drop, before, &mut *emit)?;
            self.follow(&reemission.drop, &mut dropped, before, &reemission.created)?;
            statements.append(&mut dropped);
        }
        Ok(statements)
    }

    /// The statements creating each of `reemissions` again at `after`, with
    /// the warnings their translations reported sent to `emit`.
    fn create_reemitted(
        &mut self,
        reemissions: Vec<Reemission>,
        after: Position<'_, '_>,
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

    /// Follows `emitted`, `statement`'s translation, and answers whether
    /// merging slots rewrote it or it drops one of `superseded`.
    ///
    /// `superseded` names SQLite triggers `statement` takes off that `emitted`
    /// leaves alone.
    fn follow(
        &mut self,
        statement: &Statement,
        emitted: &mut Vec<Statement>,
        at: Position<'_, '_>,
        superseded: &[ObjectName],
    ) -> Result<bool, crate::errors::Error> {
        let written = at.context.with_written_schema(at.binding);
        let written = written.with_history(StatementHistory {
            attachments: &self.attachments,
            in_transaction: at.in_transaction,
        });
        let rebuilt =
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
        let drops_superseded = !left.is_empty();
        emitted.extend(left);
        self.overlay_mirrors.follow(emitted, at.schema, at.context)?;
        self.marker_tables.follow(statement, emitted);
        self.attachments.apply(statement, emitted);
        Ok(rebuilt || drops_superseded)
    }
}

/// Translates `statement` at `at`, re-emitting around it each live trigger
/// whose translation it changes.
///
/// `sides` are the positions before and after the statement, present when a
/// trigger can depend on it, and `initial` is the schema a seeded trigger was
/// last translated on. Answers the statements and whether retranslating
/// `statement` alone cannot reproduce them.
fn translate_followed(
    statement: &Statement,
    at: Position<'_, '_>,
    sides: Option<(Position<'_, '_>, Position<'_, '_>)>,
    initial: Option<(&ParserDB, &[crate::options::TableTrigger])>,
    trackers: &mut Trackers,
    follower: &mut TriggerFollower,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Vec<Statement>, bool), crate::errors::Error> {
    let seeded_triggers = initial.map_or(&[][..], |(_, triggers)| triggers);
    let seeded_tables = at.context.with_table_triggers(seeded_triggers);
    let seeded_context = seeded_tables.with_batch_triggers(seeded_triggers);
    let reemissions = match sides {
        Some((before, after)) if !follower.is_empty() && TriggerFollower::is_event(statement) => {
            let seeded = initial.map_or(before, |(initial, _)| {
                Position { schema: initial, binding: initial, context: &seeded_context, ..before }
            });
            let captures = |side: Position<'_, '_>| {
                Captures::of(side.schema, &side.context.with_written_schema(side.binding))
            };
            follower.reemissions(
                statement,
                (before.binding, after.binding),
                (&captures(before)?, &captures(after)?),
                &mut |source, sink| trackers.translate(source, seeded, sink),
                &mut |source, sink| trackers.translate(source, after, sink),
            )?
        }
        _ => Vec::new(),
    };
    let mut emitted = match sides {
        Some((before, _)) => trackers.drop_reemitted(&reemissions, before, &mut *emit)?,
        None => Vec::new(),
    };
    // A dropped or replaced trigger takes every SQLite trigger it created.
    let replaced = match statement {
        Statement::DropTrigger(drop) => Some((&drop.trigger_name, drop.table_name.as_ref())),
        Statement::CreateTrigger(create) if create.or_replace => {
            Some((&create.name, Some(&create.table_name)))
        }
        _ => None,
    };
    let superseded = match replaced {
        Some((name, table)) => {
            let seeded = initial.map_or(at, |(initial, _)| {
                Position { schema: initial, binding: initial, context: &seeded_context, ..at }
            });
            follower.created(name, table, &mut |source, sink| {
                trackers.translate(source, seeded, sink)
            })?
        }
        None => Vec::new(),
    };
    let mut own = trackers.translate(statement, at, &mut *emit)?;
    let rendered =
        if matches!(statement, Statement::CreateTrigger(_)) { own.clone() } else { Vec::new() };
    let mut rebuilt = trackers.follow(statement, &mut own, at, &superseded)?;
    follower.follow(statement, &rendered);
    emitted.append(&mut own);
    if let Some((_, after)) = sides {
        rebuilt |= !reemissions.is_empty();
        emitted.append(&mut trackers.create_reemitted(reemissions, after, emit)?);
    }
    Ok((emitted, rebuilt))
}

/// The statements moving the replica from the shape `applied` holds to
/// `shape`, as [`Trackers::reshape`] gives them, followed by each live
/// trigger on a table whose shape changes, re-emitted as that shape takes it.
///
/// `boundary` is what the statement ending the epoch emitted, and `initial`
/// is the schema a seeded trigger was last translated on.
fn reshape_followed<'a, 's: 'a>(
    (trackers, follower): (&mut Trackers, &mut TriggerFollower),
    (applied, shape): (&mut Option<ReplicaShape<'s>>, ReplicaShape<'s>),
    (statements, boundary): (&[Statement], &[Statement]),
    at: Position<'a, '_>,
    initial: Option<(&ParserDB, &[crate::options::TableTrigger])>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<Vec<Statement>, crate::errors::Error> {
    let seeded_triggers = initial.map(|(_, triggers)| triggers);
    let Some((mut emitted, (held, held_binding), tables, captures)) = trackers.reshape(
        applied,
        shape,
        (statements, boundary),
        (at, seeded_triggers),
        &mut *emit,
    )?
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
    let after_context = at.context.with_body_key_schema(shape.2);
    let before = Position { schema: held, binding: held, context: &before_context, ..at };
    let after = Position { schema: shape.0, binding: shape.0, context: &after_context, ..at };
    let seeded_triggers = seeded_triggers.unwrap_or(&[]);
    let seeded_tables = at.context.with_table_triggers(seeded_triggers);
    let seeded_context = seeded_tables.with_batch_triggers(seeded_triggers);
    let seeded = initial.map_or(before, |(initial, _)| {
        Position { schema: initial, binding: initial, context: &seeded_context, ..before }
    });
    let reemissions = follower.reshaped(
        (&tables, &flipped),
        (&captures.0, &captures.1),
        &mut |source, sink| trackers.translate(source, seeded, sink),
        &mut |source, sink| trackers.translate(source, after, sink),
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

/// Translates `statement` at `at`, after the drops `cascaded` that a
/// `CASCADE` runs first, with the reshape moving the replica from the shape
/// `applied` holds to `shape`. Answers the statements and whether
/// retranslating `statement` alone cannot reproduce them.
///
/// `sides` and `initial` are as [`translate_followed`] takes them.
fn translate_shaped<'a, 's: 'a>(
    (trackers, follower): (&mut Trackers, &mut TriggerFollower),
    (applied, (shape, binding)): (&mut Option<ReplicaShape<'s>>, (ReplicaShape<'s>, &'s ParserDB)),
    (statement, cascaded): (&Statement, &[Statement]),
    statements: &[Statement],
    (at, sides): (Position<'a, '_>, Option<(Position<'a, '_>, Position<'a, '_>)>),
    initial: Option<(&ParserDB, &[crate::options::TableTrigger])>,
    emit: crate::warnings::WarningSink<'_>,
) -> Result<(Vec<Statement>, bool), crate::errors::Error> {
    // SQLite checks every view as a table renames, so the next epoch's shape
    // follows.
    let ends_epoch = Pg2Sqlite::schema_ends_epoch(statement);
    let mut emitted = Vec::new();
    if !ends_epoch
        && cascaded.is_empty()
        && !matches!(statement, Statement::DropTrigger(_) | Statement::DropFunction(_))
    {
        emitted = reshape_followed(
            (trackers, follower),
            (applied, shape),
            (statements, &[]),
            at,
            initial,
            &mut *emit,
        )?;
    }
    let mut rebuilt = !emitted.is_empty();
    for drop in cascaded {
        let (mut dropped, _) =
            translate_followed(drop, at, None, initial, trackers, follower, &mut *emit)?;
        rebuilt |= !dropped.is_empty();
        emitted.append(&mut dropped);
    }
    let (mut own, own_rebuilt) =
        translate_followed(statement, at, sides, initial, trackers, follower, &mut *emit)?;
    {
        let reshaped = reshape_followed(
            (trackers, follower),
            (applied, (shape.0, shape.1, binding)),
            (statements, &own),
            at,
            initial,
            emit,
        )?;
        rebuilt |= !reshaped.is_empty();
        own.extend(reshaped);
    }
    emitted.append(&mut own);
    Ok((emitted, rebuilt || own_rebuilt))
}

fn continues_declarations(statement: &Statement) -> bool {
    match statement {
        Statement::CreateTable(table) => table.query.is_none(),
        Statement::Grant(_) | Statement::Revoke(_) => true,
        _ => false,
    }
}

/// Translates `creations`, which recreate objects `schema` holds, in order as
/// one batch over `schema`, the way a batch that declares them translates.
/// Triggers sharing a slot merge into one SQLite trigger, and each trigger on
/// an overlaid table gains its overlay copies.
///
/// # Errors
///
/// Fails as the translation of a creation does.
pub(crate) fn translate_creations(
    creations: &[Statement],
    schema: &ParserDB,
    context: &TranslationContext<'_>,
) -> Result<Vec<Vec<Statement>>, crate::errors::Error> {
    let mut trackers = Trackers::seeded(None, context)?;
    let mut live = Vec::new();
    let mut dispatchers = BTreeSet::new();
    let mut translated = Vec::with_capacity(creations.len());
    for (index, creation) in creations.iter().enumerate() {
        crate::options::follow_table_triggers(&mut live, creation);
        let context = context.with_table_triggers(&live);
        let at =
            Position { index, schema, binding: schema, context: &context, in_transaction: false };
        let mut emitted = trackers.translate(creation, at, &mut |_| {})?;
        trackers.follow(creation, &mut emitted, at, &[])?;
        crate::impls::translator_impls::body_storage::append_dispatchers(
            &mut emitted,
            &context,
            &mut dispatchers,
        );
        translated.push(emitted);
        if !creations.get(index + 1).is_some_and(continues_declarations) {
            trackers.finish_declarations(&mut translated, &mut dispatchers, |index| {
                Position { index, ..at }
            })?;
        }
    }
    Ok(translated)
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

    /// Refuses a table that is both renamed and placed under row level
    /// security.
    ///
    /// Row level security is realised as a backing table, two views, and five
    /// triggers all named after the table. A SQLite table rename cannot move
    /// that generated set together.
    fn reject_rename_of_secured_table(
        statements: &[Statement],
    ) -> Result<(), crate::errors::Error> {
        let mut renamed: Vec<(String, String)> = Vec::new();
        let mut secured: Vec<String> = Vec::new();

        for statement in statements {
            match statement {
                Statement::AlterTable(alter_table) => {
                    let subject = last_ident_value_or_display(&alter_table.name);
                    for operation in &alter_table.operations {
                        match operation {
                            AlterTableOperation::RenameTable { table_name } => {
                                let (RenameTableNameKind::As(name) | RenameTableNameKind::To(name)) =
                                    table_name;
                                renamed.push((subject.clone(), last_ident_value_or_display(name)));
                            }
                            AlterTableOperation::EnableRowLevelSecurity
                            | AlterTableOperation::ForceRowLevelSecurity => {
                                secured.push(subject.clone());
                            }
                            _ => {}
                        }
                    }
                }
                Statement::CreatePolicy(policy) => {
                    secured.push(last_ident_value_or_display(&policy.table_name));
                }
                _ => {}
            }
        }

        for (old_name, new_name) in renamed {
            let Some(name) =
                secured.iter().find(|secured| **secured == old_name || **secured == new_name)
            else {
                continue;
            };
            return Err(crate::errors::Error::forward_refusal(format!(
                "table `{name}` is both renamed (`{old_name}` to `{new_name}`) and placed under \
                 row level security in the same translation unit. Row level security is realised \
                 as a backing table, two views, and five triggers named after the table, and a \
                 rename cannot move them together. Rename the table in an earlier translation \
                 unit than the one that enables row level security on it, or create it under its \
                 final name."
            )));
        }
        Ok(())
    }

    /// Starts incremental schema ingestion with external grants allowed, run
    /// as `session_role` when one is named, which then owns what the input
    /// creates, in a session starting in `time_zone` when one is named.
    ///
    /// A schema built from nothing has no role setting that could reach the
    /// session running it, so the zone it starts in is the server's.
    fn translation_ingestor(
        session_role: Option<&str>,
        time_zone: Option<&str>,
    ) -> Result<ParserDBIngestor, crate::errors::Error> {
        let options = ParseOptions::default().with_access_resolution(AccessResolution::OpenWorld);
        let options = match session_role {
            Some(role) => options.with_session_role(role),
            None => options,
        };
        let options = match time_zone {
            Some(zone) => options.with_session_time_zone(zone)?,
            None => options,
        };
        Ok(options.ingestor(&PostgreSqlDialect {}, "translation_db".to_owned()))
    }

    fn build_translation_schema(
        statements: Vec<Statement>,
    ) -> Result<ParserDB, crate::errors::Error> {
        let mut input = Self::translation_ingestor(None, None)?;
        for statement in statements {
            input = input.apply_statement(statement)?;
        }
        Ok(input.finish())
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

    /// The `DROP TRIGGER IF EXISTS` taking out of the translation schema a
    /// seeded trigger `statement` drops or replaces, since the schema holds
    /// none of the batch's own triggers.
    fn seeded_trigger_drop(statement: &Statement) -> Option<Statement> {
        let (trigger_name, table_name) = match statement {
            Statement::DropTrigger(drop) => (&drop.trigger_name, drop.table_name.as_ref()),
            Statement::CreateTrigger(create) if create.or_replace => {
                (&create.name, Some(&create.table_name))
            }
            _ => return None,
        };
        Some(Statement::DropTrigger(DropTrigger {
            if_exists: true,
            trigger_name: trigger_name.clone(),
            table_name: table_name.cloned(),
            option: None,
        }))
    }

    pub(crate) fn schema_ends_epoch(statement: &Statement) -> bool {
        if let Statement::AlterTable(alter_table) = statement {
            return alter_table
                .operations
                .iter()
                .any(|operation| matches!(operation, AlterTableOperation::RenameTable { .. }));
        }
        matches!(
            statement,
            Statement::Drop { object_type: ObjectType::Table | ObjectType::View, .. }
                | Statement::RenameTable(_)
                | Statement::DropFunction(_)
                | Statement::AlterType(sqlparser::ast::AlterType {
                    operation: sqlparser::ast::AlterTypeOperation::Rename(_),
                    ..
                })
        ) || crate::impls::translator_impls::function_moves::moves_functions(statement)
    }

    /// Whether a statement changes a table's columns, which can change what a
    /// column reference written before it binds to. An epoch keeps one
    /// snapshot for translation, so the history records one more before
    /// each such statement for binding references.
    fn changes_columns(statement: &Statement) -> bool {
        let Statement::AlterTable(alter_table) = statement else { return false };
        alter_table.operations.iter().any(|operation| {
            matches!(
                operation,
                AlterTableOperation::AddColumn { .. }
                    | AlterTableOperation::AlterColumn { .. }
                    | AlterTableOperation::DropColumn { .. }
                    | AlterTableOperation::RenameColumn { .. }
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

    /// Takes `functions` as the helper functions the statements the target
    /// database already holds may call, as the [`Script::functions`] of the
    /// translations that built it. The script translated keeps every one of
    /// them beside its own, so a connection registers the functions of the
    /// last script alone.
    ///
    /// # Errors
    ///
    /// Returns an error if a body does not parse as one SQLite statement.
    ///
    /// # Example
    ///
    /// ```
    /// # use pg2sqlite::prelude::*;
    /// let options = Pg2SqliteOptions::default();
    /// let source = Pg2Sqlite::default().sql("CREATE TABLE t (a INT);")?;
    /// let schema = source.build_schema()?;
    /// let held = source.translate_to_sql(&options)?;
    /// let migration = Pg2Sqlite::default()
    ///     .sql("CREATE INDEX t_a ON t (a);")?
    ///     .starting_functions(&held.functions)?
    ///     .translate_to_sql_with_schema(&schema, &options)?;
    /// assert!(migration.functions.is_empty());
    /// # Ok::<(), Error>(())
    /// ```
    pub fn starting_functions<S: AsRef<str>>(
        mut self,
        functions: &[HelperFunction<S>],
    ) -> Result<Self, crate::errors::Error> {
        for function in functions {
            let sql = function.body.as_ref();
            let parse_error = |source| {
                crate::errors::Error::from(crate::errors::SqlParseError::new(
                    sql.to_owned(),
                    source,
                ))
            };
            let mut statements =
                sqlparser::parser::Parser::parse_sql(&sqlparser::dialect::SQLiteDialect {}, sql)
                    .map_err(parse_error)?;
            let (Some(body), None) = (statements.pop(), statements.pop()) else {
                return Err(parse_error(sqlparser::parser::ParserError::ParserError(
                    "a helper function body is one statement".to_owned(),
                )));
            };
            self.starting_functions.push(HelperFunction {
                name: function.name.clone(),
                parameters: function.parameters.clone(),
                columns: function.columns.clone(),
                body,
            });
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

    /// Clones the git repository at `url` and loads its migrations.
    ///
    /// Only available with the `git` feature.
    ///
    /// # Errors
    ///
    /// Returns an error if the repository cannot be cloned or migrations cannot
    /// be read.
    #[cfg(feature = "git")]
    pub fn from_git(url: &str) -> Result<Self, crate::errors::Error> {
        let temp_dir = TempDir::new()?;
        Repository::clone(url, temp_dir.path())
            .map_err(|e| crate::errors::Error::GitError(e.to_string()))?;
        Self::ups(temp_dir.path())
    }

    /// The schemas the batch builds under `options` from `initial_schema`,
    /// with the key classes they bind left in `shared`.
    fn prepare_schema(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&ParserDB>,
        shared: &mut RoleIndependent,
    ) -> Result<PreparedSchema<'_>, crate::errors::Error> {
        use sql_traits::traits::DatabaseLike;

        let statements = &self.pg_statements;
        crate::impls::translator_impls::rls::ensure_usable_rls_table_suffix(options)?;
        crate::impls::session_variable::check_mappings(options)?;
        Self::reject_rename_of_secured_table(statements)?;
        Self::reject_alter_view_as(statements)?;
        let dispositions = crate::impls::transaction_blocks::analyse(statements)?;

        let mut options = options.clone();
        let had_rls_tables = match initial_schema {
            Some(schema) => schema.has_rls_tables()?,
            None => false,
        };
        let complete = initial_schema.is_some();
        let initial_namespace = initial_schema.cloned();
        let mut input = match initial_schema {
            // Ingestion resumes the session that built the schema.
            Some(schema) => schema.clone().into_ingestor(),
            None => {
                Self::translation_ingestor(
                    options.get_schema_owner_role(),
                    options.get_deployment().and_then(Deployment::default_time_zone),
                )?
            }
        };
        let mut epochs: Vec<PreparedEpoch> = Vec::new();
        let follows_triggers = initial_schema
            .is_some_and(|schema| schema.triggers().next().is_some())
            || statements.iter().any(|statement| matches!(statement, Statement::CreateTrigger(_)));
        let mut sources = Cow::Borrowed(statements.as_slice());
        let mut start = 0;
        let mut current = None;
        let schema = loop {
            if start >= statements.len() {
                break Ok(finished_schema(input, &epochs));
            }
            let boundary = statements[start..]
                .iter()
                .position(Self::schema_ends_epoch)
                .map(|offset| start + offset);
            let end = boundary.map_or(statements.len(), |index| index + 1);
            let schema_end = boundary.unwrap_or(end);
            let epoch;
            (input, epoch) = Self::prepare_epoch(
                statements,
                &mut sources,
                (start, schema_end, end),
                follows_triggers,
                (input, &mut current),
            )?;
            epochs.push(epoch);
            if let Some(index) = boundary {
                let event_before = (follows_triggers
                    && TriggerFollower::is_event(&statements[index]))
                .then(|| shared_snapshot(&input, &mut current));
                if let Some(before) = event_before.as_ref()
                    && let Cow::Owned(statement) =
                        Self::canonical_trigger_event(&statements[index], before)?
                {
                    sources.to_mut()[index] = statement;
                }
                if let Err(error) =
                    crate::impls::translator_impls::function_cascade::reject_other_dependents(
                        &statements[index],
                        &input,
                    )
                {
                    break Err(error);
                }
                match input.apply_statement(statements[index].clone()) {
                    Ok(next) => input = next,
                    Err(error) => break Err(error.into()),
                }
                current = None;
                if let (Some(before), Some(epoch)) = (event_before, epochs.last_mut()) {
                    let after = shared_snapshot(&input, &mut current);
                    epoch.events.push(EventSnapshots { index, before, after });
                }
            }
            start = end;
        };

        record_overlaid_tables(&mut options, initial_namespace.as_ref(), &sources, &epochs)?;
        for epoch in &mut epochs {
            epoch.settle_key_bindings(statements, shared.key_classes())?;
        }
        Ok(PreparedSchema {
            sources,
            schema,
            options,
            epochs,
            had_rls_tables,
            complete,
            dispositions,
            initial_schema: initial_namespace,
        })
    }

    fn canonical_trigger_owner(
        schema: &ParserDB,
        name: &ObjectName,
    ) -> Result<Option<ObjectName>, crate::errors::Error> {
        let Some(table) = crate::impls::object_name::resolve_translation_table(schema, name)?
        else {
            return Ok(None);
        };
        let mut owner = table.name.clone();
        if owner.0.len() == 1 {
            owner.0.insert(0, ObjectNamePart::Identifier(Ident::new("public")));
        }
        Ok(Some(owner))
    }

    fn canonical_trigger_event<'statement>(
        statement: &'statement Statement,
        schema: &ParserDB,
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
            Statement::Drop { object_type: ObjectType::Table, names, .. } => {
                for (index, name) in names.iter().enumerate() {
                    if let Some(owner) = Self::canonical_trigger_owner(schema, name)?
                        && owner != *name
                        && let Statement::Drop { names, .. } = canonical.to_mut()
                    {
                        names[index] = owner;
                    }
                }
            }
            Statement::AlterTable(alter_table)
                if alter_table.operations.iter().any(|operation| {
                    matches!(operation, AlterTableOperation::RenameTable { .. })
                }) =>
            {
                if let Some(owner) = Self::canonical_trigger_owner(schema, &alter_table.name)?
                    && owner != alter_table.name
                    && let Statement::AlterTable(alter_table) = canonical.to_mut()
                {
                    alter_table.name = owner;
                }
            }
            _ => {}
        }
        Ok(canonical)
    }

    /// The epoch of `statements` from `start` to `end`, whose statements up to
    /// `schema_end` are applied to `input`, with the snapshots its translation
    /// reads, and the ingestor after them. `current` holds the snapshot of
    /// `input` taken since it last changed, which every snapshot of the same
    /// state shares.
    fn prepare_epoch(
        statements: &[Statement],
        sources: &mut Cow<'_, [Statement]>,
        (start, schema_end, end): (usize, usize, usize),
        follows_triggers: bool,
        (mut input, current): (ParserDBIngestor, &mut Option<Rc<ParserDB>>),
    ) -> Result<(ParserDBIngestor, PreparedEpoch), crate::errors::Error> {
        let mut bindings = Vec::new();
        let mut before_index_drops = Vec::new();
        let mut declaration_snapshots = Vec::new();
        let mut events = Vec::new();
        crate::impls::enum_type::reject_late_added_values(&statements[start..schema_end], || {
            input.snapshot()
        })?;
        for (index, statement) in statements[start..schema_end].iter().enumerate() {
            if Self::changes_columns(statement) || Self::adds_foreign_key(statement) {
                let before = shared_snapshot(&input, current);
                bindings.push(ColumnChange::new(start + index, statement, before));
            }
            if matches!(statement, Statement::Drop { object_type: ObjectType::Index, .. }) {
                before_index_drops.push((start + index, shared_snapshot(&input, current)));
            }
            if matches!(statement, Statement::CreateTrigger(_)) {
                declaration_snapshots.push((start + index, shared_snapshot(&input, current)));
            }
            let event_before = (follows_triggers && TriggerFollower::is_event(statement))
                .then(|| shared_snapshot(&input, current));
            if let Some(before) = event_before.as_ref()
                && let Cow::Owned(statement) = Self::canonical_trigger_event(statement, before)?
            {
                sources.to_mut()[start + index] = statement;
            }
            if !Self::schema_statement_is_ignored(statement) {
                let mut applied = statement.clone();
                // PostgreSQL names an unnamed index against the catalog as
                // it stands.
                if let Statement::CreateIndex(create_index) = &mut applied
                    && create_index.name.is_none()
                    && let Some(name) = input.create_index_name(create_index)?
                {
                    create_index.name = Some(ObjectName(vec![ObjectNamePart::Identifier(name)]));
                    sources.to_mut()[start + index] = applied.clone();
                }
                input = input.apply_statement(applied)?;
                *current = None;
                if crate::impls::translator_impls::hidden_referenced_rows::declares_keys(statement)
                    && let Some(bound) =
                        crate::impls::translator_impls::hidden_referenced_rows::bind_declared_keys(
                            &sources[start + index],
                            &shared_snapshot(&input, current),
                        )?
                {
                    sources.to_mut()[start + index] = bound;
                }
                if matches!(statement, Statement::CreateView(_)) {
                    declaration_snapshots.push((start + index, shared_snapshot(&input, current)));
                }
            }
            if let Some(drop) = Self::seeded_trigger_drop(statement) {
                input = input.apply_statement(drop)?;
                *current = None;
            }
            if let Some(before) = event_before {
                let after = shared_snapshot(&input, current);
                events.push(EventSnapshots { index: start + index, before, after });
            }
        }
        let schema = shared_snapshot(&input, current);
        let epoch = PreparedEpoch {
            start,
            schema_end,
            end,
            schema,
            bindings,
            before_index_drops,
            declaration_snapshots,
            events,
            key_bindings: Vec::new(),
        };
        Ok((input, epoch))
    }
}

/// The schema holding the replica's shape once `statement`, of epoch
/// `epoch_index`, has run, with the end of the statements it holds, absent
/// when it ends the last epoch of a batch with no final schema.
///
/// An epoch-ending statement leaves the next epoch's shape.
fn epoch_shape<'s>(
    statement: &Statement,
    epochs: &'s [PreparedEpoch],
    epoch_index: usize,
    final_schema: Option<&'s ParserDB>,
) -> Option<(&'s ParserDB, usize)> {
    let epoch = &epochs[epoch_index];
    if Pg2Sqlite::schema_ends_epoch(statement) {
        match epochs.get(epoch_index + 1) {
            Some(next) => Some((&*next.schema, next.schema_end)),
            None => final_schema.map(|schema| (schema, epoch.end)),
        }
    } else {
        Some((&*epoch.schema, epoch.schema_end))
    }
}

/// The positions before and after `statement`, at `index` of epoch
/// `epoch_index`, when it is an event a trigger can depend on, `at` being the
/// statement's own position.
fn event_sides<'s, 'c>(
    statement: &Statement,
    epochs: &'s [PreparedEpoch],
    (epoch_index, index): (usize, usize),
    final_schema: Option<&'s ParserDB>,
    at: Position<'s, 'c>,
) -> Option<(Position<'s, 'c>, Position<'s, 'c>)> {
    let event = epochs[epoch_index].event(index)?;
    let shape = epoch_shape(statement, epochs, epoch_index, final_schema)
        .map_or(&*event.after, |(schema, _)| schema);
    Some((
        Position { binding: &event.before, ..at },
        Position { schema: shape, binding: &event.after, ..at },
    ))
}

impl Pg2Sqlite {
    fn translate_prepared<'a>(
        prepared: PreparedSchema<'a>,
        context: &mut TranslationContext<'_>,
        should_translate: impl FnMut(&Statement) -> bool,
    ) -> Result<PreparedStatements<'a>, crate::errors::Error> {
        let PreparedSchema {
            sources,
            schema,
            options,
            epochs,
            had_rls_tables,
            complete: _,
            dispositions,
            initial_schema,
        } = prepared;
        let statements = &*sources;
        register_pending_tables(statements, &epochs, context)?;
        // The translation reads again what registering the triggers left to
        // the server proved against the same schemas. The schemas stay alive
        // in what this returns, so the caller forgets them.
        context.batch_cache().borrow_mut().keep_for(
            initial_schema
                .iter()
                .chain(schema.as_deref().ok())
                .chain(epochs.iter().flat_map(PreparedEpoch::schemas)),
        );
        register_left_out_triggers(statements, &epochs, initial_schema.as_ref(), context);
        register_unfired_triggers(statements, &epochs, initial_schema.as_ref(), context);
        populate_prewalk_catalogs(statements, &epochs, initial_schema.as_ref(), context);
        let units = register_deferred_key_checks(
            initial_schema.iter().chain(epochs.iter().map(|epoch| &*epoch.schema)),
            context,
        )
        .and_then(|()| {
            Self::translate_units(
                statements,
                &epochs,
                &dispositions,
                (initial_schema.as_ref(), schema.as_deref().ok()),
                context,
                should_translate,
            )
        });
        let (mut translated, rebuilt_triggers, mut warnings) = units?;
        // A schema failing mid-batch leaves the statements after it
        // untranslated.
        let schema = schema?;
        let held_views = crate::impls::translator_impls::held_views::hold_forward_views(
            statements,
            &mut translated,
            initial_schema.as_ref(),
            options.get_rls_table_suffix(),
            |index| {
                epochs.iter().find(|epoch| epoch.end > index).map_or(index + 1, |epoch| epoch.end)
            },
            // A statement ending its epoch leaves the next epoch's shape.
            |index| index + usize::from(Self::schema_ends_epoch(&statements[index])),
            |index, at, create_table| {
                pass_through_view(&epochs, context, (index, at), create_table)
            },
        )?;
        let schemas = core::iter::once(&*schema).chain(epochs.iter().map(|epoch| &*epoch.schema));
        let prelude = generated_prelude(&translated, schemas, &options, had_rls_tables, context)?;
        let client_functions =
            crate::impls::client_functions::client_functions(&schema, context, &mut |warning| {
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
            crate::impls::privileges::statement_refusals::table_for(&schema, context)?;
        reject_name_collisions(
            initial_schema.as_ref(),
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
            rebuilt_triggers,
            held_views,
            prelude: prelude.into_iter().map(|(_, statement)| statement).collect(),
            warnings,
            epochs,
            dispositions,
            client_functions,
        })
    }

    /// Translates each statement of `statements` in order, between the
    /// `(initial, final)` schemas, answering its emitted statements, whether
    /// its triggers were rebuilt from others sharing their slots, and the
    /// warnings the translation raised.
    fn translate_units(
        statements: &[Statement],
        epochs: &[PreparedEpoch],
        dispositions: &[Disposition],
        (initial_schema, final_schema): (Option<&ParserDB>, Option<&ParserDB>),
        context: &mut TranslationContext<'_>,
        mut should_translate: impl FnMut(&Statement) -> bool,
    ) -> Result<TranslatedUnits, crate::errors::Error> {
        let mut trackers = Trackers::seeded(initial_schema, context)?;
        let mut follower = TriggerFollower::seeded(initial_schema);
        let initial_triggers = context.seed_table_triggers(initial_schema);
        if let Some(initial) = initial_schema {
            // The initial schema's keys joined slots as its own triggers placed
            // them.
            let seeded = context.with_table_triggers(&initial_triggers);
            trackers
                .trigger_slots
                .seed_keys(initial, &seeded.with_batch_triggers(&initial_triggers))?;
        }
        trackers.shape_triggers.clone_from(&initial_triggers);
        context.settle_batch_triggers(statements, &initial_triggers);
        let outline = crate::history::transactions::Outline::new(statements, dispositions);

        let mut warnings = Vec::new();
        let mut translated = Vec::with_capacity(statements.len());
        let mut rebuilt_triggers = Vec::with_capacity(statements.len());
        let mut emitted_dispatchers = alloc::collections::BTreeSet::new();
        // The schema whose shape the emitted statements leave the replica in,
        // with the end of the batch statements it holds.
        let mut applied = initial_schema.map(|schema| (schema, 0, schema));
        for (epoch_index, epoch) in epochs.iter().enumerate() {
            populate_spatial_index_catalog(
                &statements[epoch.start..epoch.end],
                &epoch.schema,
                context,
            );
            for (offset, statement) in statements[epoch.start..epoch.end].iter().enumerate() {
                if !continues_declarations(statement) {
                    trackers.finish_declarations(
                        &mut translated,
                        &mut emitted_dispatchers,
                        |index| epoch.position(index, context, &outline),
                    )?;
                }
                // A function dropped with `CASCADE` first drops each trigger
                // running it.
                let cascaded = follower.cascaded(statement);
                for drop in &cascaded {
                    context.follow_triggers(drop);
                }
                context.follow_triggers(statement);
                rebuilt_triggers.push(false);
                if !should_translate(statement) {
                    translated.push(Vec::new());
                    continue;
                }
                let index = epoch.start + offset;
                if let Some(left_out) = crate::impls::translator_impls::seed_rows::left_to_server(
                    statement,
                    epoch.written(index),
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
                        let at = epoch.position(index, context, &outline);
                        let sides =
                            event_sides(statement, epochs, (epoch_index, index), final_schema, at);
                        let shape = epoch_shape(statement, epochs, epoch_index, final_schema)
                            .unwrap_or((&epoch.schema, epoch.schema_end));
                        let before = epoch.body_key_schema(index);
                        let after = epoch.body_key_schema_after(index);
                        let shape = ((shape.0, shape.1, before), after);
                        let initial =
                            initial_schema.map(|schema| (schema, initial_triggers.as_slice()));
                        let (mut emitted, rebuilt) = translate_shaped(
                            (&mut trackers, &mut follower),
                            (&mut applied, shape),
                            (statement, &cascaded),
                            statements,
                            (at, sides),
                            initial,
                            &mut emit,
                        )?;
                        crate::impls::translator_impls::body_storage::append_dispatchers(
                            &mut emitted,
                            context,
                            &mut emitted_dispatchers,
                        );
                        rebuilt_triggers[index] = rebuilt;
                        translated.push(emitted);
                    }
                }
            }
            trackers.finish_declarations(&mut translated, &mut emitted_dispatchers, |index| {
                epoch.position(index, context, &outline)
            })?;
        }
        Ok((translated, rebuilt_triggers, warnings))
    }

    /// The translation of the batch under `options`, starting from
    /// `initial_schema`, with what `read` answers from the batch once placed.
    fn prepare_translation<R>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&ParserDB>,
        read: impl FnOnce(&PlacedBatch<'_, '_>) -> Result<R, crate::errors::Error>,
    ) -> Result<(PreparedTranslation, R), crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            self.prepare_translation_here(options, initial_schema, read)
        })
    }

    /// The translation [`prepare_translation`](Self::prepare_translation)
    /// answers, run on the current stack.
    fn prepare_translation_here<R>(
        &self,
        options: &Pg2SqliteOptions,
        initial_schema: Option<&ParserDB>,
        read: impl FnOnce(&PlacedBatch<'_, '_>) -> Result<R, crate::errors::Error>,
    ) -> Result<(PreparedTranslation, R), crate::errors::Error> {
        let mut shared = RoleIndependent::default();
        let prepared = self.prepare_schema(options, initial_schema, &mut shared)?;
        self.translate_schema(prepared, initial_schema, &mut shared, read)
    }

    /// The translation of the batch `prepared` holds, starting from
    /// `initial_schema`, with what `read` answers from the batch once placed.
    /// The results `shared` holds from translating the same preparation
    /// under another acting role are read again, and those of this
    /// translation left in it.
    fn translate_schema<R>(
        &self,
        prepared: PreparedSchema<'_>,
        initial_schema: Option<&ParserDB>,
        shared: &mut RoleIndependent,
        read: impl FnOnce(&PlacedBatch<'_, '_>) -> Result<R, crate::errors::Error>,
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
            rebuilt_triggers,
            held_views,
            prelude,
            mut warnings,
            epochs,
            dispositions,
            client_functions,
        } = Self::translate_prepared(prepared, &mut context, |_| true)?;
        context
            .batch_cache()
            .borrow_mut()
            .keep_for(core::iter::once(&*schema).chain(initial_schema));
        let left_to_server = crate::impls::derived_writes::reads_left_to_server(
            &schema,
            initial_schema,
            &sources,
            &context,
        );
        let mut cache = context.batch_cache().borrow_mut();
        *shared = cache.take_role_independent();
        cache.forget();
        drop(cache);
        warnings.extend(left_to_server?);
        let record =
            Record::of(&schema, &sources, &dispositions, initial_schema.is_some(), &context)?;
        let mut placed = crate::history::placement::place(
            &sources,
            &mut statements,
            &schema,
            initial_schema,
            record.relations(),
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
        let units: Vec<crate::history::Unit<'_>> = epochs
            .iter()
            .flat_map(|epoch| {
                (epoch.start..epoch.end).map(move |index| (index, epoch.written(index)))
            })
            .map(|(index, binding)| {
                crate::history::Unit {
                    source: &sources[index],
                    binding,
                    emitted: &statements[index],
                    rebuilt_trigger: rebuilt_triggers[index],
                    held_view: held_views[index],
                    disposition: &dispositions[index],
                }
            })
            .collect();
        let connection =
            history::connection_program(initial_schema, &units, &schema, &context, &mut placed);
        let (main, attached) =
            history::fresh_forms(&units, &mut placed, &schema, &context, initial_schema.is_some());
        drop(units);
        let functions = self.reached_functions(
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
    /// their PostgreSQL names, and every starting function, which a view or
    /// trigger the database holds may call, under a name none of the others
    /// takes.
    fn reached_functions<'s>(
        &'s self,
        mut translated: Vec<HelperFunction>,
        exposed: Vec<HelperFunction>,
        emitted: impl Iterator<Item = &'s Statement>,
    ) -> Vec<HelperFunction> {
        use crate::impls::helper_functions::called;
        let by_exposed = called(&translated, exposed.iter().map(|function| &function.body));
        let mut reached = called(&translated, emitted).into_iter().zip(by_exposed);
        translated.retain(|_| reached.next().is_some_and(|(emitted, exposed)| emitted || exposed));
        translated.extend(exposed);
        for function in &self.starting_functions {
            if translated.iter().all(|kept| kept.name != function.name) {
                translated.push(function.clone());
            }
        }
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
        Ok(self.prepare_translation(options, None, |_| Ok(()))?.0.script)
    }

    /// Translates loaded PostgreSQL statements using `schema` as the complete
    /// starting database state.
    ///
    /// Loaded schema statements update that state before later statements are
    /// translated.
    ///
    /// The script applies the statements to existing database files through
    /// [`FreshFiles::Both`](crate::script::FreshFiles::Both) and refuses the
    /// other selections, since a fresh file would lack every object of
    /// `schema`. When a statement may change a relation, a grant, a policy, a
    /// role or a trigger, [`Script::connect`] also recreates the connection
    /// objects the translations behind `schema` left, so a new connection runs
    /// it alone.
    ///
    /// # Errors
    ///
    /// Returns an error if schema ingestion or translation fails.
    pub fn translate_with_schema(
        &self,
        schema: &ParserDB,
        options: &Pg2SqliteOptions,
    ) -> Result<Script, crate::errors::Error> {
        Ok(self.prepare_translation(options, Some(schema), |_| Ok(()))?.0.script)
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
        let (PreparedTranslation { script, warnings }, ()) =
            self.prepare_translation(options, None, |_| Ok(()))?;
        Ok(crate::warnings::TranslationReport { script, warnings })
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
        let (PreparedTranslation { script, warnings }, manifest) =
            self.prepare_translation(options, None, Self::manifest)?;
        Ok((crate::warnings::TranslationReport { script, warnings }, manifest))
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
        crate::impls::stack_headroom::on_deep_stack(|| {
            let mut shared = RoleIndependent::default();
            let prepared = self.prepare_schema(options, None, &mut shared)?;
            roles
                .into_iter()
                .map(|role| {
                    let (PreparedTranslation { script, warnings }, manifest) =
                        if let Some(acting) = prepared.acting_as(role) {
                            self.translate_schema(acting, None, &mut shared, Self::manifest)?
                        } else {
                            // Each preparation builds its own schemas, which
                            // the results kept for another's do not name.
                            let mut own = RoleIndependent::default();
                            let prepared = self.prepare_schema(
                                &options.clone().with_acting_role(role),
                                None,
                                &mut own,
                            )?;
                            self.translate_schema(prepared, None, &mut own, Self::manifest)?
                        };
                    Ok((crate::warnings::TranslationReport { script, warnings }, manifest))
                })
                .collect()
        })
    }

    /// Translates against a complete starting `schema` and returns the script
    /// with its warnings.
    ///
    /// # Errors
    ///
    /// Returns an error if schema ingestion or translation fails.
    pub fn translate_with_report_and_schema(
        &self,
        schema: &ParserDB,
        options: &Pg2SqliteOptions,
    ) -> Result<crate::warnings::TranslationReport, crate::errors::Error> {
        let (PreparedTranslation { script, warnings }, ()) =
            self.prepare_translation(options, Some(schema), |_| Ok(()))?;
        Ok(crate::warnings::TranslationReport { script, warnings })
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
    pub fn translate_to_sql_with_schema(
        &self,
        schema: &ParserDB,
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
    /// source table, mapping its logical name to the physical table, and one
    /// [`HelperTable`](crate::manifest::HelperTable) per table the
    /// translation adds for itself. A role-configured `options` omits the
    /// source tables the role cannot SELECT.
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
        crate::impls::stack_headroom::on_deep_stack(|| self.translation_manifest_here(options))
    }

    /// The manifest [`translation_manifest`](Self::translation_manifest)
    /// answers, built on the current stack.
    fn translation_manifest_here(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        let mut shared = RoleIndependent::default();
        let prepared = self.prepare_schema(options, None, &mut shared)?;
        let recorded = prepared.options.clone();
        let mut context = prepared.context(&recorded);
        context.batch_cache().borrow_mut().adopt(shared);
        let PreparedStatements { sources, schema, mut statements, prelude, .. } =
            Self::translate_prepared(
                prepared,
                &mut context,
                Self::manifest_statement_needs_translation,
            )?;
        context.batch_cache().borrow_mut().forget();
        let placed = crate::history::placement::place(
            &sources,
            &mut statements,
            &schema,
            None,
            [],
            &context,
        )?;
        Self::manifest(&PlacedBatch {
            schema: &schema,
            sources: &sources,
            statements: &statements,
            prelude: &prelude,
            placed: &placed,
            context: &context,
        })
    }

    /// The tables `batch` stores the source's rows in and the tables it adds
    /// for its own bookkeeping.
    fn manifest(
        batch: &PlacedBatch<'_, '_>,
    ) -> Result<crate::manifest::TranslationManifest, crate::errors::Error> {
        use sql_traits::traits::{ColumnLike, DatabaseLike, TableLike};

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
                Some(role) => {
                    Some(crate::impls::privileges::RoleTable::of(table, Some(role), schema)?)
                }
                None => None,
            };
            if grants.as_ref().is_some_and(|grants| !grants.reads_any()) {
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
                            &column.attribute().data_type,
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
            });
        }

        entries.extend(crate::impls::translator_impls::view_table::manifest_entries(
            schema,
            options,
            |name| placed.home(name),
        )?);

        let helpers = crate::impls::helper_tables::listed(
            core::iter::once(prelude)
                .chain(statements.iter().map(Vec::as_slice))
                .zip(core::iter::once(None).chain(sources.iter().map(Some))),
            &entries,
            schema,
            context,
        )?;
        Ok(TranslationManifest { tables: entries, helpers })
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
    pub fn reverse_translate(
        &self,
        sqlite_stmt: &Statement,
        schema: &ParserDB,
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
    pub fn reverse_sql(
        &self,
        sqlite_sql: &str,
        schema: &ParserDB,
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
