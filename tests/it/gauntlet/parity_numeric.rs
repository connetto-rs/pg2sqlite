//! Parity for NUMERIC, compared through the scale the manifest publishes.
//!
//! pg2sqlite stores NUMERIC(p,s) as an INTEGER of minor units: 1.50 in a
//! NUMERIC(10,2) column is stored as 150 in SQLite. A naive comparison is
//! wrong by construction. Every assertion here reads the scale from the
//! manifest and applies it, never hard-coding a power of ten.
//!
//! Two constructs diverge and are recorded as findings rather than suppressed:
//! decimal literals with more fractional digits than the column scale, where
//! PostgreSQL rounds silently and the translator refuses; and NUMERIC division,
//! where integer division truncates toward zero and the translator refuses.
//!
//! Mutation proof: the test `numeric_assignments_convert_to_the_column` will
//! fail when a wrong minor-unit value is stored in SQLite (e.g. 251 instead of
//! 250 for 2.50 at scale 2), because `to_minor_units` converts the PG value
//! 2.50 to 250 and the equality check fails.

use diesel::{prelude::*, sqlite::SqliteConnection};
use helpers::establish_connection;
use pg2sqlite::{
    manifest::ColumnStorage,
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
};

use crate::{helpers, helpers::postgres as postgres_harness};

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

/// Convert a PostgreSQL decimal text representation to the minor-unit integer
/// at the given scale. Panics when the text has more fractional digits than
/// the scale allows, which indicates the test is using the wrong scale.
fn to_minor_units(pg_text: &str, scale: u32) -> i64 {
    let s = pg_text.trim();
    let (neg, s) = s.strip_prefix('-').map_or((false, s), |rest| (true, rest));
    let (whole, frac) = s.find('.').map_or((s, ""), |i| (&s[..i], &s[i + 1..]));
    let frac_len = u32::try_from(frac.len()).expect("fraction length fits u32");
    assert!(
        frac_len <= scale,
        "PG value {pg_text:?} has {frac_len} decimal digits but column scale is {scale}"
    );
    // scale - frac_len <= 18 (MAX_NUMERIC_PRECISION), so the conversion is
    // lossless.
    let padding_count = usize::try_from(scale - frac_len).expect("padding count fits usize");
    let digits = format!("{whole}{frac}{}", "0".repeat(padding_count));
    let n: i64 = digits.parse().unwrap_or_else(|_| panic!("cannot parse {digits:?} as i64"));
    if neg { -n } else { n }
}

/// Translate `sql` in the context of the amounts schema and return the last
/// translated statement. Panics when the translator refuses the statement.
///
/// Used only for SELECT arithmetic where the translated SQL must be run on
/// SQLite to align column scales (e.g. subtraction across scales).
fn translate_dml(base: &Pg2Sqlite, sql: &str) -> String {
    base.clone()
        .sql(sql)
        .expect("parse DML")
        .translate_to_sql(&options())
        .expect("translate DML")
        .into_vec()
        .into_iter()
        .last()
        .expect("at least one translated statement")
}

/// Fresh SQLite connection with the translated amounts schema applied.
///
/// DDL is applied via `diesel::sql_query` because CREATE TABLE is not
/// expressible in the diesel typed DSL.
fn sqlite_setup(base: &Pg2Sqlite) -> SqliteConnection {
    let ddl_stmts =
        base.clone().translate_to_sql(&options()).expect("translate amounts DDL").into_vec();
    let mut conn = establish_connection();
    for stmt in &ddl_stmts {
        // Migration DDL: sql_query is the correct form here.
        diesel::sql_query(stmt.as_str())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("SQLite DDL failed: {e}\n{stmt}"));
    }
    conn
}

/// Quotients whose operands PostgreSQL types `numeric` or `double precision`
/// while the SQLite value of a branch, or of a `NUMERIC(p,0)` column, is an
/// integer.
const QUOTIENTS: &str = "
CREATE TABLE readings (
    id    INTEGER PRIMARY KEY,
    flag  BOOLEAN NOT NULL,
    d     DOUBLE PRECISION,
    u     NUMERIC(8,0)
);
CREATE VIEW quotients AS SELECT id,
    CAST((CASE WHEN flag THEN 1.5 ELSE 1 END) / 2 AS double precision) AS mixed_case,
    CAST(3 / (CASE WHEN flag THEN 1.5 ELSE 2 END) AS double precision) AS mixed_divisor,
    CAST(greatest(1, 0.5) / 2 AS double precision) AS mixed_greatest,
    CAST(coalesce(d, 1) / 2 AS double precision) AS float_coalesce,
    CAST(u / 2 AS double precision) AS whole_numeric,
    CAST((CASE WHEN flag THEN 1.5 ELSE 1 END + 2) / 2 AS double precision) AS mixed_sum
FROM readings;
";

mod quotient_schema {
    diesel::table! {
        use diesel::sql_types::*;
        readings (id) {
            id   -> Integer,
            flag -> Bool,
            d    -> Nullable<Double>,
            u    -> Nullable<BigInt>,
        }
    }

    diesel::table! {
        use diesel::sql_types::*;
        quotients (id) {
            id             -> Integer,
            mixed_case     -> Nullable<Double>,
            mixed_divisor  -> Nullable<Double>,
            mixed_greatest -> Nullable<Double>,
            float_coalesce -> Nullable<Double>,
            whole_numeric  -> Nullable<Double>,
            mixed_sum      -> Nullable<Double>,
        }
    }
}

/// A division PostgreSQL computes in `numeric` or `double precision` answers
/// the same quotient in SQLite when a branch it selects holds an integer.
#[test]
fn numeric_typed_division_keeps_the_fraction() {
    use quotient_schema::{quotients, readings};

    let base = Pg2Sqlite::default().sql(QUOTIENTS).expect("parse quotients DDL");
    let mut pg_conn = postgres_harness::fresh_database();
    postgres_harness::apply(pg_conn.connection(), QUOTIENTS).expect("apply quotients DDL to PG");
    let mut sqlite_conn = sqlite_setup(&base);

    let rows = [
        (
            readings::id.eq(1),
            readings::flag.eq(true),
            readings::d.eq(None),
            readings::u.eq(Some(3)),
        ),
        (
            readings::id.eq(2),
            readings::flag.eq(false),
            readings::d.eq(Some(3.0)),
            readings::u.eq(Some(5)),
        ),
    ];
    diesel::insert_into(readings::table)
        .values(&rows)
        .execute(pg_conn.connection())
        .expect("PG insert");
    diesel::insert_into(readings::table)
        .values(&rows)
        .execute(&mut sqlite_conn)
        .expect("SQLite insert");

    let read = || quotients::table.order(quotients::id).select(quotients::all_columns);
    let expected: Vec<QuotientRow> = read().load(pg_conn.connection()).expect("PG read");
    let answered: Vec<QuotientRow> = read().load(&mut sqlite_conn).expect("SQLite read");
    assert_eq!(answered, expected);
}

/// A quotient row: the id and each column of `quotients`.
type QuotientRow =
    (i32, Option<f64>, Option<f64>, Option<f64>, Option<f64>, Option<f64>, Option<f64>);
/// A ledger whose columns hold a number at three scales, as an integer and as
/// text.
const LEDGER: &str = "
CREATE TABLE ledger (
    id     INTEGER PRIMARY KEY,
    price  NUMERIC(10,2),
    rate   NUMERIC(8,3),
    units  NUMERIC(8,0),
    whole  INTEGER,
    label  TEXT
);
";

mod ledger_schema {
    diesel::table! {
        use diesel::sql_types::*;
        ledger (id) {
            id    -> Integer,
            price -> Nullable<BigInt>,
            rate  -> Nullable<BigInt>,
            units -> Nullable<BigInt>,
            whole -> Nullable<BigInt>,
            label -> Nullable<Text>,
        }
    }
}

/// A value written into a column of another scale or type is converted as
/// PostgreSQL's assignment cast converts it, whether it comes from a column,
/// an integer or a scalar subquery, through `INSERT` or `UPDATE`.
#[test]
fn numeric_assignments_convert_to_the_column() {
    use ledger_schema::ledger;

    let base = Pg2Sqlite::default().sql(LEDGER).expect("parse ledger DDL");
    let manifest = base.translation_manifest(&options()).expect("manifest").tables;
    let scale = |column: &str| {
        let entry = manifest
            .iter()
            .find(|table| table.logical == "ledger")
            .and_then(|table| table.columns.iter().find(|found| found.name == column))
            .unwrap_or_else(|| panic!("{column} not in ledger manifest"));
        match entry.storage {
            ColumnStorage::MinorUnits { scale } => scale,
            _ => 0,
        }
    };
    let mut pg_conn = postgres_harness::fresh_database();
    postgres_harness::apply(pg_conn.connection(), LEDGER).expect("apply ledger DDL to PG");
    let mut sqlite_conn = sqlite_setup(&base);

    let writes = [
        "INSERT INTO ledger (id, price) VALUES (1, 2.50)",
        "INSERT INTO ledger (id, price, rate, units, whole, label) \
         SELECT 2, price, price, price, price, price FROM ledger WHERE id = 1",
        "UPDATE ledger SET rate = 1.125 WHERE id = 1",
        "UPDATE ledger SET price = rate WHERE id = 1",
        "INSERT INTO ledger (id, rate) SELECT 3, id FROM ledger WHERE id = 1",
        "INSERT INTO ledger (id, price) VALUES (4, (SELECT rate FROM ledger WHERE id = 1))",
        "INSERT INTO ledger (id, whole) \
         SELECT 5, count(*) FROM ledger WHERE price = (SELECT rate FROM ledger WHERE id = 2)",
    ];
    for write in writes {
        postgres_harness::apply(pg_conn.connection(), write).expect("PG write");
        // The translated statement is the system under test, so it runs as
        // written.
        diesel::sql_query(translate_dml(&base, write))
            .execute(&mut sqlite_conn)
            .unwrap_or_else(|error| panic!("SQLite write failed: {error}\n{write}"));
    }

    for id in 1..=5 {
        let pg_column = |pg_conn: &mut PgConnection, column: &str| {
            diesel::sql_query(format!(
                "SELECT CAST({column} AS TEXT) AS val FROM ledger WHERE id = {id}"
            ))
            .load::<NullableTextRow>(pg_conn)
            .expect("PG read")
            .into_iter()
            .next()
            .expect("a ledger row")
            .val
        };
        let expected = (
            pg_column(pg_conn.connection(), "price")
                .map(|text| to_minor_units(&text, scale("price"))),
            pg_column(pg_conn.connection(), "rate")
                .map(|text| to_minor_units(&text, scale("rate"))),
            pg_column(pg_conn.connection(), "units")
                .map(|text| to_minor_units(&text, scale("units"))),
            pg_column(pg_conn.connection(), "whole").map(|text| to_minor_units(&text, 0)),
            pg_column(pg_conn.connection(), "label"),
        );
        let stored: LedgerRow = ledger::table
            .filter(ledger::id.eq(id))
            .select((ledger::price, ledger::rate, ledger::units, ledger::whole, ledger::label))
            .get_result(&mut sqlite_conn)
            .expect("SQLite read");
        assert_eq!(stored, expected, "ledger row {id} diverges");
    }
}

/// A ledger row's price, rate, units and whole as stored, and its label.
type LedgerRow = (Option<i64>, Option<i64>, Option<i64>, Option<i64>, Option<String>);

/// A single nullable text column named `val` in a raw PostgreSQL result.
#[derive(QueryableByName)]
struct NullableTextRow {
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    val: Option<String>,
}
