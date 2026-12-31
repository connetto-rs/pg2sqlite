# pg2sqlite

[![CI](https://github.com/connetto-rs/pg2sqlite/workflows/Rust%20CI/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions)
[![Audit](https://github.com/connetto-rs/pg2sqlite/actions/workflows/audit.yml/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions/workflows/audit.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Codecov](https://codecov.io/gh/connetto-rs/pg2sqlite/branch/main/graph/badge.svg)](https://codecov.io/gh/connetto-rs/pg2sqlite)
[![Pages](https://github.com/connetto-rs/pg2sqlite/workflows/Pages/badge.svg)](https://github.com/connetto-rs/pg2sqlite/actions/workflows/pages.yml)

A Rust library that translates PostgreSQL SQL into runnable SQLite. Every returned statement is valid SQLite, an unsupported construct is an explicit `Err`, and constructs with no SQLite meaning (`GRANT`, `COMMENT`, ...) are dropped with a warning from `translate_with_report`. Tests execute the emitted SQL against SQLite and, for the semantics that matter, against PostgreSQL 18.

Beyond types it translates row-level security and grants into views and triggers, GIN `to_tsvector` indexes into FTS5, pgvector into [sqlite-vec](https://github.com/asg017/sqlite-vec), PostGIS into [SQLiteGIS](https://github.com/connetto-rs/sqlitegis) and PL/pgSQL trigger bodies into SQLite triggers, and it translates SQLite DML back to PostgreSQL. It is `no_std + alloc`, and the [playground](https://pg2sqlite.luca.phd) runs it as WebAssembly in the browser.

The function a replica registers for each SQL helper, and `guard_refusal`, which classifies a write guard's refusal, live in [pg2sqlite-runtime](https://github.com/connetto-rs/pg2sqlite/tree/main/runtime), which pg2sqlite re-exports, so a replica uses them without compiling the translator.

## Quick start

```rust
use pg2sqlite::prelude::*;

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let pg_sql = "
        CREATE TABLE users (
            id SERIAL PRIMARY KEY,
            username TEXT NOT NULL
        );
        INSERT INTO users (username) VALUES ('alice') ON CONFLICT DO NOTHING;
    ";

    let script = Pg2Sqlite::default()
        .sql(pg_sql)?
        .translate(&Pg2SqliteOptions::default())?;

    let mut initialization = script.initialize(FreshFiles::Main)?;
    assert_eq!(
        initialization.next().expect("connection setup").to_string(),
        "PRAGMA case_sensitive_like = 1"
    );
    assert_eq!(
        initialization.next().expect("table definition").to_string(),
        "CREATE TABLE users (id INTEGER PRIMARY KEY AUTOINCREMENT NOT NULL, username TEXT NOT NULL) STRICT"
    );
    assert_eq!(
        initialization.next().expect("seed").to_string(),
        "INSERT INTO users (username) VALUES ('alice') ON CONFLICT DO NOTHING"
    );

    Ok(())
}
```

## Semantic differences

What the engines still answer differently.

- **Connection state.** The `setup` part (`foreign_keys`, `case_sensitive_like`) has to run on every connection, `Script::connect` recreates `TEMP` objects on a connection to an existing file, and every connection registers the `functions` part, table-valued functions holding the bodies of the SQL helpers the schema calls, as `Script::register_functions` does under the `diesel` feature.
- **Case and collation.** SQLite compares ASCII byte-wise and its `lower` and `upper` fold ASCII only. `lower`, `upper` and `ILIKE` use them, with a warning over anything but ASCII text or a `C`-collated text, since PostgreSQL folds other letters by the server's `LC_CTYPE`.
- **Quiet answers.** Division by zero, a bad `CAST`, integer overflow, out-of-range dates, interval overflow and arithmetic PostgreSQL refuses over an infinite date or timestamp give `NULL` or a float where PostgreSQL raises. `NUMERIC(p,s)` is the exception and fails on overflow.
- **Enums.** A column of an enum type stores its label as `TEXT`, held to the declared labels, and compares, sorts and takes `min` or `max` in declaration order. A cast of a value that is no label gives `NULL` where PostgreSQL raises. Refused are an ordered `ANY`, `ALL` or row comparison over an enum, a two-bound `enum_range`, an `ORDER BY` after a set operation or grouping set that names an enum output whose name cannot be determined or, beside an enum, an expression no output names, an enum ordering over a compound select mixing `*` with an unaliased expression other than a column reference, `ALTER TYPE ... RENAME VALUE` and `DROP TYPE ... CASCADE` while a column uses the type.
- **Domains.** A table column of a domain is a column of its base type with the domain's default, `NOT NULL` and checks. A check that fails is reported as a broken `CHECK` of the table. Refused are an array of a domain, a cast to one, a PL/pgSQL variable of one, a check that reads the clock, a check that roles writing the table evaluate differently, a `COLLATE` other than `C` or `POSIX`, and `DROP DOMAIN ... CASCADE` while a column uses the domain.
- **Stored representations.** `translation_manifest` reports how each column is stored when that differs from what PostgreSQL returns.
- **Time.** Timestamps keep milliseconds, and `timestamptz` is stored as UTC text with its calendar arithmetic in the request's zone, refused where that zone's offset changes. `infinity` and `-infinity` are stored as those words in `date`, `timestamp` and `timestamptz` columns, though one a volatile or unrecognised function returns, or one shifted by a count such a function returns, reads as `NULL` once converted. A float infinity is SQLite's REAL infinity, which prints `Inf`. Interval columns behave as in PostgreSQL, apart from the operations that are refused.
- **Bound parameters.** A parameter bound into a date, time, timestamp or text-represented `uuid` column is stored as bound, so it must be the text the translation writes, which the column's `CHECK` holds it to. That is `2024-01-01 10:00:00.000000+00:00` for `timestamptz`, `2024-01-01 10:00:00` with up to six fractional digits for `timestamp`, `2024-01-01` for `date`, `10:00:00` with up to six fractional digits for `time`, followed by a `±HH:MM` offset for `timetz`, `infinity` or `-infinity` where PostgreSQL has them, and lowercase hyphenated hexadecimal for `uuid`. A `json` or `jsonb` column holds JSON that SQLite's `json_valid` reads. `with_stored_text_checks_omitted` leaves all of these checks out, and such a replica then takes any text in these columns, `not a uuid`, `yesterday-ish` and `{not json` included, which PostgreSQL refuses once the row is uploaded.
- **Transactions.** A failing statement leaves a SQLite transaction open, so roll back yourself.
- **Procedural storage.** External SQLite `OR FAIL` or `RAISE(FAIL)` can leave internal value rows that later invocations cannot read.
- **Row locks.** `FOR UPDATE`, `FOR SHARE` and their siblings are dropped, since SQLite locks the whole database for a write. The rows still follow PostgreSQL, so a locked table needs the `UPDATE` privilege and its rows pass the `UPDATE` policies' `USING` clauses as well as the `SELECT` policies.
- **Deferred constraint triggers.** Their checks queue until a translated `COMMIT`, or until the `Script::before_commit` statements you run before your own, which a transaction may skip while the `Script::pending_checks` query answers no row, and an autocommit write that queues one fails.
- **Triggers fired by a foreign key action.** PostgreSQL runs them once the statement ran the referenced table's `AFTER` triggers for every row. The replica runs them row by row, so a statement changing several referenced rows runs them in another order, and a warning names each key where that order matters.
- **Compound `SELECT`.** SQLite types each value, so `SELECT 1 UNION SELECT '1'` returns two rows.
- **`jsonb`.** Values are stored as text. A literal is written as PostgreSQL prints it, and a cast, bound or computed value as SQLite's JSON functions print it, which keeps the order of the keys, duplicate keys and the spelling of numbers. `=`, `IS DISTINCT FROM` and `IN` compare the text `json` answers for each side, so `1.0` and `1` differ, while `UNIQUE`, `DISTINCT` and `GROUP BY` compare the stored text. `<`, `>`, `BETWEEN` and `ORDER BY` over `jsonb` are refused. `->>` and `#>>` answer a nested object or array without spaces. A warning marks each of these.
- **`json`.** A nested object or array read from a `json` value comes back without the document's whitespace, where PostgreSQL keeps the spelling it was written in.
- **Generated keys.** `SERIAL` and `IDENTITY` become `AUTOINCREMENT`, whose counter moves on a supplied value and does not move on a rollback.
- **`NULLS NOT DISTINCT`.** A companion index enforces it, so `ON CONFLICT (key) DO UPDATE` aborts on a repeated NULL key.
- **Self-referencing `RESTRICT`.** A key into its own table that stays a SQLite foreign key is checked once the outermost statement ends, as SQLite's `NO ACTION`. A statement handing a still-referenced key to another row is accepted. One declared `INITIALLY DEFERRED` keeps SQLite's check on each row, which refuses a statement removing a row with every row referencing it.
- **Foreign keys in bodies.** Translated bodies check immediate foreign keys after each statement, excluding keys left to the server. PostgreSQL also rechecks an unchanged key when a body updates other columns of a row written earlier in the same transaction, which the replica does not. A body statement writing a table without a primary key whose columns shadow all of `rowid`, `_rowid_`, and `oid` is not checked.
- **RLS and grants.** One replica serves every acting role of the deployment, and the function `with_runtime_role_function` names answers the one a connection acts as. Blind `UPDATE` and `DELETE` are held to the `SELECT` policies. Every `UPDATE` and `DELETE` tests those before its own policies, where PostgreSQL tests them after, so a `SELECT` policy that raises an error can fail a write PostgreSQL runs. A foreign key into a table or column the role cannot read is not enforced. Neither is a unique key judging an expression or a predicate over a column hidden from a role that reads others of its table. A write the role lacks a privilege for is refused before any row, a translated one at translation unless `with_rls_exemption_function` is set, and every one by the SQLite authorizer `pg2sqlite_runtime`'s `Authorizer` installs from the record the translation leaves in the database. The authorizer refuses a read of a view or a column the role may not `SELECT` the same way, except a column an `UPDATE` of a view with a `FROM` names, and it refuses a `WITH` query named like a view the role may read no column of. SQLite does not tell the authorizer which columns an `INSERT` fills, so an untranslated insert the role may make into some column is judged by the row triggers alone, and one naming a column the role may not insert succeeds when it inserts no row or an explicit `NULL`. A foreign key into rows a policy may hide from the role is not checked on the referencing side, since PostgreSQL accepts a key into a row its writer cannot read, while deleting or rekeying a referenced row still refuses or acts on the referencing rows the replica holds.

## License

This project is licensed under the [MIT License](https://opensource.org/licenses/MIT).
