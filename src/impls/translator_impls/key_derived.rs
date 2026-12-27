//! The columns a `BEFORE` row trigger the replica leaves to the server fills,
//! as the policies and checks the replica keeps read them.
//!
//! PostgreSQL judges a row after its `BEFORE` triggers have filled it, and
//! the replica holds what the client wrote until the server's row arrives. A
//! foreign key fixes such a column when it is `NOT DEFERRABLE`, covers the
//! column beside other columns no `BEFORE` trigger fills, whose referenced
//! columns hold a unique key of the referenced table, and the column's own
//! `NOT NULL` or the table's checks prove the column non-`NULL` wherever
//! those other columns are. Every row PostgreSQL accepts then holds the
//! referenced row's value, whatever the triggers do, so the replica reads
//! that row through the key on every write. Each part of a condition reading
//! a column the replica cannot read so, because it holds no referenced row or
//! no key fixes the column, takes the value that never makes the condition
//! refuse, leaving the decision to the server.

use alloc::{borrow::Cow, collections::BTreeSet};
use core::{ops::ControlFlow, ptr};

use sql_traits::{
    traits::{ColumnLike, ForeignKeyLike, TableLike},
    utils::walk::walk_expressions_mut,
};
use sqlparser::ast::{BinaryOperator, Expr, Ident, ObjectName, TriggerEvent, UnaryOperator, Value};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        derived_writes::{Filler, fillers},
        expr_helpers::{case_when, is_not_null, is_null},
        object_name::{declared_column_ident, quoted_ident},
        query_builder::{aliased_table_factor, from_relation, single_expr_query},
        translator_impls::{
            create_trigger::translate_when,
            off_replica::OffReplica,
            plpgsql::fold,
            rls::{prefixed_column_expr, reads_prefixed_column, resolve_trigger_table_name},
            server_filled::fills,
            trigger_slots::TableKey,
        },
    },
    options::TranslationContext,
    warnings::TranslationWarning,
};

/// The alias the derived read gives the referenced table, so a key
/// referencing its own table reads the written row through `NEW` alone.
const REFERENCED: &str = "pg2sqlite_referenced";

/// A foreign key fixing one column of its table from the other columns it
/// covers.
pub(crate) struct FixingKey {
    /// The key's name.
    name: String,
    /// The referenced table's name.
    parent: String,
    /// The replica's table holding the referenced rows.
    rows: String,
    /// The referenced column the fixed column equals.
    value: String,
    /// Each other referencing column, folded, with the referenced column it
    /// equals.
    pairs: Vec<(String, String)>,
    /// Whether the table's checks prove the fixed column `NULL` on a row
    /// where another referencing column is `NULL`, which the key then leaves
    /// unchecked.
    null_when_unset: bool,
}

impl FixingKey {
    /// The referencing columns besides the fixed one, folded.
    pub(crate) fn referencing(&self) -> impl Iterator<Item = &str> {
        self.pairs.iter().map(|(referencing, _)| referencing.as_str())
    }

    /// Where the replica cannot read the fixed column of the row `row`
    /// names. That is where it holds no referenced row, and where another
    /// referencing column is `NULL` unless the checks prove the column `NULL`
    /// there, as [`Self::derived`] then reads it.
    fn unknown(&self, row: &str) -> Expr {
        let absent = is_null(self.derived(row));
        if !self.null_when_unset {
            return absent;
        }
        self.pairs
            .iter()
            .map(|(referencing, _)| is_not_null(prefixed_column_expr(row, referencing)))
            .chain([absent])
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                }
            })
            .expect("the absent row is one operand")
    }

    /// The value the key fixes for the row `row` names, `NULL` where the
    /// replica holds no referenced row.
    fn derived(&self, row: &str) -> Expr {
        let referenced = |column: &str| {
            Expr::CompoundIdentifier(vec![Ident::new(REFERENCED), quoted_ident(column)])
        };
        let selection = self
            .pairs
            .iter()
            .map(|(referencing, column)| {
                Expr::BinaryOp {
                    left: Box::new(referenced(column)),
                    op: BinaryOperator::Eq,
                    right: Box::new(prefixed_column_expr(row, referencing)),
                }
            })
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::And,
                    right: Box::new(right),
                }
            });
        let relation = aliased_table_factor(
            ObjectName::from(vec![quoted_ident(&self.rows)]),
            Some(Ident::new(REFERENCED)),
        );
        Expr::Subquery(Box::new(single_expr_query(
            referenced(&self.value),
            from_relation(relation),
            selection,
        )))
    }
}

/// `column`'s name folded as PostgreSQL folds it.
fn folded<C: ColumnLike>(column: &C) -> String {
    fold(&declared_column_ident(column))
}

/// The foreign key of `table` fixing its column `column`, as the module
/// documentation states the conditions, where the `BEFORE` triggers of the
/// batch may assign the columns `assigned`, among those referencing a table
/// the replica holds.
///
/// # Errors
///
/// Propagates a failed schema lookup.
fn fixing_key<'db, DB: sql_traits::traits::DatabaseLike>(
    table: &'db DB::Table,
    column: &'db DB::Column,
    assigned: &[&'db DB::Column],
    schema: &'db DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<FixingKey>, Error> {
    for key in table.assigned_column_keys(column, assigned, schema)? {
        if !key.fixes() {
            continue;
        }
        let parent = key.foreign_key().referenced_table(schema)?;
        if OffReplica::of_table(parent, schema, options)?.is_some() {
            continue;
        }
        let (_, value) = key
            .pairs()
            .iter()
            .find(|(host, _)| ptr::eq(*host, column))
            .expect("a key assigning a column holds it");
        let name =
            key.foreign_key().constraint_name(schema)?.map(Cow::into_owned).unwrap_or_default();
        return Ok(Some(FixingKey {
            null_when_unset: key.proves_null_when_unset(),
            name,
            parent: parent.table_name().to_owned(),
            rows: resolve_trigger_table_name(parent.table_name(), parent, schema, options)?,
            value: value.column_name().to_owned(),
            pairs: key
                .pairs()
                .iter()
                .filter(|(host, _)| !ptr::eq(*host, column))
                .map(|(host, referenced)| (folded(*host), referenced.column_name().to_owned()))
                .collect(),
        }));
    }
    Ok(None)
}

/// How the replica reads a column a trigger it leaves to the server fills.
enum Reading {
    /// Through the key fixing it.
    Fixed(FixingKey),
    /// Not at all where the condition, reading the written row, holds.
    Unknown(Box<Expr>),
    /// Not at all.
    Unread,
}

/// One column a trigger the replica leaves to the server fills.
struct FilledColumn {
    /// The column, folded.
    column: String,
    /// How each trigger filling it fills it, as a report names it.
    filling: Vec<String>,
    reading: Reading,
}

/// The columns of one table the triggers the replica leaves to the server
/// fill, as the conditions judging one kind of write read them.
pub(crate) struct ServerFilled {
    table: String,
    columns: Vec<FilledColumn>,
}

impl ServerFilled {
    /// What [`Self::of`] answers for each role served, by its position, or
    /// once where every role gets the same.
    ///
    /// # Errors
    ///
    /// Fails as [`Self::of`] does.
    pub(crate) fn of_roles<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        event: &TriggerEvent,
        schema: &'db DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Vec<Self>, Error> {
        match options.get_deployment() {
            Some(deployment) if options.splits_trigger_of(&TableKey::from(table)) => {
                deployment
                    .acting_roles()
                    .map(|role| {
                        Self::of(table, event, schema, &options.with_role_in_force(Some(role)))
                    })
                    .collect()
            }
            _ => Ok(vec![Self::of(table, event, schema, options)?]),
        }
    }

    /// The columns of `table` the triggers the replica leaves to the server
    /// fill, as the conditions judging `event`, an `INSERT` or an `UPDATE`,
    /// read them. A column no key fixes counts only where such a trigger
    /// fires on `event`.
    ///
    /// # Errors
    ///
    /// Fails as [`fillers`] and [`fixing_key`] do.
    pub(crate) fn of<'db, DB: sql_traits::traits::DatabaseLike>(
        table: &'db DB::Table,
        event: &TriggerEvent,
        schema: &'db DB,
        options: &TranslationContext<'_, DB>,
    ) -> Result<Self, Error> {
        let key = TableKey::from(table);
        let server = fillers(&key, schema, options, true)?;
        if server.is_empty() {
            return Ok(Self { table: table.table_name().to_owned(), columns: Vec::new() });
        }
        let replica = fillers(&key, schema, options, false)?;
        let assigned: Vec<&DB::Column> = table
            .columns(schema)?
            .filter(|column| {
                let name = folded(*column);
                server.iter().chain(&replica).any(|filler| filler.fills(&name))
            })
            .collect();
        // The keys of `table` do not check the rows of the tables inheriting
        // from it, which an `UPDATE` of it reaches.
        let keyed =
            matches!(event, TriggerEvent::Insert) || table.inheritors(schema)?.next().is_none();
        let mut columns = Vec::new();
        for column in table.columns(schema)? {
            let name = folded(column);
            let filling: Vec<&Filler<'_>> =
                server.iter().filter(|filler| filler.fills(&name)).collect();
            if filling.is_empty() {
                continue;
            }
            let key =
                if keyed { fixing_key(table, column, &assigned, schema, options)? } else { None };
            let reading = match key {
                Some(key) => Reading::Fixed(key),
                None => {
                    match unknown_where(&filling, event, table, schema, options) {
                        Some(reading) => reading,
                        None => continue,
                    }
                }
            };
            let filling = filling
                .iter()
                .map(|filler| fills(filler, table.table_name(), column.column_name()))
                .collect();
            columns.push(FilledColumn { column: name, filling, reading });
        }
        Ok(Self { table: table.table_name().to_owned(), columns })
    }

    /// The referencing columns, folded, of the keys fixing each of `columns`,
    /// `None` when one is not a column a key fixes.
    pub(crate) fn fixing(&self, columns: &[String]) -> Option<Vec<String>> {
        let mut referencing = Vec::new();
        for column in columns {
            let filled = self.columns.iter().find(|filled| filled.column == *column)?;
            let Reading::Fixed(key) = &filled.reading else { return None };
            for column in key.referencing() {
                if !referencing.iter().any(|read: &String| read == column) {
                    referencing.push(column.to_owned());
                }
            }
        }
        (!columns.is_empty()).then_some(referencing)
    }

    /// Whether no trigger the replica leaves to the server fills a column.
    pub(crate) fn is_empty(&self) -> bool {
        self.columns.is_empty()
    }

    /// Rewrites `condition`, which reads the judged row through `row`, as
    /// the module documentation states, answering the report of the
    /// `construct` named `name` when it reads a filled column.
    pub(crate) fn rewrite(
        &self,
        condition: &mut Expr,
        row: &str,
        (construct, name): (&str, &str),
    ) -> Option<TranslationWarning> {
        let mut read = BTreeSet::new();
        self.rewrite_part(condition, row, false, &mut read);
        if read.is_empty() {
            return None;
        }
        let read: Vec<&FilledColumn> = read.into_iter().map(|index| &self.columns[index]).collect();
        let filling: Vec<&str> =
            read.iter().flat_map(|column| column.filling.iter().map(String::as_str)).collect();
        let readings: Vec<String> = read
            .iter()
            .map(|column| {
                match &column.reading {
                    Reading::Fixed(key) => {
                        format!(
                            "reads {} from the row of {} FOREIGN KEY {} references, leaving the \
                             parts reading it to the server where the replica holds no such row",
                            column.column, key.parent, key.name
                        )
                    }
                    Reading::Unknown(_) | Reading::Unread => {
                        format!(
                            "leaves the parts reading {} to the server where it is filled, since \
                             no foreign key fixes it",
                            column.column
                        )
                    }
                }
            })
            .collect();
        Some(TranslationWarning::LeftToServer {
            construct: construct.to_owned(),
            name: name.to_owned(),
            table: self.table.clone(),
            reason: format!(
                "{} before PostgreSQL checks the row, and the replica leaves {} to the server, so \
                 it {}",
                filling.join(" and "),
                if filling.len() == 1 { "it" } else { "them" },
                readings.join(", and ")
            ),
        })
    }

    /// Rewrites `part`, under an odd number of `NOT` when `negated`, adding
    /// the position of each filled column it reads to `read`.
    fn rewrite_part(&self, part: &mut Expr, row: &str, negated: bool, read: &mut BTreeSet<usize>) {
        match part {
            Expr::Nested(inner) => self.rewrite_part(inner, row, negated, read),
            Expr::UnaryOp { op: UnaryOperator::Not, expr } => {
                self.rewrite_part(expr, row, !negated, read);
            }
            Expr::BinaryOp { left, op: BinaryOperator::And | BinaryOperator::Or, right } => {
                self.rewrite_part(left, row, negated, read);
                self.rewrite_part(right, row, negated, read);
            }
            atom => self.rewrite_atom(atom, row, negated, read),
        }
    }

    /// Rewrites `atom`, as [`Self::rewrite_part`] does.
    fn rewrite_atom(&self, atom: &mut Expr, row: &str, negated: bool, read: &mut BTreeSet<usize>) {
        let reading: Vec<usize> = (0..self.columns.len())
            .filter(|&index| reads_prefixed_column(atom, row, &self.columns[index].column))
            .collect();
        if reading.is_empty() {
            return;
        }
        let admitting = Expr::Value(Value::Boolean(!negated).into());
        let mut unknown = Vec::new();
        for &index in &reading {
            read.insert(index);
            match &self.columns[index].reading {
                Reading::Fixed(key) => unknown.push(key.unknown(row)),
                Reading::Unknown(condition) => unknown.push((**condition).clone()),
                Reading::Unread => {
                    *atom = admitting;
                    return;
                }
            }
        }
        let _: ControlFlow<()> = walk_expressions_mut(atom, |node| {
            if let Expr::CompoundIdentifier(parts) = node
                && let [qualifier, column] = parts.as_slice()
                && qualifier.value.eq_ignore_ascii_case(row)
                && let Some(FilledColumn { reading: Reading::Fixed(key), .. }) =
                    self.columns.iter().find(|filled| filled.column == fold(column))
            {
                *node = key.derived(row);
            }
            ControlFlow::Continue(())
        });
        let unknown = unknown
            .into_iter()
            .reduce(|left, right| {
                Expr::BinaryOp {
                    left: Box::new(left),
                    op: BinaryOperator::Or,
                    right: Box::new(right),
                }
            })
            .expect("the atom reads a filled column");
        let judged = core::mem::replace(atom, Expr::Value(Value::Null.into()));
        *atom = case_when(unknown, admitting, Some(judged));
    }
}

/// How the replica reads a column the triggers of `filling` fill on `event`
/// with no key fixing it, `None` where none of them fires on `event`. One
/// firing on every such write as far as the replica can tell leaves it
/// unread.
fn unknown_where<DB: sql_traits::traits::DatabaseLike>(
    filling: &[&Filler<'_>],
    event: &TriggerEvent,
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Option<Reading> {
    let mut conditions = Vec::new();
    for filler in filling {
        let Some(fired) = filler.events().iter().find(|fired| {
            matches!(
                (fired, event),
                (TriggerEvent::Insert, TriggerEvent::Insert)
                    | (TriggerEvent::Update(_), TriggerEvent::Update(_))
            )
        }) else {
            continue;
        };
        if matches!(fired, TriggerEvent::Update(columns) if !columns.is_empty()) {
            return Some(Reading::Unread);
        }
        let Some(condition) = filler.condition() else { return Some(Reading::Unread) };
        let events = core::slice::from_ref(event);
        let Ok(condition) = translate_when(condition, table, events, schema, options, &mut |_| {})
        else {
            return Some(Reading::Unread);
        };
        conditions.push(condition);
    }
    conditions
        .into_iter()
        .reduce(|left, right| {
            Expr::BinaryOp {
                left: Box::new(Expr::Nested(Box::new(left))),
                op: BinaryOperator::Or,
                right: Box::new(Expr::Nested(Box::new(right))),
            }
        })
        .map(|condition| Reading::Unknown(Box::new(condition)))
}
