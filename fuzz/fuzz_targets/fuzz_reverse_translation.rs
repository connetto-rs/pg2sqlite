//! Fuzz target for reverse SQL translation (SQLite to PostgreSQL).
//!
//! Feeds an `Arbitrary`-derived (options, sql) pair through the
//! reverse translation pipeline to find crashes or panics. The
//! schema is a committed server catalog, assembled on first iteration via
//! `LazyLock` so each step only pays for `reverse_sql` itself. Options are
//! randomised per iteration so every `with_*` toggle gets exercised
//! through the reverse path.

#![no_main]

#[path = "../../benches/catalog/mod.rs"]
mod catalog;

use std::sync::LazyLock;

use libfuzzer_sys::fuzz_target;
use pg_diesel::PgDieselDatabase;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

static SCHEMA: LazyLock<PgDieselDatabase> =
    LazyLock::new(|| catalog::held_catalog(include_bytes!("../catalog/schema.postcard.lz4")));

#[derive(Debug, arbitrary::Arbitrary)]
struct FuzzInput {
    options: Pg2SqliteOptions,
    sql: String,
}

fuzz_target!(|input: FuzzInput| {
    if input.sql.len() > 500 {
        return;
    }
    let Ok(stmts) = Pg2Sqlite::default().reverse_sql(&input.sql, &*SCHEMA, &input.options) else {
        return;
    };
    // Contract: reverse output is presented as PostgreSQL, so every rendered
    // statement must reparse under PostgreSqlDialect without error.
    for stmt in &stmts {
        let rendered = stmt.to_string();
        if let Err(e) = Parser::parse_sql(&PostgreSqlDialect {}, &rendered) {
            panic!("reverse output is not valid PostgreSQL: {e}\nSQL: {rendered}");
        }
    }
});
