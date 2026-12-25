//! Unique keys binding some of the acting roles one layout serves.
//!
//! The replica of a role that cannot read a column holds NULL there in every
//! row the server delivers. A unique key over plain columns lets such rows
//! coexist, since SQLite keeps NULLs distinct. A key encoding its NULLs for
//! `NULLS NOT DISTINCT`, computing an expression of the column, holding a
//! generated column computed from it, or indexing only the rows a predicate
//! over the column holds would refuse the second one. Such a key takes a
//! marker column of the backing table as its last part. The marker defaults to
//! NULL in a row written while the connection acts as a role that cannot read
//! what the key judges, so the key never refuses that row, and to `0` in any
//! other row, which the key then holds apart as PostgreSQL does.
//!
//! A script serving one acting role that cannot read what the key judges needs
//! no marker, so the key ends in `NULL` itself. It refuses no row and still
//! answers an `ON CONFLICT` target, which SQLite matches to a unique key only.
//!
//! The marker stands in the `CREATE TABLE`, since SQLite adds no column with
//! such a default to a table holding rows, so the keys a later statement of
//! the batch creates decide it too. Its name spells the roles it stands for,
//! which keeps it the same column from one batch to the next.

use core::ops::ControlFlow;

use sql_traits::{
    traits::{ColumnLike, IndexLike, TableLike},
    utils::walk::{WalkMut, walk_mut},
};
use sqlparser::ast::{
    ColumnDef, ColumnOption, ColumnOptionDef, DataType, Expr, Ident, ObjectName, Query, Select,
    SelectItem, SetExpr, TableAlias, TableFactor, TableWithJoins, Value, VisitorMut,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        function_helpers::integer_literal,
        object_name::{last_ident, quoted_ident, resolve_translation_table},
        query_builder::{from_relation, make_query, make_simple_select},
        role_set::{RoleSet, role_choice},
        translator_impls::withheld::Withheld,
    },
    options::{Pg2SqliteOptions, TranslationContext},
};

/// The start of every marker column's name.
const PREFIX: &str = "pg2sqlite_unbound:";

/// The marker a unique key takes for the roles it does not bind.
#[derive(PartialEq)]
pub(crate) struct Marker {
    name: String,
    unbound: RoleSet,
}

impl Marker {
    /// The marker of a unique key over `keys` holding the rows of
    /// `predicate`, `None` when a row holding NULL in the `withheld` columns
    /// never collides. The key encodes its NULLs when `nulls_collide`.
    fn of_key<'e>(
        keys: impl Iterator<Item = &'e Expr>,
        predicate: Option<&'e Expr>,
        nulls_collide: bool,
        withheld: &Withheld,
        options: &Pg2SqliteOptions,
    ) -> Option<Self> {
        let (Some(_), Some(deployment)) =
            (options.get_runtime_role_function(), options.get_deployment())
        else {
            return None;
        };
        let unbound = unbound_roles(keys, predicate, nulls_collide, withheld)?;
        let roles: Vec<&str> =
            unbound.held().filter_map(|position| deployment.acting_roles().nth(position)).collect();
        Some(Self { name: format!("{PREFIX}{}", roles.join(",")), unbound })
    }

    /// The column's name as SQLite holds it.
    pub(crate) fn into_name(self) -> String {
        self.name
    }

    /// The column's name.
    fn ident(&self) -> Ident {
        quoted_ident(&self.name)
    }

    /// The column's declaration on the backing table.
    pub(crate) fn column(&self, options: &Pg2SqliteOptions) -> ColumnDef {
        let default = role_choice(
            &self.unbound,
            &Expr::Value(Value::Null.into()),
            integer_literal(0),
            options,
        );
        ColumnDef {
            name: self.ident(),
            data_type: DataType::Integer(None),
            options: vec![ColumnOptionDef {
                name: None,
                option: ColumnOption::Default(Expr::Nested(Box::new(default))),
            }],
        }
    }
}

/// The roles that cannot read what a unique key over `keys` holding the rows
/// of `predicate` judges, `None` when a row holding NULL in the `withheld`
/// columns never collides. The key encodes its NULLs when `nulls_collide`. A
/// generated column computed from a withheld one is no NULL in such a row.
fn unbound_roles<'e>(
    keys: impl Iterator<Item = &'e Expr>,
    predicate: Option<&'e Expr>,
    nulls_collide: bool,
    withheld: &Withheld,
) -> Option<RoleSet> {
    keys.filter(|key| {
        match key {
            Expr::Identifier(column) => nulls_collide || withheld.computes(column),
            _ => true,
        }
    })
    .chain(predicate)
    .filter_map(|judged| withheld.refused_reading(judged))
    .reduce(|unbound, refused| unbound.union(&refused))
}

/// The last part of a unique key that does not bind every acting role its
/// script serves.
pub(crate) enum UnboundPart {
    /// The marker column, under a runtime role function.
    Marker(Marker),
    /// `NULL`, for the one acting role, which the key does not bind.
    Null,
}

impl UnboundPart {
    /// The part a unique key over `keys` holding the rows of `predicate` ends
    /// in, `None` when a row holding NULL in the `withheld` columns never
    /// collides. The key encodes its NULLs when `nulls_collide`.
    pub(crate) fn of_key<'e>(
        keys: impl Iterator<Item = &'e Expr>,
        predicate: Option<&'e Expr>,
        nulls_collide: bool,
        withheld: &Withheld,
        options: &Pg2SqliteOptions,
    ) -> Option<Self> {
        if options.get_runtime_role_function().is_some() {
            return Marker::of_key(keys, predicate, nulls_collide, withheld, options)
                .map(Self::Marker);
        }
        unbound_roles(keys, predicate, nulls_collide, withheld).map(|_| Self::Null)
    }

    /// The part as the index holds it.
    pub(crate) fn expression(&self) -> Expr {
        match self {
            Self::Marker(marker) => Expr::Identifier(marker.ident()),
            Self::Null => Expr::Value(Value::Null.into()),
        }
    }

    /// The part as an `ON CONFLICT` target, a list of identifiers, names it.
    /// The parentheses keep `NULL` from being quoted as a column's name.
    pub(crate) fn target(&self) -> Ident {
        match self {
            Self::Marker(marker) => marker.ident(),
            Self::Null => Ident::new("(NULL)"),
        }
    }
}

/// The markers the backing table of `table` holds, one for each set of roles
/// a unique key of the table does not bind.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn markers<DB: sql_traits::traits::DatabaseLike>(
    table: &DB::Table,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Vec<Marker>, Error> {
    let mut markers = Vec::new();
    if options.get_runtime_role_function().is_none() {
        return Ok(markers);
    }
    let withheld = Withheld::of_table(table, schema, options)?;
    if withheld.is_empty() {
        return Ok(markers);
    }
    let mut keep = |marker: Option<Marker>| {
        if let Some(marker) = marker.filter(|marker| !markers.contains(marker)) {
            markers.push(marker);
        }
    };
    for key in table.unique_indices(schema)? {
        let columns: Vec<_> = key.keys(schema)?.collect();
        let keys = || columns.iter().map(|column| column.expression());
        keep(Marker::of_key(keys(), None, false, &withheld, options));
        if !key.nulls_distinct() {
            keep(Marker::of_key(keys(), None, true, &withheld, options));
        }
    }
    for index in table.indices(schema)?.filter(|index| index.is_unique()) {
        let columns: Vec<_> = index.keys(schema)?.collect();
        let keys = || columns.iter().map(|column| column.expression());
        keep(Marker::of_key(keys(), index.predicate(), false, &withheld, options));
        if !index.nulls_distinct() {
            keep(Marker::of_key(keys(), index.predicate(), true, &withheld, options));
        }
    }
    Ok(markers)
}

/// `node`, a translated statement or query still naming tables as declared,
/// with no wildcard over a table holding a marker, which it would return
/// beside the declared columns. A `SELECT` reads the table's declared columns
/// as a subquery.
///
/// # Errors
///
/// Propagates a lookup failure.
pub(crate) fn name_declared_columns<N, DB>(
    node: &mut N,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<(), Error>
where
    N: WalkMut,
    DB: sql_traits::traits::DatabaseLike,
{
    if options.get_runtime_role_function().is_none() {
        return Ok(());
    }
    match walk_mut(node, &mut DeclaredColumns { schema, options }) {
        ControlFlow::Continue(()) => Ok(()),
        ControlFlow::Break(error) => Err(error),
    }
}

struct DeclaredColumns<'a, 'o, DB: sql_traits::traits::DatabaseLike> {
    schema: &'a DB,
    options: &'a TranslationContext<'o, DB>,
}

fn is_wildcard(item: &SelectItem) -> bool {
    matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..))
}

impl<DB: sql_traits::traits::DatabaseLike> DeclaredColumns<'_, '_, DB> {
    /// The declared columns of the table `name` names as select items, `None`
    /// when it holds no marker.
    fn beside_markers(&self, name: &ObjectName) -> Result<Option<Vec<SelectItem>>, Error> {
        let Some(table) = resolve_translation_table(self.schema, name)? else { return Ok(None) };
        if markers(table, self.schema, self.options)?.is_empty() {
            return Ok(None);
        }
        Ok(Some(
            table
                .columns(self.schema)?
                .map(|column| {
                    SelectItem::UnnamedExpr(Expr::Identifier(quoted_ident(column.column_name())))
                })
                .collect(),
        ))
    }

    fn relations(&self, relations: &mut TableWithJoins) -> Result<(), Error> {
        self.relation(&mut relations.relation)?;
        relations.joins.iter_mut().try_for_each(|join| self.relation(&mut join.relation))
    }

    fn relation(&self, factor: &mut TableFactor) -> Result<(), Error> {
        let (name, alias) = match factor {
            TableFactor::Table { name, alias, args: None, .. } => (name, alias),
            TableFactor::NestedJoin { table_with_joins, .. } => {
                return self.relations(table_with_joins);
            }
            _ => return Ok(()),
        };
        let Some(columns) = self.beside_markers(name)? else { return Ok(()) };
        let alias = alias.take().or_else(|| {
            last_ident(name).map(|name| {
                TableAlias { explicit: true, name: name.clone(), columns: Vec::new(), at: None }
            })
        });
        let table = crate::impls::query_builder::plain_table_factor(name.clone());
        let subquery: Query = make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(columns, from_relation(table), None))),
        );
        *factor = TableFactor::Derived {
            lateral: false,
            subquery: Box::new(subquery),
            alias,
            sample: None,
        };
        Ok(())
    }
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for DeclaredColumns<'_, '_, DB> {
    type Break = Error;

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Error> {
        if select.projection.iter().any(is_wildcard) {
            for relations in &mut select.from {
                if let Err(error) = self.relations(relations) {
                    return ControlFlow::Break(error);
                }
            }
        }
        ControlFlow::Continue(())
    }
}
