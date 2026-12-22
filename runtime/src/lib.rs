#![doc = include_str!("../README.md")]
#![no_std]

extern crate alloc;
// The `Arbitrary` derive names `std`, and the diesel authorizer keeps its
// last refusal behind a `std` mutex.
#[cfg(any(feature = "arbitrary", feature = "diesel"))]
extern crate std;

#[cfg(feature = "diesel")]
mod answer;
mod case_fold;
mod character;
mod helper_function;
mod jsonb;
mod regex;
pub mod statement_refusals;
pub mod write_guard;

pub use case_fold::CaseFoldFunctions;
pub use character::{CharacterError, CharacterFunctions};
pub use helper_function::HelperFunction;
pub use jsonb::JsonbFunctions;
pub use regex::RegexFunctions;
