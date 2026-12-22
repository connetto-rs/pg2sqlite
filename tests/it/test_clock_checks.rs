//! A `CHECK` reading the clock, which SQLite refuses inside a `CHECK`,
//! enforced by triggers that judge each write when it happens.

use core::sync::atomic::{AtomicBool, Ordering};

use diesel::{
    prelude::*,
    result::Error as DieselError,
    sql_types::{Bool, Text},
    sqlite::SqliteConnection,
};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

diesel::table! {
    stamped (id) {
        id -> Integer,
        started_at -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

#[declare_sql_function]
extern "SQL" {
    /// SQLite's `strftime`, reading `time` shifted by `modifier`.
    fn strftime(format: Text, time: Text, modifier: Text) -> Text;
    /// The function marking a statement as one applying the server's rows.
    fn write_exempt() -> Bool;
}

/// The text the replica stores a `timestamptz` as.
const TIMESTAMPTZ: &str = "%Y-%m-%d %H:%M:%f000+00:00";

/// The `timestamptz` text of the instant `shift` away from now.
fn stamp(connection: &mut SqliteConnection, shift: &str) -> String {
    diesel::select(strftime(TIMESTAMPTZ, "now", shift)).get_result(connection).expect("strftime")
}

fn insert(
    connection: &mut SqliteConnection,
    id: i32,
    started_at: Option<&str>,
) -> Result<usize, DieselError> {
    diesel::insert_into(stamped::table)
        .values((stamped::id.eq(id), stamped::started_at.eq(started_at)))
        .execute(connection)
}

/// The message SQLite reports for a refused write.
fn refusal(result: Result<usize, DieselError>) -> String {
    match result {
        Err(DieselError::DatabaseError(_, information)) => information.message().to_string(),
        other => panic!("the write must be refused, got {other:?}"),
    }
}

const TOLERANT: &str = "CREATE TABLE stamped (id INT PRIMARY KEY, started_at TIMESTAMPTZ CHECK \
                        (started_at <= now() + interval '5 minutes'), note TEXT);";

pub(super) const MIXED_CHECKS: &str = "CREATE TABLE stamped (id INT PRIMARY KEY CHECK (id > 0), \
     started_at TIMESTAMPTZ CHECK (started_at <= now()), note TEXT);";

pub(super) const UNENFORCED_CLOCK: &str = "CREATE TABLE stamped (id INT PRIMARY KEY, started_at TIMESTAMPTZ, note TEXT, \
     CONSTRAINT bounded CHECK (started_at <= now()), \
     CONSTRAINT ignored CHECK (started_at > now()) NOT ENFORCED);";

#[test]
fn an_unenforced_clock_check_emits_no_triggers_beside_an_enforced_one() {
    let output = helpers::translate_default_joined(UNENFORCED_CLOCK).expect("translate");
    assert!(!output.contains("ignored"), "{output}");
    for event in ["insert", "update"] {
        assert!(output.contains(&format!("CREATE TRIGGER stamped_bounded_{event} ")), "{output}");
    }
    let mut connection = helpers::apply_default(UNENFORCED_CLOCK).expect("apply");
    let past = stamp(&mut connection, "-1 hour");
    let future = stamp(&mut connection, "+1 hour");
    insert(&mut connection, 1, Some(&past)).expect("the unenforced check is ignored");
    assert!(refusal(insert(&mut connection, 2, Some(&future))).contains("bounded"));
    diesel::update(stamped::table.find(1))
        .set(stamped::started_at.eq(&past))
        .execute(&mut connection)
        .expect("an update also ignores the unenforced check");
}

#[test]
fn a_repeated_if_not_exists_table_with_a_clock_check_is_a_no_op() {
    let once = TOLERANT.replacen("CREATE TABLE", "CREATE TABLE IF NOT EXISTS", 1);
    let twice = format!("{once}\n{once}");
    let mut postgres = helpers::postgres::fresh_database();
    helpers::postgres::apply(postgres.connection(), &twice)
        .expect("PostgreSQL skips the second table");
    assert_eq!(
        helpers::translate_default_joined(&twice).expect("the repeated table translates"),
        helpers::translate_default_joined(&once).expect("the table translates"),
    );
    let mut connection = helpers::apply_default(&twice).expect("the replica applies");
    let ahead = stamp(&mut connection, "+1 hour");
    insert(&mut connection, 1, None).expect("the table accepts a row");
    refusal(insert(&mut connection, 2, Some(&ahead)));
}

/// Asserts that PostgreSQL skips `CREATE TABLE IF NOT EXISTS stamped` after
/// `existing` takes the name and that the translation emits nothing for it.
fn assert_if_not_exists_table_skipped_beside(existing: &str) {
    assert_if_not_exists_named_table_skipped_beside(existing, "stamped");
}

/// Asserts that PostgreSQL skips `CREATE TABLE IF NOT EXISTS` naming the
/// table `table` after `existing` takes the name and that the translation
/// emits nothing for it.
fn assert_if_not_exists_named_table_skipped_beside(existing: &str, table: &str) {
    let once = TOLERANT.replacen(
        "CREATE TABLE stamped",
        &format!("CREATE TABLE IF NOT EXISTS {table}"),
        1,
    );
    let skipped = format!("{existing}\n{once}");
    let mut postgres = helpers::postgres::fresh_database();
    helpers::postgres::apply(postgres.connection(), &skipped).expect("PostgreSQL skips the table");
    assert_eq!(
        helpers::translate_default_joined(&skipped).expect("the skipped table translates"),
        helpers::translate_default_joined(existing).expect("the existing relation translates"),
    );
}

#[test]
fn an_if_not_exists_table_named_as_a_view_is_a_no_op() {
    assert_if_not_exists_table_skipped_beside("CREATE VIEW stamped AS SELECT 1 AS id;");
}

#[test]
fn an_if_not_exists_table_named_as_a_sequence_is_a_no_op() {
    assert_if_not_exists_table_skipped_beside("CREATE SEQUENCE stamped;");
}

#[test]
fn an_if_not_exists_table_named_as_a_foreign_table_is_a_no_op() {
    assert_if_not_exists_table_skipped_beside(
        "CREATE EXTENSION IF NOT EXISTS postgres_fdw; CREATE SERVER remote FOREIGN DATA WRAPPER \
         postgres_fdw; CREATE FOREIGN TABLE stamped (id INT) SERVER remote;",
    );
}

#[test]
fn an_if_not_exists_table_named_as_a_composite_type_is_a_no_op() {
    assert_if_not_exists_table_skipped_beside("CREATE TYPE stamped AS (id INT);");
}

#[test]
fn an_if_not_exists_table_named_as_an_index_is_a_no_op() {
    assert_if_not_exists_table_skipped_beside(
        "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT); CREATE INDEX stamped ON notes (body);",
    );
}

#[test]
fn an_if_not_exists_table_named_as_an_index_in_its_schema_is_a_no_op() {
    assert_if_not_exists_named_table_skipped_beside(
        "CREATE SCHEMA app; CREATE TABLE app.notes (id INT PRIMARY KEY, body TEXT); CREATE INDEX \
         stamped ON app.notes (body);",
        "app.stamped",
    );
}

#[test]
fn an_if_not_exists_table_named_as_a_primary_key_index_is_a_no_op() {
    assert_if_not_exists_named_table_skipped_beside(
        "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT);",
        "notes_pkey",
    );
}

#[test]
fn an_if_not_exists_table_named_as_an_unnamed_unique_index_is_a_no_op() {
    assert_if_not_exists_named_table_skipped_beside(
        "CREATE TABLE notes (id INT, body TEXT UNIQUE);",
        "notes_body_key",
    );
}

#[test]
fn an_if_not_exists_table_named_as_a_named_unique_index_is_a_no_op() {
    assert_if_not_exists_named_table_skipped_beside(
        "CREATE TABLE notes (id INT, body TEXT, CONSTRAINT stamped UNIQUE (body));",
        "stamped",
    );
}

#[test]
fn a_caller_built_catalog_without_a_check_name_is_refused() {
    use std::sync::Arc;

    use pg2sqlite::{
        errors::{Error, RefusalCategory, TranslationDirection},
        prelude::Translator,
    };
    use sql_traits::{
        prelude::ParserDBDialect,
        structs::{
            ParserDB, ParserDBBuilder, TableAttribute,
            metadata::{CheckMetadata, ExpressionCalls, TableMetadata},
        },
    };
    use sqlparser::{
        ast::{Statement, TableConstraint},
        dialect::PostgreSqlDialect,
        parser::Parser,
    };

    let statement = Parser::parse_sql(
        &PostgreSqlDialect {},
        "CREATE TABLE stamped (id INT, CHECK (now() > TIMESTAMPTZ '2000-01-01 00:00:00+00'));",
    )
    .expect("parse")
    .remove(0);
    let Statement::CreateTable(table) = &statement else { panic!("CREATE TABLE") };
    let table = Arc::new(table.clone());
    let TableConstraint::Check(check) = &table.constraints[0] else { panic!("CHECK") };
    let check = Arc::new(TableAttribute::new(Arc::clone(&table), check.clone()));
    let mut metadata = TableMetadata::default();
    metadata.add_check_constraint(Arc::clone(&check));
    let catalog: ParserDB =
        ParserDBBuilder::new("catalog".to_owned(), ParserDBDialect::new(&PostgreSqlDialect {}))
            .add_table(Arc::clone(&table), metadata)
            .expect("table metadata")
            .add_check_constraint(
                check,
                CheckMetadata::new(table, Vec::new(), ExpressionCalls::default()),
            )
            .into();

    let error = statement
        .translate(&catalog, &Pg2SqliteOptions::default())
        .expect_err("an enforcing trigger needs the catalog constraint name");
    let Error::TranslationRefusal(refusal) = error else { panic!("unexpected error {error:?}") };
    assert_eq!(refusal.category(), RefusalCategory::UnrepresentableSemantics);
    assert_eq!(refusal.direction(), TranslationDirection::PostgreSqlToSqlite);
}

#[test]
fn a_plain_check_and_a_clock_check_both_enforce_their_rows() {
    let output = helpers::translate_default_joined(MIXED_CHECKS).expect("translate");
    assert!(output.contains("CHECK (id > 0)"), "{output}");
    for event in ["insert", "update"] {
        assert!(
            output.contains(&format!("CREATE TRIGGER stamped_stamped_started_at_check_{event} ")),
            "{output}"
        );
        assert!(!output.contains(&format!("stamped_stamped_id_check_{event}")));
    }
    let mut connection = helpers::apply_default(MIXED_CHECKS).expect("apply");
    let past = stamp(&mut connection, "-1 hour");
    let future = stamp(&mut connection, "+1 hour");
    insert(&mut connection, 1, Some(&past)).expect("both checks pass");
    refusal(insert(&mut connection, -1, Some(&past)));
    assert!(
        refusal(insert(&mut connection, 2, Some(&future))).contains("stamped_started_at_check")
    );
}

#[test]
fn a_clock_check_admits_a_row_stamped_now_and_null_and_refuses_one_an_hour_ahead() {
    let mut connection = helpers::apply_default(TOLERANT).expect("the translated table applies");
    let now = stamp(&mut connection, "+0 seconds");
    let ahead = stamp(&mut connection, "+1 hour");

    insert(&mut connection, 1, Some(&now)).expect("a row stamped now is admitted");
    insert(&mut connection, 2, None).expect("a NULL stamp passes, as it does in a CHECK");
    let violation = "23514: new row for relation \"stamped\" violates check constraint \
                     \"stamped_started_at_check\"";
    assert_eq!(refusal(insert(&mut connection, 3, Some(&ahead))), violation);
    assert_eq!(
        refusal(
            diesel::update(stamped::table.find(1))
                .set(stamped::started_at.eq(&ahead))
                .execute(&mut connection)
        ),
        violation
    );
}

#[test]
fn not_enforced_clock_checks_leave_enforced_checks_active() {
    let schema = "CREATE TABLE stamped (
        id INT PRIMARY KEY CHECK (id > 0),
        started_at TIMESTAMPTZ CHECK (started_at <= now()) NOT ENFORCED,
        note TEXT,
        CHECK (started_at >= now() + interval '1 day') NOT ENFORCED)";
    let mut connection = helpers::apply_default(schema).expect("the translated table applies");
    let ahead = stamp(&mut connection, "+1 hour");
    insert(&mut connection, 1, Some(&ahead)).unwrap();
    let behind = stamp(&mut connection, "-1 hour");
    diesel::update(stamped::table.find(1))
        .set(stamped::started_at.eq(&behind))
        .execute(&mut connection)
        .unwrap();
    assert_eq!(
        stamped::table
            .select(stamped::started_at)
            .first::<Option<String>>(&mut connection)
            .unwrap(),
        Some(behind)
    );
    assert!(insert(&mut connection, -1, Some(&ahead)).is_err());
}

/// Whether the statement applies the server's rows.
static EXEMPT: AtomicBool = AtomicBool::new(true);

/// PostgreSQL checks the whole row on every update, and a row the server
/// wrote, applied under the delivery function, is not judged again.
#[test]
fn a_delivered_write_lands_and_an_update_of_another_column_is_checked() {
    let options = Pg2SqliteOptions::default().with_delivery_function("write_exempt");
    let mut connection =
        helpers::apply_with_options(TOLERANT, &options).expect("the translated table applies");
    write_exempt_utils::register_nondeterministic_impl(&mut connection, || {
        EXEMPT.load(Ordering::Relaxed)
    })
    .expect("register the delivery function");
    let ahead = stamp(&mut connection, "+1 hour");

    insert(&mut connection, 1, Some(&ahead)).expect("a delivered write is not judged");
    EXEMPT.store(false, Ordering::Relaxed);
    refusal(insert(&mut connection, 2, Some(&ahead)));
    refusal(
        diesel::update(stamped::table.find(1)).set(stamped::note.eq("x")).execute(&mut connection),
    );
}

/// PostgreSQL checks every row the table holds when a check arrives, which a
/// trigger cannot.
#[test]
fn a_clock_check_added_to_an_existing_table_is_refused() {
    let error = helpers::translate_default_statements(
        "CREATE TABLE stamped (id INT PRIMARY KEY); \
         ALTER TABLE stamped ADD COLUMN started_at TIMESTAMPTZ CHECK (started_at <= now());",
    )
    .expect_err("the added check is refused");
    assert!(error.contains("reads the clock"), "{error}");
}

/// PostgreSQL reads a bare string beside `now() +` as an interval, so a
/// clock check and a view written with the bare string translate as the
/// `INTERVAL` literal does, and the check judges rows the same way.
#[test]
fn a_bare_interval_string_reads_as_the_interval_literal() {
    let written = |interval: &str| {
        format!(
            "CREATE TABLE stamped (id INT PRIMARY KEY, started_at TIMESTAMPTZ CHECK \
             (started_at <= now() + {interval}), note TEXT); \
             CREATE VIEW due AS SELECT id FROM stamped WHERE started_at <= now() + {interval};"
        )
    };
    let bare = written("'00:05:00'");
    assert_eq!(
        helpers::translate_default_joined(&bare).expect("the bare string translates"),
        helpers::translate_default_joined(&written("INTERVAL '00:05:00'")).expect("translate")
    );
    let mut connection = helpers::apply_default(&bare).expect("the translated table applies");
    let now = stamp(&mut connection, "+0 seconds");
    let ahead = stamp(&mut connection, "+1 hour");
    insert(&mut connection, 1, Some(&now)).expect("a row stamped now is admitted");
    assert!(refusal(insert(&mut connection, 2, Some(&ahead))).contains("23514"));
}
