//! Checks reading a column that a `BEFORE` row trigger the replica runs fills,
//! which the replica cannot judge after that trigger.

use diesel::{RunQueryDsl, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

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

pub(super) const MIXED_CHECKS: &str = "
CREATE TABLE items (id INT PRIMARY KEY CHECK (id > 0), name TEXT NOT NULL, slug TEXT,
  CONSTRAINT filled CHECK (slug = name || '!'),
  CONSTRAINT clock CHECK (now() > TIMESTAMPTZ '2000-01-01 00:00:00+00'));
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
fn filled_clock_and_plain_checks_each_enforce_their_rows() {
    let output = helpers::translate_default_joined(MIXED_CHECKS).expect("translate");
    assert!(output.contains("CHECK (id > 0)"), "{output}");
    for event in ["insert", "update"] {
        for name in ["filled", "clock"] {
            assert!(output.contains(&format!("CREATE TRIGGER items_{name}_{event} ")), "{output}");
        }
        assert!(!output.contains(&format!("items_items_id_check_{event}")));
    }
    let mut connection = helpers::apply_default(MIXED_CHECKS).expect("apply");
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::name.eq("item"), items::slug.eq("wrong")))
        .execute(&mut connection)
        .expect("the trigger repairs the checked column");
    assert_eq!(
        items::table.select(items::slug).first::<Option<String>>(&mut connection).expect("row"),
        Some("item!".to_owned())
    );
    diesel::insert_into(items::table)
        .values((items::id.eq(-1), items::name.eq("item")))
        .execute(&mut connection)
        .expect_err("the plain check refuses the row");
    let error = diesel::update(items::table)
        .set(items::slug.eq("wrong"))
        .execute(&mut connection)
        .expect_err("the filled check refuses the update");
    assert!(error.to_string().contains("filled"), "{error}");
}

#[test]
fn a_filled_check_without_translation_is_dropped_only_when_asked() {
    let error = BothCatalogs::default()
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

pub(super) fn required_slug_schema() -> String {
    SCHEMA.replace("slug TEXT,", "slug TEXT NOT NULL,")
}

#[test]
fn dropping_an_unsupported_filled_check_keeps_the_filled_not_null() {
    let schema = required_slug_schema();
    let error =
        helpers::translate_default_statements(&schema).expect_err("starts_with has no translation");
    assert!(error.contains("starts_with"), "{error}");

    let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
    let output = helpers::translate_sql(&schema, &options).expect("translate");
    assert!(!output.contains("starts_with"), "{output}");
    for event in ["insert", "update"] {
        assert!(
            output.contains(&format!("CREATE TRIGGER items_items_slug_not_null_{event} ")),
            "{output}"
        );
    }

    let mut connection = helpers::apply_with_options(&schema, &options).expect("apply");
    diesel::insert_into(items::table)
        .values((items::id.eq(1), items::name.eq("item")))
        .execute(&mut connection)
        .expect("the trigger fills the required slug");
    assert_eq!(
        items::table.select(items::slug).first::<Option<String>>(&mut connection).expect("row"),
        Some("item!".to_owned())
    );
    diesel::update(items::table)
        .set(items::slug.eq("other"))
        .execute(&mut connection)
        .expect("the unsupported check is dropped");
    let error = diesel::update(items::table)
        .set(items::slug.eq(None::<&str>))
        .execute(&mut connection)
        .expect_err("the required slug cannot be cleared");
    assert!(error.to_string().contains("null value in column \"slug\""), "{error}");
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
