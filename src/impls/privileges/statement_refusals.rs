//! The record of the writes and reads each acting role may not run, which the
//! replica's SQLite authorizer refuses before any row, as PostgreSQL does.
//!
//! The record lives in the replica's own database, in
//! [`pg2sqlite_runtime::statement_refusals::TABLE`], so a deployment shipping
//! the translated statements ships it with them, and each translation that
//! may change a relation or a grant writes it again from the schema it
//! leaves. Each row names the SQLite database its relation lives in, as the
//! translation places it, so a session's own `TEMP` table shadowing a
//! relation is written as PostgreSQL writes it.

use pg2sqlite_runtime::{
    statement_refusals::{Command, FULL_TEXT_SEARCH, TABLE},
    write_guard::permission_denied,
};
use sql_traits::traits::{
    ColumnLike, DataTypeLike, DatabaseLike, RoleLike, TableLike, VectorKind, ViewLike,
};
use sqlparser::ast::{ColumnOption, Expr, Ident, ObjectName, SqliteTableOption, Statement, Value};
use sqlstate::pg;

use super::RoleTable;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    history::{placement::Placed, transactions::Outline},
    impls::{
        ast_builder,
        object_name::{
            fts_table_name, last_ident, normalize_declared_relation_name_for_sqlite,
            vector_table_name,
        },
        session_variable,
        transaction_blocks::Disposition,
        translator_impls::{
            create_index::FtsKey,
            policy_reads::refused_policy_read,
            rls::{
                NAME_LENGTH, generated_key_column, generated_text_column, non_empty_at_most, one_of,
            },
            statement::is_data_movement_statement,
            view_table::{self, ViewShape},
            view_writes,
        },
    },
    options::{FtsIndex, TranslationContext},
    sqlstate::message_prefix,
};

/// The record's columns, in the order a row lists them.
const COLUMNS: [&str; 6] =
    ["role", "database_name", "relation", "command", "only_column", "message"];

/// The rows one `INSERT` of the record writes at most. SQLite compiles 7
/// opcodes a row and refuses a statement over a connection's limit, so the
/// size of a statement may not follow the schema's.
const ROWS_AN_INSERT: usize = 500;

/// The record of what each acting role may not write or read on each relation
/// of the schema a translation leaves, before the translation places the
/// relations.
pub(crate) struct Record {
    /// The index of the source the record's statements run ahead of.
    at: usize,
    /// What each role is refused, `None` when the translation leaves the
    /// record as it was.
    roles: Option<Vec<(String, Vec<Refusal>)>>,
}

/// One recorded refusal of `command` on `relation`, of an `UPDATE` or a
/// `SELECT` on `column` alone when it names one.
struct Refusal {
    relation: String,
    command: Command,
    column: Option<String>,
    message: String,
}

impl Record {
    /// The record of what each acting role `options` translate for may not
    /// write or read on each relation of `schema`, the schema translating
    /// `sources` leaves. It
    /// runs ahead of the first index after the last source that may change a
    /// relation or a grant at which no transaction `dispositions` bound is
    /// open, so the script's own rollback cannot discard it. It is written by
    /// no statement when no acting role is named, or on an existing database,
    /// whose relations and grants `sources` may not change.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors resolving the relations meets.
    pub(crate) fn of<DB: sql_traits::traits::DatabaseLike>(
        schema: &DB,
        sources: &[Statement],
        dispositions: &[Disposition],
        on_existing_database: bool,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        if on_existing_database {
            return Ok(Self { at: 0, roles: None });
        }
        let last_change = sources.iter().rposition(may_change_relations_or_grants);
        let at = last_change.map_or(0, |last| {
            let outline = Outline::new(sources, dispositions);
            (last + 1..sources.len())
                .find(|&index| !outline.open_before(index))
                .unwrap_or(sources.len())
        });
        let served = session_variable::served_roles(schema, options)?;
        if served.is_empty() {
            return Ok(Self { at, roles: None });
        }
        let mut roles = Vec::with_capacity(served.len());
        for role in served {
            roles.push((role.name().to_owned(), Self::refusals(role, schema, options)?));
        }
        Ok(Self { at, roles: Some(roles) })
    }

    /// What `role` may not write or read on each relation of `schema`.
    fn refusals<DB: DatabaseLike>(
        role: &DB::Role,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Refusal>, Error> {
        let mut refusals = Vec::new();
        for table in schema.tables().filter(|table| !table.is_temporary()) {
            let relation = relation_name(&normalize_declared_relation_name_for_sqlite(
                schema,
                &crate::impls::object_name::stored_table_name(table),
                false,
            )?);
            let message = permission_denied(table.table_name());
            let grants = RoleTable::kept(table, role, schema, options)?;
            if grants.reads_any()
                && let Some(message) = refused_policy_read(table, role, schema, options)?
            {
                refusals.push(Refusal {
                    relation: relation.clone(),
                    command: Command::Select,
                    column: None,
                    message,
                });
            }
            let mut refuse = |command, column: Option<&str>| {
                refusals.push(Refusal {
                    relation: relation.clone(),
                    command,
                    column: column.map(str::to_owned),
                    message: message.clone(),
                });
            };
            // A read of no column, as `count(*)`, needs `SELECT` on one.
            if grants.reads_any() {
                for column in grants.unreadable() {
                    refuse(Command::Select, Some(column));
                }
            } else {
                refuse(Command::Select, None);
            }
            if !grants.inserts_any() {
                refuse(Command::Insert, None);
            }
            if !grants.deletes() {
                refuse(Command::Delete, None);
            }
            let columns = || Ok::<_, Error>(table.columns(schema)?.map(ColumnLike::column_name));
            if columns()?.any(|column| grants.updates(column)) {
                for column in columns()?.filter(|column| !grants.updates(column)) {
                    refuse(Command::Update, Some(column));
                }
            } else {
                refuse(Command::Update, None);
            }
            for companion in Companion::of(table, schema, options)? {
                if companion.refused_to(&grants) {
                    refusals.push(Refusal {
                        relation: companion.name,
                        command: Command::Select,
                        column: None,
                        message: message.clone(),
                    });
                }
            }
        }
        for view in schema.views().filter(|view| !view.is_temporary()) {
            let relation = relation_name(&view_table::sqlite_name(view, schema)?);
            if ViewShape::of(view, schema, options)? != ViewShape::Off {
                for column in view_writes::unreadable_columns(view, role, schema)? {
                    refusals.push(Refusal {
                        relation: relation.clone(),
                        command: Command::Select,
                        column,
                        message: view_writes::view_permission_denied(view),
                    });
                }
            }
            for (command, column, message) in
                view_writes::view_write_refusals(view, role, schema, options)?
            {
                refusals.push(Refusal { relation: relation.clone(), command, column, message });
            }
        }
        Ok(refusals)
    }

    /// The statements writing the record, with each relation in the database
    /// `placed` puts it in, and the index of the source they run ahead of.
    pub(crate) fn into_statements(self, placed: &Placed) -> (usize, Vec<Statement>) {
        let Some(roles) = self.roles else { return (self.at, Vec::new()) };
        let mut rows = Vec::new();
        // The row naming a role alone says the record covers it, so it follows
        // every refusal, and a record cut short covers no role.
        let mut covered = Vec::with_capacity(roles.len());
        for (role, refusals) in roles {
            let named = |cells: [Expr; 5]| {
                core::iter::once(text(role.clone())).chain(cells).collect::<Vec<_>>()
            };
            covered.push(named(core::array::from_fn(|_| Expr::value(Value::Null))));
            rows.extend(refusals.into_iter().map(|refusal| named(refusal.cells(placed))));
        }
        rows.append(&mut covered);
        // An earlier translation may have left the record with other columns,
        // and an unqualified `DROP` reaches an attached database's record.
        let record = ObjectName::from(vec![Ident::new("main"), Ident::new(TABLE)]);
        let mut statements = vec![ast_builder::drop_table(record, true), table()];
        let mut rows = rows.into_iter().peekable();
        while rows.peek().is_some() {
            statements.push(ast_builder::insert(
                record_name(),
                COLUMNS
                    .into_iter()
                    .map(|column| ObjectName::from(vec![Ident::new(column)]))
                    .collect(),
                ast_builder::values(rows.by_ref().take(ROWS_AN_INSERT).collect()),
            ));
        }
        (self.at, statements)
    }
}

/// A relation the replica keeps beside a table, holding values of some of its
/// columns.
struct Companion<'a> {
    name: String,
    columns: Vec<&'a str>,
}

impl<'a> Companion<'a> {
    /// The FTS5 table standing for `index`, a full-text index on `table`, and
    /// its keys table when it has one.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors resolving the table's key meets.
    fn of_index<DB: DatabaseLike>(
        index: &'a FtsIndex,
        table: &'a DB::Table,
        schema: &'a DB,
    ) -> Result<Vec<Self>, Error> {
        let mut companions = Vec::new();
        let mut columns: Vec<&str> = index.columns().iter().map(String::as_str).collect();
        match FtsKey::of(table, schema, index.name())? {
            FtsKey::Rowid(key) => columns.push(key),
            FtsKey::Mapped { keys_table, columns, .. } => {
                companions.push(Self { name: keys_table, columns });
            }
        }
        companions.push(Self { name: fts_table_name(index.name()), columns });
        Ok(companions)
    }

    /// The companions of `table`, those of its full-text indexes and of its
    /// vector columns.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors resolving the table's columns meets.
    fn of<DB: DatabaseLike>(
        table: &'a DB::Table,
        schema: &'a DB,
        options: &'a TranslationContext<'_, DB>,
    ) -> Result<Vec<Self>, Error> {
        let mut companions = Vec::new();
        let base = table.table_name();
        for index in options.fts_indexes(table) {
            companions.append(&mut Self::of_index(index, table, schema)?);
        }
        for column in table.columns(schema)? {
            let indexed =
                crate::impls::type_kind::column_type(column, schema).vector(schema).is_some_and(
                    |vector| vector.kind() == VectorKind::Vector && vector.dimensions().is_some(),
                );
            if indexed {
                let name = vector_table_name(base, column.column_name());
                let columns = table
                    .primary_key_columns(schema)?
                    .chain([column])
                    .map(ColumnLike::column_name)
                    .collect();
                companions.push(Self { name, columns });
            }
        }
        Ok(companions)
    }

    /// Whether a role holding `grants` may not read a column the companion
    /// holds.
    fn refused_to(&self, grants: &RoleTable) -> bool {
        grants
            .unreadable()
            .any(|column| self.columns.iter().any(|held| held.eq_ignore_ascii_case(column)))
    }
}

/// What a translated full-text search reads that the record refuses some role.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum RefusedToSearch {
    /// Nothing.
    Nothing,
    /// The index.
    Index,
    /// The index, and the table's key to a role that reads the searched
    /// columns.
    IndexAndKey,
}

impl RefusedToSearch {
    /// What a search of `columns` through `index`, a full-text index on
    /// `table`, reads that the record refuses some role `options` translate
    /// for.
    ///
    /// # Errors
    ///
    /// Returns the lookup errors resolving the roles or the table meets.
    pub(crate) fn of<DB: DatabaseLike>(
        columns: &[String],
        index: &FtsIndex,
        table: &DB::Table,
        schema: &DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let roles = session_variable::served_roles(schema, options)?;
        if roles.is_empty() {
            return Ok(Self::Nothing);
        }
        let companions = Companion::of_index(index, table, schema)?;
        let key: Vec<&str> =
            table.primary_key_columns(schema)?.map(ColumnLike::column_name).collect();
        let mut refused = Self::Nothing;
        for role in roles {
            let grants = RoleTable::kept(table, role, schema, options)?;
            if !companions.iter().any(|companion| companion.refused_to(&grants)) {
                continue;
            }
            if columns.iter().all(|column| grants.reads(column))
                && !key.iter().all(|column| grants.reads(column))
            {
                return Ok(Self::IndexAndKey);
            }
            refused = Self::Index;
        }
        Ok(refused)
    }
}

/// Refuses `name`, which the source gives a query or a view, when it is the
/// one the authorizer passes the reads of a full-text search under.
///
/// # Errors
///
/// Refuses [`FULL_TEXT_SEARCH`] in any letter case.
pub(crate) fn refuse_search_name(name: &Ident) -> Result<(), Error> {
    if name.value.eq_ignore_ascii_case(FULL_TEXT_SEARCH) {
        return Err(Error::forward_refusal(format!(
            "The translation keeps the name '{FULL_TEXT_SEARCH}' for its own full-text searches. \
             Give this query or view another name."
        )));
    }
    Ok(())
}

impl Refusal {
    /// The record's row past its role, in the database `placed` puts the
    /// relation in.
    fn cells(self, placed: &Placed) -> [Expr; 5] {
        [
            text(placed.permanent_database(&self.relation).to_owned()),
            text(self.relation),
            text(self.command.keyword().to_owned()),
            self.column.map_or_else(|| Expr::value(Value::Null), text),
            text(format!("{}{}", message_prefix(pg::INSUFFICIENT_PRIVILEGE), self.message)),
        ]
    }
}

fn text(text: String) -> Expr {
    Expr::value(Value::SingleQuotedString(text))
}

/// The relation the replica names `name`, without its qualifier.
fn relation_name(name: &ObjectName) -> String {
    last_ident(name).map_or_else(|| name.to_string(), |ident| ident.value.clone())
}

/// Whether `statement` may change a relation, a column, a grant, a policy, a
/// role or a trigger, everything the record is written from. Every statement
/// but those reading or writing rows, bounding a transaction or touching the
/// session alone counts, so one this list misses writes the record again
/// rather than leaving it stale.
pub(crate) fn may_change_relations_or_grants(statement: &Statement) -> bool {
    !matches!(
        statement,
        Statement::Query(_)
            | Statement::Insert(_)
            | Statement::Update(_)
            | Statement::Delete(_)
            | Statement::Merge(_)
            | Statement::Truncate(_)
            | Statement::Copy { .. }
            | Statement::RefreshMaterializedView { .. }
            | Statement::StartTransaction { .. }
            | Statement::Commit { .. }
            | Statement::Rollback { .. }
            | Statement::Savepoint { .. }
            | Statement::ReleaseSavepoint { .. }
            | Statement::Set(_)
            | Statement::Reset(_)
            | Statement::Discard { .. }
            | Statement::LISTEN { .. }
            | Statement::UNLISTEN { .. }
            | Statement::NOTIFY { .. }
            | Statement::Explain { .. }
            | Statement::ExplainTable { .. }
            | Statement::ShowFunctions { .. }
            | Statement::ShowVariable { .. }
            | Statement::ShowStatus { .. }
            | Statement::ShowVariables { .. }
            | Statement::ShowCreate { .. }
            | Statement::ShowColumns { .. }
            | Statement::ShowCatalogs { .. }
            | Statement::ShowDatabases { .. }
            | Statement::ShowProcessList { .. }
            | Statement::ShowSchemas { .. }
            | Statement::ShowCharset(_)
            | Statement::ShowObjects(_)
            | Statement::ShowTables { .. }
            | Statement::ShowViews { .. }
            | Statement::ShowCollation { .. }
            | Statement::Prepare { .. }
            | Statement::Execute { .. }
            | Statement::Deallocate { .. }
            | Statement::Declare { .. }
            | Statement::Fetch { .. }
            | Statement::Open(_)
            | Statement::Close { .. }
            | Statement::Analyze(_)
            | Statement::Vacuum(_)
            | Statement::Pragma { .. }
            | Statement::Lock(_)
            | Statement::LockTables { .. }
            | Statement::UnlockTables
    ) && !is_data_movement_statement(statement)
}

fn record_name() -> ObjectName {
    ObjectName::from(vec![Ident::new(TABLE)])
}

/// The longest database name or message the record holds, far past a
/// refusal naming a relation and a column.
const TEXT_LENGTH: i64 = 4096;

/// The table holding the record under the acting roles `schema` and `options`
/// name, with the label naming it in a collision, `None` without one.
///
/// # Errors
///
/// Returns the error resolving the acting role meets.
pub(crate) fn table_for<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<(&'static str, Statement)>, Error> {
    Ok(session_variable::first_served(schema, options)?.map(|_| ("statement refusals", table())))
}

/// The table holding the record. A row naming its role alone says the record
/// covers that role, and one naming no column is a command that names none or
/// a relation whose every column is refused.
fn table() -> Statement {
    let nullable = |name, check| {
        let mut column = generated_text_column(name, check);
        column.options.retain(|option| option.option != ColumnOption::NotNull);
        column
    };
    let mut table = ast_builder::blank_create_table(record_name());
    table.columns = vec![
        generated_key_column(),
        generated_text_column("role", non_empty_at_most("role", NAME_LENGTH)),
        nullable("database_name", non_empty_at_most("database_name", TEXT_LENGTH)),
        nullable("relation", non_empty_at_most("relation", NAME_LENGTH)),
        nullable("command", one_of("command", &Command::ALL.map(Command::keyword))),
        nullable("only_column", non_empty_at_most("only_column", NAME_LENGTH)),
        nullable("message", non_empty_at_most("message", TEXT_LENGTH)),
    ];
    table.sqlite_table_options.options = vec![SqliteTableOption::Strict];
    Statement::CreateTable(table)
}
