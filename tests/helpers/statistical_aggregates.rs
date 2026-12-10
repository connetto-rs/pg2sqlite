//! Registers the nine PostgreSQL statistical aggregates, which SQLite lacks,
//! as window functions on a diesel connection.
//!
//! Each accumulator holds its values and answers in two passes over them, so
//! the answer is exact and `inverse` removes a value instead of undoing it.

// A group's row count crosses into `f64` to be divided by.
#![allow(clippy::cast_precision_loss)]

use core::marker::PhantomData;

use diesel::{
    QueryResult, declare_sql_function,
    sql_types::{Double, Nullable},
    sqlite::{SqliteAggregateFunction, SqliteConnection, SqliteWindowFunction},
};

#[declare_sql_function]
extern "SQL" {
    #[aggregate]
    #[window]
    fn var_pop(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn var_samp(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn variance(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn stddev_pop(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn stddev(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn stddev_samp(x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn covar_pop(y: Nullable<Double>, x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn covar_samp(y: Nullable<Double>, x: Nullable<Double>) -> Nullable<Double>;
    #[aggregate]
    #[window]
    fn corr(y: Nullable<Double>, x: Nullable<Double>) -> Nullable<Double>;
}

pub const STATISTICAL_AGGREGATES: &[&str] = &[
    "var_pop",
    "var_samp",
    "variance",
    "stddev_pop",
    "stddev",
    "stddev_samp",
    "covar_pop",
    "covar_samp",
    "corr",
];

/// Registers every name in [`STATISTICAL_AGGREGATES`] on `connection`.
///
/// # Errors
///
/// Propagates a diesel registration failure.
pub fn register_statistical_aggregates(connection: &mut SqliteConnection) -> QueryResult<()> {
    var_pop_utils::register_impl::<Samples<VarPop, f64>, _>(connection)?;
    var_samp_utils::register_impl::<Samples<VarSamp, f64>, _>(connection)?;
    variance_utils::register_impl::<Samples<VarSamp, f64>, _>(connection)?;
    stddev_pop_utils::register_impl::<Samples<StddevPop, f64>, _>(connection)?;
    stddev_utils::register_impl::<Samples<StddevSamp, f64>, _>(connection)?;
    stddev_samp_utils::register_impl::<Samples<StddevSamp, f64>, _>(connection)?;
    covar_pop_utils::register_impl::<Samples<CovarPop, (f64, f64)>, _, _>(connection)?;
    covar_samp_utils::register_impl::<Samples<CovarSamp, (f64, f64)>, _, _>(connection)?;
    corr_utils::register_impl::<Samples<Corr, (f64, f64)>, _, _>(connection)
}

/// One row's contribution, present only when every argument is non-NULL.
trait Sample: Copy + Send + core::panic::UnwindSafe + 'static {
    type Args;

    fn complete(args: Self::Args) -> Option<Self>;

    /// Bit identity, so `inverse` removes exactly the value a step put in.
    fn same(self, other: Self) -> bool;
}

impl Sample for f64 {
    type Args = Option<f64>;

    fn complete(args: Self::Args) -> Option<Self> {
        args
    }

    fn same(self, other: Self) -> bool {
        self.to_bits() == other.to_bits()
    }
}

impl Sample for (f64, f64) {
    type Args = (Option<f64>, Option<f64>);

    fn complete((y, x): Self::Args) -> Option<Self> {
        Some((y?, x?))
    }

    fn same(self, other: Self) -> bool {
        self.0.same(other.0) && self.1.same(other.1)
    }
}

trait Statistic<T>: Send + core::panic::UnwindSafe + 'static {
    fn answer(samples: &[T]) -> Option<f64>;
}

/// The held samples of one group or frame, answered by `S`.
struct Samples<S, T> {
    held: Vec<T>,
    statistic: PhantomData<S>,
}

impl<S, T> Default for Samples<S, T> {
    fn default() -> Self {
        Self { held: Vec::new(), statistic: PhantomData }
    }
}

impl<S: Statistic<T>, T: Sample> SqliteAggregateFunction<T::Args> for Samples<S, T> {
    type Output = Option<f64>;

    fn step(&mut self, args: T::Args) {
        self.held.extend(T::complete(args));
    }

    fn finalize(aggregator: Option<Self>) -> Self::Output {
        aggregator.and_then(|samples| S::answer(&samples.held))
    }
}

impl<S: Statistic<T>, T: Sample> SqliteWindowFunction<T::Args> for Samples<S, T> {
    fn value(aggregator: Option<&Self>) -> Self::Output {
        aggregator.and_then(|samples| S::answer(&samples.held))
    }

    fn inverse(&mut self, args: T::Args) {
        if let Some(sample) = T::complete(args)
            && let Some(position) = self.held.iter().position(|held| held.same(sample))
        {
            self.held.remove(position);
        }
    }
}

/// Row count and sum of squared deviations, or `None` over no rows.
fn deviations(values: &[f64]) -> Option<(f64, f64)> {
    if values.is_empty() {
        return None;
    }
    let count = values.len() as f64;
    let mean = values.iter().sum::<f64>() / count;
    Some((count, values.iter().map(|value| (value - mean) * (value - mean)).sum()))
}

struct VarPop;
struct VarSamp;
struct StddevPop;
struct StddevSamp;

impl Statistic<f64> for VarPop {
    fn answer(values: &[f64]) -> Option<f64> {
        deviations(values).map(|(count, squares)| squares / count)
    }
}

/// PostgreSQL answers NULL for a sample statistic over fewer than two rows.
impl Statistic<f64> for VarSamp {
    fn answer(values: &[f64]) -> Option<f64> {
        deviations(values)
            .filter(|(count, _)| *count >= 2.0)
            .map(|(count, squares)| squares / (count - 1.0))
    }
}

impl Statistic<f64> for StddevPop {
    fn answer(values: &[f64]) -> Option<f64> {
        VarPop::answer(values).map(f64::sqrt)
    }
}

impl Statistic<f64> for StddevSamp {
    fn answer(values: &[f64]) -> Option<f64> {
        VarSamp::answer(values).map(f64::sqrt)
    }
}

/// Row count and the two means, or `None` over no pairs.
fn means(pairs: &[(f64, f64)]) -> Option<(f64, f64, f64)> {
    if pairs.is_empty() {
        return None;
    }
    let count = pairs.len() as f64;
    let mean_y = pairs.iter().map(|(y, _)| y).sum::<f64>() / count;
    let mean_x = pairs.iter().map(|(_, x)| x).sum::<f64>() / count;
    Some((count, mean_y, mean_x))
}

/// Row count and the sum of co-deviations, or `None` over no pairs.
fn co_deviations(pairs: &[(f64, f64)]) -> Option<(f64, f64)> {
    let (count, mean_y, mean_x) = means(pairs)?;
    Some((count, pairs.iter().map(|(y, x)| (y - mean_y) * (x - mean_x)).sum()))
}

struct CovarPop;
struct CovarSamp;
struct Corr;

impl Statistic<(f64, f64)> for CovarPop {
    fn answer(pairs: &[(f64, f64)]) -> Option<f64> {
        co_deviations(pairs).map(|(count, products)| products / count)
    }
}

impl Statistic<(f64, f64)> for CovarSamp {
    fn answer(pairs: &[(f64, f64)]) -> Option<f64> {
        co_deviations(pairs)
            .filter(|(count, _)| *count >= 2.0)
            .map(|(count, products)| products / (count - 1.0))
    }
}

/// NULL when either side does not vary, as PostgreSQL answers.
impl Statistic<(f64, f64)> for Corr {
    fn answer(pairs: &[(f64, f64)]) -> Option<f64> {
        let (_, mean_y, mean_x) = means(pairs)?;
        let (_, products) = co_deviations(pairs)?;
        let spread_y = pairs.iter().map(|(y, _)| (y - mean_y) * (y - mean_y)).sum::<f64>();
        let spread_x = pairs.iter().map(|(_, x)| (x - mean_x) * (x - mean_x)).sum::<f64>();
        (spread_y != 0.0 && spread_x != 0.0).then(|| products / (spread_y * spread_x).sqrt())
    }
}
