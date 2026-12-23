//! A generated column computed from a column the acting role cannot read is
//! refused, since a delivered row holds `NULL` in the input and SQLite would
//! compute the column from it.

use diesel::{prelude::*, sql_types::Bool};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::{catalogs::BothCatalogs, deployment::deployment, establish_connection};

diesel::table! {
    priced (id) {
        id -> Integer,
        net -> Integer,
    }
}

diesel::table! {
    /// The table behind the `priced` view.
    priced_rls (id) {
        id -> Integer,
        price -> Nullable<Integer>,
    }
}

#[declare_sql_function]
extern "SQL" {
    fn delivers() -> Bool;
}

/// A table computing `net` from `price`, with `grants` on it.
fn priced(grants: &str) -> String {
    format!(
        "CREATE ROLE bob;
         CREATE ROLE carol;
         CREATE TABLE priced (
             id INT PRIMARY KEY,
             price INT,
             note TEXT,
             net INT GENERATED ALWAYS AS (coalesce(price, 0) * 2) STORED
         );
         {grants}"
    )
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_deployment(deployment(["bob", "carol"], []))
}

fn assert_names_the_grant(refusal: &str) {
    assert!(refusal.contains("generated column net of priced"), "{refusal}");
    assert!(refusal.contains("GRANT SELECT (price) ON priced TO bob"), "{refusal}");
}

#[test]
fn a_generated_column_is_refused_without_its_input() {
    let bob = options().with_acting_role("bob");
    let batch = BothCatalogs::default()
        .sql(&priced("GRANT SELECT (id, net) ON priced TO bob;"))
        .expect("parse");
    assert_names_the_grant(&batch.translate(&bob).expect_err("translated").to_string());
    let manifest = batch.translation_manifest(&bob);
    assert_names_the_grant(&manifest.expect_err("listed").to_string());
}

#[test]
fn only_the_role_missing_the_input_is_refused() {
    let sql = priced("GRANT SELECT (id, net) ON priced TO bob; GRANT SELECT ON priced TO carol;");
    let batch = Pg2Sqlite::default().sql(&sql).expect("parse");
    batch.translate(&options().with_acting_role("carol")).expect("carol reads the input");
    let refused = batch.translate_with_manifest_as(&options(), ["carol", "bob"]);
    assert_names_the_grant(&refused.expect_err("translated").to_string());
}

#[test]
fn a_role_reading_no_value_computed_from_a_hidden_input_is_served() {
    let bob = options().with_acting_role("bob");
    for grants in ["GRANT SELECT (id, note) ON priced TO bob;", "GRANT SELECT ON priced TO carol;"]
    {
        let batch = BothCatalogs::default().sql(&priced(grants)).expect("parse");
        batch.translate(&bob).unwrap_or_else(|error| panic!("{grants}: {error}"));
    }
}

#[test]
fn a_delivered_row_holding_the_input_computes_the_column() {
    let options = options().with_acting_role("bob").with_rls_exemption_function("delivers");
    let script = BothCatalogs::default()
        .sql(&priced("GRANT SELECT (id, price, net) ON priced TO bob;"))
        .expect("parse")
        .translate(&options)
        .expect("bob reads the input");
    let mut replica = establish_connection();
    delivers_utils::register_impl(&mut replica, || true).expect("register the exemption");
    for statement in script.iter() {
        // Translated DDL is runtime text no typed DSL carries.
        let statement = statement.to_string();
        diesel::sql_query(&statement)
            .execute(&mut replica)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    diesel::insert_into(priced_rls::table)
        .values((priced_rls::id.eq(1), priced_rls::price.eq(4)))
        .execute(&mut replica)
        .expect("store the delivered row");
    assert_eq!(priced::table.load::<(i32, i32)>(&mut replica).expect("read priced"), [(1, 8)]);
}
