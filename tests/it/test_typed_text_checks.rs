//! The `CHECK` a column stored as text carries for its PostgreSQL type.
//!
//! A `uuid` under the text representation, a date or time, and a JSON
//! document are all `TEXT` in the replica. A value written past the
//! translator, a bound parameter or a row applied directly, reaches the column
//! as it is, so the column itself admits only the text the translation
//! writes for the type.

use diesel::{prelude::*, result::DatabaseErrorKind, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::{apply_translated_ddl, jsonb_functions};

diesel::table! {
    typed (id) {
        id -> Integer,
        v -> Nullable<Text>,
    }
}

fn text_uuid_options() -> Pg2SqliteOptions {
    jsonb_functions::with_functions(Pg2SqliteOptions::default())
        .with_uuid_representation(UuidRepresentation::Text)
}

/// A replica holding `typed (id, v <data_type>)`.
fn replica(data_type: &str) -> SqliteConnection {
    replica_with(data_type, &text_uuid_options())
}

/// A replica holding `typed (id, v <data_type>)`, translated with `options`.
fn replica_with(data_type: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    apply_translated_ddl(
        &format!("CREATE TABLE typed (id INT PRIMARY KEY, v {data_type});"),
        options,
    )
}

fn write(
    connection: &mut SqliteConnection,
    id: i32,
    value: Option<&str>,
) -> diesel::QueryResult<usize> {
    diesel::insert_into(typed::table)
        .values((typed::id.eq(id), typed::v.eq(value)))
        .execute(connection)
}

/// Asserts the replica of `data_type` takes every value of `admitted` and
/// NULL, and that its `CHECK` refuses every value of `refused`.
fn assert_admits(data_type: &str, admitted: &[&str], refused: &[&str]) {
    let mut connection = replica(data_type);
    let mut id = 0;
    for value in admitted.iter().copied().map(Some).chain([None]) {
        id += 1;
        write(&mut connection, id, value)
            .unwrap_or_else(|error| panic!("{data_type} must admit {value:?}: {error}"));
    }
    for value in refused {
        id += 1;
        assert!(
            matches!(
                write(&mut connection, id, Some(value)),
                Err(diesel::result::Error::DatabaseError(DatabaseErrorKind::CheckViolation, _))
            ),
            "{data_type} must refuse {value:?} through its CHECK"
        );
    }
}

#[test]
fn a_timestamptz_holds_utc_text_with_microseconds() {
    assert_admits(
        "timestamptz",
        &[
            "2024-01-01 10:00:00.000000+00:00",
            "2024-02-29 23:59:59.999999+00:00",
            "0001-01-01 00:00:00.000000+00:00",
            "9999-12-31 23:59:59.999999+00:00",
            "infinity",
            "-infinity",
        ],
        &[
            "yesterday-ish",
            "2024-01-01T10:00:00Z",
            "2024-01-01 10:00:00+00:00",
            "2024-01-01 10:00:00.123+00:00",
            "2024-01-01 10:00:00.000000+01:00",
            "2024-01-01 10:00:00.000000 UTC",
            "2023-02-29 00:00:00.000000+00:00",
            "2024-01-01 24:00:00.000000+00:00",
            "2024-01-01 10:60:00.000000+00:00",
            "0000-01-01 00:00:00.000000+00:00",
            "Infinity",
        ],
    );
}

/// With the stored-text checks left out, every column that would carry one
/// takes text PostgreSQL refuses for its type.
#[test]
fn leaving_out_the_stored_text_checks_admits_any_text() {
    let options = text_uuid_options().with_stored_text_checks_omitted();
    for (data_type, value) in [
        ("uuid", "not a uuid"),
        ("timestamptz", "yesterday-ish"),
        ("timestamp", "2024-02-30 10:00:00"),
        ("date", "tomorrow"),
        ("time", "25:00:00"),
        ("timetz", "10:00:00+00"),
        ("json", "{not json"),
        ("jsonb", "{not json"),
    ] {
        let mut connection = replica_with(data_type, &options);
        write(&mut connection, 1, Some(value))
            .unwrap_or_else(|error| panic!("{data_type} must admit {value:?}: {error}"));
    }
}
