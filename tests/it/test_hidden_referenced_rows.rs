//! Foreign keys into a table whose rows a `SELECT` policy may hide from the
//! acting role.
//!
//! PostgreSQL checks a key without row security, so the replica, holding only
//! the rows the role reads, leaves the referencing check to the server and
//! keeps what deleting or rekeying a referenced row does to the referencing
//! rows it holds.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::TranslationWarning,
};
use sqlippy::prelude::{
    Constrainer, DefaultConstrainer, Error, IdentifierCase, Level, LintGroup, ParseOptions,
    ParserDB,
};
use sqlparser::dialect::SQLiteDialect;

use crate::{
    helpers,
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

diesel::table! {
    /// The names a trigger on `users` records.
    names (id) {
        /// Primary key.
        id -> Text,
        /// The key into `names` itself.
        parent -> Nullable<Text>,
    }
}

diesel::table! {
    /// The backing table of `nodes`, holding every row the server delivered.
    nodes_rls (id) {
        /// Primary key.
        id -> Integer,
    }
}

/// `memberships` after its key column is renamed.
mod renamed {
    diesel::table! {
        /// The referencing table.
        memberships (id) {
            /// Primary key.
            id -> Integer,
            /// The key into `users`, renamed from `user_id`.
            member_id -> Nullable<Integer>,
        }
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
        .with_acting_role("app")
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
    let script =
        Pg2Sqlite::default().sql(pg).expect("parse").translate_to_sql(options).expect("translate");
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
fn rekeying_a_referenced_row_is_refused_while_a_referencing_row_remains() {
    for (key, major, expected) in [
        ("REFERENCES users (id)", None, REFUSAL),
        ("REFERENCES users (id) ON UPDATE RESTRICT", Some(17), REFUSAL),
        ("REFERENCES users (id) ON UPDATE RESTRICT", Some(18), RESTRICT_REFUSAL),
    ] {
        let options = major.map_or_else(options, |major| options().with_postgres_major(major));
        let (mut connection, _) = replica_with(&script(key), &options);
        connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
        let rekey = refusal(&mut connection, "UPDATE users SET id = 3 WHERE id = 1");
        assert_eq!(rekey, expected, "{key} on {major:?}");
        connection
            .batch_execute("UPDATE users SET name = 'visible' WHERE id = 1")
            .expect("an update keeping the key checks nothing");
    }
}

#[test]
fn a_refusal_tests_its_condition_in_the_trigger_when_clause() {
    for (key, major) in [
        ("REFERENCES users (id)", None),
        ("REFERENCES users (id) ON DELETE RESTRICT ON UPDATE RESTRICT", Some(18)),
    ] {
        let options = major.map_or_else(options, |major| options().with_postgres_major(major));
        let triggers: Vec<String> = Pg2Sqlite::default()
            .sql(&script(key))
            .expect("parse")
            .translate_to_sql(&options)
            .expect("translate")
            .into_vec()
            .into_iter()
            .filter(|statement| {
                statement.starts_with(
                    "CREATE TRIGGER memberships_memberships_user_id_fkey_pg2sqlite_key_",
                )
            })
            .collect();
        assert_eq!(triggers.len(), 2, "{key}: {triggers:#?}");
        for trigger in triggers {
            let (head, body) = trigger.split_once(" BEGIN ").expect("a trigger body");
            assert!(
                head.contains("EXISTS (SELECT 1 FROM memberships WHERE user_id = OLD.id)"),
                "{trigger}"
            );
            assert!(
                body.starts_with("SELECT RAISE(ABORT, '") && !body.contains(" WHERE "),
                "{trigger}"
            );
        }
    }
}

/// `memberships` and `badges` both keying `users (id)` with `NO ACTION`.
fn two_keys() -> String {
    script_with(
        "name = 'visible'",
        "REFERENCES users (id)",
        "CREATE TABLE badges (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         GRANT SELECT, INSERT, UPDATE, DELETE ON badges TO app;",
    )
}

#[test]
fn sqlippy_finds_no_shared_filter_in_the_body_of_merged_refusals() {
    let statements = helpers::translate_pg(&two_keys(), &options()).expect("translate");
    let database = ParseOptions::default()
        .with_identifier_case(IdentifierCase::Folded)
        .parse(&SQLiteDialect {}, &format!("{};", statements.join(";\n")))
        .expect("the translation parses as SQLite");
    let mut constrainer = DefaultConstrainer::<ParserDB>::default();
    constrainer.set_group_level(LintGroup::Perf, Level::Warn);
    let findings: Vec<String> = constrainer
        .diagnostics(&database)
        .into_iter()
        .filter(|diagnostic| {
            matches!(
                diagnostic,
                Error::Violation(violation) if violation.rule().name == "trigger_filter_in_body"
            )
        })
        .map(|diagnostic| diagnostic.to_string())
        .collect();
    assert!(findings.is_empty(), "{}", findings.join("\n"));
}

#[test]
fn merged_refusals_refuse_the_writes_each_key_refuses() {
    let (mut connection, _) = replica_with(&two_keys(), &options());
    let badge_refusal = "23503: update or delete on table \"users\" violates foreign key \
                         constraint \"badges_user_id_fkey\" on table \"badges\"";
    for (child, expected) in [("memberships", REFUSAL), ("badges", badge_refusal)] {
        connection
            .batch_execute(&format!("INSERT INTO {child} VALUES (1, 1)"))
            .unwrap_or_else(|error| panic!("{child}: {error}"));
        for write in ["UPDATE users SET id = 3 WHERE id = 1", "DELETE FROM users WHERE id = 1"] {
            assert_eq!(refusal(&mut connection, write), expected, "{write} under {child}");
        }
        connection
            .batch_execute("UPDATE users SET name = 'visible' WHERE id = 1")
            .unwrap_or_else(|error| panic!("an update keeping the key under {child}: {error}"));
        deliver(&mut connection, "UPDATE users_rls SET id = 3 WHERE id = 1");
        deliver(&mut connection, "UPDATE users_rls SET id = 1 WHERE id = 3");
        connection
            .batch_execute(&format!("DELETE FROM {child}"))
            .unwrap_or_else(|error| panic!("{child}: {error}"));
    }
    connection
        .batch_execute("UPDATE users SET id = 3 WHERE id = 1; DELETE FROM users WHERE id = 3")
        .expect("nothing references user 1");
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
fn dropping_one_child_keeps_the_other_childs_check() {
    let (mut connection, _) =
        replica_with(&format!("{} DROP TABLE badges;", two_keys()), &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").unwrap();
    assert_eq!(refusal(&mut connection, "DELETE FROM users WHERE id = 1"), REFUSAL);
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
    let error = Pg2Sqlite::default().sql(&source).unwrap().translate(&options()).unwrap_err();
    assert!(error.to_string().contains("INSERT with non-SELECT source"), "{error}");
}

#[test]
fn a_merged_refusal_reading_a_later_table_is_created_once() {
    let source = "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, UPDATE, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_update ON users FOR UPDATE TO app USING (true);
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
         CREATE FUNCTION record_name() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO names VALUES (NEW.name, NULL); RETURN NEW; END $$;
         CREATE TRIGGER record_name AFTER UPDATE ON users
         FOR EACH ROW EXECUTE FUNCTION record_name();
         CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         ALTER TABLE memberships ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, INSERT, UPDATE, DELETE ON memberships TO app;
         CREATE POLICY memberships_all ON memberships TO app USING (true) WITH CHECK (true);
         CREATE TABLE names (id TEXT PRIMARY KEY, parent TEXT REFERENCES names (id));
         GRANT SELECT, INSERT ON names TO app;";
    let (mut connection, _) = replica_with(source, &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    assert_eq!(refusal(&mut connection, "UPDATE users SET id = 3 WHERE id = 1"), REFUSAL);
    connection
        .batch_execute("UPDATE users SET name = 'visible' WHERE id = 1")
        .expect("an update keeping the key checks nothing");
    let recorded: Vec<(String, Option<String>)> =
        names::table.select((names::id, names::parent)).load(&mut connection).expect("names");
    assert_eq!(recorded, [("visible".to_owned(), None)]);
}

#[test]
fn a_restrict_key_is_refused_without_the_server_major() {
    for key in
        ["REFERENCES users (id) ON DELETE RESTRICT", "REFERENCES users (id) ON UPDATE RESTRICT"]
    {
        let refusal = Pg2Sqlite::default()
            .sql(&script(key))
            .expect("parse")
            .translate_to_sql(&options())
            .expect_err("the refusal depends on the server's major")
            .to_string();
        assert!(refusal.contains("with_postgres_major"), "{key}: {refusal}");
    }
}

#[test]
fn cascade_deletes_and_rekeys_the_referencing_rows() {
    let mut connection = replica("REFERENCES users (id) ON DELETE CASCADE ON UPDATE CASCADE");
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1), (2, 2)").expect("memberships");
    connection.batch_execute("UPDATE users SET id = 3 WHERE id = 1").expect("rekey");
    assert_eq!(memberships(&mut connection), [(1, Some(3)), (2, Some(2))]);
    connection.batch_execute("DELETE FROM users WHERE id = 3").expect("delete");
    assert_eq!(memberships(&mut connection), [(2, Some(2))]);
}

#[test]
fn set_null_and_set_default_rewrite_the_referencing_rows() {
    let mut connection = replica("REFERENCES users (id) ON DELETE SET NULL ON UPDATE SET DEFAULT");
    deliver(&mut connection, "INSERT INTO users_rls (id, name) VALUES (4, 'visible')");
    connection.batch_execute("INSERT INTO memberships VALUES (1, 4), (2, 1)").expect("memberships");
    connection.batch_execute("DELETE FROM users WHERE id = 1").expect("delete");
    connection.batch_execute("UPDATE users SET id = 5 WHERE id = 4").expect("rekey");
    assert_eq!(memberships(&mut connection), [(1, Some(1)), (2, None)]);
}

#[test]
fn set_default_without_a_default_clears_the_referencing_rows() {
    let pg = script_with("name = 'visible'", "REFERENCES users (id) ON DELETE SET DEFAULT", "")
        .replace("DEFAULT 1 ", "");
    let (mut connection, _) = replica_with(&pg, &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    connection.batch_execute("DELETE FROM users WHERE id = 1").expect("delete");
    assert_eq!(memberships(&mut connection), [(1, None)]);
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
fn an_exempt_write_fires_no_check() {
    let mut connection = replica("REFERENCES users (id)");
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    deliver(&mut connection, "DELETE FROM users_rls WHERE id = 1");
}

#[test]
fn a_replica_marking_key_actions_runs_them_beside_the_refusals() {
    let options = options().with_server_derived_write_function("derived").with_postgres_major(18);
    let (mut connection, _) = replica_with(
        &script("REFERENCES users (id) ON DELETE CASCADE ON UPDATE RESTRICT"),
        &options,
    );
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    assert_eq!(refusal(&mut connection, "UPDATE users SET id = 3 WHERE id = 1"), RESTRICT_REFUSAL);
    connection.batch_execute("DELETE FROM users WHERE id = 1").expect("the replica cascades");
    assert_eq!(memberships(&mut connection), []);
}

/// `users`, hidden as in [`script_with`], and `memberships`, whose
/// `memberships_user_archive_fkey` is `archive` and whose
/// `memberships_user_fkey` cascades a delete of the same user through
/// `organization_id`, declared as `organization`.
fn archive_script(archive: &str, organization: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, organization_id INT NOT NULL DEFAULT 1,
           archived BOOLEAN NOT NULL DEFAULT FALSE, name TEXT NOT NULL,
           UNIQUE (organization_id, id), UNIQUE (id, archived));
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, UPDATE, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_update ON users FOR UPDATE TO app USING (true);
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
         CREATE TABLE memberships (id INT PRIMARY KEY, organization_id INT {organization},
           user_id INT NOT NULL, user_archived BOOLEAN NOT NULL DEFAULT FALSE,
           CONSTRAINT memberships_user_archive_fkey FOREIGN KEY (user_id, user_archived)
             REFERENCES users (id, archived) {archive},
           CONSTRAINT memberships_user_fkey FOREIGN KEY (organization_id, user_id)
             REFERENCES users (organization_id, id) ON DELETE CASCADE);
         GRANT SELECT, INSERT, UPDATE, DELETE ON memberships TO app;"
    )
}

const ARCHIVE_REFUSAL: &str = "23503: update or delete on table \"users\" violates foreign key \
                               constraint \"memberships_user_archive_fkey\" on table \
                               \"memberships\"";

const DEFERRED_ARCHIVE: &str = "ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED";

fn membership_count(connection: &mut SqliteConnection) -> i64 {
    memberships::table.count().get_result(connection).expect("count memberships")
}

#[test]
fn a_deferred_check_beside_a_cascade_of_the_same_row_refuses_no_delete() {
    let options = options().with_server_derived_write_function("derived");
    let (mut connection, before_commit) =
        replica_with(&archive_script(DEFERRED_ARCHIVE, "NOT NULL"), &options);
    connection
        .batch_execute("INSERT INTO memberships (id, organization_id, user_id) VALUES (1, 1, 1)")
        .expect("membership");
    transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 1")
        .expect("the cascade removes the membership before the deferred check");
    assert_eq!(membership_count(&mut connection), 0);
}

#[test]
fn a_deferred_check_still_refuses_rows_a_null_column_keeps_out_of_the_cascade() {
    let options = options().with_server_derived_write_function("derived");
    let (mut connection, before_commit) =
        replica_with(&archive_script(DEFERRED_ARCHIVE, ""), &options);
    deliver(&mut connection, "INSERT INTO users_rls (id, name) VALUES (2, 'visible')");
    connection
        .batch_execute(
            "INSERT INTO memberships (id, organization_id, user_id) VALUES (1, 1, 1), (2, NULL, 2)",
        )
        .expect("memberships");
    transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 1")
        .expect("the cascade removes the membership of user 1");
    let error = transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 2")
        .expect_err("the NULL organization keeps membership 2 out of the cascade");
    assert!(error.to_string().contains(ARCHIVE_REFUSAL), "{error}");
}

#[test]
fn a_deferred_update_check_beside_a_cascade_still_refuses() {
    let options = options().with_server_derived_write_function("derived");
    let (mut connection, before_commit) =
        replica_with(&archive_script("DEFERRABLE INITIALLY DEFERRED", "NOT NULL"), &options);
    connection
        .batch_execute("INSERT INTO memberships (id, organization_id, user_id) VALUES (1, 1, 1)")
        .expect("membership");
    let error = transaction(
        &mut connection,
        &before_commit,
        "UPDATE users SET archived = TRUE WHERE id = 1",
    )
    .expect_err("no user holds the membership's archive key at commit");
    assert!(error.to_string().contains(ARCHIVE_REFUSAL), "{error}");
    transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 1")
        .expect("the cascade removes the membership before the deferred check");
}

#[test]
fn an_immediate_check_declared_before_a_cascade_keeps_its_refusal() {
    let options = options().with_server_derived_write_function("derived");
    let (mut connection, _) =
        replica_with(&archive_script("ON UPDATE CASCADE", "NOT NULL"), &options);
    connection
        .batch_execute("INSERT INTO memberships (id, organization_id, user_id) VALUES (1, 1, 1)")
        .expect("membership");
    assert_eq!(refusal(&mut connection, "DELETE FROM users WHERE id = 1"), ARCHIVE_REFUSAL);
}

#[test]
fn a_key_added_later_keeps_its_referenced_side() {
    let pg = script_with(
        "name = 'visible'",
        "",
        "ALTER TABLE memberships ADD CONSTRAINT member FOREIGN KEY (user_id) REFERENCES users (id);",
    );
    let (mut connection, _) = replica_with(&pg, &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1), (2, 2)").expect("memberships");
    assert_eq!(
        refusal(&mut connection, "DELETE FROM users WHERE id = 1"),
        "23503: update or delete on table \"users\" violates foreign key constraint \"member\" on \
         table \"memberships\""
    );
}

#[test]
fn dropping_the_referencing_table_or_column_drops_the_referenced_side() {
    for key in ["REFERENCES users (id)", "REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED"] {
        for extra in [
            "DROP TABLE memberships;",
            "ALTER TABLE memberships DROP COLUMN user_id;",
            "ALTER TABLE memberships RENAME TO members; DROP TABLE members;",
        ] {
            let pg = script_with("name = 'visible'", key, extra);
            let (mut connection, before_commit) = replica_with(&pg, &options());
            transaction(&mut connection, &before_commit, "DELETE FROM users WHERE id = 1")
                .unwrap_or_else(|error| panic!("{key} {extra}: {error}"));
        }
    }
}

#[test]
fn a_key_into_rows_the_role_reads_in_full_stays_a_sqlite_key() {
    let pg = script_with("true", "REFERENCES users (id)", "");
    let (mut connection, _) = replica_with(&pg, &options());
    let error = connection
        .batch_execute("INSERT INTO memberships VALUES (1, 2)")
        .expect_err("user 2 is not on the replica");
    assert!(error.to_string().contains("FOREIGN KEY constraint failed"), "{error}");
}

#[test]
fn a_column_key_into_rows_a_relation_reading_helper_may_hide_is_left_to_the_server() {
    let pg = "CREATE ROLE app;
         CREATE TABLE blocks (id INT PRIMARY KEY);
         GRANT SELECT ON blocks TO app;
         CREATE FUNCTION unblocked() RETURNS BOOLEAN LANGUAGE sql STABLE AS $$
           SELECT NOT EXISTS (SELECT 1 FROM blocks)
         $$;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (true);
         CREATE POLICY users_unblocked ON users AS RESTRICTIVE FOR ALL TO app
           USING ((SELECT unblocked()));
         CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         GRANT SELECT, INSERT ON memberships TO app;";
    let (mut connection, _) = replica_with(pg, &options());
    diesel::insert_into(memberships::table)
        .values((memberships::id.eq(1), memberships::user_id.eq(2)))
        .execute(&mut connection)
        .expect("user 2 exists on the server");
    assert_eq!(memberships(&mut connection), [(1, Some(2))]);
}

#[test]
fn the_report_names_the_key_and_the_hiding_policy() {
    let report = Pg2Sqlite::default()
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
fn the_report_names_no_policy_when_none_lets_the_role_read() {
    let pg = script_with("true", "REFERENCES users (id)", "")
        .replace("CREATE POLICY users_select ON users FOR SELECT TO app USING (true);", "");
    let report = Pg2Sqlite::default()
        .sql(&pg)
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate");
    let hidden: Vec<String> = report
        .warnings
        .iter()
        .filter(|warning| matches!(warning, TranslationWarning::HiddenReferencedRows { .. }))
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        hidden,
        ["the replica leaves the check of foreign key memberships_user_id_fkey on memberships to \
          the server, since no policy lets the acting role read users"]
    );
}

#[test]
fn a_key_into_a_withheld_column_of_hidden_rows_is_left_to_the_server_whole() {
    let pg = "CREATE ROLE app;
              CREATE TABLE users (id INT PRIMARY KEY, handle TEXT UNIQUE);
              ALTER TABLE users ENABLE ROW LEVEL SECURITY;
              GRANT SELECT (id), DELETE ON users TO app;
              CREATE POLICY users_select ON users FOR SELECT TO app USING (id > 0);
              CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
              CREATE TABLE memberships (
                  id INT PRIMARY KEY,
                  handle TEXT REFERENCES users (handle) ON DELETE CASCADE
              );
              GRANT SELECT, INSERT, UPDATE, DELETE ON memberships TO app;";
    let report = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(&options())
        .expect("translate");
    let keys: Vec<String> = report
        .warnings
        .iter()
        .filter(|warning| {
            matches!(
                warning,
                TranslationWarning::HiddenReferencedRows { .. }
                    | TranslationWarning::LeftToServer { .. }
            )
        })
        .map(ToString::to_string)
        .collect();
    assert_eq!(
        keys,
        ["left FOREIGN KEY (handle) REFERENCES users on memberships to the server, since it \
          references handle of users, which the acting role cannot read and the replica holds as \
          NULL"]
    );

    // Renaming the referencing table or dropping its key column has no
    // referenced side to move or drop.
    let script = Pg2Sqlite::default()
        .sql(&format!(
            "{pg} ALTER TABLE memberships RENAME TO members; ALTER TABLE members DROP COLUMN handle;"
        ))
        .expect("parse")
        .translate_to_sql(&options())
        .expect("translate");
    for statement in script.into_vec() {
        assert!(!statement.contains("_pg2sqlite_key"), "{statement}");
    }
}

#[test]
fn renaming_the_referencing_table_moves_the_referenced_side() {
    let pg = script_with(
        "name = 'visible'",
        "REFERENCES users (id)",
        "CREATE TABLE teams (id INT PRIMARY KEY);
         GRANT SELECT ON teams TO app;
         ALTER TABLE memberships ADD COLUMN team_id INT REFERENCES teams (id);
         ALTER TABLE memberships RENAME TO members;",
    );
    let (mut connection, _) = replica_with(&pg, &options());
    connection
        .batch_execute("INSERT INTO members (id, user_id) VALUES (1, 1)")
        .expect("membership");
    assert_eq!(
        refusal(&mut connection, "DELETE FROM users WHERE id = 1"),
        "23503: update or delete on table \"users\" violates foreign key constraint \
         \"memberships_user_id_fkey\" on table \"members\""
    );
}

#[test]
fn renaming_a_key_column_keeps_the_referenced_side() {
    let pg = script_with(
        "name = 'visible'",
        "REFERENCES users (id) ON DELETE SET DEFAULT",
        "ALTER TABLE memberships RENAME COLUMN user_id TO member_id;",
    );
    let (mut connection, _) = replica_with(&pg, &options());
    deliver(&mut connection, "INSERT INTO users_rls (id, name) VALUES (4, 'visible')");
    connection.batch_execute("INSERT INTO memberships VALUES (1, 4)").expect("membership");
    connection.batch_execute("DELETE FROM users WHERE id = 4").expect("delete");
    let members: Vec<Option<i32>> = renamed::memberships::table
        .select(renamed::memberships::member_id)
        .load(&mut connection)
        .expect("read memberships");
    assert_eq!(members, [Some(1)]);

    for drop in ["DROP TABLE memberships;", "ALTER TABLE memberships DROP COLUMN member_id;"] {
        let pg = script_with(
            "name = 'visible'",
            "REFERENCES users (id)",
            &format!("ALTER TABLE memberships RENAME COLUMN user_id TO member_id; {drop}"),
        );
        let (mut connection, _) = replica_with(&pg, &options());
        connection.batch_execute("DELETE FROM users WHERE id = 1").expect(drop);
    }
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

#[test]
fn a_key_into_its_own_table_cascades_through_every_descendant() {
    let pg = "CREATE ROLE app;
         CREATE TABLE nodes (id INT PRIMARY KEY, parent INT REFERENCES nodes (id) ON DELETE CASCADE,
             name TEXT NOT NULL);
         CREATE TABLE leaves (id INT PRIMARY KEY, node INT REFERENCES nodes (id) ON DELETE CASCADE,
             first_node INT REFERENCES nodes (id) ON DELETE CASCADE);
         CREATE TABLE tags (id INT PRIMARY KEY, leaf INT REFERENCES leaves (id));
         ALTER TABLE nodes ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, DELETE ON nodes TO app;
         GRANT SELECT ON leaves, tags TO app;
         CREATE POLICY nodes_select ON nodes FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY nodes_delete ON nodes FOR DELETE TO app USING (true);";
    let script = Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&options())
        .expect("translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open an in-memory SQLite");
    key_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("register the exemption");
    for statement in script.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    deliver(
        &mut connection,
        "INSERT INTO nodes_rls (id, parent, name) VALUES
             (1, NULL, 'visible'), (2, 1, 'hidden'), (3, 2, 'hidden'), (4, NULL, 'visible')",
    );
    connection.batch_execute("DELETE FROM nodes WHERE id = 1").expect("delete the root");
    let left: Vec<i32> = nodes_rls::table
        .select(nodes_rls::id)
        .order(nodes_rls::id)
        .load(&mut connection)
        .expect("read");
    assert_eq!(left, [4]);
}

#[test]
fn a_cycle_of_actions_through_hidden_rows_is_refused() {
    let deletes = "CREATE TABLE a (id INT PRIMARY KEY, name TEXT NOT NULL, b_id INT);
         CREATE TABLE b (id INT PRIMARY KEY, name TEXT NOT NULL,
             a_id INT REFERENCES a (id) ON DELETE CASCADE);
         ALTER TABLE a ADD FOREIGN KEY (b_id) REFERENCES b (id) ON DELETE CASCADE;
         CREATE TABLE secret (id INT PRIMARY KEY);
         ALTER TABLE b ADD COLUMN secret_id INT REFERENCES secret (id);";
    let updates = "CREATE TABLE a (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE b (id INT PRIMARY KEY, name TEXT NOT NULL,
             a_id INT UNIQUE REFERENCES a (id) ON UPDATE CASCADE);
         ALTER TABLE a ADD FOREIGN KEY (id) REFERENCES b (a_id) ON UPDATE CASCADE;";
    for (tables, action) in [(deletes, "ON DELETE"), (updates, "ON UPDATE")] {
        let pg = format!(
            "CREATE ROLE app;
             {tables}
             ALTER TABLE a ENABLE ROW LEVEL SECURITY;
             ALTER TABLE b ENABLE ROW LEVEL SECURITY;
             GRANT SELECT ON a, b TO app;
             CREATE POLICY a_select ON a FOR SELECT TO app USING (name = 'visible');
             CREATE POLICY b_select ON b FOR SELECT TO app USING (name = 'visible');"
        );
        let refusal = Pg2Sqlite::default()
            .sql(&pg)
            .expect("parse")
            .translate_to_sql(&options())
            .expect_err("the cycle is refused")
            .to_string();
        assert!(refusal.contains(&format!("its {action} action leads back")), "{refusal}");
    }
}

#[test]
fn a_cycle_of_actions_past_the_role_s_writes_is_refused() {
    let refusal = Pg2Sqlite::default()
        .sql(
            "CREATE ROLE app;
             CREATE TABLE a (id INT PRIMARY KEY, b_id INT);
             CREATE TABLE b (id INT PRIMARY KEY, a_id INT REFERENCES a (id) ON DELETE CASCADE);
             ALTER TABLE a ADD FOREIGN KEY (b_id) REFERENCES b (id) ON DELETE CASCADE;
             GRANT SELECT, DELETE ON a, b TO app;",
        )
        .expect("parse")
        .translate_to_sql(&options())
        .expect_err("the cycle is refused")
        .to_string();
    assert!(refusal.contains("writes rows the acting role may not write itself"), "{refusal}");
    assert!(refusal.contains(", or let the role write "), "{refusal}");
}

#[test]
fn rebuilding_the_referenced_table_keeps_the_referenced_side() {
    let pg = "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE);
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
         CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         GRANT SELECT, INSERT ON memberships TO app;
         ALTER TABLE users DROP COLUMN email;";
    let (mut connection, _) = replica_with(pg, &options());
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    assert_eq!(refusal(&mut connection, "DELETE FROM users WHERE id = 1"), REFUSAL);
}

#[test]
fn a_deferred_key_of_the_starting_schema_survives_a_rebuild_of_the_referenced_table() {
    let pg = "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL, email TEXT UNIQUE);
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);
         CREATE TABLE memberships (id INT PRIMARY KEY,
             user_id INT REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED);
         GRANT SELECT, INSERT ON memberships TO app;";
    let starting = Pg2Sqlite::default().sql(pg).expect("parse").build_schema().expect("schema");
    let (mut connection, _) = replica_with(pg, &options());
    let migration = Pg2Sqlite::default()
        .sql("ALTER TABLE users DROP COLUMN email;")
        .expect("parse")
        .translate_to_sql_with_schema(&starting, &options())
        .expect("translate");
    let before_commit = migration.before_commit.clone();
    for statement in migration.into_vec() {
        connection.batch_execute(&statement).unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection.batch_execute("INSERT INTO memberships VALUES (1, 1)").expect("membership");
    // The view built with the starting schema still reads the dropped column.
    let error = transaction(&mut connection, &before_commit, "DELETE FROM users_rls WHERE id = 1")
        .expect_err("the membership still references the user at commit");
    assert!(error.to_string().contains(REFUSAL), "{error}");
}

#[test]
fn dropping_a_key_column_before_the_policy_arrives_drops_the_referenced_side() {
    let pg = "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, name TEXT NOT NULL);
         CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT REFERENCES users (id));
         ALTER TABLE memberships DROP COLUMN user_id;
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, DELETE ON users TO app;
         GRANT SELECT, INSERT ON memberships TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);";
    let (mut connection, _) = replica_with(pg, &options());
    connection
        .batch_execute("DELETE FROM users WHERE id = 1")
        .expect("nothing references the user");
}

#[test]
fn a_deferred_check_reads_the_rows_another_key_action_wrote() {
    let users = "CREATE ROLE app;
         CREATE TABLE users (id INT PRIMARY KEY, revision INT NOT NULL DEFAULT 5,
           name TEXT NOT NULL, UNIQUE (id, revision));
         ALTER TABLE users ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, UPDATE, DELETE ON users TO app;
         CREATE POLICY users_select ON users FOR SELECT TO app USING (name = 'visible');
         CREATE POLICY users_update ON users FOR UPDATE TO app USING (true);
         CREATE POLICY users_delete ON users FOR DELETE TO app USING (true);";
    for (action, memberships_table, seed, write, rows) in [
        (
            "a sibling ON UPDATE CASCADE",
            "CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT NOT NULL,
               revision INT NOT NULL,
               FOREIGN KEY (user_id) REFERENCES users (id) ON UPDATE CASCADE,
               FOREIGN KEY (user_id, revision) REFERENCES users (id, revision)
                 DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO memberships VALUES (1, 1, 5)",
            "UPDATE users SET id = 3 WHERE id = 1",
            vec![(1, Some(3))],
        ),
        (
            "a sibling ON DELETE SET NULL",
            "CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT, revision INT NOT NULL,
               FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE SET NULL,
               FOREIGN KEY (user_id, revision) REFERENCES users (id, revision)
                 DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO memberships VALUES (1, 1, 5)",
            "DELETE FROM users WHERE id = 1",
            vec![(1, None)],
        ),
        (
            "an ON DELETE CASCADE through another table",
            "CREATE TABLE teams (id INT PRIMARY KEY,
               user_id INT NOT NULL REFERENCES users (id) ON DELETE CASCADE,
               UNIQUE (id, user_id));
             GRANT SELECT, INSERT, UPDATE, DELETE ON teams TO app;
             CREATE TABLE memberships (id INT PRIMARY KEY, team_id INT NOT NULL,
               user_id INT NOT NULL,
               FOREIGN KEY (team_id, user_id) REFERENCES teams (id, user_id) ON DELETE CASCADE,
               FOREIGN KEY (user_id) REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO teams VALUES (1, 1); INSERT INTO memberships VALUES (1, 1, 1)",
            "DELETE FROM users WHERE id = 1",
            vec![],
        ),
        (
            "a sibling ON DELETE SET DEFAULT",
            "CREATE TABLE memberships (id INT PRIMARY KEY, user_id INT NOT NULL DEFAULT 0,
               FOREIGN KEY (user_id) REFERENCES users (id) ON DELETE SET DEFAULT,
               FOREIGN KEY (user_id) REFERENCES users (id) DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO memberships VALUES (1, 1)",
            "DELETE FROM users WHERE id = 1",
            vec![(1, Some(0))],
        ),
    ] {
        let pg = format!(
            "{users}
             {memberships_table}
             GRANT SELECT, INSERT, UPDATE, DELETE ON memberships TO app;"
        );
        let (mut connection, before_commit) =
            replica_with(&pg, &options().with_server_derived_write_function("derived"));
        deliver(&mut connection, "INSERT INTO users_rls (id, name) VALUES (0, 'visible')");
        connection.batch_execute(seed).expect("seed");
        transaction(&mut connection, &before_commit, write)
            .unwrap_or_else(|error| panic!("{action}: {error}"));
        assert_eq!(memberships(&mut connection), rows, "{action}");
    }
}

/// `DROP TABLE ... CASCADE` of the referenced table takes the key, kept by
/// triggers, off the referencing table, which keeps its rows.
#[test]
fn dropping_the_referenced_table_with_cascade_takes_the_key() {
    for key in ["REFERENCES users (id)", "REFERENCES users (id) ON DELETE CASCADE"] {
        let pg = script_with("name = 'visible'", key, "DROP TABLE users CASCADE;");
        let statements = Pg2Sqlite::default()
            .sql(&pg)
            .expect("parse")
            .translate_to_sql(&options())
            .expect("translate");
        let mut connection = SqliteConnection::establish(":memory:").expect("open");
        key_write_exempt_utils::register_nondeterministic_impl(&mut connection, || false)
            .expect("register the exemption");
        derived_utils::register_nondeterministic_impl(&mut connection, |step: i32| step)
            .expect("register derived");
        statements.register_functions(&mut connection).expect("register the helper functions");
        for statement in statements.into_vec() {
            connection
                .batch_execute(&statement)
                .unwrap_or_else(|error| panic!("{key}: {error}\n{statement}"));
        }
        diesel::insert_into(memberships::table)
            .values((memberships::id.eq(1), memberships::user_id.eq(999)))
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{key}: {error}"));
        diesel::update(memberships::table)
            .set(memberships::user_id.eq(998))
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("{key}: {error}"));
        assert_eq!(memberships(&mut connection), [(1, Some(998))], "{key}");
    }
}
