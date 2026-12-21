//! Checks reading a column that a `BEFORE` row trigger the replica runs fills,
//! which the replica cannot judge after that trigger.

use diesel::{RunQueryDsl, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

diesel::table! {
    items (id) {
        id -> Integer,
        name -> Text,
        slug -> Nullable<Text>,
    }
}

const SCHEMA: &str = "
CREATE TABLE items (id INT PRIMARY KEY, name TEXT NOT NULL, slug TEXT,
  CHECK (starts_with(slug, name)));
CREATE FUNCTION fill_slug() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.slug := NEW.name || '!';
  RETURN NEW;
END
$$;
CREATE TRIGGER items_fill_slug BEFORE INSERT ON items
  FOR EACH ROW EXECUTE FUNCTION fill_slug();
";

#[test]
fn a_filled_check_without_translation_is_dropped_only_when_asked() {
    let error = Pg2Sqlite::default()
        .sql(SCHEMA)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default())
        .expect_err("the check has no SQLite translation");
    assert!(error.to_string().contains("starts_with"), "{error}");

    let dropping = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
    let mut connection = helpers::apply_with_options(SCHEMA, &dropping).expect("apply the replica");
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::name.eq("item")))
        .execute(&mut connection)
        .expect("items_fill_slug fills slug");
    diesel::update(items::table)
        .set(items::slug.eq("other"))
        .execute(&mut connection)
        .expect("the replica dropped the check");
}

#[test]
fn a_supported_filled_column_check_is_kept_when_dropping_unsupported_checks() {
    let schema = SCHEMA.replacen(
        "slug TEXT,\n  CHECK (starts_with(slug, name)));",
        "slug TEXT CONSTRAINT checked_slug CHECK (slug = name || '!'));",
        1,
    );
    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
    let mut connection = helpers::apply_with_options(&schema, &options).expect("apply the replica");
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::name.eq("item")))
        .execute(&mut connection)
        .expect("the trigger fills the checked column");
    let error = diesel::update(items::table)
        .set(items::slug.eq("other"))
        .execute(&mut connection)
        .expect_err("the supported check refuses the update");
    assert!(error.to_string().contains("checked_slug"));
}

#[test]
fn a_filled_check_marked_not_enforced_accepts_violating_updates() {
    let schema = SCHEMA.replacen(
        "slug TEXT,\n  CHECK (starts_with(slug, name)));",
        "slug TEXT CHECK (slug = name || '!') NOT ENFORCED, CHECK (name <> ''));",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let mut connection = helpers::apply_default(&schema).expect("apply the replica");
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::name.eq("item")))
        .execute(&mut connection)
        .unwrap();
    diesel::update(items::table).set(items::slug.eq("other")).execute(&mut connection).unwrap();
    assert_eq!(
        items::table.select(items::slug).first::<Option<String>>(&mut connection).unwrap(),
        Some("other".to_owned())
    );
    assert!(diesel::update(items::table).set(items::name.eq("")).execute(&mut connection).is_err());
}
