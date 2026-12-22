//! Execution contracts for the caller-scoped exemption from row-level security
//! and generated write guards.

use std::sync::{
    Arc,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

use diesel::{
    Connection, ExpressionMethods, QueryDsl, RunQueryDsl, SqliteConnection,
    connection::SimpleConnection,
};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::{
    helpers,
    helpers::{catalogs::BothCatalogs, deployment::deployment},
};

const EXEMPTION_FUNCTION: &str = "write_is_exempt";

const POLICY_SCHEMA: &str = "
CREATE TABLE shared_items (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL,
    body TEXT NOT NULL DEFAULT ''
);
ALTER TABLE shared_items ENABLE ROW LEVEL SECURITY;
CREATE POLICY shared_items_select ON shared_items FOR SELECT USING (true);
CREATE POLICY shared_items_insert ON shared_items
    FOR INSERT WITH CHECK (owner = 'alice');
CREATE POLICY shared_items_update ON shared_items
    FOR UPDATE USING (owner = 'alice') WITH CHECK (owner = 'alice');
CREATE POLICY shared_items_delete ON shared_items
    FOR DELETE USING (owner = 'alice');
";

const TRIGGER_CHAIN_SCHEMA: &str = "
CREATE TABLE parent_items (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL
);
CREATE TABLE child_items (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL,
    note TEXT NOT NULL
);
ALTER TABLE parent_items ENABLE ROW LEVEL SECURITY;
ALTER TABLE child_items ENABLE ROW LEVEL SECURITY;
CREATE POLICY parent_items_select ON parent_items FOR SELECT USING (true);
CREATE POLICY parent_items_insert ON parent_items
    FOR INSERT WITH CHECK (owner = 'alice');
CREATE POLICY child_items_select ON child_items
    FOR SELECT USING (owner = 'alice');
CREATE POLICY child_items_insert ON child_items
    FOR INSERT WITH CHECK (owner = 'alice');
CREATE POLICY child_items_update ON child_items
    FOR UPDATE USING (owner = 'alice') WITH CHECK (owner = 'alice');
CREATE OR REPLACE FUNCTION touch_child() RETURNS TRIGGER AS $$
BEGIN
    UPDATE child_items SET note = 'touched' WHERE id = NEW.id;
    RETURN NEW;
END;
$$ LANGUAGE plpgsql;
CREATE TRIGGER touch_child_after_parent
AFTER INSERT ON parent_items
FOR EACH ROW EXECUTE FUNCTION touch_child();
";

const FUNCTION_POLICY_SCHEMA: &str = "
CREATE FUNCTION policy_allows(owner TEXT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT false $$;
CREATE TABLE function_items (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL
);
ALTER TABLE function_items ENABLE ROW LEVEL SECURITY;
CREATE POLICY function_items_select ON function_items FOR SELECT USING (true);
CREATE POLICY function_items_insert ON function_items
    FOR INSERT WITH CHECK (policy_allows(owner));
";

/// `gated_items` is read in full and only inserted into, so it stays a plain
/// table, and `column_items` is read and updated in part, so it gets a view.
const GRANT_GATED_SCHEMA: &str = "
CREATE ROLE app_user;
CREATE TABLE gated_items (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL
);
CREATE TABLE column_items (
    id INTEGER PRIMARY KEY,
    body TEXT NOT NULL,
    note TEXT NOT NULL,
    secret TEXT NOT NULL DEFAULT ''
);
GRANT SELECT, INSERT ON gated_items TO app_user;
GRANT SELECT (id, body, note), UPDATE (body), DELETE ON column_items TO app_user;
";

/// Seeds a table the role reads without its key.
const HIDDEN_KEY_SCHEMA: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
INSERT INTO notes (body) VALUES ('first');
GRANT SELECT (body) ON notes TO app;
";

/// Seeds and changes a table whose policy reads a table created after them.
const SEED_BEFORE_POLICY_READ_SCHEMA: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE kinds (id TEXT PRIMARY KEY);
ALTER TABLE kinds ENABLE ROW LEVEL SECURITY;
INSERT INTO kinds (id) VALUES ('sample'), ('device'), ('reagent');
UPDATE kinds SET id = 'specimen' WHERE id = 'reagent';
CREATE TABLE allowed (id TEXT PRIMARY KEY);
INSERT INTO allowed (id) VALUES ('sample'), ('specimen');
GRANT SELECT ON kinds, allowed TO app;
CREATE POLICY kinds_read ON kinds FOR SELECT TO app USING (id IN (SELECT id FROM allowed));
";

const HIDDEN_ROWS_SCHEMA: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE owned_notes (id TEXT PRIMARY KEY, owner TEXT NOT NULL);
ALTER TABLE owned_notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY owned_notes_read ON owned_notes FOR SELECT TO app USING (owner = 'alice');
CREATE POLICY owned_notes_write ON owned_notes FOR INSERT TO app WITH CHECK (owner = 'alice');
CREATE POLICY owned_notes_update ON owned_notes FOR UPDATE TO app USING (owner = 'alice');
GRANT SELECT, INSERT, UPDATE ON owned_notes TO app;
CREATE TABLE sealed_notes (id TEXT PRIMARY KEY);
ALTER TABLE sealed_notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY sealed_notes_write ON sealed_notes FOR INSERT TO app WITH CHECK (true);
GRANT SELECT, INSERT ON sealed_notes TO app;
";

mod schema {
    diesel::table! {
        shared_items (id) {
            id -> Integer,
            owner -> Text,
            body -> Text,
        }
    }
    diesel::table! {
        shared_items_rls (id) {
            id -> Integer,
            owner -> Text,
            body -> Text,
        }
    }
    diesel::table! {
        parent_items_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }
    diesel::table! {
        child_items (id) {
            id -> Integer,
            owner -> Text,
            note -> Text,
        }
    }
    diesel::table! {
        child_items_rls (id) {
            id -> Integer,
            owner -> Text,
            note -> Text,
        }
    }
    diesel::table! {
        function_items_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }
    diesel::table! {
        gated_items (id) {
            id -> Integer,
            body -> Text,
        }
    }
    diesel::table! {
        column_items (id) {
            id -> Integer,
            body -> Text,
            note -> Text,
        }
    }
    diesel::table! {
        column_items_rls (id) {
            id -> Integer,
            body -> Text,
            note -> Text,
            secret -> Text,
        }
    }
    diesel::table! {
        rls_audit (id) {
            id -> Integer,
            table_name -> Text,
        }
    }
    diesel::table! {
        kinds (id) {
            id -> Text,
        }
    }
    diesel::table! {
        kinds_rls (id) {
            id -> Text,
        }
    }
    diesel::table! {
        notes (body) {
            body -> Text,
        }
    }
    diesel::table! {
        owned_notes (id) {
            id -> Text,
            owner -> Text,
        }
    }
    diesel::table! {
        sealed_notes (id) {
            id -> Text,
        }
    }
}

diesel::define_sql_function! {
    /// Reports whether generated write guards are exempt.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

diesel::define_sql_function! {
    /// Reports whether a policy admits an owner.
    fn policy_allows(owner: diesel::sql_types::Text) -> diesel::sql_types::Bool;
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_strict_rls_write_deny()
        .with_rls_exemption_function(EXEMPTION_FUNCTION)
}

fn translated(pg: &str, options: &Pg2SqliteOptions) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse PostgreSQL")
        .translate_to_sql(options)
        .expect("translate SQLite")
        .into_vec()
}

fn apply_with_exemption(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> (SqliteConnection, Arc<AtomicBool>) {
    let mut connection = helpers::apply_with_options(pg, options).expect("apply");
    let exempt = Arc::new(AtomicBool::new(false));
    let function_state = Arc::clone(&exempt);
    write_is_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        function_state.load(Ordering::Relaxed)
    })
    .expect("register RLS exemption");
    (connection, exempt)
}

#[test]
fn exemption_skips_registered_policy_evaluation_but_not_function_resolution() {
    let policy_options = options().with_user_defined_functions(["policy_allows"]);
    let (mut connection, exempt) = apply_with_exemption(FUNCTION_POLICY_SCHEMA, &policy_options);
    let calls = Arc::new(AtomicUsize::new(0));
    let function_calls = Arc::clone(&calls);
    policy_allows_utils::register_nondeterministic_impl(&mut connection, move |_owner: String| {
        function_calls.fetch_add(1, Ordering::Relaxed);
        false
    })
    .expect("register policy function");
    exempt.store(true, Ordering::Relaxed);
    diesel::insert_into(schema::function_items_rls::table)
        .values((schema::function_items_rls::id.eq(1), schema::function_items_rls::owner.eq("bob")))
        .execute(&mut connection)
        .expect("exemption skips policy evaluation");
    assert_eq!(calls.load(Ordering::Relaxed), 0);

    let (mut missing_connection, missing_exempt) =
        apply_with_exemption(FUNCTION_POLICY_SCHEMA, &policy_options);
    missing_exempt.store(true, Ordering::Relaxed);
    let error = diesel::insert_into(schema::function_items_rls::table)
        .values((schema::function_items_rls::id.eq(2), schema::function_items_rls::owner.eq("bob")))
        .execute(&mut missing_connection)
        .expect_err("SQLite must resolve every policy function");
    assert!(error.to_string().contains("policy_allows"));
}

#[test]
fn exemption_covers_insert_update_and_delete_through_the_rls_view() {
    let (mut connection, exempt) = apply_with_exemption(POLICY_SCHEMA, &options());

    assert!(
        diesel::insert_into(schema::shared_items::table)
            .values((
                schema::shared_items::id.eq(1),
                schema::shared_items::owner.eq("bob"),
                schema::shared_items::body.eq("blocked"),
            ))
            .execute(&mut connection)
            .is_err()
    );

    exempt.store(true, Ordering::Relaxed);
    diesel::insert_into(schema::shared_items::table)
        .values((
            schema::shared_items::id.eq(1),
            schema::shared_items::owner.eq("bob"),
            schema::shared_items::body.eq("inserted"),
        ))
        .execute(&mut connection)
        .expect("exempt view insert");

    exempt.store(false, Ordering::Relaxed);
    diesel::update(schema::shared_items::table.find(1))
        .set(schema::shared_items::body.eq("blocked"))
        .execute(&mut connection)
        .expect("policy-denied update is a no-op");
    assert_eq!(
        schema::shared_items_rls::table
            .find(1)
            .select(schema::shared_items_rls::body)
            .get_result::<String>(&mut connection)
            .expect("read blocked update result"),
        "inserted"
    );
    exempt.store(true, Ordering::Relaxed);
    diesel::update(schema::shared_items::table.find(1))
        .set(schema::shared_items::body.eq("updated"))
        .execute(&mut connection)
        .expect("exempt view update");

    exempt.store(false, Ordering::Relaxed);
    diesel::delete(schema::shared_items::table.find(1))
        .execute(&mut connection)
        .expect("policy-denied delete is a no-op");
    assert_eq!(
        schema::shared_items_rls::table
            .count()
            .get_result::<i64>(&mut connection)
            .expect("count after blocked delete"),
        1
    );
    exempt.store(true, Ordering::Relaxed);
    diesel::delete(schema::shared_items::table.find(1))
        .execute(&mut connection)
        .expect("exempt view delete");
    assert_eq!(
        schema::shared_items_rls::table
            .count()
            .get_result::<i64>(&mut connection)
            .expect("count backing rows"),
        0
    );
}

#[test]
fn grant_gates_honour_exemption() {
    use schema::{column_items, column_items_rls, gated_items};
    let role_options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["app_user"], []))
        .with_acting_role("app_user")
        .with_rls_exemption_function(EXEMPTION_FUNCTION);
    let (mut connection, exempt) = apply_with_exemption(GRANT_GATED_SCHEMA, &role_options);

    diesel::insert_into(gated_items::table)
        .values((gated_items::id.eq(1), gated_items::body.eq("inserted")))
        .execute(&mut connection)
        .expect("the role inserts");
    let rename = || diesel::update(gated_items::table.find(1)).set(gated_items::body.eq("updated"));
    assert!(rename().execute(&mut connection).is_err(), "the role may not update");
    assert!(diesel::delete(gated_items::table.find(1)).execute(&mut connection).is_err());
    exempt.store(true, Ordering::Relaxed);
    rename().execute(&mut connection).expect("exempt update");
    diesel::delete(gated_items::table.find(1)).execute(&mut connection).expect("exempt delete");

    diesel::insert_into(column_items_rls::table)
        .values((
            column_items_rls::id.eq(1),
            column_items_rls::body.eq("body"),
            column_items_rls::note.eq("note"),
            column_items_rls::secret.eq("secret"),
        ))
        .execute(&mut connection)
        .expect("seed the backing row");
    let annotate =
        || diesel::update(column_items::table.find(1)).set(column_items::note.eq("noted"));
    exempt.store(false, Ordering::Relaxed);
    assert!(annotate().execute(&mut connection).is_err(), "the role may not update note");
    let insert = || {
        diesel::insert_into(column_items::table).values((
            column_items::id.eq(2),
            column_items::body.eq("body"),
            column_items::note.eq("note"),
        ))
    };
    assert!(insert().execute(&mut connection).is_err(), "the role may not insert");
    exempt.store(true, Ordering::Relaxed);
    annotate().execute(&mut connection).expect("exempt update of note");
    insert().execute(&mut connection).expect("exempt insert");
    assert_eq!(
        column_items_rls::table
            .select((column_items_rls::id, column_items_rls::note, column_items_rls::secret))
            .order(column_items_rls::id)
            .load::<(i32, String, String)>(&mut connection)
            .expect("read the backing rows"),
        [(1, "noted".to_owned(), "secret".to_owned()), (2, "note".to_owned(), String::new())]
    );
}

/// A delivered parent fires no translated trigger, so the hidden child its
/// trigger would touch keeps the note the server delivered, which the exempt
/// statement reads through the view as PostgreSQL's table owner does, and the
/// monitor records nothing. The view hides it again once the exemption is off.
#[test]
fn a_delivered_row_fires_no_translated_trigger() {
    let (mut connection, exempt) = apply_with_exemption(
        TRIGGER_CHAIN_SCHEMA,
        &options().with_delivery_function(EXEMPTION_FUNCTION),
    );
    exempt.store(true, Ordering::Relaxed);
    diesel::insert_into(schema::child_items_rls::table)
        .values((
            schema::child_items_rls::id.eq(1),
            schema::child_items_rls::owner.eq("bob"),
            schema::child_items_rls::note.eq("original"),
        ))
        .execute(&mut connection)
        .expect("seed hidden child");
    diesel::insert_into(schema::parent_items_rls::table)
        .values((schema::parent_items_rls::id.eq(1), schema::parent_items_rls::owner.eq("bob")))
        .execute(&mut connection)
        .expect("deliver the parent");

    let visible_notes = |connection: &mut SqliteConnection| {
        schema::child_items::table
            .select(schema::child_items::note)
            .load::<String>(connection)
            .expect("read children through the view")
    };
    assert_eq!(visible_notes(&mut connection), ["original"]);
    assert_eq!(
        schema::rls_audit::table
            .count()
            .get_result::<i64>(&mut connection)
            .expect("count monitoring rows"),
        0
    );
    exempt.store(false, Ordering::Relaxed);
    assert_eq!(visible_notes(&mut connection), Vec::<String>::new());
}

#[test]
fn hardened_connection_accepts_only_innocuous_exemption_function() {
    use diesel::sqlite::SqliteFunctionBehavior;

    let translated = translated(
        POLICY_SCHEMA,
        &Pg2SqliteOptions::default()
            .with_rls_audit_table_name("rls_audit")
            .with_rls_exemption_function(EXEMPTION_FUNCTION),
    );
    let flags = SqliteFunctionBehavior::INNOCUOUS;
    let mut connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("open hardened SQLite");
    connection
        .register_noarg_sql_function::<diesel::sql_types::Bool, _, _>(
            EXEMPTION_FUNCTION,
            flags,
            || true,
        )
        .expect("register innocuous exemption");
    connection.batch_execute("PRAGMA trusted_schema = OFF").expect("disable trusted schema");
    for statement in &translated {
        connection.batch_execute(statement).expect("apply hardened DDL");
    }
    crate::helpers::raw_query::execute(
        &mut connection,
        "INSERT INTO shared_items_rls (id, owner, body) VALUES (1, 'bob', 'server')",
        [],
    )
    .expect("innocuous exemption runs from the trigger");

    let mut unsafe_connection =
        diesel::sqlite::SqliteConnection::establish(":memory:").expect("open unsafe SQLite");
    unsafe_connection
        .register_noarg_sql_function::<diesel::sql_types::Bool, _, _>(
            EXEMPTION_FUNCTION,
            SqliteFunctionBehavior::empty(),
            || true,
        )
        .expect("register non-innocuous exemption");
    unsafe_connection.batch_execute("PRAGMA trusted_schema = OFF").expect("disable trusted schema");
    for statement in &translated {
        unsafe_connection.batch_execute(statement).expect("apply unsafe DDL");
    }
    let error = crate::helpers::raw_query::execute(
        &mut unsafe_connection,
        "INSERT INTO shared_items_rls (id, owner, body) VALUES (1, 'bob', 'server')",
        [],
    )
    .expect_err("non-innocuous schema function must fail");
    assert!(error.to_string().contains("unsafe use"));
}

fn role_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app")
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function(EXEMPTION_FUNCTION)
}

/// The script `sql` translates to under a deployment acting as `app`, loaded
/// with the exemption on, and the switch that turns it off.
fn load_exempt(sql: &str) -> (SqliteConnection, Arc<AtomicBool>) {
    let script = BothCatalogs::default()
        .sql(sql)
        .expect("parse PostgreSQL")
        .translate(&role_options())
        .expect("translate SQLite");
    load_exempt_script(&script)
}

fn load_exempt_parserdb(sql: &str) -> (SqliteConnection, Arc<AtomicBool>) {
    let script = Pg2Sqlite::default()
        .sql(sql)
        .expect("parse PostgreSQL")
        .translate(&role_options())
        .expect("translate SQLite");
    load_exempt_script(&script)
}

fn load_exempt_script(
    script: &pg2sqlite::script::Script<sqlparser::ast::Statement>,
) -> (SqliteConnection, Arc<AtomicBool>) {
    let mut connection =
        <SqliteConnection as diesel::Connection>::establish(":memory:").expect("connect");
    let exempt = Arc::new(AtomicBool::new(true));
    let function_state = Arc::clone(&exempt);
    write_is_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        function_state.load(Ordering::Relaxed)
    })
    .expect("register RLS exemption");
    for statement in script.iter() {
        // The emitted script is the artifact under test, which no typed DSL
        // can stand in for.
        diesel::sql_query(statement.to_string())
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
    (connection, exempt)
}

/// An exempt update or delete through a view hiding the key is refused, since
/// the trigger cannot name the backing row.
#[test]
fn exempt_writes_through_a_view_hiding_the_key_are_refused() {
    let (mut connection, _exempt) = load_exempt_parserdb(HIDDEN_KEY_SCHEMA);
    let unfound = "cannot update or delete a row of notes";

    let error = diesel::update(schema::notes::table)
        .set(schema::notes::body.eq("edited"))
        .execute(&mut connection)
        .expect_err("the view hides the key");
    assert!(error.to_string().contains(unfound), "{error}");
    let error = diesel::delete(schema::notes::table)
        .execute(&mut connection)
        .expect_err("the view hides the key");
    assert!(error.to_string().contains(unfound), "{error}");
    assert_eq!(
        schema::notes::table
            .select(schema::notes::body)
            .load::<String>(&mut connection)
            .expect("read notes through the view"),
        ["first"]
    );
}

/// Before the table its policy reads exists, a table's seeds reach every row as
/// its owner's do in PostgreSQL. The policy applies once the script ends.
#[test]
fn seeds_load_before_the_table_the_policy_reads() {
    let (mut connection, exempt) = load_exempt(SEED_BEFORE_POLICY_READ_SCHEMA);

    assert_eq!(
        schema::kinds_rls::table
            .select(schema::kinds_rls::id)
            .order(schema::kinds_rls::id)
            .load::<String>(&mut connection)
            .expect("read the backing table"),
        ["device", "sample", "specimen"]
    );
    exempt.store(false, Ordering::Relaxed);
    assert_eq!(
        schema::kinds::table
            .select(schema::kinds::id)
            .order(schema::kinds::id)
            .load::<String>(&mut connection)
            .expect("read kinds through the view"),
        ["sample", "specimen"]
    );
}

#[derive(diesel::QueryableByName)]
struct NoteId {
    #[diesel(sql_type = diesel::sql_types::Text)]
    id: String,
}

/// An exempt statement reads every row through a row-secured view, the row it
/// just wrote included, as PostgreSQL's table owner does, under policies that
/// hide some rows, under none admitting any row, and in a locking read. The
/// views filter again once the exemption is off.
#[test]
fn exempt_reads_see_every_row_through_the_view() {
    let (mut connection, exempt) = load_exempt(HIDDEN_ROWS_SCHEMA);
    diesel::insert_into(schema::owned_notes::table)
        .values((schema::owned_notes::id.eq("n1"), schema::owned_notes::owner.eq("bob")))
        .execute(&mut connection)
        .expect("exempt insert of a hidden row");
    diesel::insert_into(schema::sealed_notes::table)
        .values(schema::sealed_notes::id.eq("s1"))
        .execute(&mut connection)
        .expect("exempt insert into a sealed table");
    let locking_read = BothCatalogs::default()
        .sql(&format!("{HIDDEN_ROWS_SCHEMA}SELECT id FROM owned_notes FOR UPDATE;"))
        .expect("parse PostgreSQL")
        .translate(&role_options())
        .expect("translate SQLite")
        .iter()
        .last()
        .expect("the locking read translates")
        .to_string();

    let reads = |connection: &mut SqliteConnection| {
        let owned = schema::owned_notes::table
            .filter(schema::owned_notes::id.eq("n1"))
            .select(schema::owned_notes::id)
            .load::<String>(connection)
            .expect("read owned notes through the view");
        let sealed = schema::sealed_notes::table
            .select(schema::sealed_notes::id)
            .load::<String>(connection)
            .expect("read sealed notes through the view");
        // The translated locking read is pg2sqlite's output, which no typed
        // query can state.
        let locked = diesel::sql_query(&locking_read)
            .load::<NoteId>(connection)
            .unwrap_or_else(|error| panic!("{locking_read}: {error}"))
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();
        (owned, sealed, locked)
    };
    assert_eq!(reads(&mut connection), (vec!["n1".into()], vec!["s1".into()], vec!["n1".into()]));
    exempt.store(false, Ordering::Relaxed);
    assert_eq!(reads(&mut connection), (Vec::new(), Vec::new(), Vec::new()));
}
