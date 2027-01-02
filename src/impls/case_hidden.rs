//! Bare column names SQLite reads as another column than PostgreSQL, which
//! alone tells `key` from `"KEY"`.

use alloc::{collections::BTreeSet, rc::Rc};

use sql_traits::traits::{ColumnLike, DatabaseLike, TableLike};
use sqlparser::ast::{Expr, Ident};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        batch_cache::address, object_name::written_ident,
        translator_impls::trigger_slots::folded_ident,
    },
    options::TranslationContext,
};

/// `reference` qualified by the relation PostgreSQL reads it from, when it is
/// a bare column name SQLite would read as, or not tell from, a column
/// spelled in another letter case. `None` when the bare name reads alike.
///
/// # Errors
///
/// Refuses a name no qualifier reaches, and propagates a lookup failure.
pub(crate) fn qualified<DB: DatabaseLike>(
    reference: &Expr,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Option<Expr>, Error> {
    let Expr::Identifier(name) = reference else { return Ok(None) };
    if name.quote_style.is_none() && options.is_variable(&name.value) {
        return Ok(None);
    }
    let read = folded_ident(name);
    let mixed = mixed_case_columns(options.written_schema().unwrap_or(schema), options)?;
    let lowered = read.to_ascii_lowercase();
    let spellings: Vec<Ident> = mixed
        .iter()
        .chain([&lowered])
        .filter(|spelling| **spelling != read && spelling.eq_ignore_ascii_case(&read))
        .map(|spelling| Ident::with_quote('"', spelling))
        .collect();
    if spellings.is_empty() {
        return Ok(None);
    }
    let Some((level, binding)) = options.column_binding(reference) else { return Ok(None) };
    let hidden = |relation: Option<&Ident>| {
        spellings.iter().any(|spelling| {
            let other = match relation {
                Some(relation) => {
                    Expr::CompoundIdentifier(vec![relation.clone(), spelling.clone()])
                }
                None => Expr::Identifier(spelling.clone()),
            };
            options.exposes_within(&other, level)
        })
    };
    if !hidden(None) {
        return Ok(None);
    }
    binding
        .relation()
        .map(|(relation, quoted)| written_ident(relation, quoted))
        .filter(|relation| !hidden(Some(relation)))
        .map(|relation| Expr::CompoundIdentifier(vec![relation, name.clone()]))
        .filter(|qualified| {
            options.column_binding(qualified).is_some_and(|(reached, _)| reached == level)
        })
        .map(Some)
        .ok_or_else(|| {
            Error::forward_refusal(format!(
                "the column {name} stands beside one whose name differs only in case, which \
                 PostgreSQL keeps apart and SQLite does not, and no qualifier reaches it. Give \
                 its relation an alias of its own."
            ))
        })
}

/// The names of the columns of `schema`'s tables holding an ASCII capital.
///
/// # Errors
///
/// Propagates a lookup failure.
fn mixed_case_columns<DB: DatabaseLike>(
    schema: &DB,
    options: &TranslationContext<'_, DB>,
) -> Result<Rc<BTreeSet<String>>, Error> {
    let at = address(schema);
    if let Some(kept) = options.batch_cache().borrow().mixed_case_columns.get(&at) {
        return Ok(Rc::clone(kept));
    }
    let mut names = BTreeSet::new();
    for table in schema.tables() {
        for column in table.columns(schema)? {
            let name = column.column_name();
            if name.bytes().any(|byte| byte.is_ascii_uppercase()) && !names.contains(name) {
                names.insert(name.to_owned());
            }
        }
    }
    let names = Rc::new(names);
    let mut cache = options.batch_cache().borrow_mut();
    if cache.holds(at) {
        cache.mixed_case_columns.insert(at, Rc::clone(&names));
    }
    Ok(names)
}
