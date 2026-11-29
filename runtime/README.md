# pg2sqlite-runtime

[![CI](https://github.com/connetto-rs/pg2sqlite/workflows/Rust%20CI/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

The SQLite functions and collation a [pg2sqlite](https://github.com/connetto-rs/pg2sqlite) replica registers on each connection, and the classifier of its write guards' refusals, without the translator. `JsonbFunctions` canonicalises, extracts and orders `jsonb` text as PostgreSQL does, `CaseFoldFunctions` folds case as PostgreSQL's `lower` and `upper` do under a glibc UTF-8 `LC_CTYPE`, `RegexFunctions` answers `~` with a constant pattern as PostgreSQL does without flags, and `HelperFunction` names a translated SQL helper a connection runs as a table-valued function. pg2sqlite re-exports all four, so the names a translation emits and the names a connection registers are one value. `write_guard::guard_refusal` reads the message a write guard raised and tells a refusal for the role's privileges from a refusal by a row-level security policy. `statement_refusals::StatementRefusals` holds the writes the acting role may not run, which a translation records in the database. It is `no_std + alloc` and names no database driver. [pg2sqlite-diesel](https://github.com/connetto-rs/pg2sqlite/tree/main/diesel) registers the functions and refuses those writes on a native or WebAssembly diesel `SqliteConnection`.

```rust
use core::cmp::Ordering;

use pg2sqlite_runtime::{CaseFoldFunctions, JsonbFunctions};

assert_eq!(
    JsonbFunctions::canonical_text(r#"{"b":1.50,"a":2,"a":3}"#).as_deref(),
    Ok(r#"{"a": 3, "b": 1.50}"#),
);
assert_eq!(JsonbFunctions::compare("1.0", "1"), Ordering::Equal);
assert_eq!(CaseFoldFunctions::lowercase("ÄBC"), "äbc");
```

## License

This project is licensed under the [MIT License](https://opensource.org/licenses/MIT).
