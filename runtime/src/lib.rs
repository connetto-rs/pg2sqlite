#![doc = include_str!("../README.md")]
#![no_std]

extern crate alloc;
// The `Arbitrary` derive names `std`, the diesel authorizer keeps its last
// refusal behind a `std` mutex, and a managed connection locks its clocks
// behind one.
#[cfg(any(feature = "arbitrary", feature = "diesel"))]
extern crate std;

mod case_fold;
mod clock;
mod group;
mod helper_function;
mod jsonb;
#[cfg(feature = "managed")]
mod managed;
pub mod statement_refusals;
mod temporal;
#[cfg(feature = "managed")]
mod transaction;
mod typmod;
pub mod write_guard;

pub use case_fold::CaseFoldFunctions;
#[cfg(feature = "clock")]
pub use clock::JiffUtcProvider;
pub use clock::{
    CLOCK_TIMESTAMP, ClockError, STATEMENT_TIMESTAMP, TRANSACTION_TIMESTAMP, UtcInstant,
    UtcProvider,
};
#[cfg(feature = "managed")]
pub use diesel_dynamic_schema::dynamic_value::{DynamicRow, SqliteAnyValue};
pub use group::{BeginMode, ExecutionGroup, TransactionControl};
pub use helper_function::HelperFunction;
pub use jsonb::JsonbFunctions;
#[cfg(feature = "managed")]
pub use managed::{
    ExecutionError, Guard, ManagedConnection, ManagedRows, Nested, Outermost,
    READER_ERROR_PREFIX, Registration, Savepoint, StatementError, Transaction,
};
pub use temporal::{
    TemporalArgument, TemporalError, TemporalFunction, TemporalFunctions, TemporalKind,
    TemporalValue, extract_scale,
};
