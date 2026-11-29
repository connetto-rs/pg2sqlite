# pg2sqlite-diesel

[![CI](https://github.com/connetto-rs/pg2sqlite/workflows/Rust%20CI/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)

Installs what [pg2sqlite-runtime](https://github.com/connetto-rs/pg2sqlite/tree/main/runtime) defines on a native or WebAssembly diesel `SqliteConnection`. `Register` adds `JsonbFunctions`, `CaseFoldFunctions`, `RegexFunctions` and `HelperFunction` to a connection. `Authorizer` reads the writes the acting role may not run from the record a translation leaves in the database, and refuses each while SQLite prepares it, before any row, as PostgreSQL does.

```rust
use diesel::{prelude::*, sql_types::{Nullable, Text}, sqlite::SqliteConnection};
use pg2sqlite_diesel::Register;
use pg2sqlite_runtime::{CaseFoldFunctions, JsonbFunctions};

#[declare_sql_function]
extern "SQL" {
    fn pg_jsonb(text: Nullable<Text>) -> Nullable<Text>;
    fn pg_lower(text: Nullable<Text>) -> Nullable<Text>;
}

let mut connection = SqliteConnection::establish(":memory:")?;
JsonbFunctions::new("pg_jsonb", "pg_jsonb_text", "pg_jsonb").register(&mut connection)?;
CaseFoldFunctions::new("pg_lower", "pg_upper").register(&mut connection)?;

let document: Option<String> =
    diesel::select(pg_jsonb(Some(r#"{"b":1.50,"a":2,"a":3}"#))).get_result(&mut connection)?;
assert_eq!(document.as_deref(), Some(r#"{"a": 3, "b": 1.50}"#));
let lowered: Option<String> = diesel::select(pg_lower(Some("ÄBC"))).get_result(&mut connection)?;
assert_eq!(lowered.as_deref(), Some("äbc"));
# Ok::<(), Box<dyn std::error::Error>>(())
```

## License

This project is licensed under the [MIT License](https://opensource.org/licenses/MIT).
