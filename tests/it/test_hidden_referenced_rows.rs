//! Foreign keys into a table whose rows a `SELECT` policy may hide from the
//! acting role.
//!
//! PostgreSQL checks a key without row security, so the replica, holding only
//! the rows the role reads, leaves the referencing check to the server and
//! keeps what deleting or rekeying a referenced row does to the referencing
//! rows it holds.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{prelude::Pg2SqliteOptions, warnings::TranslationWarning};

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
    support::{refusal::refusal, transaction::transaction},
};

diesel::table! {
    /// The referencing table.
    memberships (id) {
        /// Primary key.
        id -> Integer,
        /// The key into `users`.
        user_id -> Nullable<Integer>,
    }
}

diesel::define_sql_function! {
    /// Whether the connection writes past the generated guards.
    fn key_write_exempt() -> diesel::sql_types::Bool;
}

diesel::define_sql_function! {
    /// Opens a marked write for `1` and closes one for `-1`.
    fn derived(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
}

const REFUSAL: &str = "23503: update or delete on table \"users\" violates foreign key \
                       constraint \"memberships_user_id_fkey\" on table \"memberships\"";

const RESTRICT_REFUSAL: &str = "23001: update or delete on table \"users\" violates RESTRICT \
                                setting of foreign key constraint \"memberships_user_id_fkey\" \
                                on table \"memberships\"";

/// `users`, whose rows the acting role reads only when `policy` holds, and
/// `memberships`, whose `user_id` column declares `key`, followed by `extra`.
fn script_with(policy: &str, key: &str, extra: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, UPDATE, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING ({policy});
         CREATE POLICY users_update ON users FOR UPDATE TO app USING (true);
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
         CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT DEFAULT 1 {key});
         GRANT SELECT, INSERT, UPDATE, DELETE ON memberships TO app;
         {extra}"
    )
}

fn script(key: &str) -> String {
    script_with("name = 'visible'", key, "")
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("key_write_exempt")
        .with_delivery_function("key_write_exempt")
        .acting_as("app")
}

/// Runs `sql` as the server applies its rows, exempt from the generated
/// guards.
fn deliver(connection: &mut SqliteConnection, sql: &str) {
    key_write_exempt_utils::register_nondeterministic_impl(connection, || true)
        .expect("exempt the delivery");
    connection.batch_execute(sql).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    key_write_exempt_utils::register_nondeterministic_impl(connection, || false)
        .expect("end the exemption");
}

/// `pg` translated with `options` and applied to a fresh connection holding
/// the visible user 1, with the statements a `COMMIT` has to run first.
fn replica_with(pg: &str, options: &Pg2SqliteOptions) -> (SqliteConnection, Vec<String>) {
    let script = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate");
    let before_commit = script.before_commit.clone();
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    key_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the exemption");
    derived_utils::register_nondeterministic_impl(&mut connection, |step: i32| step)
        .expect("register derived");
    script.register_functions(&mut connection).expect("register the helper functions");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    deliver(&mut connection, "INSERT INTO users_rls (id, name) VALUES (1, 'visible')");
    (connection, before_commit)
}

fn replica(key: &str) -> SqliteConnection {
    replica_with(&script(key), &options()).0
}

fn memberships(connection: &mut SqliteConnection) -> Vec<(i32, Option<i32>)> {
    memberships::table
        .select((memberships::id, memberships::user_id))
        .order(memberships::id)
        .load(connection)
        .expect("read memberships")
}

#[test]
fn a_write_referencing_a_row_the_role_cannot_read_commits() {
    let mut connection = replica("REFERENCES users (id)");
    diesel::insert_into(memberships::table)
        .values((memberships::id.eq(1), memberships::user_id.eq(2)))
        .execute(&mut connection)
        .expect("user 2 exists on the server");
    assert_eq!(memberships(&mut connection), [(1, Some(2))]);
}

#[test]
fn deleting_a_referenced_row_is_refused_while_a_referencing_row_remains() {
    for (key, major, expected) in [
        ("REFERENCES users (id)", None, REFUSAL),
        ("REFERENCES users", None, REFUSAL),
        ("REFERENCES users (id) ON DELETE NO ACTION", Some(18), REFUSAL),
        ("REFERENCES users (id) ON DELETE RESTRICT", Some(17), REFUSAL),
        ("REFERENCES users (id) ON DELETE RESTRICT", Some(18), RESTRICT_REFUSAL),
    ] {
        let options = major.map_or_else(options, |major| options().with_postgres_major(major));
        let (mut connection, _) = replica_with(&script(key), &options);
        connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
        let delete = refusal(&mut connection, "DELETE FROM users WHERE id = 1");
        assert_eq!(delete, expected, "{key} on {major:?}");
        connection.batch_execute("DELETE FROM memberships").expect("drop the membership");
        connection.batch_execute("DELETE FROM users WHERE id = 1").expect("nothing references it");
    }
}

#[test]
fn parent_writes_between_child_declarations_run_the_keys_in_force() {
    let source = script_with(
        "name = 'visible'",
        "REFERENCES users (id) ON DELETE CASCADE",
        "GRANT INSERT ON users TO app;
         CREATE POLICY users_insert ON users FOR INSERT TO app WITH CHECK (true);
         CREATE TABLE badges (id INT PRIMARY KEY, user_id INT REFERENCES users (id) ON DELETE CASCADE);
         GRANT SELECT, INSERT, UPDATE, DELETE ON badges TO app;
         INSERT INTO users VALUES (2, 'visible');
         INSERT INTO memberships VALUES (2, 2);
         INSERT INTO badges VALUES (2, 2);
         DELETE FROM users WHERE id = 2;
         CREATE TABLE awards (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         GRANT SELECT, INSERT, UPDATE, DELETE ON awards TO app;",
    );
    let (mut connection, _) = replica_with(&source, &options());
    assert_eq!(memberships(&mut connection), []);
    connection.batch_execute("INSERT INTO badges VALUES (2, 1)").expect("badge 2 cascaded");
    connection.batch_execute("INSERT INTO awards VALUES (1, 1)").unwrap();
    assert!(refusal(&mut connection, "DELETE FROM users WHERE id = 1").contains("awards"));
}

#[test]
fn a_key_sharing_an_update_of_trigger_refuses_an_unguardable_insert() {
    let source = script_with(
        "name = 'visible'",
        "",
        "CREATE TABLE log (seen INT);
         GRANT SELECT, INSERT, UPDATE, DELETE ON log TO app;
         CREATE FUNCTION on_update() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO log SELECT 1 UNION ALL SELECT 2; RETURN NULL; END $$;
         CREATE TRIGGER audit AFTER UPDATE OF id ON users
             FOR EACH ROW EXECUTE FUNCTION on_update();
         CREATE TABLE sessions (id INT PRIMARY KEY, user_id INT REFERENCES users ON UPDATE CASCADE);
         GRANT SELECT, INSERT, UPDATE, DELETE ON sessions TO app;
         SELECT 1;",
    );
    let error = BothCatalogs::default().sql(&source).unwrap().translate(&options()).unwrap_err();
    assert!(error.to_string().contains("INSERT with non-SELECT source"), "{error}");
}

#[test]
fn a_restrict_key_is_refused_without_the_server_major() {
    for key in
        ["REFERENCES users (id) ON DELETE RESTRICT", "REFERENCES users (id) ON UPDATE RESTRICT"]
    {
        let refusal = BothCatalogs::default()
            .sql(&script(key))
            .expect("parse")
            .translate_to_sql(&options())
            .expect_err("the refusal depends on the server's major")
            .to_string();
        assert!(refusal.contains("with_postgres_major"), "{key}: {refusal}");
    }
}

#[test]
fn a_deferred_key_checks_the_referencing_rows_at_commit() {
    let (mut connection, before_commit) =
        replica_with(&script("REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED"), &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    let error = transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 1")
        .expect_err("the membership still references the user at commit");
    assert!(error.to_string().contains(REFUSAL), "{error}");
    transaction(
        &mut connection,
        &before_commit,
        "DELETE FROM users WHERE id = 1; DELETE FROM memberships;",
    )
    .expect("nothing references the user by the commit");
    assert_eq!(memberships(&mut connection), Vec::new());
}

#[test]
fn the_report_names_the_key_and_the_hiding_policy() {
    let report = BothCatalogs::default()
        .sql(&script("REFERENCES users (id)"))
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate");
    let hidden: Vec<&TranslationWarning> = report
        .warnings
        .iter()
        .filter(|warning| matches!(warning, TranslationWarning::HiddenReferencedRows { .. }))
        .collect();
    assert_eq!(
        hidden,
        [&TranslationWarning::HiddenReferencedRows {
            name: "memberships_user_id_fkey".to_owned(),
            table: "memberships".to_owned(),
            referenced: "users".to_owned(),
            policies: vec!["users_select".to_owned()],
        }]
    );
    assert_eq!(
        hidden[0].to_string(),
        "the replica leaves the check of foreign key memberships_user_id_fkey on memberships to \
         the server, since users_select may hide rows of users from the acting role"
    );
}

#[test]
fn two_unnamed_keys_on_one_column_keep_their_own_names() {
    let pg = script_with(
        "name = 'visible'",
        "REFERENCES users (id)",
        "CREATE TABLE admins (id INT PRIMARY KEY, name TEXT NOT NULL);
         ALTER TABLE admins ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, DELETE ON admins TO app;
         CREATE POLICY admins_select ON admins FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY admins_delete ON admins FOR DELETE TO app USING (true);
         ALTER TABLE memberships ADD FOREIGN KEY (user_id) REFERENCES admins (id);",
    );
    let (mut connection, _) = replica_with(&pg, &options());
    deliver(&mut connection, "INSERT INTO admins_rls (id, name) VALUES (1, 'visible')");
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    assert_eq!(refusal(&mut connection, "DELETE FROM users WHERE id = 1"), REFUSAL);
    assert_eq!(
        refusal(&mut connection, "DELETE FROM admins WHERE id = 1"),
        "23503: update or delete on table \"admins\" violates foreign key constraint \
         \"memberships_user_id_fkey1\" on table \"memberships\""
    );
}
