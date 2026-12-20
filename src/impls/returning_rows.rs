//! PostgreSQL row versions in `RETURNING` lists.

use alloc::borrow::Cow;
use core::{ops::ControlFlow, ptr};

use sql_traits::{
    structs::ColumnScope,
    traits::{ColumnLike, TableLike},
    utils::walk::{walk, walk_expressions, walk_mut},
};
use sqlparser::ast::{
    Delete, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, Insert, ObjectName,
    OnConflictAction, OnInsert, Query, Select, SelectItem, SelectItemQualifiedWildcardKind,
    TableFactor, TableObject, Update, Value, Visitor, VisitorMut,
};

use super::{
    object_name::{last_ident, resolve_translation_table},
    returning_scope::delete_target,
    shared_helpers::{TranslationDirection, translate_select_item},
};
use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

#[derive(Clone, Copy)]
enum RowValue {
    Current,
    Absent,
    Unavailable,
}

pub(crate) struct ReturningRows<'a> {
    target: Option<&'a ObjectName>,
    qualifier: Option<&'a Ident>,
    bindings: Bindings<'a>,
    old: RowValue,
    new: RowValue,
}

impl<'a> ReturningRows<'a> {
    pub(crate) fn insert(insert: &'a Insert) -> Self {
        let target = match &insert.table {
            TableObject::TableName(name) => Some(name),
            _ => None,
        };
        let mut bindings = Bindings::default();
        if let Some(visible) = insert
            .table_alias
            .as_ref()
            .map(|alias| &alias.alias)
            .or_else(|| target.and_then(last_ident))
        {
            bindings.record(visible);
        }
        let updates = matches!(&insert.on, Some(OnInsert::OnConflict(conflict))
            if matches!(conflict.action, OnConflictAction::DoUpdate(_)));
        Self {
            target,
            qualifier: None,
            bindings,
            old: if updates { RowValue::Unavailable } else { RowValue::Absent },
            new: RowValue::Current,
        }
    }

    pub(crate) fn update(update: &'a Update) -> Self {
        let mut bindings = Bindings::default();
        if update.returning.is_some() {
            let _ = walk(&update.table, &mut bindings);
            let _ = walk(&update.from, &mut bindings);
        }
        let qualifier = update.from.as_ref().and_then(|_| factor_qualifier(&update.table.relation));
        Self {
            target: factor_name(&update.table.relation),
            qualifier,
            bindings,
            old: RowValue::Unavailable,
            new: RowValue::Current,
        }
    }

    pub(crate) fn delete(delete: &'a Delete) -> Self {
        let mut bindings = Bindings::default();
        if delete.returning.is_some() {
            let _ = walk(&delete.from, &mut bindings);
            let _ = walk(&delete.using, &mut bindings);
        }
        let qualifier = delete
            .using
            .as_ref()
            .and_then(|_| delete_target(&delete.from))
            .and_then(factor_qualifier);
        Self {
            target: delete_target(&delete.from).and_then(factor_name),
            qualifier,
            bindings,
            old: RowValue::Current,
            new: RowValue::Absent,
        }
    }
    pub(crate) fn translate<D: TranslationDirection<DB>, DB: sql_traits::traits::DatabaseLike>(
        &self,
        returning: Option<&[SelectItem]>,
        schema: &DB,
        options: &D::Options<'_>,
        emit: crate::warnings::WarningSink<'_>,
    ) -> Result<Option<Vec<SelectItem>>, Error> {
        if !D::IS_FORWARD {
            return returning
                .map(|items| {
                    items
                        .iter()
                        .map(|item| translate_select_item::<D, DB>(item, schema, options, emit))
                        .collect()
                })
                .transpose();
        }
        self.map(returning.map(|items| items.iter().map(Cow::Borrowed)), schema, |item| {
            translate_select_item::<D, DB>(&item, schema, options, emit)
        })
    }

    pub(crate) fn rewrite<DB: sql_traits::traits::DatabaseLike>(
        &self,
        returning: Option<Vec<SelectItem>>,
        schema: &DB,
    ) -> Result<Option<Vec<SelectItem>>, Error> {
        self.map(returning.map(|items| items.into_iter().map(Cow::Owned)), schema, |item| {
            Ok(item.into_owned())
        })
    }

    fn map<'item, DB: sql_traits::traits::DatabaseLike>(
        &self,
        returning: Option<impl ExactSizeIterator<Item = Cow<'item, SelectItem>>>,
        schema: &DB,
        mut transform: impl FnMut(Cow<'item, SelectItem>) -> Result<SelectItem, Error>,
    ) -> Result<Option<Vec<SelectItem>>, Error> {
        let Some(items) = returning else { return Ok(None) };
        let mut output = Vec::with_capacity(items.len());
        for item in items {
            if let SelectItem::QualifiedWildcard(
                SelectItemQualifiedWildcardKind::ObjectName(name),
                wildcard,
            ) = item.as_ref()
                && name.0.len() == 1
                && let Some(version) = last_ident(name).and_then(|ident| self.version(ident, &[]))
            {
                match version {
                    RowValue::Unavailable => return Err(unavailable()),
                    RowValue::Current if self.qualifier.is_none() => {
                        output.push(transform(Cow::Owned(SelectItem::Wildcard(wildcard.clone())))?);
                    }
                    RowValue::Current | RowValue::Absent => {
                        let table = self
                            .target
                            .map(|name| resolve_translation_table(schema, name))
                            .transpose()?
                            .flatten()
                            .ok_or_else(target_definition)?;
                        let visitor = Rewrite::new(self, schema);
                        for column in table.columns(schema)? {
                            let alias = Ident::with_quote('"', column.column_name());
                            let expr = if matches!(version, RowValue::Current) {
                                visitor.current_column(&alias)?
                            } else {
                                Expr::Value(Value::Null.into())
                            };
                            output.push(transform(Cow::Owned(SelectItem::ExprWithAlias {
                                expr,
                                alias,
                            }))?);
                        }
                    }
                }
                continue;
            }
            let mentions_version = walk_expressions(item.as_ref(), |expr| {
                let possible = match expr {
                    Expr::Identifier(ident) => version_index(ident).is_some(),
                    Expr::CompoundIdentifier(parts) => parts.first().is_some_and(|ident| version_index(ident).is_some()),
                    Expr::QualifiedWildcard(name, _) => last_ident(name).is_some_and(|ident| version_index(ident).is_some()),
                    Expr::Function(function) => {
                        if let FunctionArguments::List(arguments) = &function.args {
                            arguments.args.iter().any(|argument| {
                                let (FunctionArg::Unnamed(value)
                                | FunctionArg::Named { arg: value, .. }
                                | FunctionArg::ExprNamed { arg: value, .. }) = argument;
                                matches!(value, FunctionArgExpr::QualifiedWildcard(name)
                                    if last_ident(name).is_some_and(|ident| version_index(ident).is_some()))
                            })
                        } else {
                            false
                        }
                    }
                    _ => false,
                };
                if possible { ControlFlow::Break(()) } else { ControlFlow::Continue(()) }
            }).is_break();
            if !mentions_version && walk(item.as_ref(), &mut StarProbe).is_continue() {
                output.push(transform(item)?);
                continue;
            }
            let mut rewritten = item.into_owned();
            let mut visitor = Rewrite::new(self, schema);
            if let ControlFlow::Break(error) = walk_mut(&mut rewritten, &mut visitor) {
                return Err(error);
            }
            output.push(transform(Cow::Owned(rewritten))?);
        }
        Ok(Some(output))
    }

    fn version(&self, ident: &Ident, scopes: &[Bindings<'_>]) -> Option<RowValue> {
        let index = version_index(ident)?;
        if self.bindings.names[index] || scopes.iter().any(|scope| scope.names[index]) {
            return None;
        }
        Some(if index == 0 { self.old } else { self.new })
    }
}

fn factor_name(factor: &TableFactor) -> Option<&ObjectName> {
    match factor {
        TableFactor::Table { name, .. } => Some(name),
        _ => None,
    }
}

fn version_index(ident: &Ident) -> Option<usize> {
    ["old", "new"].iter().position(|name| {
        if ident.quote_style.is_some() {
            ident.value == *name
        } else {
            ident.value.eq_ignore_ascii_case(name)
        }
    })
}

fn unavailable() -> Error {
    Error::forward_refusal(
        "RETURNING old cannot be translated because SQLite's RETURNING sees only the row after the write.",
    )
}

#[derive(Default)]
struct Bindings<'a> {
    names: [bool; 2],
    depth: usize,
    target: Option<&'a Ident>,
    target_shadowed: bool,
    columns: [bool; 2],
}

impl Bindings<'_> {
    fn record(&mut self, ident: &Ident) {
        self.target_shadowed |= self.target.is_some_and(|target| {
            sql_traits::utils::identifier_resolution::identifiers_match(
                &target.value,
                target.quote_style.is_some(),
                &ident.value,
                ident.quote_style.is_some(),
            )
        });
        if let Some(index) = version_index(ident) {
            self.names[index] = true;
        }
    }
}

impl Visitor for Bindings<'_> {
    type Break = ();

    fn pre_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &Query) -> ControlFlow<()> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
        if self.depth != 0 {
            return ControlFlow::Continue(());
        }
        let alias = match factor {
            TableFactor::Table { name, alias, .. } | TableFactor::Function { name, alias, .. } => {
                if alias.is_none()
                    && let Some(ident) = last_ident(name)
                {
                    self.record(ident);
                }
                alias
            }
            TableFactor::Derived { alias, .. }
            | TableFactor::TableFunction { alias, .. }
            | TableFactor::UNNEST { alias, .. }
            | TableFactor::NestedJoin { alias, .. }
            | TableFactor::JsonTable { alias, .. } => alias,
            _ => return ControlFlow::Continue(()),
        };
        if let Some(alias) = alias {
            self.record(&alias.name);
        }
        ControlFlow::Continue(())
    }
}

struct Rewrite<'a, 'target, DB: sql_traits::traits::DatabaseLike> {
    rows: &'a ReturningRows<'target>,
    schema: &'a DB,
    scopes: Vec<Bindings<'target>>,
    local_columns: Vec<(usize, [bool; 2])>,
    query_depth: usize,
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for Rewrite<'_, '_, DB> {
    type Break = Error;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Error> {
        self.enter_query(query).map_or_else(ControlFlow::Break, |()| ControlFlow::Continue(()))
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<Error> {
        self.query_depth -= 1;
        if self.query_depth == 0 {
            self.local_columns.clear();
        }
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, select: &mut Select) -> ControlFlow<Error> {
        let mut bindings =
            Bindings { target: self.rows.target.and_then(last_ident), ..Bindings::default() };
        let _ = walk(&select.from, &mut bindings);
        bindings.columns = self
            .local_columns
            .iter()
            .find_map(|(address, columns)| {
                (*address == ptr::from_ref(select).addr()).then_some(*columns)
            })
            .unwrap_or_default();
        self.scopes.push(bindings);
        if !select.projection.iter().any(|item| starred_version(item).is_some()) {
            return ControlFlow::Continue(());
        }
        let mut projection = Vec::with_capacity(select.projection.len());
        for item in core::mem::take(&mut select.projection) {
            let Some(version) =
                starred_version(&item).and_then(|ident| self.rows.version(ident, &self.scopes))
            else {
                projection.push(item);
                continue;
            };
            if matches!(version, RowValue::Unavailable) {
                return ControlFlow::Break(unavailable());
            }
            let result = (|| {
                let table = self
                    .rows
                    .target
                    .map(|target| resolve_translation_table(self.schema, target))
                    .transpose()?
                    .flatten()
                    .ok_or_else(target_definition)?;
                for column in table.columns(self.schema)? {
                    let alias = Ident::with_quote('"', column.column_name());
                    let expr = if matches!(version, RowValue::Current) {
                        self.current_column(&alias)?
                    } else {
                        Expr::Value(Value::Null.into())
                    };
                    projection.push(SelectItem::ExprWithAlias { expr, alias });
                }
                Ok::<_, Error>(())
            })();
            if let Err(error) = result {
                return ControlFlow::Break(error);
            }
        }
        select.projection = projection;
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _: &mut Select) -> ControlFlow<Error> {
        self.scopes.pop();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Error> {
        self.rewrite_expr(expr).map_or_else(ControlFlow::Break, |()| ControlFlow::Continue(()))
    }
}

impl<DB: sql_traits::traits::DatabaseLike> Rewrite<'_, '_, DB> {
    fn enter_query(&mut self, query: &Query) -> Result<(), Error> {
        if self.query_depth == 0
            && walk_expressions(query, |expr| {
                if matches!(expr, Expr::Identifier(ident) if version_index(ident).is_some()) {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            })
            .is_break()
        {
            let scope = crate::options::query_column_scope(query, self.schema)?;
            let mut collector = LocalColumns {
                scope: &scope,
                output: &mut self.local_columns,
                references: [
                    Expr::Identifier(Ident::new("old")),
                    Expr::Identifier(Ident::new("new")),
                ],
            };
            let _ = walk(query, &mut collector);
        }
        self.query_depth += 1;
        Ok(())
    }

    fn rewrite_expr(&mut self, expr: &mut Expr) -> Result<(), Error> {
        if let Expr::Function(function) = expr
            && let FunctionArguments::List(arguments) = &mut function.args
        {
            for argument in &mut arguments.args {
                let (FunctionArg::Unnamed(value)
                | FunctionArg::Named { arg: value, .. }
                | FunctionArg::ExprNamed { arg: value, .. }) = argument;
                if let FunctionArgExpr::QualifiedWildcard(name) = value
                    && name.0.len() == 1
                    && let Some(ident) = last_ident(name)
                    && let Some(version) = self.rows.version(ident, &self.scopes)
                {
                    match version {
                        RowValue::Unavailable => return Err(unavailable()),
                        RowValue::Absent => {
                            *value = FunctionArgExpr::Expr(Expr::Value(Value::Null.into()));
                        }
                        RowValue::Current => return Err(whole_row()),
                    }
                }
            }
        }
        if let Expr::Identifier(ident) = expr
            && let Some(index) = version_index(ident)
        {
            if self.scopes.iter().any(|scope| scope.columns[index]) {
                return Ok(());
            }
            if let Some(table) = self
                .rows
                .target
                .map(|name| resolve_translation_table(self.schema, name))
                .transpose()?
                .flatten()
                && table.columns(self.schema)?.any(|column| {
                    sql_traits::utils::identifier_resolution::identifiers_match(
                        column.column_name(),
                        true,
                        &ident.value,
                        ident.quote_style.is_some(),
                    )
                })
            {
                return Ok(());
            }
        }
        let (ident, column) = match &*expr {
            Expr::CompoundIdentifier(parts) if parts.len() == 2 => (&parts[0], Some(&parts[1])),
            Expr::Identifier(ident) => (ident, None),
            Expr::QualifiedWildcard(name, _) if name.0.len() == 1 => {
                let Some(ident) = last_ident(name) else { return Ok(()) };
                (ident, None)
            }
            _ => return Ok(()),
        };
        let Some(version) = self.rows.version(ident, &self.scopes) else { return Ok(()) };
        match version {
            RowValue::Unavailable => return Err(unavailable()),
            RowValue::Absent => *expr = Expr::Value(Value::Null.into()),
            RowValue::Current => *expr = self.current_column(column.ok_or_else(whole_row)?)?,
        }
        Ok(())
    }

    fn current_column(&self, column: &Ident) -> Result<Expr, Error> {
        if self.scopes.is_empty() {
            return Ok(match self.rows.qualifier {
                Some(qualifier) => {
                    Expr::CompoundIdentifier(vec![qualifier.clone(), column.clone()])
                }
                None => Expr::Identifier(column.clone()),
            });
        }
        if self.scopes.iter().any(|scope| scope.target_shadowed) {
            return Err(Error::forward_refusal(
                "A RETURNING subquery shadows the target table's name, so SQLite cannot read the correlated row version.",
            ));
        }
        let target = self.rows.target.and_then(last_ident).ok_or_else(target_definition)?;
        Ok(Expr::CompoundIdentifier(vec![target.clone(), column.clone()]))
    }
}

fn starred_version(item: &SelectItem) -> Option<&Ident> {
    let SelectItem::QualifiedWildcard(SelectItemQualifiedWildcardKind::ObjectName(name), _) = item
    else {
        return None;
    };
    let ident = last_ident(name)?;
    (name.0.len() == 1 && version_index(ident).is_some()).then_some(ident)
}

struct StarProbe;

impl Visitor for StarProbe {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if select.projection.iter().any(|item| starred_version(item).is_some()) {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    }
}

fn factor_qualifier(factor: &TableFactor) -> Option<&Ident> {
    let TableFactor::Table { name, alias, .. } = factor else { return None };
    alias.as_ref().map(|alias| &alias.name).or_else(|| last_ident(name))
}

impl<'scope, 'target, DB: sql_traits::traits::DatabaseLike> Rewrite<'scope, 'target, DB> {
    fn new(rows: &'scope ReturningRows<'target>, schema: &'scope DB) -> Self {
        Self { rows, schema, scopes: Vec::new(), local_columns: Vec::new(), query_depth: 0 }
    }
}

struct LocalColumns<'scope, 'query, 'database, DB: sql_traits::traits::DatabaseLike> {
    scope: &'scope ColumnScope<'query, 'database, DB>,
    output: &'scope mut Vec<(usize, [bool; 2])>,
    references: [Expr; 2],
}

impl<DB: sql_traits::traits::DatabaseLike> Visitor for LocalColumns<'_, '_, '_, DB> {
    type Break = ();

    fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
        if let Some(columns) = self
            .scope
            .scope_for_select(select)
            .map(|scope| {
                self.references.each_ref().map(|reference| {
                    !matches!(scope.resolve_column_definition(reference), Ok(None))
                })
            })
            .filter(|columns| columns.iter().any(|bound| *bound))
        {
            self.output.push((ptr::from_ref(select).addr(), columns));
        }
        ControlFlow::Continue(())
    }
}

fn whole_row() -> Error {
    Error::forward_refusal(
        "RETURNING a whole row cannot be translated to a SQLite row value. Return its columns individually.",
    )
}

fn target_definition() -> Error {
    Error::forward_refusal("RETURNING a row version requires the target table definition.")
}
