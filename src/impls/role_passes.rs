//! Holds the acting roles of a deployment to one translation, for a replica
//! whose role a function answers on each connection.

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// The one answer `answers` holds for every role, `lines` naming what an
/// answer holds in order.
///
/// # Errors
///
/// Returns the first error `answers` holds, and refuses two roles whose
/// answers differ, naming the first line they differ on.
///
/// # Panics
///
/// Panics when `answers` is empty, since a deployment always declares an
/// acting role.
pub(crate) fn agreeing<T: PartialEq>(
    answers: &mut dyn Iterator<Item = (&str, Result<T, Error>)>,
    lines: impl Fn(&T) -> Vec<String>,
) -> Result<T, Error> {
    let (first, answer) = answers.next().expect("a deployment declares an acting role");
    let answer = answer?;
    for (role, other) in answers {
        let other = other?;
        if other != answer {
            let end = || core::iter::once(String::new());
            let (left, right) = lines(&answer)
                .into_iter()
                .chain(end())
                .zip(lines(&other).into_iter().chain(end()))
                .find(|(left, right)| left != right)
                .unwrap_or_default();
            return Err(Error::forward_refusal(format!(
                "The acting roles '{first}' and '{role}' translate differently, `{left}` against \
                 `{right}`, and one translation serving every acting role holds them to the \
                 same. Translate for each role with translate_with_manifest_as(...)."
            )));
        }
    }
    Ok(answer)
}
