//! The helpers a replica runs as table-valued functions.

use alloc::{string::String, vec::Vec};

/// A helper the replica runs as a table-valued function, as PostgreSQL calls
/// it instead of inlining its body.
///
/// A call site reads it as `name(arguments)` in a `FROM` list, binding each
/// argument to the parameter `?k` of `body` at the same position, and reads
/// its rows under `columns`. The body runs as a statement of its own, so its
/// relations open no cursor in the program of the statement calling it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperFunction<S> {
    /// The name a call site reads the function by.
    pub name: String,
    /// The parameters, which a call site passes as arguments in this order.
    pub parameters: Vec<String>,
    /// The columns of each row the function answers.
    pub columns: Vec<String>,
    /// The query answering a call, reading each argument as `?k`.
    pub body: S,
}
