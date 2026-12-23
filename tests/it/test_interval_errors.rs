//! Tests for INTERVAL expression rejection and error messages.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

/// INTERVAL expressions are not valid SQLite syntax; the translator must reject
/// them. SQLite uses date modifier strings like date('now', '-7 days') instead.
#[test]
fn test_interval_translation_basic_errors() {
    let sql = "
        CREATE TABLE events (
            id INTEGER PRIMARY KEY,
            event_time TEXT NOT NULL
        );
        SELECT * FROM events WHERE event_time > INTERVAL '1 day';
    ";

    let result = Pg2Sqlite::default()
        .sql(sql)
        .unwrap()
        .translate(&Pg2SqliteOptions::default())
        .map(pg2sqlite::script::Script::into_vec);
    assert!(result.is_err(), "INTERVAL expression must cause a translation error");
    let err = result.unwrap_err().to_string().to_lowercase();
    assert!(err.contains("interval"), "Error must mention INTERVAL, got: {err}");
}
