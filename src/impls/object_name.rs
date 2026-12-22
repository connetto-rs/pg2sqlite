//! Helpers for structured [`sqlparser::ast::ObjectName`] manipulation.

use core::ops::ControlFlow;

use sql_traits::{
    errors::LookupError,
    structs::{IdentifierCase, TargetName, WrittenRelation},
    traits::{
        DatabaseLike, FunctionLike, IndexLike, Relation, SchemaLike, SequenceLike, TableLike,
        UserDefinedTypeKind, UserDefinedTypeLike, ViewLike,
    },
    utils::{
        identifier_resolution::{identifiers_match, is_temporary_schema},
        walk::{WalkMut, walk_expressions, walk_expressions_mut},
    },
};
use sqlparser::ast::{CreateTable, Expr, Ident, ObjectName, ObjectNamePart, TriggerEvent};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The comparison a column lookup takes, folded because a table carrying both
/// `a` and `"A"` is refused where it is created.
pub(crate) const COLUMN_LOOKUP_CASE: IdentifierCase = IdentifierCase::Folded;

/// Returns the last identifier segment of an object name.
pub(crate) fn last_ident(name: &ObjectName) -> Option<&Ident> {
    name.0.last().and_then(ObjectNamePart::as_ident)
}

/// The diagnostic spelling of a stored relation, bare only when its name
/// reaches it.
pub(crate) fn diagnostic_relation_name<DB: DatabaseLike>(
    schema: &DB,
    relation: &WrittenRelation<'_, DB>,
) -> Result<ObjectName, Error> {
    let target = match relation {
        WrittenRelation::Table { table, .. } | WrittenRelation::ForeignTable { table, .. } => {
            stored_table_target(*table)
        }
        WrittenRelation::View { view, .. } => view.target_name(),
    };
    let bare = TargetName::new(target.name(), target.name_is_quoted());
    let visible =
        schema.resolve_target_relation(bare, IdentifierCase::AsWritten)?.is_some_and(|relation| {
            let reached = match relation {
                Relation::Table(table) | Relation::ForeignTable(table) => {
                    stored_table_target(table)
                }
                Relation::View(view) => view.target_name(),
                Relation::MaterializedView(view) => view.target_name(),
                Relation::Sequence(sequence) => sequence.target_name(),
            };
            same_stored_target(&target, &reached)
        });
    Ok(diagnostic_target_name(&target, visible))
}

/// The diagnostic spelling of a function, qualified when its bare name is
/// ambiguous or hidden.
pub(crate) fn diagnostic_function_name<F: FunctionLike>(
    schema: &F::DB,
    function: &F,
) -> Result<ObjectName, Error> {
    let target = function.target_name();
    let bare = TargetName::new(target.name(), target.name_is_quoted());
    let visible = match schema.resolve_target_function(bare, IdentifierCase::AsWritten) {
        Ok(reached) => {
            reached.is_some_and(|reached| same_stored_target(&target, &reached.target_name()))
        }
        Err(LookupError::AmbiguousFunctionLookup { .. }) => false,
        Err(error) => return Err(error.into()),
    };
    Ok(diagnostic_target_name(&target, visible))
}

/// Whether two catalog names identify the same object.
fn same_stored_target(left: &TargetName<'_>, right: &TargetName<'_>) -> bool {
    identifiers_match(left.name(), left.name_is_quoted(), right.name(), right.name_is_quoted())
        && identifiers_match(
            left.schema().unwrap_or("public"),
            left.schema_is_quoted(),
            right.schema().unwrap_or("public"),
            right.schema_is_quoted(),
        )
}

/// The spelling of `target`, including its catalog schema when it is hidden.
fn diagnostic_target_name(target: &TargetName<'_>, visible: bool) -> ObjectName {
    let name = TargetName::new(target.name(), target.name_is_quoted());
    let name = if visible {
        name
    } else {
        name.with_schema(target.schema().unwrap_or("public"), target.schema_is_quoted())
    };
    target_object_name(&name)
}

/// Whether two written identifiers name the same object, as PostgreSQL folds
/// them.
pub(crate) fn same_identifier(left: &Ident, right: &Ident) -> bool {
    identifiers_match(
        &left.value,
        left.quote_style.is_some(),
        &right.value,
        right.quote_style.is_some(),
    )
}

/// Whether `expr` names `column`, bare or qualified.
pub(crate) fn reads_column(expr: &Expr, column: &Ident) -> bool {
    walk_expressions(expr, |node| {
        match node {
            Expr::Identifier(ident) if same_identifier(ident, column) => ControlFlow::Break(()),
            Expr::CompoundIdentifier(parts)
                if parts.last().is_some_and(|ident| same_identifier(ident, column)) =>
            {
                ControlFlow::Break(())
            }
            _ => ControlFlow::Continue(()),
        }
    })
    .is_break()
}

/// The lower-case catalogue name `ident` can name, or `None` when delimiting
/// makes it a name of its own.
///
/// PostgreSQL lowercases an undelimited identifier and keeps a delimited one
/// exactly, and every name this crate knows is lower case, so `"Vector"` and
/// `"RANDOM"` name something else entirely. Measured on 17.3: `"random"()`
/// resolves to the built-in while `"NOW"()` does not exist.
#[must_use]
pub(crate) fn catalog_name(ident: &Ident) -> Option<String> {
    let lowered = ident.value.to_ascii_lowercase();
    if ident.quote_style.is_some() && ident.value != lowered {
        return None;
    }
    Some(lowered)
}

/// The PostgreSQL catalogue function name named by an unqualified call or an
/// explicit `pg_catalog` call.
#[must_use]
pub(crate) fn postgres_catalog_function_name(name: &ObjectName) -> Option<String> {
    let function = last_ident(name).and_then(catalog_name)?;
    match name.0.as_slice() {
        [_] => Some(function),
        [schema, _]
            if schema
                .as_ident()
                .and_then(catalog_name)
                .is_some_and(|schema| schema == "pg_catalog") =>
        {
            Some(function)
        }
        _ => None,
    }
}

/// Returns the last identifier's value if `name` ends in a bare identifier.
/// Otherwise falls back to the full `ObjectName`'s `Display` form. Useful when
/// synthesizing single-quoted SQL string literals from a table or column
/// reference (e.g. `SELECT CreateSpatialIndex('features', 'geom')`).
#[must_use]
pub(crate) fn last_ident_value_or_display(name: &ObjectName) -> String {
    last_ident(name).map_or_else(|| name.to_string(), |ident| ident.value.clone())
}

/// Appends a suffix to the last identifier in an object name.
pub(crate) fn append_suffix(name: &ObjectName, suffix: &str) -> ObjectName {
    let mut updated = name.clone();
    if let Some(ObjectNamePart::Identifier(ident)) = updated.0.last_mut() {
        ident.value.push_str(suffix);
    }
    updated
}

/// Strips `table`, the table `node` belongs to, from its column references,
/// since SQLite places the table under another name or forbids any qualifier.
pub(crate) fn unqualify_own_columns<V: WalkMut>(node: &mut V, table: &ObjectName) {
    let Some(table) = last_ident(table) else { return };
    let _ = walk_expressions_mut(node, |expr| {
        if let Expr::CompoundIdentifier(parts) = expr
            && let [.., qualifier, column] = parts.as_slice()
            && same_identifier(qualifier, table)
        {
            *expr = Expr::Identifier(column.clone());
        }
        ControlFlow::<()>::Continue(())
    });
}

/// The FTS5 shadow table built over `base`, derived in one place by the
/// `create_index` builders that write it and the `expr` MATCH rewrite that
/// reads it.
#[must_use]
pub(crate) fn fts_table_name(base: &str) -> String {
    format!("{base}_fts")
}

/// What a table's name takes on to name the table pairing each row of its
/// FTS5 index with its primary key.
const FTS_KEYS_SUFFIX: &str = "_pg2sqlite_fts_keys";

/// The table pairing each row of the FTS5 index over `base` with `base`'s
/// primary key, when that key cannot be the FTS5 rowid.
#[must_use]
pub(crate) fn fts_keys_table_name(base: &str) -> String {
    format!("{base}{FTS_KEYS_SUFFIX}")
}

/// Whether `name` names a table [`fts_keys_table_name`] derives.
#[must_use]
pub(crate) fn is_fts_keys_table(name: &str) -> bool {
    strip_folded_suffix(name, FTS_KEYS_SUFFIX).is_some()
}

/// What `name` holds ahead of `suffix`, compared as SQLite folds names,
/// `None` when `name` does not end with `suffix`.
#[must_use]
pub(crate) fn strip_folded_suffix<'n>(name: &'n str, suffix: &str) -> Option<&'n str> {
    let split = name.len().checked_sub(suffix.len())?;
    name.get(split..)?.eq_ignore_ascii_case(suffix).then(|| name.get(..split)).flatten()
}

/// The name of an AFTER sync trigger of a shadow table (`fts5`, `vec0`),
/// `{table}_ai`, `{table}_ad`, `{table}_au`, one vocabulary for both surfaces.
#[must_use]
pub(crate) fn sync_trigger_name(shadow_table: &str, event: &TriggerEvent) -> String {
    let suffix = match event {
        TriggerEvent::Insert => "ai",
        TriggerEvent::Delete => "ad",
        TriggerEvent::Update(_) => "au",
        TriggerEvent::Truncate => {
            unreachable!("sync triggers are only built for insert, delete and update")
        }
    };
    format!("{shadow_table}_{suffix}")
}

/// Returns an object name normalized for SQLite by keeping only the terminal
/// identifier part.
#[must_use]
pub(crate) fn sqlite_unqualified_object_name(name: &ObjectName) -> ObjectName {
    name.0.last().cloned().map_or_else(|| name.clone(), |last| ObjectName(vec![last]))
}

fn unsupported_schema_qualification(name: &ObjectName, reason: &str) -> Error {
    Error::UnsupportedSchemaQualification {
        object_name: name.to_string(),
        reason: reason.to_string(),
    }
}

struct SchemaQualifiedNameParts<'a> {
    explicit_schema: Option<&'a Ident>,
    object_part: ObjectNamePart,
}

fn parse_schema_qualified_name_parts(
    name: &ObjectName,
) -> Result<SchemaQualifiedNameParts<'_>, Error> {
    match name.0.as_slice() {
        [object] => {
            object.as_ident().ok_or_else(|| {
                unsupported_schema_qualification(name, "table segment must be an identifier")
            })?;
            Ok(SchemaQualifiedNameParts { explicit_schema: None, object_part: object.clone() })
        }
        [schema, object] => {
            let schema_ident = schema.as_ident().ok_or_else(|| {
                unsupported_schema_qualification(name, "schema segment must be an identifier")
            })?;
            object.as_ident().ok_or_else(|| {
                unsupported_schema_qualification(name, "table segment must be an identifier")
            })?;
            Ok(SchemaQualifiedNameParts {
                explicit_schema: Some(schema_ident),
                object_part: object.clone(),
            })
        }
        _ => {
            Err(unsupported_schema_qualification(
                name,
                "object names with more than two parts are not supported",
            ))
        }
    }
}

fn schema_resolves<DB: sql_traits::traits::DatabaseLike>(schema: &DB, schema_name: &Ident) -> bool {
    identifiers_match("public", false, &schema_name.value, schema_name.quote_style.is_some())
        || is_temporary_schema(&schema_name.value, schema_name.quote_style.is_some())
        || schema.schema(&schema_name.to_string()).is_some()
}

fn ensure_schema_resolves<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    name: &ObjectName,
    explicit_schema: Option<&Ident>,
) -> Result<(), Error> {
    if let Some(schema_name) = explicit_schema
        && !schema_resolves(schema, schema_name)
    {
        return Err(unsupported_schema_qualification(
            name,
            &format!("schema '{schema_name}' does not resolve in the translation schema"),
        ));
    }
    Ok(())
}

/// Validates schema qualification for forward translation under the
/// "resolvable schema" policy.
pub(crate) fn validate_schema_qualified_object_name_for_sqlite<
    DB: sql_traits::traits::DatabaseLike,
>(
    schema: &DB,
    name: &ObjectName,
) -> Result<(), Error> {
    let parts = parse_schema_qualified_name_parts(name)?;
    ensure_schema_resolves(schema, name, parts.explicit_schema)
}

/// Maps relation names to SQLite's `main` and `temp` database namespaces.
pub(crate) fn normalize_schema_qualified_object_name_for_sqlite<
    DB: sql_traits::traits::DatabaseLike,
>(
    schema: &DB,
    name: &ObjectName,
) -> Result<ObjectName, Error> {
    normalize_relation_name_for_sqlite(schema, name, false)
}

/// Preserves the database of a relation declaration when a temporary relation
/// shadows its name.
pub(crate) fn normalize_declared_relation_name_for_sqlite<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    name: &ObjectName,
    temporary: bool,
) -> Result<ObjectName, Error> {
    normalize_relation_name_for_sqlite(schema, name, !temporary)
}

/// The name SQLite reaches `table` under, qualified with `main` when a
/// temporary relation of `schema` shadows it.
pub(crate) fn sqlite_table_name<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    table: &DB::Table,
) -> Result<ObjectName, Error> {
    normalize_declared_relation_name_for_sqlite(
        schema,
        &target_object_name(&TargetName::new(table.table_name(), table.table_name_is_quoted())),
        table.is_temporary(),
    )
}

fn normalize_relation_name_for_sqlite<DB: sql_traits::traits::DatabaseLike>(
    schema: &DB,
    name: &ObjectName,
    permanent_declaration: bool,
) -> Result<ObjectName, Error> {
    let parts = parse_schema_qualified_name_parts(name)?;
    ensure_schema_resolves(schema, name, parts.explicit_schema)?;
    if parts.explicit_schema.is_some_and(|schema_name| {
        is_temporary_schema(&schema_name.value, schema_name.quote_style.is_some())
    }) {
        return Ok(ObjectName(vec![
            ObjectNamePart::Identifier(Ident::new("temp")),
            parts.object_part,
        ]));
    }
    if (parts.explicit_schema.is_some() || permanent_declaration)
        && let Some(identifier) = parts.object_part.as_ident()
        && (schema.tables().any(|table| {
            table.is_temporary()
                && identifiers_match(
                    table.table_name(),
                    table.table_name_is_quoted(),
                    &identifier.value,
                    identifier.quote_style.is_some(),
                )
        }) || schema.views().any(|view| {
            view.is_temporary()
                && identifiers_match(
                    view.view_name(),
                    view.view_name_is_quoted(),
                    &identifier.value,
                    identifier.quote_style.is_some(),
                )
        }) || schema.indexes().any(|index| {
            sql_traits::traits::TableIndexLike::table(index, schema).is_temporary()
                && index.name().is_some_and(|name| {
                    identifiers_match(
                        name,
                        index.name_is_quoted(),
                        &identifier.value,
                        identifier.quote_style.is_some(),
                    )
                })
        }))
    {
        return Ok(ObjectName(vec![
            ObjectNamePart::Identifier(Ident::new("main")),
            parts.object_part,
        ]));
    }
    Ok(ObjectName(vec![parts.object_part]))
}

/// Resolves the table a statement names, an unqualified name searching
/// `pg_temp` before `public` as PostgreSQL does.
pub(crate) fn resolve_translation_table<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    name: &ObjectName,
) -> Result<Option<&'a <DB as DatabaseLike>::Table>, Error> {
    validate_schema_qualified_object_name_for_sqlite(schema, name)?;
    let Some(target) = crate::traits::schema::lookup_target(name) else { return Ok(None) };
    Ok(schema.resolve_target_table(target, IdentifierCase::AsWritten)?)
}

/// The table `target` names, the one its name reached when the key was
/// declared, so no later temporary table or search path moves it, `None`
/// when `schema` holds no such table.
pub(crate) fn resolve_key_parent<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    target: &ObjectName,
) -> Result<Option<&'a DB::Table>, Error> {
    resolve_stored_table(schema, target)
}

/// The table `name` names as `schema` stores it, a table's own name or the
/// table a foreign key was bound to, without walking the search path.
pub(crate) fn resolve_stored_table<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    name: &ObjectName,
) -> Result<Option<&'a DB::Table>, Error> {
    validate_schema_qualified_object_name_for_sqlite(schema, name)?;
    let Some(target) = crate::traits::schema::lookup_target(name) else { return Ok(None) };
    Ok(schema.table_by_target(target, schema.identifier_case())?)
}

/// The name a table declaration creates while `schema` holds the search path,
/// an unqualified one landing in the first schema of the path that exists.
fn creation_target<'a, DB: DatabaseLike>(
    schema: &'a DB,
    create_table: &'a CreateTable,
) -> TargetName<'a> {
    let target = TargetName::new(create_table.table_name(), create_table.table_name_is_quoted());
    if let Some(schema_name) = create_table.table_schema() {
        return target.with_schema(schema_name, create_table.table_schema_is_quoted());
    }
    if create_table.is_temporary() {
        return target.with_schema("pg_temp", false);
    }
    let creation = schema.search_path().find(|&(entry, quoted)| {
        is_temporary_schema(entry, quoted)
            || schema.schemas().any(|declared| {
                identifiers_match(declared.name(), declared.name_is_quoted(), entry, quoted)
            })
    });
    let Some((entry, quoted)) = creation else { return target };
    target.with_schema(entry, quoted)
}

/// Resolves a table declaration to the catalogue node of `schema` for its
/// stored owner, placing an unqualified name with the search path `written`
/// holds, the catalog the declaration was written against.
pub(crate) fn resolve_declared_table<'a, DB: sql_traits::traits::DatabaseLike>(
    schema: &'a DB,
    written: &DB,
    create_table: &CreateTable,
) -> Result<Option<&'a DB::Table>, LookupError> {
    schema.table_by_target(creation_target(written, create_table), IdentifierCase::AsWritten)
}

/// [`resolve_declared_table`] over `schema`, placing an unqualified name with
/// the search path of the catalog `options` says the statement was written
/// against.
pub(crate) fn resolve_declared_table_in<'a, DB: DatabaseLike>(
    schema: &'a DB,
    options: &crate::options::TranslationContext<'_, DB>,
    create_table: &CreateTable,
) -> Result<Option<&'a DB::Table>, LookupError> {
    resolve_declared_table(schema, options.written_schema().unwrap_or(schema), create_table)
}

/// Whether a table, foreign table, view, sequence, index, key index or
/// composite type of `schema` already takes the name a table declaration
/// creates under the search path of `schema`.
pub(crate) fn declared_name_is_taken<DB: DatabaseLike>(
    schema: &DB,
    create_table: &CreateTable,
) -> bool {
    const ONE_RELATION: &str = "a catalog holds one relation per schema and name";
    const HELD: &str = "the catalog holds the tables it lists";
    let target = creation_target(schema, create_table);
    let case = IdentifierCase::AsWritten;
    let named = |name: &str, quoted: bool, schema_name: Option<&str>, schema_quoted: bool| {
        same_stored_target(&target, &{
            let candidate = TargetName::new(name, quoted);
            match schema_name {
                Some(schema_name) => candidate.with_schema(schema_name, schema_quoted),
                None => candidate,
            }
        })
    };
    schema.table_by_target(target.clone(), case).expect(ONE_RELATION).is_some()
        || schema.foreign_table_by_target(target.clone(), case).expect(ONE_RELATION).is_some()
        || schema.view_by_target(target.clone(), case).expect(ONE_RELATION).is_some()
        || schema.sequence_by_target(target.clone(), case).expect(ONE_RELATION).is_some()
        || schema.indexes().any(|index| {
            index.name().is_some_and(|name| {
                named(name, index.name_is_quoted(), index.schema(), index.schema_is_quoted())
            })
        })
        || schema.tables().any(|table| {
            table.unique_indices(schema).expect(HELD).any(|key| {
                key.backing_index_name(schema).expect(HELD).is_some_and(|name| {
                    named(&name, key.name_is_quoted(), key.schema(), key.schema_is_quoted())
                })
            })
        })
        || schema.user_defined_types().any(|user_type| {
            user_type.kind() == UserDefinedTypeKind::Composite
                && named(
                    user_type.name(),
                    user_type.name_is_quoted(),
                    user_type.schema(),
                    user_type.schema_is_quoted(),
                )
        })
}

/// Quotes an SQL identifier with double quotes, escaping interior quotes.
#[must_use]
pub(crate) fn quote_identifier(name: &str) -> String {
    let is_simple = match name.chars().next() {
        Some(first) => {
            (first == '_' || first.is_ascii_alphabetic())
                && name.chars().skip(1).all(|c| c == '_' || c.is_ascii_alphanumeric())
        }
        None => false,
    };

    if is_simple { name.to_string() } else { format!("\"{}\"", name.replace('"', "\"\"")) }
}

/// Creates an identifier that keeps double-quote style when formatted.
#[must_use]
pub(crate) fn quoted_ident(name: &str) -> Ident {
    if quote_identifier(name) == name { Ident::new(name) } else { Ident::with_quote('"', name) }
}

/// The name `target` spells, schema first when it has one, each part spelled
/// by [`written_ident`].
pub(crate) fn target_object_name(target: &TargetName<'_>) -> ObjectName {
    let part = |name: &str, quoted: bool| ObjectNamePart::Identifier(written_ident(name, quoted));
    ObjectName(
        target
            .schema()
            .map(|schema| part(schema, target.schema_is_quoted()))
            .into_iter()
            .chain([part(target.name(), target.name_is_quoted())])
            .collect(),
    )
}

/// The name the catalog holds `table` under, schema first when it has one.
pub(crate) fn stored_table_target<T: sql_traits::traits::TableLike>(table: &T) -> TargetName<'_> {
    let target = TargetName::new(table.table_name(), table.table_name_is_quoted());
    match table.table_schema() {
        Some(qualifier) => target.with_schema(qualifier, table.table_schema_is_quoted()),
        None => target,
    }
}

/// The name the catalog holds `table` under, spelled as a statement names it.
pub(crate) fn stored_table_name<T: sql_traits::traits::TableLike>(table: &T) -> ObjectName {
    target_object_name(&stored_table_target(table))
}

/// A column's name, quoted where the schema quotes it.
pub(crate) fn declared_column_ident<T: sql_traits::traits::ColumnLike>(column: &T) -> Ident {
    written_ident(column.column_name(), column.column_name_is_quoted())
}

/// `value` as a statement writes it, `quoted` when PostgreSQL stores it as
/// it is, delimited only where folding the bare name would change it.
pub(crate) fn written_ident(value: &str, quoted: bool) -> Ident {
    let folds_to_itself =
        value.chars().next().is_some_and(|first| first == '_' || first.is_ascii_lowercase())
            && value.chars().all(|character| {
                character == '_' || character.is_ascii_lowercase() || character.is_ascii_digit()
            });
    if quoted && !folds_to_itself { Ident::with_quote('"', value) } else { Ident::new(value) }
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::structs::ParserDB;
    use sqlparser::{
        ast::{Ident, ObjectName, ObjectNamePart, ObjectNamePartFunction},
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    use super::{
        append_suffix, last_ident, normalize_schema_qualified_object_name_for_sqlite,
        quote_identifier, quoted_ident, resolve_translation_table, sqlite_unqualified_object_name,
        validate_schema_qualified_object_name_for_sqlite,
    };
    use crate::impls::test_fixtures::empty_schema;

    fn name(parts: &[&str]) -> ObjectName {
        ObjectName(
            parts.iter().map(|p| ObjectNamePart::Identifier(Ident::new(*p))).collect::<Vec<_>>(),
        )
    }

    #[test]
    fn last_ident_and_append_suffix_work_for_identifier_names() {
        let object = name(&["public", "users"]);
        assert_eq!(last_ident(&object).map(|i| i.value.as_str()), Some("users"));

        let suffixed = append_suffix(&object, "_rls");
        assert_eq!(suffixed.to_string(), "public.users_rls");
    }

    #[test]
    fn identifier_quoting_helpers_escape_and_prefix_names() {
        assert_eq!(quote_identifier("simple_name"), "simple_name");
        assert_eq!(quote_identifier("a b"), "\"a b\"");
        assert_eq!(quote_identifier("a\"b"), "\"a\"\"b\"");

        let ident = quoted_ident("spaced ident");
        assert_eq!(ident.to_string(), "\"spaced ident\"");
        assert_eq!(quoted_ident("simple_name").to_string(), "simple_name");
    }

    #[test]
    fn sqlite_name_normalization_keeps_only_terminal_segment() {
        assert_eq!(sqlite_unqualified_object_name(&name(&["users"])).to_string(), "users");
        assert_eq!(
            sqlite_unqualified_object_name(&name(&["public", "users"])).to_string(),
            "users"
        );
        assert_eq!(
            sqlite_unqualified_object_name(&name(&["catalog", "public", "users"])).to_string(),
            "users"
        );
    }

    #[test]
    fn implicit_public_helpers_reject_non_public_and_three_part_names() {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(&PostgreSqlDialect {}, "CREATE TABLE users(id INT PRIMARY KEY);")
                .unwrap(),
            "test".to_string(),
        )
        .unwrap();

        let err =
            resolve_translation_table(&schema, &name(&["my_custom_app", "users"])).unwrap_err();
        assert!(err.to_string().contains("does not resolve in the translation schema"));

        let err =
            resolve_translation_table(&schema, &name(&["catalog", "public", "users"])).unwrap_err();
        assert!(err.to_string().contains("object names with more than two parts"));
    }

    #[test]
    fn schema_qualified_helpers_allow_resolvable_non_public_schemas_and_unqualify_output() {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(
                &PostgreSqlDialect {},
                "
                CREATE SCHEMA my_custom_app;
                CREATE TABLE my_custom_app.users(id INT PRIMARY KEY);
                ",
            )
            .unwrap(),
            "test".to_string(),
        )
        .unwrap();

        let name = name(&["my_custom_app", "users"]);
        validate_schema_qualified_object_name_for_sqlite(&schema, &name).unwrap();
        assert_eq!(
            normalize_schema_qualified_object_name_for_sqlite(&schema, &name).unwrap().to_string(),
            "users"
        );
        assert!(resolve_translation_table(&schema, &name).unwrap().is_some());
    }

    #[test]
    fn schema_qualified_helpers_reject_unresolvable_non_public_schemas() {
        let schema = ParserDB::from_statements(
            Parser::parse_sql(&PostgreSqlDialect {}, "CREATE TABLE users(id INT PRIMARY KEY);")
                .unwrap(),
            "test".to_string(),
        )
        .unwrap();

        let err = validate_schema_qualified_object_name_for_sqlite(
            &schema,
            &name(&["my_custom_app", "users"]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not resolve in the translation schema"));

        let err = normalize_schema_qualified_object_name_for_sqlite(
            &schema,
            &name(&["my_custom_app", "users"]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("does not resolve in the translation schema"));
    }

    #[test]
    fn translation_table_lookup_rejects_non_identifier_segments() {
        let schema = empty_schema();
        let function_part = ObjectNamePart::Function(ObjectNamePartFunction {
            name: Ident::new("remote"),
            args: vec![],
        });

        let err = resolve_translation_table(&schema, &ObjectName(vec![function_part.clone()]))
            .unwrap_err();
        assert!(err.to_string().contains("table segment must be an identifier"));

        let err = resolve_translation_table(
            &schema,
            &ObjectName(vec![
                function_part.clone(),
                ObjectNamePart::Identifier(Ident::new("users")),
            ]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("schema segment must be an identifier"));

        let err = resolve_translation_table(
            &schema,
            &ObjectName(vec![ObjectNamePart::Identifier(Ident::new("public")), function_part]),
        )
        .unwrap_err();
        assert!(err.to_string().contains("table segment must be an identifier"));
    }

    #[test]
    fn implicit_public_lookup_resolves_public_and_unqualified_tables() {
        let unqualified_schema = ParserDB::from_statements(
            Parser::parse_sql(&PostgreSqlDialect {}, "CREATE TABLE users(id INT PRIMARY KEY);")
                .unwrap(),
            "test".to_string(),
        )
        .unwrap();
        assert!(
            resolve_translation_table(&unqualified_schema, &name(&["users"])).unwrap().is_some()
        );
        assert!(
            resolve_translation_table(&unqualified_schema, &name(&["public", "users"]))
                .unwrap()
                .is_some()
        );

        let public_schema = ParserDB::from_statements(
            Parser::parse_sql(
                &PostgreSqlDialect {},
                "CREATE TABLE public.users(id INT PRIMARY KEY);",
            )
            .unwrap(),
            "test".to_string(),
        )
        .unwrap();
        assert!(resolve_translation_table(&public_schema, &name(&["users"])).unwrap().is_some());
        assert!(
            resolve_translation_table(&public_schema, &name(&["public", "users"]))
                .unwrap()
                .is_some()
        );
    }
}
