//! A replica `json_each` over the paired function of a setting declared as a
//! set of rows, read back as the `jsonb_to_recordset` it lowers from.
//!
//! Only the declaration types the fields, so only that source reverses, and
//! only where every read of a `json_each` column is a declared field in the
//! form the replica stores it.

use core::ops::ControlFlow;

use sql_traits::{
    structs::RowField,
    utils::{
        quote_identifier,
        walk::{WalkMut, walk, walk_mut},
    },
};
use sqlparser::ast::{
    BinaryOperator, Expr, FunctionArg, FunctionArgExpr, FunctionArguments, Ident, OrderBy,
    OrderByKind, Query, Select, SelectItem, SetExpr, TableAlias, TableAliasColumnDef, TableFactor,
    TableWithJoins, Value, ValueWithSpan, Visitor, VisitorMut,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        query_builder::{from_relation, table_function_factor},
        session_variable::{
            ReversedRowSet, call_has_no_arguments, function_name_lower, mapping_for_function,
            reverse_row_set, stored_value,
        },
        translator_impls::expr::sqlite_json_path_keys,
    },
    options::Pg2SqliteOptions,
};

/// The columns SQLite's `json_each` answers, the hidden `json` and `root`
/// included.
pub(crate) const JSON_EACH_COLUMNS: [&str; 10] =
    ["key", "value", "type", "atom", "id", "parent", "fullkey", "path", "json", "root"];

/// The rows a select walks through `json_each` over a paired set of rows.
pub(crate) struct PresentedRows<'o, DB: sql_traits::traits::DatabaseLike> {
    /// The name the row source answers to, its alias or `json_each`.
    relation: Ident,
    rows: ReversedRowSet<'o>,
    schema: &'o DB,
    options: &'o Pg2SqliteOptions,
}

/// The rows `select` walks when its one row source is `json_each` over a
/// paired function, `None` when it is not.
pub(crate) fn presented_rows<'o, DB: sql_traits::traits::DatabaseLike>(
    select: &Select,
    schema: &'o DB,
    options: &'o Pg2SqliteOptions,
) -> Option<Result<PresentedRows<'o, DB>, Error>> {
    let [
        TableWithJoins {
            relation: TableFactor::Table { name, args: Some(args), alias, .. },
            joins,
        },
    ] = select.from.as_slice()
    else {
        return None;
    };
    if !joins.is_empty()
        || function_name_lower(name) != "json_each"
        || alias.as_ref().is_some_and(|alias| !alias.columns.is_empty())
    {
        return None;
    }
    let [FunctionArg::Unnamed(FunctionArgExpr::Expr(document))] = args.args.as_slice() else {
        return None;
    };
    let (paired, empty_is_null) = paired_document(document)?;
    let mapping = mapping_for_function(&paired, options)?;
    let relation =
        alias.as_ref().map_or_else(|| Ident::new("json_each"), |alias| alias.name.clone());
    Some(reverse_row_set(mapping, empty_is_null, options).and_then(|rows| {
        let presented = PresentedRows { relation, rows, schema, options };
        if select
            .projection
            .iter()
            .any(|item| matches!(item, SelectItem::Wildcard(_) | SelectItem::QualifiedWildcard(..)))
        {
            return Err(presented.refusal("*"));
        }
        Ok(presented)
    }))
}

/// The paired function `document` calls, and whether it reads an empty
/// setting as none, written `f()` or `nullif(f(), '')`.
fn paired_document(document: &Expr) -> Option<(String, bool)> {
    let Expr::Function(call) = document else { return None };
    let name = function_name_lower(&call.name);
    if call_has_no_arguments(&call.args) {
        return Some((name, false));
    }
    if name != "nullif" {
        return None;
    }
    let [inner, Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(empty), .. })] =
        positional(&call.args)?
    else {
        return None;
    };
    let Expr::Function(paired) = inner else { return None };
    (empty.is_empty() && call_has_no_arguments(&paired.args))
        .then(|| (function_name_lower(&paired.name), true))
}

/// The arguments of a call passing two expressions positionally and nothing
/// else.
fn positional(args: &FunctionArguments) -> Option<[&Expr; 2]> {
    let FunctionArguments::List(list) = args else { return None };
    if list.duplicate_treatment.is_some() || !list.clauses.is_empty() {
        return None;
    }
    let [
        FunctionArg::Unnamed(FunctionArgExpr::Expr(first)),
        FunctionArg::Unnamed(FunctionArgExpr::Expr(second)),
    ] = list.args.as_slice()
    else {
        return None;
    };
    Some([first, second])
}

/// `query`'s ordering with each declared field read rewritten, `None` when it
/// orders nothing or its body walks no presented rows.
///
/// # Errors
///
/// Refuses what [`PresentedRows::rewrite`] refuses.
pub(crate) fn presented_order_by<DB: sql_traits::traits::DatabaseLike>(
    query: &Query,
    schema: &DB,
    options: &Pg2SqliteOptions,
) -> Result<Option<OrderBy>, Error> {
    let (Some(order_by), SetExpr::Select(select)) = (&query.order_by, query.body.as_ref()) else {
        return Ok(None);
    };
    let Some(rows) = presented_rows(select, schema, options).transpose()? else {
        return Ok(None);
    };
    let mut order_by = order_by.clone();
    if let OrderByKind::Expressions(exprs) = &mut order_by.kind {
        for order in exprs {
            rows.rewrite(&mut order.expr)?;
        }
    }
    Ok(Some(order_by))
}

impl<DB: sql_traits::traits::DatabaseLike> PresentedRows<'_, DB> {
    /// The `FROM` PostgreSQL reads the rows from.
    pub(crate) fn into_relation(self) -> Vec<TableWithJoins> {
        let columns = self
            .rows
            .fields
            .iter()
            .map(|field| {
                TableAliasColumnDef {
                    name: field_ident(field),
                    data_type: Some(field.data_type.clone()),
                }
            })
            .collect();
        let alias = TableAlias { explicit: true, name: self.relation, columns, at: None };
        from_relation(table_function_factor(
            "jsonb_to_recordset",
            vec![self.rows.document],
            Some(alias),
            false,
        ))
    }

    /// Rewrites each read of a declared field in `node` to the recordset's
    /// column.
    ///
    /// # Errors
    ///
    /// Refuses any other read of a `json_each` column, a bare name of a
    /// declared field, and a read inside a nested query.
    pub(crate) fn rewrite<N: WalkMut>(&self, node: &mut N) -> Result<(), Error> {
        match walk_mut(node, &mut Reads { rows: self, depth: 0 }) {
            ControlFlow::Continue(()) => Ok(()),
            ControlFlow::Break(error) => Err(error),
        }
    }

    /// The declared field `expr` reads in the form the replica stores it.
    fn stored_field(&self, expr: &Expr) -> Result<Option<&RowField>, Error> {
        let mut first = FirstRead { rows: self };
        let ControlFlow::Break((read, field)) = walk(expr, &mut first) else { return Ok(None) };
        let pattern = format!("the field {} of the rows of {}", field.name, self.rows.pattern);
        let stored = stored_value(&pattern, &field.data_type, read, self.schema, self.options)?;
        Ok((stored == *expr).then_some(field))
    }

    /// The declared field `expr` reads as text, written `value ->> '$.f'` or
    /// `json_extract(value, '$.f')`.
    fn text_read(&self, expr: &Expr) -> Option<&RowField> {
        let (value, path) = match expr {
            Expr::BinaryOp { left, op: BinaryOperator::LongArrow, right } => (&**left, &**right),
            Expr::Function(call)
                if function_name_lower(&call.name) == "json_extract"
                    && call.over.is_none()
                    && call.filter.is_none() =>
            {
                let [value, path] = positional(&call.args)?;
                (value, path)
            }
            _ => return None,
        };
        let Expr::Value(ValueWithSpan { value: Value::SingleQuotedString(path), .. }) = path else {
            return None;
        };
        if !self.names_value(value) {
            return None;
        }
        let [key] = sqlite_json_path_keys(path)?.try_into().ok()?;
        self.rows.fields.iter().find(|field| field.name == key)
    }

    /// Whether `expr` names the `value` column of `json_each`.
    fn names_value(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Identifier(ident) => ident.value.eq_ignore_ascii_case("value"),
            Expr::CompoundIdentifier(parts) => {
                matches!(parts.as_slice(), [relation, name]
                    if relation.value.eq_ignore_ascii_case(&self.relation.value)
                        && name.value.eq_ignore_ascii_case("value"))
            }
            _ => false,
        }
    }

    /// Whether `expr` names a `json_each` column or, bare, a declared field,
    /// which inside the recordset's select reads the recordset.
    fn reads_the_rows(&self, expr: &Expr) -> bool {
        match expr {
            Expr::Identifier(ident) => {
                JSON_EACH_COLUMNS.iter().any(|column| ident.value.eq_ignore_ascii_case(column))
                    || self
                        .rows
                        .fields
                        .iter()
                        .any(|field| ident.value.eq_ignore_ascii_case(&field.name))
            }
            Expr::CompoundIdentifier(parts) => {
                matches!(parts.as_slice(), [relation, _]
                    if relation.value.eq_ignore_ascii_case(&self.relation.value))
            }
            _ => false,
        }
    }

    fn refusal(&self, read: &str) -> Error {
        let fields =
            self.rows.fields.iter().map(|field| field.name.as_str()).collect::<Vec<_>>().join(", ");
        Error::reverse_refusal(format!(
            "{read} cannot reverse inside a select over the rows of {}, since \
             jsonb_to_recordset answers only its declared fields ({fields}), each read on the \
             replica as value ->> '$.<field>' in the form it stores the field's type.",
            self.rows.pattern
        ))
    }
}

/// The field's name as PostgreSQL matches it against an object's keys.
fn field_ident(field: &RowField) -> Ident {
    if quote_identifier(&field.name) == field.name {
        Ident::new(&field.name)
    } else {
        Ident::with_quote('"', &field.name)
    }
}

/// Finds the first text read of a declared field.
struct FirstRead<'r, 'o, DB: sql_traits::traits::DatabaseLike> {
    rows: &'r PresentedRows<'o, DB>,
}

impl<'r, DB: sql_traits::traits::DatabaseLike> Visitor for FirstRead<'r, '_, DB> {
    type Break = (Expr, &'r RowField);

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match self.rows.text_read(expr) {
            Some(field) => ControlFlow::Break((expr.clone(), field)),
            None => ControlFlow::Continue(()),
        }
    }
}

/// Rewrites declared field reads outside nested queries and refuses every
/// other read of the rows.
struct Reads<'r, 'o, DB: sql_traits::traits::DatabaseLike> {
    rows: &'r PresentedRows<'o, DB>,
    depth: usize,
}

impl<DB: sql_traits::traits::DatabaseLike> VisitorMut for Reads<'_, '_, DB> {
    type Break = Error;

    fn pre_visit_query(&mut self, _: &mut Query) -> ControlFlow<Self::Break> {
        self.depth += 1;
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _: &mut Query) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Self::Break> {
        if self.depth == 0 {
            match self.rows.stored_field(expr) {
                Ok(Some(field)) => {
                    *expr = Expr::CompoundIdentifier(vec![
                        self.rows.relation.clone(),
                        field_ident(field),
                    ]);
                    return ControlFlow::Continue(());
                }
                Ok(None) => {}
                Err(error) => return ControlFlow::Break(error),
            }
        }
        if self.rows.reads_the_rows(expr) {
            return ControlFlow::Break(self.rows.refusal(&expr.to_string()));
        }
        ControlFlow::Continue(())
    }
}
