//! Maintenance trigger translation, including R106 sequential assignments and
//! R107 statement-supplied override.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

// Schema definitions for test tables
diesel::table! {
    /// Brands table for testing maintenance triggers.
    brands (id) {
        /// Brand ID.
        id -> Integer,
        /// Brand name.
        name -> Text,
        /// Timestamp of last edit.
        edited_at -> Nullable<Text>,
    }
}

diesel::table! {
    /// Single-assignment table for the WHEN-clause merge test.
    w2 (id) {
        /// Row ID.
        id -> Integer,
        /// Tag field maintained by the trigger under test.
        tag -> Nullable<Text>,
    }
}

#[derive(Insertable)]
#[diesel(table_name = w2)]
struct NewW2 {
    id: i32,
    tag: Option<String>,
}

/// A brand record with auto-updated edit timestamp.
#[derive(Queryable, Selectable)]
#[diesel(table_name = brands)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
#[allow(dead_code)]
struct Brand {
    /// Brand ID.
    id: i32,
    /// Brand name.
    name: String,
    /// Timestamp of last edit.
    edited_at: Option<String>,
}

/// Insertable brand record.
#[derive(Insertable)]
#[diesel(table_name = brands)]
struct NewBrand {
    /// Brand ID.
    id: i32,
    /// Brand name.
    name: String,
    /// Timestamp of last edit.
    edited_at: Option<String>,
}

// ---------------------------------------------------------------------------
// Schema-qualified declarations (R117)
// ---------------------------------------------------------------------------

/// Whether the table was declared as `brands` or `public.brands`, and
/// whichever way the trigger spells it, the emitted script is one and the
/// same. Before the fix a qualified declaration missed the maintenance path
/// and fell to the plpgsql refusal for `NEW` assignments.
#[test]
fn all_four_qualification_combinations_emit_the_same_script()
-> Result<(), Box<dyn std::error::Error>> {
    let spell = |decl: &str, on: &str| {
        format!(
            "CREATE TABLE {decl} (
    id SERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    edited_at TEXT
);

CREATE OR REPLACE FUNCTION update_brands_edited_at() RETURNS TRIGGER AS $$
BEGIN
    NEW.edited_at = CURRENT_TIMESTAMP;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER trigger_update_brands_edited_at
BEFORE UPDATE ON {on}
FOR EACH ROW EXECUTE FUNCTION update_brands_edited_at();"
        )
    };

    let baseline = BothCatalogs::default()
        .sql(&spell("brands", "brands"))?
        .translate_to_sql(&Pg2SqliteOptions::default())?
        .into_vec();

    for (decl, on) in [
        ("brands", "public.brands"),
        ("public.brands", "brands"),
        ("public.brands", "public.brands"),
    ] {
        let translated = BothCatalogs::default()
            .sql(&spell(decl, on))?
            .translate_to_sql(&Pg2SqliteOptions::default())?
            .into_vec();
        assert_eq!(
            translated, baseline,
            "declaring {decl} and triggering on {on} must not change the emitted script"
        );
    }

    // The shared script runs and the trigger stamps the row.
    let mut connection = helpers::apply_statements(&baseline);
    diesel::insert_into(brands::table)
        .values(&NewBrand {
            id: 1,
            name: "Adidas".to_string(),
            edited_at: Some("2020-01-01".to_string()),
        })
        .execute(&mut connection)?;
    diesel::update(brands::table.filter(brands::id.eq(1)))
        .set(brands::name.eq("Nike"))
        .execute(&mut connection)?;
    let count = diesel::update(
        brands::table.filter(brands::id.eq(1).and(brands::edited_at.ne("2020-01-01"))),
    )
    .set(brands::name.eq("Verified"))
    .execute(&mut connection)?;
    assert_eq!(count, 1, "the maintenance trigger must have stamped edited_at");

    Ok(())
}

/// The RLS redirect engages for a declaration it never saw before the fix:
/// the whole script is qualified the way pg_dump spells it, and the trigger
/// must land on the backing table all the same. A mixed spelling, declaring
/// `public.brands` and altering `brands`, is refused earlier by the schema
/// build itself, so the uniform shape is the one this pins.
#[test]
fn a_qualified_rls_declaration_still_lands_on_the_backing_table()
-> Result<(), Box<dyn std::error::Error>> {
    let sql = "
CREATE TABLE public.brands (
    id SERIAL PRIMARY KEY,
    name VARCHAR(255) NOT NULL,
    edited_at TEXT
);

ALTER TABLE public.brands ENABLE ROW LEVEL SECURITY;
CREATE POLICY brands_select_all ON public.brands FOR SELECT USING (true);
CREATE POLICY brands_insert_all ON public.brands FOR INSERT WITH CHECK (true);
CREATE POLICY brands_update_all ON public.brands FOR UPDATE USING (true) WITH CHECK (true);

CREATE OR REPLACE FUNCTION update_brands_edited_at() RETURNS TRIGGER AS $$
BEGIN
    NEW.edited_at = CURRENT_TIMESTAMP;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER trigger_update_brands_edited_at
BEFORE UPDATE ON public.brands
FOR EACH ROW EXECUTE FUNCTION update_brands_edited_at();
";

    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let translated = BothCatalogs::default().sql(sql)?.translate(&options)?.into_vec();

    let trigger_sql = translated
        .iter()
        .map(ToString::to_string)
        .find(|sql| sql.contains("CREATE TRIGGER trigger_update_brands_edited_at"))
        .expect("translated trigger statement should exist");
    assert!(
        trigger_sql.contains("AFTER UPDATE ON brands_rls"),
        "maintenance trigger must target the backing table as AFTER UPDATE: {trigger_sql}"
    );
    assert!(
        trigger_sql.contains("WHEN"),
        "maintenance trigger must carry a WHEN clause: {trigger_sql}"
    );

    let mut connection = helpers::apply_translated_ddl(sql, &options);
    diesel::sql_query(
        "INSERT INTO brands (id, name, edited_at) VALUES (1, 'Adidas', '2020-01-01')",
    )
    .execute(&mut connection)?;
    diesel::sql_query("UPDATE brands SET name = 'Nike' WHERE id = 1").execute(&mut connection)?;

    let updated =
        brands::table.filter(brands::id.eq(1)).select(Brand::as_select()).first(&mut connection)?;
    assert_eq!(updated.name, "Nike");

    Ok(())
}

// ── Maintenance trigger with a source WHEN clause ───────────────────────────

/// A source `WHEN` still decides whether the maintenance trigger fires,
/// alongside the guard that keeps it from firing on its own write.
#[test]
fn maintenance_trigger_keeps_its_source_when_clause() {
    let sql = "
CREATE TABLE w2 (id INT PRIMARY KEY, tag TEXT);

CREATE OR REPLACE FUNCTION w2_maintain() RETURNS TRIGGER AS $$
BEGIN
    NEW.tag := NEW.tag || '!';
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER w2_maint BEFORE UPDATE ON w2
FOR EACH ROW WHEN (OLD.id > 0) EXECUTE FUNCTION w2_maintain();
";
    let mut conn = helpers::apply_translated_ddl(sql, &Pg2SqliteOptions::default());
    // Typed Diesel DSL for DML; translator-emitted DDL above uses sql_query
    // (dynamic schema).
    let rows = [NewW2 { id: 0, tag: Some("hi".into()) }, NewW2 { id: 1, tag: Some("hi".into()) }];
    diesel::insert_into(w2::table).values(&rows[..]).execute(&mut conn).expect("insert");
    diesel::update(w2::table).set(w2::tag.eq("hi")).execute(&mut conn).expect("update");
    let tags: Vec<Option<String>> =
        w2::table.order(w2::id.asc()).select(w2::tag).load(&mut conn).expect("select");
    assert_eq!(
        tags,
        [Some("hi".to_owned()), Some("hi!".to_owned())],
        "the trigger fires once on the row its WHEN admits and never on the other"
    );
}

// ── R106: sequential NEW.col assignments ────────────────────────────────────

diesel::table! {
    /// Three-column table whose a and b are maintained in sequence.
    chain (id) {
        /// Row id.
        id -> Integer,
        /// First maintenance column.
        a -> Nullable<Text>,
        /// Second maintenance column, assigned from the first.
        b -> Nullable<Text>,
    }
}

#[derive(Queryable, Selectable, Debug)]
#[diesel(table_name = chain)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct ChainRow {
    a: Option<String>,
    b: Option<String>,
}

#[derive(Insertable)]
#[diesel(table_name = chain)]
struct NewChain {
    id: i32,
    a: Option<String>,
    b: Option<String>,
}

/// R106: PostgreSQL runs plpgsql assignments in order, so `NEW.b := NEW.a`
/// reads the value the earlier assignment wrote. One SQLite `UPDATE` evaluates
/// its whole SET list against the pre-update row, so the second column used to
/// get the pre-maintenance value. The plan's probe: a becomes `X` from `x` and
/// b must then become `X` too.
#[test]
fn chained_maintenance_assignments_see_earlier_writes() {
    let sql = "
CREATE TABLE chain (id INT PRIMARY KEY, a TEXT, b TEXT);

CREATE OR REPLACE FUNCTION chain_maintain() RETURNS TRIGGER AS $$
BEGIN
    NEW.a := upper(NEW.a);
    NEW.b := NEW.a;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;

CREATE TRIGGER chain_maint BEFORE UPDATE ON chain
FOR EACH ROW EXECUTE FUNCTION chain_maintain();
";
    let options = helpers::case_fold_functions::with_functions(Pg2SqliteOptions::default());
    let mut conn = helpers::apply_translated_ddl(sql, &options);
    diesel::insert_into(chain::table)
        .values(&NewChain { id: 1, a: Some("abc".into()), b: Some("zzz".into()) })
        .execute(&mut conn)
        .expect("insert");
    diesel::update(chain::table.filter(chain::id.eq(1)))
        .set((chain::a.eq("x"), chain::b.eq("y")))
        .execute(&mut conn)
        .expect("update");

    let row = chain::table
        .filter(chain::id.eq(1))
        .select(ChainRow::as_select())
        .first(&mut conn)
        .expect("select");
    assert_eq!(row.a.as_deref(), Some("X"), "a must hold the uppercased value");
    assert_eq!(
        row.b.as_deref(),
        Some("X"),
        "b must see the value the earlier assignment wrote (PostgreSQL sequential semantics)"
    );
}
