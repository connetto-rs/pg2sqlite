//! The tables a translation creates for itself, followed through the emitted
//! statements so that each is listed under the name and in the database the
//! script leaves it in.

use alloc::collections::BTreeSet;

use pg2sqlite_runtime::statement_refusals::TABLE as REFUSALS;
use sql_traits::{
    structs::ParserDB,
    traits::{DatabaseLike, TableLike},
};
use sqlparser::ast::{AlterTableOperation, ObjectName, ObjectType, RenameTableNameKind, Statement};

use super::{
    object_name::{is_fts_keys_table, last_ident_value_or_display},
    privileges::statement_refusals,
    translator_impls::{
        body_storage, deferred_constraint, definer,
        hidden_referenced_rows::body_statement_keys::is_capture_table, reentry,
        rls::resolve_trigger_table_name,
    },
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    manifest::{HelperKind, HelperTable, Placement, TableManifestEntry},
    options::TranslationContext,
};

/// The helper tables the translation of `schema` leaves in the replica, by
/// running each unit's statements in order and then the statements writing
/// the record of refused writes, other than a table of `schema` or one an
/// entry of `tables` names.
///
/// A unit pairs what the translation emits with the source statement it
/// translates, `None` for statements the translation adds on its own.
///
/// # Errors
///
/// Returns the errors resolving the acting role or a table's physical name
/// meets.
pub(crate) fn listed<'s>(
    units: impl IntoIterator<Item = (&'s [Statement], Option<&'s Statement>)>,
    tables: &[TableManifestEntry],
    schema: &ParserDB,
    context: &TranslationContext<'_>,
) -> Result<Vec<HelperTable>, Error> {
    let mut source_tables = BTreeSet::new();
    for table in schema.tables() {
        let logical = table.table_name();
        let physical = resolve_trigger_table_name(logical, table, schema, context)?;
        source_tables.insert(logical.to_ascii_lowercase());
        source_tables.insert(physical.to_ascii_lowercase());
    }
    for entry in tables {
        for name in [Some(&entry.logical), Some(&entry.physical)]
            .into_iter()
            .chain([entry.overlay.as_ref(), entry.shared_write.as_ref()])
            .flatten()
        {
            source_tables.insert(name.to_ascii_lowercase());
        }
    }
    let mut helpers = Vec::new();
    for (statements, source) in units {
        for statement in statements {
            apply(&mut helpers, source, statement, context);
        }
    }
    if let Some((_, refusals)) = statement_refusals::table_for(schema, context)? {
        apply(&mut helpers, None, &refusals, context);
    }
    helpers.retain(|helper| !source_tables.contains(&helper.name.to_ascii_lowercase()));
    Ok(helpers)
}

fn apply(
    helpers: &mut Vec<HelperTable>,
    source: Option<&Statement>,
    statement: &Statement,
    context: &TranslationContext<'_>,
) {
    match statement {
        Statement::CreateTable(create) => {
            if let Some(kind) = table_kind(&create.name, context) {
                create_helper(helpers, &create.name, create.temporary, kind);
            }
        }
        Statement::CreateVirtualTable { name, module_name, .. }
            if !matches!(source, Some(Statement::CreateVirtualTable { .. })) =>
        {
            let kind = if module_name.value.eq_ignore_ascii_case("fts5") {
                HelperKind::FullTextIndex
            } else if module_name.value.eq_ignore_ascii_case("vec0") {
                HelperKind::VectorIndex
            } else {
                return;
            };
            create_helper(helpers, name, false, kind);
        }
        Statement::Drop { object_type: ObjectType::Table, names, .. } => {
            for name in names {
                if let Some(index) = position(helpers, name) {
                    helpers.remove(index);
                }
            }
        }
        Statement::AlterTable(alter) => {
            for operation in &alter.operations {
                if let AlterTableOperation::RenameTable {
                    table_name: RenameTableNameKind::As(to) | RenameTableNameKind::To(to),
                } = operation
                    && let Some(index) = position(helpers, &alter.name)
                {
                    helpers[index].name = last_ident_value_or_display(to);
                }
            }
        }
        _ => {}
    }
}

/// The kind of helper `name` names when a `CREATE TABLE` creates it, `None`
/// for a table of the source's.
fn table_kind(name: &ObjectName, context: &TranslationContext<'_>) -> Option<HelperKind> {
    let unqualified = last_ident_value_or_display(name);
    let is = |fixed: &str| unqualified.eq_ignore_ascii_case(fixed);
    if is(definer::STACK) {
        Some(HelperKind::DefinerFrames)
    } else if is(body_storage::VALUES) {
        Some(HelperKind::BodyValues)
    } else if is(REFUSALS) {
        Some(HelperKind::StatementRefusals)
    } else if context.get_rls_audit_table_name().is_some_and(is) {
        Some(HelperKind::RowSecurityAudit)
    } else if context.has_body_table(name) {
        Some(HelperKind::BodyInputs)
    } else if is_fts_keys_table(&unqualified) {
        Some(HelperKind::FullTextKeys)
    } else if is_capture_table(name) {
        Some(HelperKind::ReferencedKeyRecords)
    } else {
        reentry::helper_kind(name).or_else(|| deferred_constraint::helper_kind(&unqualified))
    }
}

fn create_helper(
    helpers: &mut Vec<HelperTable>,
    name: &ObjectName,
    temporary: bool,
    kind: HelperKind,
) {
    let placement = if temporary { Placement::Temp } else { qualified_placement(name) };
    let unqualified = last_ident_value_or_display(name);
    if !helpers.iter().any(|helper| {
        helper.placement == placement && helper.name.eq_ignore_ascii_case(&unqualified)
    }) {
        helpers.push(HelperTable { name: unqualified, placement, kind });
    }
}

/// The database a name's qualifier names, `main` for an unqualified name.
fn qualified_placement(name: &ObjectName) -> Placement {
    match qualifier(name) {
        None => Placement::Main,
        Some(schema) if schema.eq_ignore_ascii_case("main") => Placement::Main,
        Some(schema) if schema.eq_ignore_ascii_case("temp") => Placement::Temp,
        Some(_) => Placement::Attached,
    }
}

fn qualifier(name: &ObjectName) -> Option<&str> {
    match name.0.as_slice() {
        [schema, _] => schema.as_ident().map(|schema| schema.value.as_str()),
        _ => None,
    }
}

/// The helper `name` resolves to as SQLite resolves a table name, searching
/// `temp`, then `main`, then the attached database when it is unqualified.
fn position(helpers: &[HelperTable], name: &ObjectName) -> Option<usize> {
    let unqualified = last_ident_value_or_display(name);
    let named = |placement: Placement| {
        helpers.iter().position(|helper| {
            helper.placement == placement && helper.name.eq_ignore_ascii_case(&unqualified)
        })
    };
    match qualifier(name) {
        Some(_) => named(qualified_placement(name)),
        None => {
            named(Placement::Temp)
                .or_else(|| named(Placement::Main))
                .or_else(|| named(Placement::Attached))
        }
    }
}
