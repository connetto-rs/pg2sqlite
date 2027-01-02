//! The calls a node makes, each met with the context of the query around it.
//!
//! PostgreSQL selects the function a call runs by the types of its arguments,
//! and an argument may be a column of a query inside the node, which the
//! context the node stands in does not declare.

use core::ops::ControlFlow;

use sql_traits::{
    structs::{ColumnDefinitionScope, ColumnScope},
    traits::DatabaseLike,
    utils::walk::{Walk, WalkMut, walk, walk_mut},
};
use sqlparser::ast::{
    Expr, Function, Query, Select, SetExpr, TableFactor, TableFunctionArgs, Visitor, VisitorMut,
    With,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{function_helpers::relation_function, shared_helpers::with_enclosed_scope},
    options::TranslationContext,
};

/// The first answer `find` gives for a call `node` makes in an expression, a
/// call before the calls among its arguments, each with the context of the
/// query around it.
///
/// # Errors
///
/// Returns the error `find` returns, and a failure to read the relations of a
/// query in `node`.
pub(crate) fn find_call_in_scope<N: Walk, B, DB: DatabaseLike>(
    node: &N,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    find: impl FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<B>, Error>,
) -> Result<Option<B>, Error> {
    find_call(node, false, schema, options, find)
}

/// [`find_call_in_scope`], where `find` is also given the calls a `FROM` item
/// makes.
///
/// # Errors
///
/// Fails as [`find_call_in_scope`] does.
pub(crate) fn find_any_call_in_scope<N: Walk, B, DB: DatabaseLike>(
    node: &N,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    find: impl FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<B>, Error>,
) -> Result<Option<B>, Error> {
    find_call(node, true, schema, options, find)
}

fn find_call<N: Walk, B, DB: DatabaseLike>(
    node: &N,
    in_from: bool,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    mut find: impl FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<B>, Error>,
) -> Result<Option<B>, Error> {
    match walk(node, &mut Outermost { depth: 0, in_from, schema, options, answer: &mut find }) {
        ControlFlow::Break(found) => found.map(Some),
        ControlFlow::Continue(()) => Ok(None),
    }
}

/// Writes each call `node` makes as the expression `rewrite` answers for it,
/// `None` leaving it as written, the calls among the arguments of a call
/// before it, each with the context of the query around it.
///
/// # Errors
///
/// Returns the error `rewrite` returns, and a failure to read the relations of
/// a query in `node`.
pub(crate) fn rewrite_calls_in_scope<N: WalkMut, DB: DatabaseLike>(
    node: &mut N,
    schema: &DB,
    options: &TranslationContext<'_, DB>,
    mut rewrite: impl FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<Expr>, Error>,
) -> Result<(), Error> {
    match walk_mut(
        node,
        &mut Outermost { depth: 0, in_from: false, schema, options, answer: &mut rewrite },
    ) {
        ControlFlow::Break(error) => Err(error),
        ControlFlow::Continue(()) => Ok(()),
    }
}

/// What a query or a `SELECT` of a node adds to the context of its calls.
struct Level<'g, DB: DatabaseLike> {
    /// The columns its expressions read, `None` where it declares none of its
    /// own.
    scope: Option<ColumnDefinitionScope<'g, 'g, 'g, DB>>,
    with: Option<With>,
}

/// The levels of one query in the order a walk enters them, and the ones a
/// walk over the query or a copy of it stands in.
struct Levels<'g, DB: DatabaseLike> {
    recorded: Vec<Level<'g, DB>>,
    entered: usize,
    open: Vec<usize>,
}

impl<'g, DB: DatabaseLike> Levels<'g, DB> {
    /// The levels of `query`, which `graph` records the scopes of.
    fn of(graph: &'g ColumnScope<'g, 'g, DB>, query: &Query) -> Self {
        struct Recorder<'g, DB: DatabaseLike> {
            graph: &'g ColumnScope<'g, 'g, DB>,
            levels: Vec<Level<'g, DB>>,
        }
        impl<DB: DatabaseLike> Visitor for Recorder<'_, DB> {
            type Break = ();

            fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<()> {
                // An `ORDER BY` of a lone `SELECT` reads the columns it does.
                let scope = match query.body.as_ref() {
                    SetExpr::Select(select) => self.graph.scope_for_select(select),
                    _ => None,
                };
                self.levels.push(Level { scope, with: query.with.clone() });
                ControlFlow::Continue(())
            }

            fn pre_visit_select(&mut self, select: &Select) -> ControlFlow<()> {
                self.levels.push(Level { scope: self.graph.scope_for_select(select), with: None });
                ControlFlow::Continue(())
            }
        }
        let mut recorder = Recorder { graph, levels: Vec::new() };
        let _: ControlFlow<()> = walk(query, &mut recorder);
        Self { recorded: recorder.levels, entered: 0, open: Vec::new() }
    }

    fn enter(&mut self) {
        self.open.push(self.entered);
        self.entered += 1;
    }

    fn leave(&mut self) {
        self.open.pop();
    }

    /// Runs `answer` with the context of the levels the walk stands in, the
    /// query standing in `options`.
    fn within<R>(
        &self,
        options: &TranslationContext<'_, DB>,
        mut answer: impl FnMut(&TranslationContext<'_, DB>) -> R,
    ) -> R {
        let open = || self.open.iter().map(|level| &self.recorded[*level]);
        let clauses: Vec<&With> = open().filter_map(|level| level.with.as_ref()).collect();
        // A scope resolves the references to the ones around it.
        let scope = open().rev().find_map(|level| level.scope);
        within_clauses(options, &clauses, &mut |options| {
            match scope {
                Some(scope) => answer(&options.with_definition_scope(scope)),
                None => answer(options),
            }
        })
    }
}

/// Runs `answer` with `options` enclosed in each of `clauses`, outermost
/// first.
fn within_clauses<R, DB: DatabaseLike>(
    options: &TranslationContext<'_, DB>,
    clauses: &[&With],
    answer: &mut dyn FnMut(&TranslationContext<'_, DB>) -> R,
) -> R {
    match clauses.split_first() {
        Some((outermost, inner)) => {
            within_clauses(&options.enclosed_in_cte_clause(outermost), inner, answer)
        }
        None => answer(options),
    }
}

/// Whether `query` makes a call in an expression, or in a `FROM` item where
/// `in_from` says so.
fn makes_call(query: &Query, in_from: bool) -> bool {
    struct Calls {
        in_from: bool,
    }
    impl Visitor for Calls {
        type Break = ();

        fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<()> {
            match expr {
                Expr::Function(_) => ControlFlow::Break(()),
                _ => ControlFlow::Continue(()),
            }
        }

        fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<()> {
            if self.in_from && from_call(factor).is_some() {
                return ControlFlow::Break(());
            }
            ControlFlow::Continue(())
        }
    }
    walk(query, &mut Calls { in_from }).is_break()
}

/// The call a `FROM` item makes.
fn from_call(factor: &TableFactor) -> Option<Function> {
    match factor {
        TableFactor::Table { name, args: Some(TableFunctionArgs { args, .. }), .. }
        | TableFactor::Function { name, args, .. } => Some(relation_function(name, args)),
        _ => None,
    }
}

/// Meets the calls of a node outside its queries, and hands each outermost
/// query to [`InQuery`].
struct Outermost<'o, 'c, DB: DatabaseLike, F> {
    depth: usize,
    /// Whether the calls of a `FROM` item are met too.
    in_from: bool,
    schema: &'o DB,
    options: &'o TranslationContext<'c, DB>,
    answer: &'o mut F,
}

impl<DB: DatabaseLike, F> Outermost<'_, '_, DB, F> {
    /// Whether the walk enters an outermost query, one making a call.
    fn enters(&mut self, query: &Query) -> bool {
        self.depth += 1;
        self.depth == 1 && makes_call(query, self.in_from)
    }
}

impl<B, DB, F> Visitor for Outermost<'_, '_, DB, F>
where
    DB: DatabaseLike,
    F: FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<B>, Error>,
{
    type Break = Result<B, Error>;

    fn pre_visit_query(&mut self, query: &Query) -> ControlFlow<Self::Break> {
        if !self.enters(query) {
            return ControlFlow::Continue(());
        }
        let (in_from, options, answer) = (self.in_from, self.options, &mut *self.answer);
        with_enclosed_scope(query, self.schema, options, |graph, query| {
            Ok(walk(
                query,
                &mut InQuery { levels: Levels::of(graph, query), in_from, options, answer },
            ))
        })
        .unwrap_or_else(|error| ControlFlow::Break(Err(error)))
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        match expr {
            Expr::Function(call) if self.depth == 0 => found((self.answer)(call, self.options)),
            _ => ControlFlow::Continue(()),
        }
    }
}

impl<DB, F> VisitorMut for Outermost<'_, '_, DB, F>
where
    DB: DatabaseLike,
    F: FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<Expr>, Error>,
{
    type Break = Error;

    fn pre_visit_query(&mut self, query: &mut Query) -> ControlFlow<Error> {
        if !self.enters(query) {
            return ControlFlow::Continue(());
        }
        let (options, answer) = (self.options, &mut *self.answer);
        let written = query.clone();
        with_enclosed_scope(&written, self.schema, options, |graph, written| {
            Ok(walk_mut(
                query,
                &mut InQuery {
                    levels: Levels::of(graph, written),
                    in_from: false,
                    options,
                    answer,
                },
            ))
        })
        .unwrap_or_else(ControlFlow::Break)
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Error> {
        self.depth -= 1;
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Error> {
        match expr {
            Expr::Function(call) if self.depth == 0 => {
                let answered = (self.answer)(call, self.options);
                replaced(expr, answered)
            }
            _ => ControlFlow::Continue(()),
        }
    }
}

/// Meets the calls of one query, each in the context of its level.
struct InQuery<'g, 'o, 'c, DB: DatabaseLike, F> {
    levels: Levels<'g, DB>,
    in_from: bool,
    options: &'o TranslationContext<'c, DB>,
    answer: &'o mut F,
}

impl<B, DB, F> Visitor for InQuery<'_, '_, '_, DB, F>
where
    DB: DatabaseLike,
    F: FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<B>, Error>,
{
    type Break = Result<B, Error>;

    fn pre_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
        self.levels.enter();
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &Query) -> ControlFlow<Self::Break> {
        self.levels.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, _select: &Select) -> ControlFlow<Self::Break> {
        self.levels.enter();
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _select: &Select) -> ControlFlow<Self::Break> {
        self.levels.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_expr(&mut self, expr: &Expr) -> ControlFlow<Self::Break> {
        let Expr::Function(call) = expr else { return ControlFlow::Continue(()) };
        found(self.levels.within(self.options, |options| (self.answer)(call, options)))
    }

    fn pre_visit_table_factor(&mut self, factor: &TableFactor) -> ControlFlow<Self::Break> {
        let Some(call) = self.in_from.then(|| from_call(factor)).flatten() else {
            return ControlFlow::Continue(());
        };
        found(self.levels.within(self.options, |options| (self.answer)(&call, options)))
    }
}

impl<DB, F> VisitorMut for InQuery<'_, '_, '_, DB, F>
where
    DB: DatabaseLike,
    F: FnMut(&Function, &TranslationContext<'_, DB>) -> Result<Option<Expr>, Error>,
{
    type Break = Error;

    fn pre_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Error> {
        self.levels.enter();
        ControlFlow::Continue(())
    }

    fn post_visit_query(&mut self, _query: &mut Query) -> ControlFlow<Error> {
        self.levels.leave();
        ControlFlow::Continue(())
    }

    fn pre_visit_select(&mut self, _select: &mut Select) -> ControlFlow<Error> {
        self.levels.enter();
        ControlFlow::Continue(())
    }

    fn post_visit_select(&mut self, _select: &mut Select) -> ControlFlow<Error> {
        self.levels.leave();
        ControlFlow::Continue(())
    }

    fn post_visit_expr(&mut self, expr: &mut Expr) -> ControlFlow<Error> {
        let Expr::Function(call) = expr else { return ControlFlow::Continue(()) };
        let answered = self.levels.within(self.options, |options| (self.answer)(call, options));
        replaced(expr, answered)
    }
}

/// Stops the walk at an answer or an error.
fn found<B>(answered: Result<Option<B>, Error>) -> ControlFlow<Result<B, Error>> {
    answered.transpose().map_or(ControlFlow::Continue(()), ControlFlow::Break)
}

/// Writes `expr` as the expression `answered` holds.
fn replaced(expr: &mut Expr, answered: Result<Option<Expr>, Error>) -> ControlFlow<Error> {
    match answered {
        Ok(Some(rewritten)) => *expr = rewritten,
        Ok(None) => {}
        Err(error) => return ControlFlow::Break(error),
    }
    ControlFlow::Continue(())
}
