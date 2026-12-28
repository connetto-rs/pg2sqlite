#![doc = include_str!("../README.md")]
#![no_std]

extern crate alloc;
// The diesel authorizer keeps its last refusal behind a `std` mutex.
#[cfg(feature = "diesel")]
extern crate std;

mod helper_function;
pub mod statement_refusals;
pub mod write_guard;

pub use helper_function::HelperFunction;
