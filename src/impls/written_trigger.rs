//! A written `CREATE TRIGGER` read against a catalog of any kind.

use alloc::string::String;

use sql_traits::{
    errors::LookupError,
    structs::{TargetName, TriggerFacts},
    traits::{DatabaseLike, Relation, TriggerLike},
};
use sqlparser::ast::CreateTrigger;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The relation `trigger` fires on in `schema`, resolved and refused as a
/// stored trigger's is.
///
/// # Errors
///
/// Returns the lookup error resolving the target raises, and refuses a
/// target that is a materialized view or a sequence or is missing.
pub(crate) fn written_relation<'db, DB: DatabaseLike>(
    trigger: &CreateTrigger,
    schema: &'db DB,
) -> Result<Relation<'db, DB>, LookupError> {
    match schema.resolve_bound_relation(trigger.target_relation_name())? {
        Some(relation @ (Relation::Table(_) | Relation::ForeignTable(_) | Relation::View(_))) => {
            Ok(relation)
        }
        Some(Relation::MaterializedView(_) | Relation::Sequence(_)) => {
            let target = trigger.target_relation_name();
            Err(LookupError::TriggerRelationWrongKind {
                object_name: stored_part(target.name(), target.name_is_quoted()),
            })
        }
        None => {
            Err(LookupError::RelationNotFound {
                object_name: stored_name(&trigger.target_relation_name()),
            })
        }
    }
}

/// The facts of `trigger`, running `function`, that the maintenance and
/// definer reads of `schema` take.
pub(crate) fn written_facts<'a, DB: DatabaseLike>(
    trigger: &'a CreateTrigger,
    function: Option<&'a DB::Function>,
    schema: &'a DB,
) -> TriggerFacts<'a, DB> {
    TriggerFacts::new(
        trigger.stored_name(),
        written_relation(trigger, schema),
        function,
        trigger.events(),
        trigger.timing(),
        trigger.orientation(),
        trigger.condition(),
        trigger.deferral(),
    )
}

/// The name PostgreSQL stores for a part written as `value`.
fn stored_part(value: &str, quoted: bool) -> String {
    if quoted { value.to_owned() } else { value.to_ascii_lowercase() }
}

/// `target` as PostgreSQL prints a stored qualified name.
fn stored_name(target: &TargetName<'_>) -> String {
    let name = stored_part(target.name(), target.name_is_quoted());
    match target.schema() {
        Some(schema) => {
            let mut qualified = stored_part(schema, target.schema_is_quoted());
            qualified.push('.');
            qualified.push_str(&name);
            qualified
        }
        None => name,
    }
}
