//! A reversed statement reports, for each `$N` the statement fixes a type for,
//! the PostgreSQL type it takes and how the value bound on the SQLite side
//! maps onto it.

use pg2sqlite::prelude::{ColumnStorage, Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation};

const SCHEMA: &str = "CREATE TABLE teams (id UUID PRIMARY KEY, name TEXT NOT NULL);
CREATE TABLE members (
    team_id UUID NOT NULL,
    user_id UUID NOT NULL,
    balance NUMERIC(12,2) NOT NULL,
    seats INT NOT NULL,
    PRIMARY KEY (team_id, user_id)
);";

/// The SQL and the reported parameters of the one statement `sqlite_sql`
/// reverses to, each parameter as its number, type and storage.
fn reverse_with(
    sqlite_sql: &str,
    representation: UuidRepresentation,
) -> (String, Vec<(u32, String, ColumnStorage)>) {
    let translator = Pg2Sqlite::default().sql(SCHEMA).unwrap();
    let schema = translator.build_schema().unwrap();
    let options = Pg2SqliteOptions::default().with_uuid_representation(representation);
    let mut reversed = translator.reverse_sql(sqlite_sql, &schema, &options).unwrap();
    assert_eq!(reversed.len(), 1, "{sqlite_sql}");
    let reversed = reversed.remove(0);
    let parameters = reversed
        .parameters
        .iter()
        .map(|(number, parameter)| (*number, parameter.data_type.to_string(), parameter.storage))
        .collect();
    (reversed.statement.to_string(), parameters)
}

fn parameters(sqlite_sql: &str) -> Vec<(u32, String, ColumnStorage)> {
    reverse_with(sqlite_sql, UuidRepresentation::Blob).1
}

fn uuid_blob(number: u32) -> (u32, String, ColumnStorage) {
    (number, "UUID".to_owned(), ColumnStorage::UuidBlob)
}

fn balance(number: u32) -> (u32, String, ColumnStorage) {
    (number, "NUMERIC(12,2)".to_owned(), ColumnStorage::MinorUnits { scale: 2 })
}

fn seats(number: u32) -> (u32, String, ColumnStorage) {
    (number, "INTEGER".to_owned(), ColumnStorage::Direct)
}

#[test]
fn uuid_compared_under_blob_storage_takes_a_uuid_from_sixteen_bytes() {
    let (sql, parameters) =
        reverse_with("SELECT user_id FROM members WHERE team_id = ?", UuidRepresentation::Blob);
    assert_eq!(sql, "SELECT user_id FROM members WHERE team_id = $1");
    assert_eq!(parameters, [uuid_blob(1)]);
}

#[test]
fn uuid_compared_under_text_storage_takes_a_uuid_from_its_text() {
    let (_, parameters) =
        reverse_with("SELECT user_id FROM members WHERE team_id = ?", UuidRepresentation::Text);
    assert_eq!(parameters, [(1, "UUID".to_owned(), ColumnStorage::UuidText)]);
}

#[test]
fn either_side_of_a_comparison_reads_the_aliased_column() {
    assert_eq!(
        parameters(
            "SELECT m.user_id FROM members AS m JOIN teams AS t ON t.id = m.team_id \
             WHERE ? = t.id AND m.seats > ?"
        ),
        [uuid_blob(1), seats(2)]
    );
}

#[test]
fn in_list_items_and_between_bounds_take_the_operand_column() {
    assert_eq!(
        parameters(
            "SELECT user_id FROM members WHERE user_id IN (?, ?) AND balance BETWEEN ? AND ?"
        ),
        [uuid_blob(1), uuid_blob(2), balance(3), balance(4)]
    );
}

#[test]
fn inserted_values_and_upsert_assignments_take_the_written_columns() {
    assert_eq!(
        parameters(
            "INSERT INTO members (team_id, user_id, balance, seats) VALUES (?, ?, ?, ?) \
             ON CONFLICT (team_id, user_id) DO UPDATE SET balance = ?"
        ),
        [uuid_blob(1), uuid_blob(2), balance(3), seats(4), balance(5)]
    );
}

#[test]
fn update_assignments_and_filters_take_their_columns() {
    assert_eq!(
        parameters("UPDATE members SET seats = ? WHERE team_id = ? AND user_id = ?"),
        [seats(1), uuid_blob(2), uuid_blob(3)]
    );
}

#[test]
fn a_correlated_subquery_reads_the_enclosing_relation() {
    assert_eq!(
        parameters(
            "SELECT user_id FROM members WHERE seats > \
             (SELECT count(*) FROM teams WHERE teams.id = members.team_id AND members.user_id = ?)"
        ),
        [uuid_blob(1)]
    );
}

#[test]
fn positions_that_fix_no_column_report_nothing() {
    assert_eq!(
        parameters("SELECT ?, seats * ? FROM members WHERE balance * ? > 0 LIMIT ? OFFSET ?"),
        []
    );
}

#[test]
fn a_reused_number_keeps_a_type_its_positions_agree_on() {
    assert_eq!(
        parameters(
            "SELECT ?1, name FROM teams WHERE id = ?1 \
             OR id IN (SELECT team_id FROM members WHERE user_id = ?1)"
        ),
        [uuid_blob(1)]
    );
}

#[test]
fn a_reused_number_whose_positions_disagree_reports_nothing() {
    assert_eq!(parameters("SELECT user_id FROM members WHERE team_id = ?1 OR seats = ?1"), []);
}

#[test]
fn reported_numbers_follow_sqlite_bind_indexes() {
    assert_eq!(
        parameters("SELECT user_id FROM members WHERE team_id = ?3 AND seats = ?"),
        [uuid_blob(3), seats(4)]
    );
}
