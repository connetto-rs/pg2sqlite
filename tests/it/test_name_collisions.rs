//! F18: two objects that leave with the same SQLite name.
//!
//! PostgreSQL gives every schema its own namespace and scopes trigger names to
//! a table. SQLite has one namespace for tables, views and indexes together,
//! and one for triggers across the whole database. So objects that were
//! distinct on the way in can arrive at the same name, and the emitted script
//! then fails at apply, or worse, silently keeps the first one when the create
//! carries `IF NOT EXISTS`.
//!
//! The check walks the emitted statements keeping the namespace SQLite itself
//! would keep, so a name freed by a `DROP` is available again. Every sequence
//! asserted here to translate was measured as valid SQLite before it was
//! written down, and the collisions were measured as the failures they are.

use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

fn translate_err(sql: &str) -> String {
    BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

/// A PL/pgSQL trigger body, since a `CREATE TRIGGER` needs one in the batch.
const TRIGGER_FUNCTION: &str = "CREATE FUNCTION f() RETURNS TRIGGER AS $$
     BEGIN NEW.n := 1; RETURN NEW; END; $$ LANGUAGE plpgsql;";

/// The one spelling SQLite does not raise on. It keeps the first table and
/// sends the second's rows into it, which is the silent case.
#[test]
fn if_not_exists_does_not_excuse_a_collision() {
    let error = translate_err(
        "CREATE SCHEMA x; CREATE SCHEMA y;
         CREATE TABLE IF NOT EXISTS x.t (id INT PRIMARY KEY);
         CREATE TABLE IF NOT EXISTS y.t (id INT PRIMARY KEY, n INT);",
    );
    assert!(error.contains("y.t"), "{error}");
}

// --- collisions no schema causes ------------------------------------------

/// PostgreSQL scopes a trigger name to its table, SQLite to the database.
#[test]
fn the_same_trigger_name_on_two_tables_is_refused() {
    let error = translate_err(&format!(
        "CREATE TABLE a (id INT PRIMARY KEY, n INT);
         CREATE TABLE b (id INT PRIMARY KEY, n INT);
         {TRIGGER_FUNCTION}
         CREATE TRIGGER touch BEFORE INSERT ON a FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TRIGGER touch BEFORE INSERT ON b FOR EACH ROW EXECUTE FUNCTION f();"
    ));
    assert!(error.contains("touch"), "{error}");
}

#[test]
fn dropped_names_and_distinct_namespaces_allow_object_creation() {
    for (name, source) in [
        (
            "dropped trigger",
            format!(
                "CREATE TABLE a (id INT PRIMARY KEY, n INT);
         CREATE TABLE b (id INT PRIMARY KEY, n INT);
         {TRIGGER_FUNCTION}
         CREATE TRIGGER touch BEFORE INSERT ON a FOR EACH ROW EXECUTE FUNCTION f();
         DROP TRIGGER touch ON a;
         CREATE TRIGGER touch BEFORE INSERT ON b FOR EACH ROW EXECUTE FUNCTION f();"
            ),
        ),
        (
            "distinct schema names",
            "CREATE SCHEMA x; CREATE SCHEMA y;
         CREATE TABLE x.a (id INT PRIMARY KEY);
         CREATE TABLE y.b (id INT PRIMARY KEY);"
                .to_owned(),
        ),
        (
            "trigger and table namesakes",
            format!(
                "CREATE TABLE a (id INT PRIMARY KEY, n INT);
         CREATE TABLE touch (id INT PRIMARY KEY);
         {TRIGGER_FUNCTION}
         CREATE TRIGGER touch BEFORE INSERT ON a FOR EACH ROW EXECUTE FUNCTION f();"
            ),
        ),
    ] {
        std::panic::catch_unwind(|| helpers::execute_all(&source, &Pg2SqliteOptions::default()))
            .unwrap_or_else(|failure| panic!("{name} failed {failure:?}"));
    }
}

/// Before the fix, a collision with a vec0-generated artifact labelled the
/// first holder as "a generated RLS trigger or view", wrong for a vec0 virtual
/// table. After the fix the label names "vec0". R2-21.
#[test]
fn vec0_collision_names_vec0_artifact_not_rls() {
    // items_embedding_vec is the vec0 virtual table the translator generates
    // for items.embedding vector(3). A user-declared table with the same name
    // collides in SQLite's flat object namespace.
    let error = BothCatalogs::default()
        .sql(
            "CREATE EXTENSION vector;
             CREATE TABLE items (id INT PRIMARY KEY, embedding vector(3));
             CREATE TABLE items_embedding_vec (id INT PRIMARY KEY);",
        )
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("vec0 name collision must be refused")
        .to_string();
    assert!(
        !error.contains("RLS"),
        "vec0 collision must not mention RLS; the artifact is a vec0 table, got: {error}"
    );
    assert!(
        error.contains("generated") || error.contains("vec0"),
        "vec0 collision must name the generated artifact kind, got: {error}"
    );
}
