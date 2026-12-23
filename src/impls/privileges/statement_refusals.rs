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
    statement_refusals::{Command, TABLE},
    write_guard::permission_denied,
};
use sql_traits::traits::{ColumnLike, DatabaseLike, RoleLike, TableLike, ViewLike};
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
        object_name::{last_ident, normalize_declared_relation_name_for_sqlite},
        session_variable,
        transaction_blocks::Disposition,
        translator_impls::{
            off_replica::OffReplica,
            rls::{
                NAME_LENGTH, generated_key_column, generated_text_column, non_empty_at_most, one_of,
            },
            statement::is_data_movement_statement,
            view_table::{self, ViewShape},
            view_writes,
        },
    },
    options::TranslationContext,
    sqlstate::message_prefix,
};

/// The record's columns, in the order a row lists them.
const COLUMNS: [&str; 6] =
    ["role", "database_name", "relation", "command", "column_name", "message"];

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

/// One recorded refusal of `command` on `relation`, of `column` for an
/// `UPDATE`, and for a `SELECT` of one column alone.
struct Refusal {
    relation: String,
    command: Command,
    column: Option<String>,
    message: String,
}

impl Record {
    /// The record of what each acting role `options` translate for may not
    /// write or read on each relation of `schema`, the schema translating
    /// `sources` leaves, which every pass over the roles writes alike. It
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
            let every_column = options.get_runtime_role_function().is_some();
            if !every_column && OffReplica::of_table(table, schema, options)?.is_some() {
                continue;
            }
            let relation = relation_name(&normalize_declared_relation_name_for_sqlite(
                schema,
                &crate::impls::object_name::stored_table_name(table),
                false,
            )?);
            let message = permission_denied(table.table_name());
            let grants = RoleTable::kept(table, role, schema, options)?;
            let mut refuse = |command, column: Option<&str>| {
                refusals.push(Refusal {
                    relation: relation.clone(),
                    command,
                    column: column.map(str::to_owned),
                    message: message.clone(),
                });
            };
            // A read of no column, as `count(*)`, needs `SELECT` on one.
            if !grants.reads_any() {
                refuse(Command::Select, None);
            }
            for column in grants.unreadable() {
                refuse(Command::Select, Some(column));
            }
            if !grants.inserts_any() {
                refuse(Command::Insert, None);
            }
            if !grants.deletes() {
                refuse(Command::Delete, None);
            }
            for column in table.columns(schema)? {
                let column = column.column_name();
                if (every_column || grants.reads(column)) && !grants.updates(column) {
                    refuse(Command::Update, Some(column));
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
        for (role, refusals) in roles {
            let named = |cells: [Expr; 5]| {
                core::iter::once(text(role.clone())).chain(cells).collect::<Vec<_>>()
            };
            rows.push(named(core::array::from_fn(|_| Expr::value(Value::Null))));
            rows.extend(refusals.into_iter().map(|refusal| named(refusal.cells(placed))));
        }
        let statements = vec![
            table(),
            ast_builder::delete(record_name(), None),
            ast_builder::insert(
                record_name(),
                COLUMNS
                    .into_iter()
                    .map(|column| ObjectName::from(vec![Ident::new(column)]))
                    .collect(),
                ast_builder::values(rows),
            ),
        ];
        (self.at, statements)
    }
}

impl Refusal {
    /// The record's row past its role, in the database `placed` puts the
    /// relation in.
    fn cells(self, placed: &Placed) -> [Expr; 5] {
        [
            text(placed.database(&self.relation).to_owned()),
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
    Ok(session_variable::acting_role(schema, options)?.map(|_| ("statement refusals", table())))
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
        nullable("column_name", non_empty_at_most("column_name", NAME_LENGTH)),
        nullable("message", non_empty_at_most("message", TEXT_LENGTH)),
    ];
    table.if_not_exists = true;
    table.sqlite_table_options.options = vec![SqliteTableOption::Strict];
    Statement::CreateTable(table)
}
