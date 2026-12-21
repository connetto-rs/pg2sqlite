#![allow(missing_docs)]
//! Finding 2: an INSERT through an RLS view must succeed when the table has a
//! BEFORE INSERT maintenance trigger that mutates NEW but no UPDATE policy.
//! PostgreSQL ground truth: INSERT (1,'a') → (1,'a*'), DELETE succeeds.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

// ── Two-column BEFORE INSERT maintenance trigger ──

diesel::table! {
    items (id) {
        id -> Integer,
        tag -> Nullable<Text>,
        slug -> Nullable<Text>,
    }
}

diesel::table! {
    items_rls (id) {
        id -> Integer,
        tag -> Nullable<Text>,
        slug -> Nullable<Text>,
    }
}

/// SELECT and INSERT policies; BEFORE INSERT trigger maintains two columns (tag
/// and slug).
const ITEMS_SCHEMA: &str = "
    CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, slug TEXT);
    ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY items_sel ON items FOR SELECT USING (true);
    CREATE POLICY items_ins ON items FOR INSERT WITH CHECK (true);
    CREATE FUNCTION items_maintain() RETURNS TRIGGER AS $$
    BEGIN
        NEW.tag := NEW.tag || '!';
        NEW.slug := upper(NEW.slug);
        RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
    CREATE TRIGGER items_maint_trg BEFORE INSERT ON items
    FOR EACH ROW EXECUTE FUNCTION items_maintain();
";

/// A caller UPDATE of the backing table stays denied without an UPDATE policy
/// even when it writes exactly the values the maintenance trigger computes.
#[test]
fn caller_update_writing_the_maintained_values_is_denied() {
    let mut conn = helpers::apply_translated_ddl(
        ITEMS_SCHEMA,
        &helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default())
            .with_rls_audit_table_name("rls_audit"),
    );
    diesel::insert_into(items::table)
        .values((items::id.eq(1_i32), items::tag.eq("hello"), items::slug.eq("world")))
        .execute(&mut conn)
        .expect("INSERT through RLS view must succeed");
    let result = diesel::update(items_rls::table.find(1))
        .set((items_rls::tag.eq(items_rls::tag.concat("!")), items_rls::slug.eq("WORLD")))
        .execute(&mut conn);
    assert!(result.is_err(), "a caller UPDATE must be denied without an UPDATE policy");
}

diesel::table! {
    guarded (id) {
        id -> Integer,
        tag -> Nullable<Text>,
    }
}

diesel::table! {
    guarded_rls (id) {
        id -> Integer,
        tag -> Nullable<Text>,
    }
}

/// An `UPDATE` policy admitting no row, beside a `BEFORE INSERT` maintenance
/// trigger.
const GUARDED_SCHEMA: &str = "
    CREATE TABLE guarded (id INT PRIMARY KEY, tag TEXT);
    ALTER TABLE guarded ENABLE ROW LEVEL SECURITY;
    CREATE POLICY guarded_sel ON guarded FOR SELECT USING (true);
    CREATE POLICY guarded_ins ON guarded FOR INSERT WITH CHECK (true);
    CREATE POLICY guarded_upd ON guarded FOR UPDATE USING (false);
    CREATE FUNCTION guarded_tag() RETURNS trigger AS $$
    BEGIN
        NEW.tag := NEW.tag || '*';
        RETURN NEW;
    END;
    $$ LANGUAGE plpgsql;
    CREATE TRIGGER guarded_tag_trg BEFORE INSERT ON guarded
        FOR EACH ROW EXECUTE FUNCTION guarded_tag();
";

/// PostgreSQL runs no `UPDATE` for a `BEFORE INSERT` trigger, so the insert
/// answers to the `INSERT` policy alone and stores `a*`, while a caller
/// `UPDATE` stays held to the `UPDATE` policy.
#[test]
fn maintenance_write_passes_an_update_policy_refusing_the_row() {
    let mut conn = helpers::apply_translated_ddl(
        GUARDED_SCHEMA,
        &Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
    );
    diesel::insert_into(guarded::table)
        .values((guarded::id.eq(1_i32), guarded::tag.eq("a")))
        .execute(&mut conn)
        .expect("INSERT through RLS view must succeed");
    let tag: Option<String> =
        guarded_rls::table.find(1).select(guarded_rls::tag).first(&mut conn).expect("select");
    assert_eq!(tag.as_deref(), Some("a*"));

    let result =
        diesel::update(guarded_rls::table.find(1)).set(guarded_rls::tag.eq("b")).execute(&mut conn);
    assert!(result.is_err(), "a caller UPDATE must answer to the UPDATE policy");
}

diesel::table! {
    priced (id) {
        id -> Integer,
        price -> Nullable<BigInt>,
    }
}

diesel::table! {
    priced_rls (id) {
        id -> Integer,
        price -> Nullable<BigInt>,
    }
}

/// The maintenance write stores `1.25` in a `NUMERIC(10,2)` column as the
/// scaled integer 125, so the exemption letting it past the missing `UPDATE`
/// policy has to expect 125. Expecting `1.25` denies the trigger's own write
/// and with it the insert. PostgreSQL stores 1.25.
#[test]
fn rls_maintenance_exemption_expects_the_scaled_numeric() {
    let mut conn = helpers::apply_translated_ddl(
        "CREATE TABLE priced (id INT PRIMARY KEY, price NUMERIC(10,2));
         ALTER TABLE priced ENABLE ROW LEVEL SECURITY;
         CREATE POLICY priced_sel ON priced FOR SELECT USING (true);
         CREATE POLICY priced_ins ON priced FOR INSERT WITH CHECK (true);
         CREATE FUNCTION fix_price() RETURNS trigger AS $$
         BEGIN
             NEW.price := 1.25;
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER priced_fix BEFORE INSERT ON priced
             FOR EACH ROW EXECUTE FUNCTION fix_price();",
        &Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
    );
    diesel::insert_into(priced::table)
        .values(priced::id.eq(1))
        .execute(&mut conn)
        .expect("INSERT through RLS view must succeed");
    let price: Option<i64> =
        priced_rls::table.find(1).select(priced_rls::price).first(&mut conn).expect("select");
    assert_eq!(price, Some(125));
}
