//! A table's replica shape, its storage name, policy or grant view, guards,
//! deny triggers and the keys of the tables referencing it, follows the
//! grant, policy, row-security and column changes of the batch, and keeps
//! the rows written before them.

use core::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use diesel::{Connection, ExpressionMethods, QueryDsl, RunQueryDsl, SqliteConnection};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, Script};

use crate::helpers::deployment::deployment;

diesel::table! {
    sqlite_master (name) {
        #[sql_name = "type"]
        kind -> Text,
        name -> Text,
        tbl_name -> Text,
        sql -> Nullable<Text>,
    }
}

diesel::table! {
    /// The table whose shape changes, read through its view when it has one.
    notes (id) {
        id -> Integer,
        owner -> Text,
    }
}

diesel::table! {
    /// The table the trigger on `notes` writes.
    audit (note) {
        note -> Integer,
    }
}

diesel::define_sql_function! {
    /// Whether the connection writes past the generated guards.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

/// The role and `notes`, as a literal both constants build on.
macro_rules! table {
    () => {
        "
CREATE ROLE app NOLOGIN;
CREATE TABLE notes (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO app;
"
    };
}

/// The role and `notes`.
const TABLE: &str = table!();

/// The role, `notes` and its seed rows.
const HEAD: &str =
    concat!(table!(), "INSERT INTO notes VALUES (1, 'app'), (2, 'other'), (3, 'app');");

/// An index on `notes` and a trigger on it writing `audit`.
const ATTACHED: &str = "
CREATE INDEX notes_owner ON notes (owner);
CREATE TABLE audit (note INTEGER);
GRANT SELECT, INSERT ON audit TO app;
CREATE FUNCTION log_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO audit VALUES (NEW.id);
  RETURN NEW;
END $$;
CREATE TRIGGER notes_log AFTER INSERT ON notes FOR EACH ROW EXECUTE FUNCTION log_note();
";

/// Row-level security on `notes` admitting the role's own rows.
const SECURED: &str = "
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY notes_mine ON notes TO app USING (owner = 'app');
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app")
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("write_is_exempt")
        .with_delivery_function("write_is_exempt")
}

/// A connection whose exemption the returned switch turns on and off.
fn connection() -> (SqliteConnection, Arc<AtomicBool>) {
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    let exempt = Arc::new(AtomicBool::new(true));
    let state = Arc::clone(&exempt);
    write_is_exempt_utils::register_nondeterministic_impl(&mut connection, move || {
        state.load(Ordering::Relaxed)
    })
    .expect("register the exemption");
    (connection, exempt)
}

/// Runs `script` on `connection`.
fn apply(connection: &mut SqliteConnection, script: &Script) {
    for statement in script.iter() {
        // The emitted script is the artifact under test, which no typed DSL
        // can stand in for.
        diesel::sql_query(statement.to_string())
            .execute(connection)
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
    }
}

fn translated(sql: &str) -> Script {
    Pg2Sqlite::default()
        .sql(sql)
        .expect("parse PostgreSQL")
        .translate(&options())
        .unwrap_or_else(|error| panic!("{sql}\ntranslates: {error}"))
}

/// `sql` translated and loaded under the exemption.
fn loaded(sql: &str) -> (SqliteConnection, Arc<AtomicBool>) {
    let (mut connection, exempt) = connection();
    apply(&mut connection, &translated(sql));
    (connection, exempt)
}

/// One line describing a table's columns and keys.
#[derive(diesel::QueryableByName)]
struct Described {
    #[diesel(sql_type = diesel::sql_types::Text)]
    description: String,
}

/// The columns and keys of the table `name`, whose definition text SQLite
/// keeps as written, so a table rebuilt from the schema spells the same
/// columns in another order of clauses.
fn table_description(connection: &mut SqliteConnection, name: &str) -> String {
    // Pragma table-valued functions have no typed DSL.
    diesel::sql_query(
        "SELECT coalesce((SELECT group_concat(name || ' ' || type || ' ' || \"notnull\" || ' ' \
         || coalesce(dflt_value, '') || ' ' || pk, ', ') FROM pragma_table_xinfo(?1)), '') \
         || ' | ' || coalesce((SELECT group_concat(\"from\" || ' ' || \"table\" || ' ' || \
         coalesce(\"to\", ''), ', ') FROM pragma_foreign_key_list(?1)), '') AS description",
    )
    .bind::<diesel::sql_types::Text, _>(name)
    .get_result::<Described>(connection)
    .expect("describe the table")
    .description
}

/// Every object SQLite holds, as `(type, name, table, definition)`. A view,
/// trigger or index is defined by its text without the double quotes a
/// table rename adds, a table by its columns and keys. The audit table and
/// the sequence its key keeps stay with their rows once row security has
/// been on, so they are left out.
fn objects(connection: &mut SqliteConnection) -> Vec<(String, String, String, Option<String>)> {
    let held = sqlite_master::table
        .select((
            sqlite_master::kind,
            sqlite_master::name,
            sqlite_master::tbl_name,
            sqlite_master::sql,
        ))
        .filter(sqlite_master::name.ne_all(["rls_audit", "sqlite_sequence"]))
        .order((sqlite_master::kind, sqlite_master::name))
        .load::<(String, String, String, Option<String>)>(connection)
        .expect("read sqlite_master");
    held.into_iter()
        .map(|(kind, name, table, sql)| {
            let definition = if kind == "table" {
                Some(table_description(connection, &name))
            } else {
                sql.map(|sql| sql.replace('"', ""))
            };
            (kind, name, table, definition)
        })
        .collect()
}

/// The objects `late` holds and `early` does not, and those `early` holds
/// and `late` does not, both empty.
fn assert_same_objects(late: &mut SqliteConnection, early: &mut SqliteConnection) {
    let (late, early) = (objects(late), objects(early));
    let only_late: Vec<_> = late.iter().filter(|object| !early.contains(object)).collect();
    let only_early: Vec<_> = early.iter().filter(|object| !late.contains(object)).collect();
    assert!(
        only_late.is_empty() && only_early.is_empty(),
        "late only: {only_late:#?}\nearly only: {only_early:#?}"
    );
}

/// What the role reads of `notes`, and what is stored, read past the guards.
fn notes_rows(connection: &mut SqliteConnection, exempt: &AtomicBool) -> [Vec<(i32, String)>; 2] {
    let mut read = |exempted: bool| {
        exempt.store(exempted, Ordering::Relaxed);
        notes::table
            .select((notes::id, notes::owner))
            .order(notes::id)
            .load::<(i32, String)>(connection)
            .expect("read notes")
    };
    let role = read(false);
    let stored = read(true);
    [role, stored]
}

/// The objects of `late` and `early` agree, and so do the rows each holds of
/// `notes`.
fn assert_same_replica(
    (mut late, late_exempt): (SqliteConnection, Arc<AtomicBool>),
    (mut early, early_exempt): (SqliteConnection, Arc<AtomicBool>),
) {
    assert_same_objects(&mut late, &mut early);
    assert_eq!(notes_rows(&mut late, &late_exempt), notes_rows(&mut early, &early_exempt));
}

#[test]
fn rows_written_before_a_column_of_the_same_epoch_stay() {
    let column = "ALTER TABLE notes ADD COLUMN body TEXT;";
    let rows = "INSERT INTO notes (id, owner) VALUES (1, 'app'), (2, 'other'), (3, 'app');";
    assert_same_replica(
        loaded(&format!("{TABLE}{SECURED}{rows}{column}")),
        loaded(&format!("{TABLE}{SECURED}{column}{rows}")),
    );
}

#[test]
fn rows_written_before_a_policy_on_a_column_of_the_same_epoch_stay() {
    let column = "ALTER TABLE notes ADD COLUMN body TEXT;
        CREATE POLICY notes_blank ON notes TO app USING (body IS NULL);";
    let rows = "INSERT INTO notes (id, owner) VALUES (1, 'app'), (2, 'other'), (3, 'app');";
    assert_same_replica(
        loaded(&format!("{TABLE}{SECURED}{rows}{column}")),
        loaded(&format!("{TABLE}{SECURED}{column}{rows}")),
    );
}

/// `allowed`, which a later policy on `notes` reads, and the role's grant on
/// it.
const ALLOWED: &str = "
CREATE TABLE allowed (id INTEGER PRIMARY KEY);
GRANT SELECT ON allowed TO app;
INSERT INTO allowed VALUES (1), (2);
";

/// A write the owner makes on `notes`, placed before or after the statements
/// its replica shape reads.
const WRITTEN: &str = "INSERT INTO notes VALUES (4, 'app');";

/// A column `allowed` gains, which `OPEN_POLICY` reads.
const ALLOWED_OPEN: &str = "ALTER TABLE allowed ADD COLUMN open BOOLEAN NOT NULL DEFAULT TRUE;";

/// A policy on `notes` reading the column `allowed` gains.
const OPEN_POLICY: &str =
    "CREATE POLICY notes_open ON notes TO app USING (id IN (SELECT id FROM allowed WHERE open));";

/// A write before the column another table gains for a policy on `notes`
/// leaves the replica a write after that policy leaves.
#[test]
fn a_write_before_a_column_another_table_gains_for_a_policy_lands() {
    let secured = "ALTER TABLE notes ENABLE ROW LEVEL SECURITY;";
    assert_same_replica(
        loaded(&format!("{HEAD}{secured}{ALLOWED}{WRITTEN}{ALLOWED_OPEN}{OPEN_POLICY}")),
        loaded(&format!("{HEAD}{secured}{ALLOWED}{ALLOWED_OPEN}{OPEN_POLICY}{WRITTEN}")),
    );
}

/// Two triggers sharing `notes`'s `AFTER INSERT` both run once each, whether
/// row-level security comes after them in the batch or before them.
#[test]
fn an_enable_keeps_two_triggers_sharing_an_event() {
    let stamped = "
CREATE FUNCTION stamp_note() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO audit VALUES (NEW.id * 10);
  RETURN NEW;
END $$;
CREATE TRIGGER notes_stamp AFTER INSERT ON notes FOR EACH ROW EXECUTE FUNCTION stamp_note();
";
    let (mut late, late_exempt) = loaded(&format!("{HEAD}{ATTACHED}{stamped}{SECURED}"));
    let (mut early, early_exempt) = loaded(&format!("{HEAD}{SECURED}{ATTACHED}{stamped}"));
    assert_same_objects(&mut late, &mut early);
    for (connection, exempt) in [(&mut late, &late_exempt), (&mut early, &early_exempt)] {
        exempt.store(false, Ordering::Relaxed);
        diesel::insert_into(notes::table)
            .values((notes::id.eq(4), notes::owner.eq("app")))
            .execute(connection)
            .expect("insert a note of the role's own");
        assert_eq!(
            audit::table
                .select(audit::note)
                .order(audit::note)
                .load::<i32>(connection)
                .expect("read audit"),
            [4, 40]
        );
    }
}

/// A table the batch revokes every privilege on is off the replica, without
/// the vector companion its granted form holds.
#[test]
fn a_table_revoked_in_its_batch_has_no_vector_companion() {
    let embeddings = "
CREATE EXTENSION vector;
CREATE ROLE app NOLOGIN;
CREATE TABLE embeddings (id SERIAL PRIMARY KEY, embedding vector(3));
GRANT SELECT, INSERT ON embeddings TO app;
";
    let script =
        |sql: &str| -> Vec<String> { translated(sql).iter().map(ToString::to_string).collect() };
    let companion = |statement: &String| statement.contains("embeddings_embedding_vec");
    let granted = script(embeddings);
    assert!(granted.iter().any(companion), "{granted:#?}");
    let revoked = script(&format!("{embeddings}REVOKE ALL ON embeddings FROM app;"));
    assert!(!revoked.iter().any(companion), "{revoked:#?}");
}

diesel::table! {
    /// A table under row-level security whose rows `sessions` reference.
    accounts (id) {
        id -> Text,
    }
}

diesel::table! {
    /// The table the trigger on `accounts` writes, created after `sessions`.
    labels (kind) {
        kind -> Text,
    }
}

/// A trigger on `accounts` writing `labels`, a table created after
/// `sessions`, whose key into `accounts` joins that trigger's slot.
const LATE_SLOT: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE accounts (id TEXT PRIMARY KEY);
ALTER TABLE accounts ENABLE ROW LEVEL SECURITY;
GRANT SELECT, UPDATE ON accounts TO app;
CREATE POLICY accounts_visible ON accounts TO app USING (id <> 'hidden');
CREATE FUNCTION label_account() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO labels VALUES (NEW.id);
  RETURN NULL;
END $$;
CREATE TRIGGER label_account AFTER UPDATE ON accounts FOR EACH ROW EXECUTE FUNCTION label_account();
CREATE TABLE sessions (id TEXT PRIMARY KEY, account TEXT REFERENCES accounts (id));
ALTER TABLE sessions ENABLE ROW LEVEL SECURITY;
GRANT SELECT ON sessions TO app;
CREATE POLICY sessions_visible ON sessions TO app USING (true);
CREATE TABLE kinds (id TEXT PRIMARY KEY);
CREATE TABLE labels (kind TEXT PRIMARY KEY REFERENCES kinds (id));
GRANT SELECT ON kinds TO app;
GRANT SELECT, INSERT ON labels TO app;
INSERT INTO accounts VALUES ('a'), ('b');
INSERT INTO sessions VALUES ('s', 'a');
INSERT INTO kinds VALUES ('c');
";

#[test]
fn a_trigger_writing_a_later_table_keeps_the_keys_joining_it() {
    let (mut connection, exempt) = loaded(LATE_SLOT);
    exempt.store(false, Ordering::Relaxed);
    let refusal = diesel::update(accounts::table.filter(accounts::id.eq("a")))
        .set(accounts::id.eq("z"))
        .execute(&mut connection)
        .expect_err("a session still references the account");
    assert!(refusal.to_string().contains("violates foreign key constraint"), "{refusal}");
    diesel::update(accounts::table.filter(accounts::id.eq("b")))
        .set(accounts::id.eq("c"))
        .execute(&mut connection)
        .expect("no session references the account");
    assert_eq!(
        labels::table.select(labels::kind).load::<String>(&mut connection),
        Ok(vec!["c".to_owned()])
    );
}

/// Rows written before row security is enabled and before a later column
/// land in the backing table, and the role reads only its own.
#[test]
fn a_write_before_row_security_and_a_later_column_lands() {
    let (mut connection, exempt) = loaded(&format!(
        "{HEAD}INSERT INTO notes VALUES (4, 'app');{SECURED}ALTER TABLE notes ADD COLUMN body TEXT;"
    ));
    let row = |id: i32, owner: &str| (id, owner.to_owned());
    assert_eq!(
        notes_rows(&mut connection, &exempt),
        [
            vec![row(1, "app"), row(3, "app"), row(4, "app")],
            vec![row(1, "app"), row(2, "other"), row(3, "app"), row(4, "app")]
        ]
    );
}

#[test]
fn a_trigger_dropped_before_the_table_it_writes_stays_dropped() {
    let (mut connection, exempt) = loaded(&LATE_SLOT.replace(
        "CREATE TABLE kinds",
        "DROP TRIGGER label_account ON accounts;\nCREATE TABLE kinds",
    ));
    exempt.store(false, Ordering::Relaxed);
    let refusal = diesel::update(accounts::table.filter(accounts::id.eq("a")))
        .set(accounts::id.eq("z"))
        .execute(&mut connection)
        .expect_err("a session still references the account");
    assert!(refusal.to_string().contains("violates foreign key constraint"), "{refusal}");
    diesel::update(accounts::table.filter(accounts::id.eq("b")))
        .set(accounts::id.eq("c"))
        .execute(&mut connection)
        .expect("no session references the account");
    assert_eq!(labels::table.select(labels::kind).load::<String>(&mut connection), Ok(vec![]));
}
