//! Replays parity cases on databases of leased clusters.

use pg2sqlite::{
    parity::{ParityError, Probe, Replay},
    postgres::Server,
    prelude::Pg2SqliteOptions,
};
use sql_traits::parity::Case;

use super::catalogs::with_database;

/// What [`pg2sqlite::parity::replay`] answers when the schema of `case` runs
/// on an empty database of a leased cluster.
///
/// # Errors
///
/// Returns the error the replay raises.
///
/// # Panics
///
/// Panics as [`with_database`] does.
pub fn replay(
    case: &Case,
    owner: &Pg2SqliteOptions,
    probes: &[Probe<'_>],
) -> Result<Replay, ParityError> {
    with_database(|connection| {
        pg2sqlite::parity::replay(case, owner, probes, &mut Server::new(connection, ["public"]))
    })
}
