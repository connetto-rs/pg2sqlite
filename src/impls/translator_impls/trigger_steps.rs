//! An oversized trigger run as several SQLite programs.
//!
//! SQLite compiles a trigger into one program and refuses a program past
//! `SQLITE_LIMIT_VDBE_OP` opcodes. A trigger whose statements exceed
//! [`PROGRAM_SIZE`] runs them as steps, the `INSTEAD OF INSERT` triggers of one
//! view, each a program of its own. It inserts one row a step into the view, in
//! order, holding the step's number and the `OLD` and `NEW` columns the steps
//! read. The view selects those columns from the trigger's table, so they keep
//! its affinity and collation.
//!
//! A smaller trigger stays whole, since a step nests its statements one trigger
//! deeper toward `SQLITE_LIMIT_TRIGGER_DEPTH`. So do the statements that can
//! raise `RAISE(IGNORE)`, which from a step would end the step alone.

use core::{
    fmt::{self, Write},
    ops::ControlFlow,
};

use sql_traits::utils::walk::{WalkMut, walk_expressions_mut};
use sqlparser::ast::{
    BinaryOperator, CreateTrigger, Expr, Ident, ObjectName, ObjectNamePart, SelectItem, SetExpr,
    Statement, TriggerEvent, TriggerPeriod, Value,
};

use crate::impls::{
    ast_builder,
    object_name::{append_suffix, last_ident, strip_folded_suffix},
    query_builder::{from_relation, make_query, make_simple_select, plain_table_factor},
    translator_impls::definer::ignores_the_write,
};
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The most SQL text, in bytes, a program holds. The triggers measured compile
/// to at most one opcode every two bytes.
const PROGRAM_SIZE: usize = 24_000;

/// What a trigger's name takes on to name the view its steps fire on.
const SUFFIX: &str = "_pg2sqlite_steps";

/// [`SUFFIX`] for a trigger in `temp`, which may share its name with a trigger
/// in `main`.
const TEMPORARY_SUFFIX: &str = "_pg2sqlite_temp_steps";

/// The view's column holding the number of the step to run.
const STEP: &str = "step";

/// A column of the row a trigger fires on that its steps read.
struct Read {
    /// Whether it is read from `OLD` rather than `NEW`.
    old: bool,
    column: Ident,
}

impl Read {
    const fn row(&self) -> &'static str {
        if self.old { "OLD" } else { "NEW" }
    }

    /// The view's column holding it.
    fn alias(&self) -> Ident {
        let row = if self.old { "old" } else { "new" };
        Ident::with_quote('"', format!("{row}_{}", self.column.value))
    }
}

/// Reads each `OLD.<column>` and `NEW.<column>` of `node` from the row inserted
/// into the view, adding the columns to `reads`.
fn read_from_view<V: WalkMut>(node: &mut V, reads: &mut Vec<Read>) {
    let _ = walk_expressions_mut(node, |expr| {
        if let Expr::CompoundIdentifier(parts) = expr
            && let [row, column] = parts.as_slice()
            && let old = row.value.eq_ignore_ascii_case("OLD")
            && (old || row.value.eq_ignore_ascii_case("NEW"))
        {
            let position = reads
                .iter()
                .position(|read| {
                    read.old == old && read.column.value.eq_ignore_ascii_case(&column.value)
                })
                .unwrap_or_else(|| {
                    reads.push(Read { old, column: column.clone() });
                    reads.len() - 1
                });
            *expr = Expr::CompoundIdentifier(vec![Ident::new("NEW"), reads[position].alias()]);
        }
        ControlFlow::<()>::Continue(())
    });
}

/// Counts the bytes written to it.
struct Length(usize);

impl Write for Length {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        self.0 += text.len();
        Ok(())
    }
}

/// The SQL text of `statements`, in bytes.
fn size(statements: &[Statement]) -> usize {
    let mut length = Length(0);
    for statement in statements {
        // Counting never fails.
        let _ = write!(length, "{statement}");
    }
    length.0
}

fn is_temporary(name: &ObjectName) -> bool {
    name.0.len() > 1
        && name.0[0].as_ident().is_some_and(|schema| schema.value.eq_ignore_ascii_case("temp"))
}

/// The view the steps of the trigger `runner` fire on.
pub(crate) fn steps_view(runner: &ObjectName) -> ObjectName {
    append_suffix(runner, if is_temporary(runner) { TEMPORARY_SUFFIX } else { SUFFIX })
}

/// Whether `name` names a view steps fire on.
pub(crate) fn is_steps_view(name: &ObjectName) -> bool {
    last_ident(name).is_some_and(|name| {
        [SUFFIX, TEMPORARY_SUFFIX]
            .into_iter()
            .any(|suffix| strip_folded_suffix(&name.value, suffix).is_some())
    })
}

fn number(value: usize) -> Expr {
    Expr::Value(Value::Number(value.to_string(), false).into())
}

/// What a trigger runs in place of some of its statements.
enum Run {
    /// The statements themselves.
    Inline(Vec<Statement>),
    /// The step holding them.
    Step(Vec<Statement>),
}

/// `units` grouped in order into steps of at most [`PROGRAM_SIZE`], a larger
/// unit being a step alone and an empty one none.
fn grouped(units: Vec<Vec<Statement>>) -> Vec<Run> {
    let mut runs = Vec::new();
    let mut held = 0;
    for mut unit in units {
        if unit.is_empty() {
            continue;
        }
        if unit.iter().any(ignores_the_write) {
            runs.push(Run::Inline(unit));
            continue;
        }
        let added = size(&unit);
        match runs.last_mut() {
            Some(Run::Step(step)) if held + added <= PROGRAM_SIZE => {
                step.append(&mut unit);
                held += added;
            }
            _ => {
                runs.push(Run::Step(unit));
                held = added;
            }
        }
    }
    runs
}

/// The statements creating `trigger`, last, with the body `units` hold in
/// order, each unit run whole by one program.
pub(crate) fn create(mut trigger: CreateTrigger, units: Vec<Vec<Statement>>) -> Vec<Statement> {
    if units.iter().map(|unit| size(unit)).sum::<usize>() <= PROGRAM_SIZE {
        trigger.statements = Some(ast_builder::begin_end(units.into_iter().flatten().collect()));
        return vec![Statement::CreateTrigger(trigger)];
    }
    let view = steps_view(&trigger.name);
    // A trigger names the relations it writes unqualified, and SQLite looks
    // them up in the trigger's own database.
    let unqualified = ObjectName(view.0.last().cloned().into_iter().collect());
    let temporary = is_temporary(&view);
    let created = if temporary { unqualified.clone() } else { view.clone() };

    let mut reads = Vec::new();
    let mut runs = grouped(units);
    for run in &mut runs {
        if let Run::Step(statements) = run {
            read_from_view(statements, &mut reads);
        }
    }
    let targets: Vec<ObjectName> = core::iter::once(Ident::new(STEP))
        .chain(reads.iter().map(Read::alias))
        .map(|column| ObjectName(vec![ObjectNamePart::Identifier(column)]))
        .collect();
    let mut steps = Vec::new();
    let mut body = Vec::new();
    for run in runs {
        match run {
            Run::Inline(mut statements) => body.append(&mut statements),
            Run::Step(statements) => {
                let position = steps.len() + 1;
                let row = core::iter::once(number(position))
                    .chain(reads.iter().map(|read| {
                        Expr::CompoundIdentifier(vec![Ident::new(read.row()), read.column.clone()])
                    }))
                    .collect();
                body.push(ast_builder::insert(
                    unqualified.clone(),
                    targets.clone(),
                    ast_builder::values(vec![row]),
                ));
                steps.push(ast_builder::trigger(
                    append_suffix(&view, &format!("_{position}")),
                    created.clone(),
                    TriggerPeriod::InsteadOf,
                    TriggerEvent::Insert,
                    true,
                    Some(Expr::BinaryOp {
                        left: Box::new(Expr::CompoundIdentifier(vec![
                            Ident::new("NEW"),
                            Ident::new(STEP),
                        ])),
                        op: BinaryOperator::Eq,
                        right: Box::new(number(position)),
                    }),
                    statements,
                ));
            }
        }
    }
    let projection = core::iter::once((number(0), Ident::new(STEP)))
        .chain(reads.iter().map(|read| (Expr::Identifier(read.column.clone()), read.alias())))
        .map(|(expr, alias)| SelectItem::ExprWithAlias { expr, alias })
        .collect();
    let mut definition = ast_builder::create_view(
        created,
        Vec::new(),
        make_query(
            None,
            SetExpr::Select(Box::new(make_simple_select(
                projection,
                from_relation(plain_table_factor(trigger.table_name.clone())),
                None,
            ))),
        ),
    );
    if let Statement::CreateView(definition) = &mut definition {
        definition.temporary = temporary;
    }
    trigger.statements = Some(ast_builder::begin_end(body));
    let mut statements = vec![ast_builder::drop_view(view, true), definition];
    statements.append(&mut steps);
    statements.push(Statement::CreateTrigger(trigger));
    statements
}
