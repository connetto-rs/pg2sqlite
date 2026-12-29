# pg2sqlite-runtime

[![CI](https://github.com/connetto-rs/pg2sqlite/workflows/Rust%20CI/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

The functions a [pg2sqlite](https://github.com/connetto-rs/pg2sqlite) replica registers on each connection, and the classifier of its write guards' refusals, without the translator. `HelperFunction` runs a translated SQL helper as a table-valued function, and pg2sqlite re-exports it. `write_guard::guard_refusal` reads the message a write guard raised and tells a refusal for the role's privileges from a refusal by a row-level security policy. `statement_refusals::Authorizer` reads the writes and reads one acting role may not run from the record a translation leaves in the database, and refuses each while SQLite prepares it, before any row, as PostgreSQL does. It is `no_std + alloc`, and with the `diesel` feature it registers on a native or WebAssembly diesel `SqliteConnection`.

```rust
use pg2sqlite_runtime::write_guard::{GuardRefusal, WriteCommand, guard_refusal, no_policy};

let message = no_policy(WriteCommand::Insert, "orders");
assert_eq!(guard_refusal(&message), Some(GuardRefusal::Policy { table: Some("orders") }));
assert_eq!(guard_refusal("UNIQUE constraint failed: orders.id"), None);
```

## License

This project is licensed under the [MIT License](https://opensource.org/licenses/MIT).
