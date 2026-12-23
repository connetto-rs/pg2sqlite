//! ISO week numbering for `date_part('week', ...)` and `EXTRACT(WEEK ...)`.
//!
//! PostgreSQL numbers weeks by ISO 8601, Monday based, with week 1 holding the
//! first Thursday. SQLite's `%W` is Sunday based and disagrees at every year
//! boundary. Its `%V` is the ISO one, available since 3.30.0 and well under the
//! 3.47.0 floor.
//!
//! Measured on PostgreSQL 16 and SQLite 3.51.1:
//!
//! | date | `%W` | `%V` = PostgreSQL week | `%G` = ISOYEAR | `%u` = ISODOW |
//! |---|---|---|---|---|
//! | 2023-01-01 | 0 | 52 | 2022 | 7 |
//! | 2021-01-01 | 0 | 53 | 2020 | 5 |
//! | 2024-12-30 | 53 | 1 | 2025 | 1 |
//! | 2020-12-31 | 52 | 53 | 2020 | 4 |
//! | 2024-03-15 | 11 | 11 | 2024 | 5 |

use crate::helpers::run_translated as run_translated_helper;

/// The three dates the item names, plus one more year boundary and one ordinary
/// date. The first four are where ISO and calendar weeks disagree.
const DATES: [&str; 5] = ["2023-01-01", "2021-01-01", "2024-12-30", "2020-12-31", "2024-03-15"];

fn evaluate(expression: &str) -> Vec<Option<String>> {
    let rows = DATES
        .iter()
        .enumerate()
        .map(|(index, date)| format!("({}, '{date}')", index + 1))
        .collect::<Vec<_>>()
        .join(", ");
    run_translated_helper::run_translated_utc_parserdb(&format!(
        "CREATE TABLE t (id INT PRIMARY KEY, d TEXT);
             INSERT INTO t VALUES {rows};
             SELECT {expression} FROM t ORDER BY id;"
    ))
}

fn expected(values: [&str; 5]) -> Vec<Option<String>> {
    values.iter().map(|value| Some((*value).to_string())).collect()
}

#[test]
fn iso_date_fields_preserve_week_year_boundaries_and_weekday_numbering() {
    let cases = [
        ("date_part('week', d)", ["52", "53", "1", "53", "11"]),
        ("EXTRACT(ISOYEAR FROM d)", ["2022", "2020", "2025", "2020", "2024"]),
        ("EXTRACT(ISODOW FROM d)", ["7", "5", "1", "4", "5"]),
        ("EXTRACT(DOW FROM d)", ["0", "5", "1", "4", "5"]),
    ];
    for (expression, values) in &cases {
        assert_eq!(evaluate(expression), expected(*values), "{expression}");
    }
}
