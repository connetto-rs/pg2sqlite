//! The constructs the replica keeps that read what it leaves the server to
//! write: a foreign key action, and the statements of a trigger it leaves to
//! the server whole.
//!
//! Until the server's rows reach it, the replica holds the rows such a write
//! changes as they were before it. A construct the replica keeps that reads
//! them admits or refuses a later write, or shows a row, on those rows where
//! the server decides on the rows the write leaves: a policy of any command,
//! a `CHECK`, a trigger, a unique key or index and a foreign key, each
//! reading the table itself or through the functions it calls.

use alloc::{borrow::Cow, collections::BTreeSet, rc::Rc};

use sql_traits::traits::{
    CheckConstraintLike, ColumnLike, ForeignKeyLike, FunctionLike, IndexLike, TableLike,
    UniqueIndexLike, ViewLike,
};
use sqlparser::ast::{CreateTrigger, Expr, ReferentialAction, Statement};

use super::{
    Event, action_writes_rows,
    chain::{self, Chain, Read, helpers, record_reads},
    columns::{Columns, columns_read, row_columns_read},
    firing::live_triggers,
    foreign_key_left_to_server, key_name, left_to_server, trigger_chain, written_trigger_function,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    history::transactions::Outline,
    impls::{
        object_name::{last_ident, last_ident_value_or_display},
        role_set::{RoleSet, covers_every},
        translator_impls::{
            hidden_referenced_rows::{checks_referencing_rows, runs_actions},
            off_replica::OffReplica,
            plpgsql::{expand_relation, fold},
            rls::{EnforcedClause, enforced_policy_clauses},
            unfired::never_firing,
        },
    },
    options::TranslationContext,
    warnings::{KeptConstruct, TranslationWarning},
};

/// A foreign key whose action, or a trigger whose statements, the replica
/// leaves to the server, named as [`TranslationWarning::LeftToServer`] names
/// it.
#[derive(Clone, PartialEq, Eq)]
struct Writer {
    /// `"FOREIGN KEY"` or `"TRIGGER"`.
    construct: &'static str,
    name: String,
    /// The table it is declared on, as written.
    table: String,
}

/// The writes one writer leaves to the server on one table.
struct Omitted {
    writer: Writer,
    /// The table written, folded.
    relation: String,
    /// The columns the writes change there.
    changes: Columns,
    /// The roles whose writes it leaves, `None` for every role.
    roles: Option<RoleSet>,
}

/// A construct the replica keeps, and what it reads.
struct Reader {
    construct: &'static str,
    name: String,
    /// The table it is declared on, as written.
    table: String,
    reads: Vec<Read>,
    /// The roles it runs for, `None` for every role.
    roles: Option<RoleSet>,
}

/// The triggers a schema leaves in place.
type Triggers<'a> = [&'a CreateTrigger];

/// A trigger on a table the replica holds, with its function and what the
/// function does.
struct ReadTrigger<'a, DB: sql_traits::traits::DatabaseLike> {
    trigger: &'a CreateTrigger,
    run: Option<(&'a DB::Function, Rc<Chain>)>,
    /// The roles the replica leaves the trigger to the server for, since a
    /// definer body it runs reads rows they may not.
    left_out: Option<RoleSet>,
    /// The roles that never fire the trigger.
    never: Option<RoleSet>,
}

/// Reads each trigger of `triggers` on a table the replica holds.
fn read_triggers<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    triggers: &'a Triggers<'a>,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<ReadTrigger<'a, DB>>, Error> {
    let mut read = Vec::new();
    for trigger in triggers {
        if OffReplica::of(&trigger.table_name, schema, options)?.is_some() {
            continue;
        }
        let never = never_firing(trigger, schema, options)?;
        if never.as_ref().is_some_and(RoleSet::is_every) {
            continue;
        }
        let function = written_trigger_function(trigger, schema)?;
        read.push(ReadTrigger {
            trigger,
            run: trigger_chain(function, schema, options)?,
            left_out: left_to_server(
                crate::impls::batch_cache::HeldTrigger::Written(trigger),
                || Ok(function),
                schema,
                options,
            )?
            .map(|left| left.roles),
            never,
        });
    }
    Ok(read)
}

/// A [`TranslationWarning::ReadsLeftToServer`] for each read path of the
/// constructs the replica keeps on `schema`, the schema `statements` build, and
/// each writer it leaves to the server that changes what is read there: a
/// foreign key action where the replica leaves those actions or every foreign
/// key out, and a trigger the replica leaves to the server whole.
///
/// # Errors
///
/// Fails when a trigger's function, a helper's body or a constraint cannot
/// be read, and as [`OffReplica::of`] does.
pub(crate) fn reads_left_to_server<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    (statements, outline): (&[Statement], &Outline),
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<TranslationWarning>, Error> {
    if !leaves_key_actions(options) && options.get_runtime_role_function().is_none() {
        return Ok(Vec::new());
    }
    stale_reads(schema, &live_triggers(statements, outline), options)
}

/// Whether the replica leaves foreign key actions writing rows to the server.
fn leaves_key_actions<DB: sql_traits::traits::DatabaseLike>(
    options: &TranslationContext<'_, DB>,
) -> bool {
    options.get_server_derived_write_function().is_some() || options.is_foreign_keys_omitted()
}

/// Every pair of a read path and a writer left to the server that changes what
/// is read there, with the kept constructs reading by that path, the foreign
/// keys in the order `schema` holds them, then the triggers.
fn stale_reads<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    triggers: &Triggers<'_>,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<TranslationWarning>, Error> {
    let triggers = read_triggers(schema, triggers, options)?;
    let omitted = omitted_writes(schema, &triggers, options)?;
    if omitted.is_empty() {
        return Ok(Vec::new());
    }
    let readers = readers(schema, triggers, options)?;
    let mut warnings = Vec::new();
    for write in &omitted {
        let mut held = BTreeSet::new();
        for table in schema.tables().filter(|table| table.stored_table_name() == write.relation) {
            held.extend(table.columns(schema)?.map(ColumnLike::stored_column_name));
        }
        // `add` keeps one entry per writer and table, so no other write shares
        // these paths.
        let mut paths: Vec<(&[String], Vec<String>, Vec<KeptConstruct>)> = Vec::new();
        for reader in &readers {
            if let (Some(left), Some(run)) = (&write.roles, &reader.roles)
                && !left.meets(run)
            {
                continue;
            }
            let mut through: Option<&[String]> = None;
            let mut columns = BTreeSet::new();
            let mut whole = false;
            for read in reader.reads.iter().filter(|read| {
                read.relation == write.relation && write.changes.meets(&read.columns)
            }) {
                through.get_or_insert(&read.through);
                let shared = write.changes.shared_with(&read.columns, &held);
                whole |= shared.is_empty();
                columns.extend(shared);
            }
            let Some(through) = through else { continue };
            let columns = if whole { Vec::new() } else { columns.into_iter().collect() };
            let construct = KeptConstruct {
                construct: reader.construct.to_owned(),
                name: reader.name.clone(),
                table: reader.table.clone(),
            };
            match paths.iter_mut().find(|path| path.0 == through && path.1 == columns) {
                Some((.., constructs)) if constructs.contains(&construct) => {}
                Some((.., constructs)) => constructs.push(construct),
                None => paths.push((through, columns, vec![construct])),
            }
        }
        warnings.extend(paths.into_iter().map(|(through, columns, constructs)| {
            TranslationWarning::ReadsLeftToServer {
                constructs,
                through: through.to_vec(),
                read: write.relation.clone(),
                columns,
                writer: write.writer.construct.to_owned(),
                writer_name: write.writer.name.clone(),
                writer_table: write.writer.table.clone(),
            }
        }));
    }
    Ok(warnings)
}

/// Adds to `omitted` that `writer` changes `changes` of `relation` for
/// `roles`.
fn add(
    omitted: &mut Vec<Omitted>,
    writer: &Writer,
    relation: String,
    changes: Columns,
    roles: Option<&RoleSet>,
) {
    match omitted.iter_mut().find(|known| known.writer == *writer && known.relation == relation) {
        Some(known) => known.changes.extend(changes),
        None => {
            omitted.push(Omitted {
                writer: writer.clone(),
                relation,
                changes,
                roles: roles.cloned(),
            });
        }
    }
}

/// The writes of each foreign key action that writes rows, where the replica
/// leaves those to the server, then those of each trigger it leaves to the
/// server whole, every row of each table it writes. A table left off the
/// replica takes its keys with it, and a key whose actions the replica runs
/// as triggers leaves no write.
fn omitted_writes<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    triggers: &[ReadTrigger<'_, DB>],
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Omitted>, Error> {
    let mut omitted = Vec::new();
    for table in schema.tables() {
        if !leaves_key_actions(options) || OffReplica::of_table(table, schema, options)?.is_some() {
            continue;
        }
        for key in table.foreign_keys(schema)? {
            let target =
                crate::impls::object_name::target_object_name(&key.referenced_table_name());
            let on_delete = action_writes_rows(Some(key.on_delete(schema)));
            if (on_delete.is_none() && action_writes_rows(Some(key.on_update(schema))).is_none())
                || OffReplica::referenced_by(&target, schema, options)?.is_some()
                || (!options.is_foreign_keys_omitted()
                    && runs_actions(
                        table,
                        &target,
                        [key.on_delete(schema), key.on_update(schema)],
                        key.host_columns(schema)?
                            .map(crate::impls::object_name::declared_column_ident),
                        key.referenced_column_names(),
                        schema,
                        options,
                    )?)
            {
                continue;
            }
            let changes = if on_delete == Some(ReferentialAction::Cascade) {
                Columns::Row
            } else {
                Columns::Named(
                    key.host_columns(schema)?
                        .map(|column| column.stored_column_name().into_owned())
                        .collect(),
                )
            };
            let writer = Writer {
                construct: "FOREIGN KEY",
                name: key_name(
                    &target,
                    key.constraint_name(schema)?.as_deref(),
                    key.host_columns(schema)?.map(ColumnLike::column_name),
                ),
                table: table.table_name().to_owned(),
            };
            add(&mut omitted, &writer, table.stored_table_name().into_owned(), changes, None);
        }
    }
    for ReadTrigger { trigger, run, left_out, .. } in triggers {
        let (Some(roles), Some((_, chain))) = (left_out, run) else { continue };
        let writer = Writer {
            construct: "TRIGGER",
            name: last_ident_value_or_display(&trigger.name),
            table: last_ident_value_or_display(&trigger.table_name),
        };
        for relation in &chain.written {
            add(&mut omitted, &writer, relation.clone(), Columns::Row, Some(roles));
        }
    }
    Ok(omitted)
}

/// The constructs the replica keeps on the tables it holds, and what each
/// reads.
fn readers<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    triggers: Vec<ReadTrigger<'_, DB>>,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Reader>, Error> {
    let mut readers = Vec::new();
    for table in schema.tables() {
        if OffReplica::of_table(table, schema, options)?.is_none() {
            table_readers(table, schema, options, &mut readers)?;
        }
    }
    for ReadTrigger { trigger, run, left_out, never } in triggers {
        // A trigger left to the server for every role firing it never runs on
        // the replica.
        if covers_every(left_out.as_ref(), never.as_ref()) {
            continue;
        }
        let Some((function, chain)) = run else { continue };
        let Some(record) = last_ident(&trigger.table_name).map(fold) else { continue };
        let events: Vec<Event> = trigger.events.iter().map(Event::of).collect();
        let body = (chain.old.clone(), chain.new.clone());
        let mut reads = chain.reads.clone();
        reads.extend(stored_reads(&record, &events, body, &[function.name().to_owned()], schema));
        if let Some(condition) = &trigger.condition {
            reads.extend(expression_reads(condition, None, schema, options)?);
            let (mut old, mut new) = (Columns::none(), Columns::none());
            record_reads(condition, &mut old, &mut new);
            reads.extend(stored_reads(&record, &events, (old, new), &[], schema));
        }
        readers.push(Reader {
            construct: "TRIGGER",
            name: last_ident_value_or_display(&trigger.name),
            table: last_ident_value_or_display(&trigger.table_name),
            reads,
            roles: left_out.map(|left| left.complement()),
        });
    }
    Ok(readers)
}

/// The reads of the row a trigger on `record`, folded, firing on `events`
/// makes where it reads the fields `old` and `new` of `OLD` and `NEW`,
/// through `through`. `OLD`, and the columns of `NEW` an update leaves
/// alone, hold the row as the relation stores it, and `NEW` of an insert
/// holds none of it. A view's row holds whole rows of the tables beneath it.
fn stored_reads<DB: sql_traits::traits::DatabaseLike>(
    record: &str,
    events: &[Event],
    (old, new): (Columns, Columns),
    through: &[String],
    schema: &DB,
) -> Vec<Read> {
    let mut stored = Columns::none();
    if events.iter().any(|event| matches!(event, Event::Update | Event::Delete)) {
        stored.extend(old);
    }
    if events.contains(&Event::Update) {
        stored.extend(new);
    }
    if stored.is_empty() {
        return Vec::new();
    }
    if !schema.views().any(|view| view.stored_view_name() == record) {
        return vec![Read {
            relation: record.to_owned(),
            columns: stored,
            through: through.to_vec(),
            definer: None,
            decides: true,
            alters: false,
            target: None,
        }];
    }
    let mut beneath = BTreeSet::new();
    expand_relation(record.to_owned(), schema, &mut beneath);
    beneath
        .into_iter()
        .map(|relation| {
            Read {
                relation,
                columns: Columns::Row,
                through: through.to_vec(),
                definer: None,
                decides: true,
                alters: false,
                target: None,
            }
        })
        .collect()
}

/// Adds the policies, checks, unique keys and indexes and foreign keys the
/// replica keeps on `table` to `readers`.
fn table_readers<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    readers: &mut Vec<Reader>,
) -> Result<(), Error> {
    let own = table.stored_table_name();
    let declared = table.table_name().to_owned();
    let reader = |construct, name: Option<Cow<'_, str>>, reads| {
        Reader {
            construct,
            name: name.map(Cow::into_owned).unwrap_or_default(),
            table: declared.clone(),
            reads,
            roles: None,
        }
    };
    let mut policies: Vec<Reader> = Vec::new();
    for EnforcedClause { policy: name, condition, stored } in
        enforced_policy_clauses(table, schema, options)?
    {
        let reads = expression_reads(&condition, stored.then_some(&*own), schema, options)?;
        match policies.iter_mut().find(|policy| policy.name == name) {
            Some(policy) => policy.reads.extend(reads),
            None => policies.push(reader("POLICY", Some(Cow::Borrowed(name)), reads)),
        }
    }
    readers.append(&mut policies);
    for check in table.check_constraints(schema)? {
        let expression = check.expression(schema);
        let reads = expression_reads(expression, Some(&own), schema, options)?;
        readers.push(reader("CHECK", check.constraint_name(schema)?, reads));
    }
    for key in table.unique_indices(schema)? {
        let reads = expression_reads(key.expression(schema)?, Some(&own), schema, options)?;
        let construct = if key.is_primary_key(schema)? { "PRIMARY KEY" } else { "UNIQUE" };
        readers.push(reader(construct, key.constraint_name(schema)?, reads));
    }
    for index in table.indices(schema)?.filter(|index| index.is_unique()) {
        let expression = index.expression(schema)?;
        let mut reads = expression_reads(expression, Some(&own), schema, options)?;
        if let Some(predicate) = index.predicate() {
            reads.extend(expression_reads(predicate, Some(&own), schema, options)?);
        }
        readers.push(reader("UNIQUE INDEX", index.name().map(Cow::Borrowed), reads));
    }
    for key in table.foreign_keys(schema)? {
        let target = crate::impls::object_name::target_object_name(&key.referenced_table_name());
        let name = key.constraint_name(schema)?;
        let mut ignored = |_| {};
        // A key into a table left off the replica leaves with it.
        if OffReplica::referenced_by(&target, schema, options)?.is_some()
            || foreign_key_left_to_server(
                &target,
                key.referenced_column_names(),
                (name.as_deref(), key.host_columns(schema)?.map(ColumnLike::column_name)),
                &crate::impls::object_name::stored_table_name(table),
                schema,
                options,
                &mut ignored,
            )?
        {
            continue;
        }
        let mut reads = vec![Read {
            relation: (*own).to_owned(),
            columns: Columns::Named(
                key.host_columns(schema)?
                    .map(|column| column.stored_column_name().into_owned())
                    .collect(),
            ),
            through: Vec::new(),
            definer: None,
            decides: true,
            alters: false,
            target: None,
        }];
        // A key into rows no acting role reads in full keeps only its
        // referenced side, which reads the referencing rows.
        if checks_referencing_rows(table, &target, key.referenced_column_names(), schema, options)?
        {
            reads.push(Read {
                relation: key.referenced_table(schema)?.stored_table_name().into_owned(),
                columns: Columns::Named(
                    key.referenced_columns(schema)?
                        .map(|column| column.stored_column_name().into_owned())
                        .collect(),
                ),
                through: Vec::new(),
                definer: None,
                decides: true,
                alters: false,
                target: None,
            });
        }
        readers.push(Reader {
            construct: "FOREIGN KEY",
            name: key_name(
                &target,
                name.as_deref(),
                key.host_columns(schema)?.map(ColumnLike::column_name),
            ),
            table: declared.clone(),
            reads,
            roles: None,
        });
    }
    Ok(())
}

/// What `expression` reads, itself and through the functions it calls,
/// reading the columns of `own`, folded, from the row the table stores where
/// it judges one.
fn expression_reads<DB: sql_traits::traits::DatabaseLike>(
    expression: &Expr,
    own: Option<&str>,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Read>, Error> {
    let direct = match own {
        Some(own) => row_columns_read(expression, own, schema)?,
        None => columns_read(expression, schema)?,
    };
    let mut reads: Vec<Read> = direct
        .into_iter()
        .map(|(relation, columns)| {
            Read {
                relation,
                columns,
                through: Vec::new(),
                definer: None,
                decides: true,
                alters: false,
                target: None,
            }
        })
        .collect();
    for helper in helpers(expression, schema, options)? {
        reads.extend(chain::read(helper, schema, options)?.reads.iter().cloned());
    }
    Ok(reads)
}
