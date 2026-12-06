//! A replica that syncs its writes to PostgreSQL marks the writes the server
//! derives, under `with_server_derived_write_function`.
//!
//! The replica uploads the rows its transaction changed, and the server runs
//! its own triggers and foreign key actions while applying the upload. Every
//! trigger and every foreign key action writing rows runs whole on the
//! replica, so the checks reading what they write judge the rows the server
//! will hold, and each statement they write with runs between calls of the
//! named function, so the consumer keeps those rows out of the upload.

extern crate alloc;

use alloc::sync::Arc;
use core::sync::atomic::{AtomicI32, Ordering};

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions, postgres_error},
    warnings::TranslationWarning,
};
use sql_traits::structs::Deployment;
use sqlstate::pg;

use crate::{helpers::establish_connection, support::transaction::transaction};

diesel::table! {
    /// The organizations of the fixtures.
    organizations (id) {
        /// The organization.
        id -> Integer,
    }
}

diesel::table! {
    /// Who belongs to which organization.
    memberships (organization_id, user_id) {
        /// The organization.
        organization_id -> Integer,
        /// The member.
        user_id -> Integer,
    }
}

diesel::table! {
    /// The teams a member sits in, removed with the membership.
    team_members (team_id, user_id) {
        /// The team.
        team_id -> Integer,
        /// The organization of the membership.
        organization_id -> Integer,
        /// The member.
        user_id -> Integer,
    }
}

diesel::table! {
    /// The roles granted to a member.
    grants (organization_id, user_id) {
        /// The organization.
        organization_id -> Integer,
        /// The member.
        user_id -> Integer,
        /// The role granted.
        role -> Text,
    }
}

diesel::table! {
    /// The rows the observing triggers record.
    observed (relation, user_id) {
        /// The table written.
        relation -> Text,
        /// The row's member.
        user_id -> Integer,
        /// How many marked writes were open when the row was written.
        depth -> Integer,
    }
}

diesel::table! {
    /// The parent of the referential-action fixtures.
    folders (id) {
        /// The folder.
        id -> Integer,
    }
}

diesel::table! {
    /// The child of the referential-action fixtures.
    documents (id) {
        /// The document.
        id -> Integer,
        /// The folder the document sits in, set to NULL by the server.
        folder_id -> Nullable<Integer>,
        /// The folder the document was created in, a plain key.
        origin_id -> Integer,
    }
}

diesel::define_sql_function! {
    /// Opens a marked write for `1` and closes one for `-1`.
    fn derived(step: diesel::sql_types::Integer) -> diesel::sql_types::Integer;
}

diesel::define_sql_function! {
    /// How many marked writes are open.
    fn derived_depth() -> diesel::sql_types::Integer;
}

/// The founding schema of the request: a membership insert runs a definer
/// trigger granting the founder the admin role, and a deferred check refuses
/// an organization without an admin at commit.
const FOUNDING: &str = "
CREATE ROLE founder_writer NOLOGIN BYPASSRLS;
CREATE TABLE organizations (
  id INTEGER PRIMARY KEY,
  created_by_id INTEGER NOT NULL
);
CREATE TABLE memberships (
  organization_id INTEGER REFERENCES organizations,
  user_id INTEGER NOT NULL,
  PRIMARY KEY (organization_id, user_id)
);
CREATE TABLE grants (
  organization_id INTEGER REFERENCES organizations,
  user_id INTEGER NOT NULL,
  role TEXT NOT NULL,
  PRIMARY KEY (organization_id, user_id)
);
GRANT USAGE ON SCHEMA public TO founder_writer;
GRANT SELECT ON organizations TO founder_writer;
GRANT INSERT ON grants TO founder_writer;
CREATE FUNCTION grant_founder() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = public AS $$
BEGIN
  INSERT INTO grants (organization_id, user_id, role)
    SELECT id, NEW.user_id, 'admin' FROM organizations
    WHERE id = NEW.organization_id AND created_by_id = NEW.user_id;
  RETURN NULL;
END
$$;
ALTER FUNCTION grant_founder() OWNER TO founder_writer;
CREATE TRIGGER memberships_founder AFTER INSERT ON memberships
  FOR EACH ROW
  EXECUTE FUNCTION grant_founder();
CREATE FUNCTION require_admin() RETURNS TRIGGER
LANGUAGE plpgsql AS $$
BEGIN
  IF NOT EXISTS (
    SELECT 1 FROM grants
    WHERE organization_id = NEW.id AND role = 'admin'
  ) THEN
    RAISE EXCEPTION 'organization requires an admin'
      USING ERRCODE = '23514';
  END IF;
  RETURN NULL;
END
$$;
CREATE CONSTRAINT TRIGGER organizations_admin AFTER INSERT ON organizations
  DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION require_admin();
";

/// A membership whose delete removes its grants through a trigger and its
/// team memberships through a cascade, and whose insert grants the member
/// through two PL/pgSQL helpers.
const MEMBERSHIPS: &str = "
CREATE TABLE organizations (id INTEGER PRIMARY KEY);
CREATE TABLE memberships (organization_id INTEGER NOT NULL REFERENCES organizations (id),
  user_id INTEGER NOT NULL, PRIMARY KEY (organization_id, user_id));
CREATE TABLE team_members (team_id INTEGER NOT NULL, organization_id INTEGER NOT NULL,
  user_id INTEGER NOT NULL, PRIMARY KEY (team_id, user_id),
  FOREIGN KEY (organization_id, user_id) REFERENCES memberships (organization_id, user_id)
    ON DELETE CASCADE);
CREATE TABLE grants (organization_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
  role TEXT NOT NULL, PRIMARY KEY (organization_id, user_id));
CREATE FUNCTION record_grant(organization INTEGER, member INTEGER) RETURNS VOID
LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO grants (organization_id, user_id, role) VALUES (organization, member, 'member');
END
$$;
CREATE FUNCTION grant_member(organization INTEGER, member INTEGER) RETURNS VOID
LANGUAGE plpgsql AS $$
BEGIN
  PERFORM record_grant(organization, member);
END
$$;
CREATE FUNCTION membership_granted() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  PERFORM grant_member(NEW.organization_id, NEW.user_id);
  RETURN NULL;
END
$$;
CREATE TRIGGER memberships_granted AFTER INSERT ON memberships
  FOR EACH ROW EXECUTE FUNCTION membership_granted();
CREATE FUNCTION delete_membership_grants() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  DELETE FROM grants WHERE organization_id = OLD.organization_id AND user_id = OLD.user_id;
  RETURN NULL;
END
$$;
CREATE TRIGGER memberships_grants_removed AFTER DELETE ON memberships
  FOR EACH ROW EXECUTE FUNCTION delete_membership_grants();
";

fn replica_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_server_derived_write_function("derived")
}

/// A replica of `pg` translated under `options`.
struct Replica {
    connection: SqliteConnection,
    /// The statements a `COMMIT` runs first.
    before_commit: Vec<String>,
    /// How many marked writes are open, as `derived` counts them.
    depth: Arc<AtomicI32>,
}

impl Replica {
    fn new(pg: &str, options: &Pg2SqliteOptions) -> Self {
        Self::on(establish_connection(), pg, options)
    }

    /// A replica of `pg` translated under `options` on `connection`.
    fn on(mut connection: SqliteConnection, pg: &str, options: &Pg2SqliteOptions) -> Self {
        let mut script = Pg2Sqlite::default()
            .sql(pg)
            .expect("fixture parses")
            .translate_to_sql(options)
            .expect("fixture translates");
        let before_commit = core::mem::take(&mut script.before_commit);
        script.register_functions(&mut connection).expect("register helper functions");
        let depth = Arc::new(AtomicI32::new(0));
        let counted = Arc::clone(&depth);
        derived_utils::register_nondeterministic_impl(&mut connection, move |step: i32| {
            counted.fetch_add(step, Ordering::Relaxed) + step
        })
        .expect("register derived");
        let read = Arc::clone(&depth);
        derived_depth_utils::register_nondeterministic_impl(&mut connection, move || {
            read.load(Ordering::Relaxed)
        })
        .expect("register derived_depth");
        // The script is the translator's own output, which no typed query
        // expresses.
        for statement in script.into_vec() {
            connection
                .batch_execute(&format!("{statement};"))
                .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
        }
        connection
            .batch_execute("CREATE TABLE observed (relation TEXT, user_id INTEGER, depth INTEGER);")
            .expect("observed");
        Self { connection, before_commit, depth }
    }

    /// Records each row written into `table` on `event` with the depth of
    /// the marked writes open then.
    fn observe(&mut self, table: &str, event: &str) {
        let row = if event == "DELETE" { "OLD" } else { "NEW" };
        self.connection
            .batch_execute(&format!(
                "CREATE TRIGGER {table}_{event}_observed AFTER {event} ON {table} BEGIN
                   INSERT INTO observed VALUES ('{table}', {row}.user_id, derived_depth());
                 END;"
            ))
            .expect("observer");
    }

    fn observed(&mut self) -> Vec<(String, i32, i32)> {
        observed::table
            .select((observed::relation, observed::user_id, observed::depth))
            .load(&mut self.connection)
            .expect("observed rows")
    }

    fn transaction(&mut self, writes: &str) -> QueryResult<()> {
        transaction(&mut self.connection, &self.before_commit, writes)
    }
}

/// The construct, name and table of every object the replica leaves to the
/// server, in report order.
fn left_to_server_with(pg: &str, options: &Pg2SqliteOptions) -> Vec<(String, String, String)> {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("fixture parses")
        .translate_with_report(options)
        .expect("fixture translates")
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, name, table, .. } => {
                    Some((construct, name, table))
                }
                _ => None,
            }
        })
        .collect()
}

fn left_to_server(pg: &str) -> Vec<(String, String, String)> {
    left_to_server_with(pg, &replica_options())
}

fn owned(entries: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    entries
        .iter()
        .map(|(construct, name, table)| {
            ((*construct).to_owned(), (*name).to_owned(), (*table).to_owned())
        })
        .collect()
}

fn granted(connection: &mut SqliteConnection) -> Vec<(i32, i32, String)> {
    grants::table
        .select((grants::organization_id, grants::user_id, grants::role))
        .order((grants::organization_id, grants::user_id))
        .load(connection)
        .expect("grants")
}

#[test]
fn the_founding_grant_is_derived_on_the_replica_between_the_marks() {
    let mut replica = Replica::new(FOUNDING, &replica_options());
    replica.observe("grants", "INSERT");
    replica
        .transaction(
            "INSERT INTO organizations (id, created_by_id) VALUES (1, 2);
             INSERT INTO memberships (organization_id, user_id) VALUES (1, 2);",
        )
        .expect("the founding commits");
    replica
        .transaction(
            "INSERT INTO organizations (id, created_by_id) VALUES (3, 9);
             INSERT INTO grants (organization_id, user_id, role) VALUES (3, 5, 'admin');",
        )
        .expect("a grant the client writes satisfies the check");

    assert_eq!(
        granted(&mut replica.connection),
        [(1, 2, "admin".to_owned()), (3, 5, "admin".to_owned())]
    );
    assert_eq!(replica.observed(), [("grants".to_owned(), 2, 1), ("grants".to_owned(), 5, 0)]);
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);
}

#[test]
fn the_founding_check_still_refuses_an_organization_nobody_founds() {
    let mut replica = Replica::new(FOUNDING, &replica_options());
    let error = replica
        .transaction(
            "INSERT INTO organizations (id, created_by_id) VALUES (1, 2);
             INSERT INTO memberships (organization_id, user_id) VALUES (1, 7);",
        )
        .expect_err("a member who did not create the organization gets no grant")
        .to_string();
    let refused = postgres_error(&error).unwrap_or_else(|| panic!("no refusal: {error}"));
    assert_eq!(
        (refused.sqlstate(), refused.message()),
        (pg::CHECK_VIOLATION, "organization requires an admin")
    );
}

#[test]
fn every_trigger_and_key_action_runs_its_writes_between_the_marks() {
    let mut replica = Replica::new(MEMBERSHIPS, &replica_options());
    replica.observe("grants", "INSERT");
    replica.observe("grants", "DELETE");
    replica.observe("team_members", "DELETE");
    replica
        .transaction(
            "INSERT INTO organizations (id) VALUES (1);
             INSERT INTO memberships (organization_id, user_id) VALUES (1, 7);
             INSERT INTO team_members (team_id, organization_id, user_id) VALUES (3, 1, 7);",
        )
        .expect("seed");
    assert_eq!(granted(&mut replica.connection), [(1, 7, "member".to_owned())]);

    replica
        .transaction("DELETE FROM memberships WHERE organization_id = 1 AND user_id = 7;")
        .expect("the membership goes");
    assert_eq!(granted(&mut replica.connection), Vec::new());
    let teamed: i64 =
        team_members::table.count().get_result(&mut replica.connection).expect("count");
    assert_eq!(teamed, 0, "the replica cascades the team membership");
    let mut observed = replica.observed();
    observed.sort();
    assert_eq!(
        observed,
        [
            ("grants".to_owned(), 7, 1),
            ("grants".to_owned(), 7, 1),
            ("team_members".to_owned(), 7, 1)
        ]
    );
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);
}

#[test]
fn no_key_is_left_to_the_server_for_the_rows_its_action_writes() {
    assert_eq!(left_to_server(MEMBERSHIPS), owned(&[]));
}

#[test]
fn without_the_option_the_replica_runs_the_cascade_too() {
    let mut replica = Replica::new(MEMBERSHIPS, &Pg2SqliteOptions::default());
    replica.observe("grants", "INSERT");
    replica
        .transaction(
            "INSERT INTO organizations (id) VALUES (1);
             INSERT INTO memberships (organization_id, user_id) VALUES (1, 7);
             INSERT INTO team_members (team_id, organization_id, user_id) VALUES (3, 1, 7);
             DELETE FROM memberships WHERE organization_id = 1 AND user_id = 7;",
        )
        .expect("the membership comes and goes");
    let teamed: i64 =
        team_members::table.count().get_result(&mut replica.connection).expect("count");
    assert_eq!(teamed, 0);
    assert_eq!(replica.observed(), [("grants".to_owned(), 7, 0)], "nothing is marked");
}

#[test]
fn an_instead_of_trigger_writes_the_views_own_rows_unmarked() {
    let pg = "
CREATE TABLE organizations (id INTEGER PRIMARY KEY);
CREATE TABLE grants (organization_id INTEGER NOT NULL, user_id INTEGER NOT NULL,
  role TEXT NOT NULL, PRIMARY KEY (organization_id, user_id));
CREATE VIEW members AS SELECT organization_id, user_id FROM grants;
CREATE FUNCTION insert_member() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO grants (organization_id, user_id, role) VALUES (NEW.organization_id, NEW.user_id, 'member');
  RETURN NEW;
END
$$;
CREATE TRIGGER members_insert INSTEAD OF INSERT ON members
  FOR EACH ROW EXECUTE FUNCTION insert_member();
";
    let mut replica = Replica::new(pg, &replica_options());
    replica.observe("grants", "INSERT");
    replica
        .transaction("INSERT INTO members (organization_id, user_id) VALUES (1, 7);")
        .expect("a write through the view");
    assert_eq!(replica.observed(), [("grants".to_owned(), 7, 0)]);
}

/// Whether parsing or translating `pg` for a replica fails.
fn replica_refuses(pg: &str) -> bool {
    Pg2Sqlite::default()
        .sql(pg)
        .and_then(|parsed| parsed.translate_to_sql(&replica_options()))
        .is_err()
}

#[test]
fn a_trigger_sqlite_cannot_run_is_refused() {
    let in_other_language = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE FUNCTION scripted() RETURNS TRIGGER LANGUAGE plv8 AS $$ return NEW; $$;
CREATE TRIGGER notes_scripted BEFORE INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION scripted();
";
    assert!(replica_refuses(in_other_language));
    let unparsable_plpgsql = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE FUNCTION broken() RETURNS TRIGGER LANGUAGE plpgsql AS $$ BEGIN INSERT INTO; END $$;
CREATE TRIGGER notes_broken BEFORE INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION broken();
";
    assert!(replica_refuses(unparsable_plpgsql));
    let unparsable_sql = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE FUNCTION broken_helper() RETURNS VOID LANGUAGE sql AS $$ INSERT INTO $$;
CREATE FUNCTION calls_broken() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  PERFORM broken_helper();
  RETURN NULL;
END
$$;
CREATE TRIGGER notes_broken AFTER INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION calls_broken();
";
    assert!(replica_refuses(unparsable_sql));
    let built_at_run_time = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE FUNCTION built() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  EXECUTE 'DELETE FROM notes WHERE id = ' || NEW.id;
  RETURN NULL;
END
$$;
CREATE TRIGGER notes_built AFTER INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION built();
";
    assert!(replica_refuses(built_at_run_time));
    let missing_function = "
CREATE TABLE notes (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL);
CREATE TRIGGER notes_missing AFTER INSERT ON notes
  FOR EACH ROW EXECUTE FUNCTION missing_function();
";
    assert!(replica_refuses(missing_function));
}

#[test]
fn a_key_that_changes_child_rows_runs_marked_and_a_plain_key_still_refuses() {
    let pg = "
CREATE TABLE folders (id INTEGER PRIMARY KEY);
CREATE TABLE documents (id INTEGER PRIMARY KEY,
  folder_id INTEGER REFERENCES folders (id) ON DELETE SET NULL,
  origin_id INTEGER NOT NULL CONSTRAINT documents_origin REFERENCES folders (id) ON UPDATE RESTRICT);
";
    assert_eq!(left_to_server(pg), owned(&[]));

    let mut replica = Replica::new(pg, &replica_options());
    diesel::insert_into(folders::table)
        .values(&vec![folders::id.eq(1), folders::id.eq(2)])
        .execute(&mut replica.connection)
        .expect("folders");
    diesel::insert_into(documents::table)
        .values((documents::id.eq(1), documents::folder_id.eq(1), documents::origin_id.eq(2)))
        .execute(&mut replica.connection)
        .expect("document");
    diesel::delete(folders::table.find(1)).execute(&mut replica.connection).expect("folder delete");
    let folder: Option<i32> = documents::table
        .find(1)
        .select(documents::folder_id)
        .first(&mut replica.connection)
        .expect("doc");
    assert_eq!(folder, None);
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);

    let refused = diesel::delete(folders::table.find(2))
        .execute(&mut replica.connection)
        .expect_err("documents_origin stays");
    assert!(refused.to_string().contains("FOREIGN KEY constraint failed"), "{refused}");
}

#[test]
fn a_column_keeps_its_other_options_when_its_key_is_left_out() {
    let pg = "
CREATE TABLE folders (id INTEGER PRIMARY KEY);
CREATE TABLE documents (id INTEGER PRIMARY KEY,
  folder_id INTEGER REFERENCES folders (id) ON DELETE CASCADE NOT NULL,
  origin_id INTEGER NOT NULL);
";
    let options = replica_options().with_foreign_keys_omitted();
    assert_eq!(
        left_to_server_with(pg, &options),
        owned(&[("FOREIGN KEY", "(folder_id) REFERENCES folders", "documents")]),
    );
    let mut connection = Replica::new(pg, &options).connection;
    let refused = diesel::insert_into(documents::table)
        .values((
            documents::id.eq(1),
            documents::folder_id.eq(None::<i32>),
            documents::origin_id.eq(1),
        ))
        .execute(&mut connection)
        .expect_err("NOT NULL stays");
    assert!(refused.to_string().contains("NOT NULL constraint failed"), "{refused}");
}

#[test]
fn an_added_key_that_cascades_leaves_its_check_and_runs_its_cascade() {
    let pg = "
CREATE TABLE folders (id INTEGER PRIMARY KEY);
CREATE TABLE documents (id INTEGER PRIMARY KEY, folder_id INTEGER, origin_id INTEGER NOT NULL);
ALTER TABLE documents ADD CONSTRAINT documents_folder
  FOREIGN KEY (folder_id) REFERENCES folders (id) ON DELETE CASCADE;
";
    assert_eq!(left_to_server(pg), owned(&[("FOREIGN KEY", "documents_folder", "documents")]));
    let mut replica = Replica::new(pg, &replica_options());
    replica
        .transaction(
            "INSERT INTO documents (id, folder_id, origin_id) VALUES (2, 9, 1);
             INSERT INTO folders (id) VALUES (1);
             INSERT INTO documents (id, folder_id, origin_id) VALUES (1, 1, 1);
             DELETE FROM folders WHERE id = 1;",
        )
        .expect("the server checks the key, and the replica cascades the delete");
    let documents: Vec<i32> =
        documents::table.select(documents::id).load(&mut replica.connection).expect("documents");
    assert_eq!(documents, [2]);
}

#[test]
fn a_deferred_key_beside_a_cascade_of_the_same_row_reads_the_cascaded_rows() {
    for constraint in [
        "CONSTRAINT documents_folder_archive FOREIGN KEY (folder_id, folder_archived)
           REFERENCES folders (id, archived) DEFERRABLE INITIALLY DEFERRED,",
        "CONSTRAINT documents_folder_deferred FOREIGN KEY (folder_id) REFERENCES folders
           DEFERRABLE INITIALLY DEFERRED,",
    ] {
        let pg = format!(
            "CREATE TABLE folders (id INTEGER PRIMARY KEY, owner_id INTEGER NOT NULL,
               archived BOOLEAN NOT NULL DEFAULT FALSE, UNIQUE (owner_id, id),
               UNIQUE (id, archived));
             CREATE TABLE documents (id INTEGER PRIMARY KEY, folder_id INTEGER,
               origin_id INTEGER NOT NULL, owner_id INTEGER,
               folder_archived BOOLEAN NOT NULL DEFAULT FALSE, {constraint}
               CONSTRAINT documents_folder FOREIGN KEY (owner_id, folder_id)
                 REFERENCES folders (owner_id, id) ON DELETE CASCADE);"
        );
        assert_eq!(left_to_server(&pg), owned(&[]));
        let mut replica = Replica::new(&pg, &replica_options());
        replica
            .transaction(
                "INSERT INTO folders (id, owner_id) VALUES (1, 7);
                 INSERT INTO documents (id, folder_id, origin_id, owner_id) VALUES (1, 1, 1, 7);",
            )
            .expect("seed");
        replica
            .transaction("DELETE FROM folders WHERE id = 1;")
            .unwrap_or_else(|error| panic!("{constraint}: {error}"));
        let left: i64 =
            documents::table.count().get_result(&mut replica.connection).expect("count");
        assert_eq!(left, 0, "{constraint}");
    }
}

#[test]
fn a_deferred_key_beside_a_cascade_of_another_row_is_kept() {
    let pg = "
CREATE TABLE folders (id INTEGER PRIMARY KEY);
CREATE TABLE documents (id INTEGER PRIMARY KEY, folder_id INTEGER,
  origin_id INTEGER NOT NULL REFERENCES folders (id) ON DELETE CASCADE,
  CONSTRAINT documents_folder FOREIGN KEY (folder_id) REFERENCES folders (id)
    DEFERRABLE INITIALLY DEFERRED);
";
    assert_eq!(left_to_server(pg), owned(&[]));
    let mut replica = Replica::new(pg, &replica_options());
    replica
        .transaction(
            "INSERT INTO folders (id) VALUES (1), (2);
             INSERT INTO documents (id, folder_id, origin_id) VALUES (1, 1, 2);",
        )
        .expect("seed");
    let refused = replica
        .transaction("DELETE FROM folders WHERE id = 1;")
        .expect_err("the cascade removes documents of folder 2 only");
    assert!(refused.to_string().contains("FOREIGN KEY constraint failed"), "{refused}");
}

/// Parents whose deferred check refuses a parent marked done with an empty
/// child, children whose key into the parent cascades the parent's state,
/// and an acting role writing both.
const CASCADED_STATES: &str = "
CREATE ROLE postgres SUPERUSER;
CREATE ROLE app NOLOGIN;
CREATE TABLE parents (id INT PRIMARY KEY, state TEXT NOT NULL, UNIQUE (id, state));
CREATE TABLE children (
    id INT PRIMARY KEY,
    parent_id INT NOT NULL,
    parent_state TEXT NOT NULL,
    item INT,
    FOREIGN KEY (parent_id, parent_state) REFERENCES parents (id, state) ON UPDATE CASCADE
);
CREATE FUNCTION check_parent() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    IF NEW.state = 'done' AND EXISTS (
        SELECT 1 FROM children child WHERE child.parent_id = NEW.id AND child.item IS NULL
    ) THEN
        RAISE EXCEPTION 'parent % is done with an empty child', NEW.id USING ERRCODE = 'check_violation';
    END IF;
    RETURN NULL;
END;
$$;
CREATE CONSTRAINT TRIGGER parents_check AFTER UPDATE ON parents
    DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION check_parent();
GRANT SELECT, INSERT, UPDATE (state) ON parents TO app;
GRANT SELECT, INSERT, UPDATE (item) ON children TO app;
";

#[test]
fn a_check_beside_a_marked_cascade_keeps_its_refusal() {
    let deployment = Deployment::new("postgres", ["app"], []).expect("a valid deployment");
    let options = replica_options()
        .with_deployment(deployment)
        .with_acting_role("app")
        .with_rls_audit_table_name("rls_audit");
    assert_eq!(left_to_server_with(CASCADED_STATES, &options), owned(&[]));
    let mut replica = Replica::new(CASCADED_STATES, &options);
    replica
        .transaction(
            "INSERT INTO parents (id, state) VALUES (1, 'open');
             INSERT INTO children (id, parent_id, parent_state, item) VALUES (1, 1, 'open', NULL);",
        )
        .expect("seed");
    let error = replica
        .transaction("UPDATE parents SET state = 'done' WHERE id = 1;")
        .expect_err("a parent with an empty child cannot be done")
        .to_string();
    let refused = postgres_error(&error).unwrap_or_else(|| panic!("no refusal: {error}"));
    assert_eq!(
        (refused.sqlstate(), refused.message()),
        (pg::CHECK_VIOLATION, "parent 1 is done with an empty child"),
    );
}

/// The `parent_id` of every child, `NULL` spelled out, in `id` order.
fn child_parents(connection: &mut SqliteConnection) -> Option<String> {
    diesel::select(diesel::dsl::sql::<diesel::sql_types::Nullable<diesel::sql_types::Text>>(
        "(SELECT group_concat(coalesce(parent_id, 'NULL'), ',') FROM (SELECT parent_id FROM \
         children ORDER BY id))",
    ))
    .get_result(connection)
    .expect("children")
}

#[test]
fn a_deferred_key_reads_the_rows_another_key_action_wrote() {
    for (action, pg, seed, write, parents) in [
        (
            "a sibling ON UPDATE CASCADE",
            "CREATE TABLE parents (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL,
               UNIQUE (id, revision));
             CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL,
               revision INTEGER NOT NULL,
               FOREIGN KEY (parent_id) REFERENCES parents (id) ON UPDATE CASCADE,
               FOREIGN KEY (parent_id, revision) REFERENCES parents (id, revision)
                 DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO parents VALUES (1, 5); INSERT INTO children VALUES (1, 1, 5);",
            "UPDATE parents SET id = 3 WHERE id = 1;",
            Some("3"),
        ),
        (
            "a sibling ON DELETE SET NULL",
            "CREATE TABLE parents (id INTEGER PRIMARY KEY, revision INTEGER NOT NULL,
               UNIQUE (id, revision));
             CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER,
               revision INTEGER NOT NULL,
               FOREIGN KEY (parent_id) REFERENCES parents (id) ON DELETE SET NULL,
               FOREIGN KEY (parent_id, revision) REFERENCES parents (id, revision)
                 DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO parents VALUES (1, 5); INSERT INTO children VALUES (1, 1, 5);",
            "DELETE FROM parents WHERE id = 1;",
            Some("NULL"),
        ),
        (
            "an ON DELETE CASCADE through another table",
            "CREATE TABLE parents (id INTEGER PRIMARY KEY);
             CREATE TABLE links (id INTEGER PRIMARY KEY,
               parent_id INTEGER NOT NULL REFERENCES parents (id) ON DELETE CASCADE,
               UNIQUE (id, parent_id));
             CREATE TABLE children (id INTEGER PRIMARY KEY, link_id INTEGER NOT NULL,
               parent_id INTEGER NOT NULL,
               FOREIGN KEY (link_id, parent_id) REFERENCES links (id, parent_id)
                 ON DELETE CASCADE,
               FOREIGN KEY (parent_id) REFERENCES parents (id) DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO parents VALUES (1); INSERT INTO links VALUES (1, 1);
             INSERT INTO children VALUES (1, 1, 1);",
            "DELETE FROM parents WHERE id = 1;",
            None,
        ),
        (
            "a sibling ON DELETE SET DEFAULT",
            "CREATE TABLE parents (id INTEGER PRIMARY KEY);
             CREATE TABLE children (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL DEFAULT 0,
               FOREIGN KEY (parent_id) REFERENCES parents (id) ON DELETE SET DEFAULT,
               FOREIGN KEY (parent_id) REFERENCES parents (id) DEFERRABLE INITIALLY DEFERRED);",
            "INSERT INTO parents VALUES (0), (1); INSERT INTO children VALUES (1, 1);",
            "DELETE FROM parents WHERE id = 1;",
            Some("0"),
        ),
    ] {
        assert_eq!(left_to_server(pg), owned(&[]), "{action}");
        let mut replica = Replica::new(pg, &replica_options());
        replica.transaction(seed).expect("seed");
        replica.transaction(write).unwrap_or_else(|error| panic!("{action}: {error}"));
        assert_eq!(child_parents(&mut replica.connection).as_deref(), parents, "{action}");
        assert_eq!(replica.depth.load(Ordering::Relaxed), 0, "{action}");
    }
}

#[test]
fn a_cycle_of_key_actions_is_refused() {
    let refusal = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE left_nodes (id INTEGER PRIMARY KEY, right_id INTEGER);
             CREATE TABLE right_nodes (id INTEGER PRIMARY KEY,
               left_id INTEGER REFERENCES left_nodes (id) ON DELETE CASCADE);
             ALTER TABLE left_nodes ADD FOREIGN KEY (right_id) REFERENCES right_nodes (id)
               ON DELETE CASCADE;",
        )
        .expect("fixture parses")
        .translate_to_sql(&replica_options())
        .expect_err("SQLite fires a trigger once in a chain")
        .to_string();
    assert!(refusal.contains("leads back to its own trigger"), "{refusal}");
}

#[test]
fn an_added_key_without_actions_writing_rows_is_refused() {
    let refusal = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE right_nodes (id INTEGER PRIMARY KEY);
             CREATE TABLE left_nodes (id INTEGER PRIMARY KEY, right_id INTEGER);
             ALTER TABLE left_nodes ADD FOREIGN KEY (right_id) REFERENCES right_nodes (id);",
        )
        .expect("fixture parses")
        .translate_to_sql(&replica_options())
        .expect_err("SQLite adds no key to a table it already created")
        .to_string();
    assert!(refusal.contains("has no SQLite equivalent"), "{refusal}");
}

diesel::table! {
    /// The nodes of the archive fixture.
    nodes (id) {
        /// The node.
        id -> Integer,
        /// The node's parent.
        parent_id -> Nullable<Integer>,
        /// When the node was archived itself.
        archived_at -> Nullable<Text>,
        /// Whether the parent is archived, cascaded from it.
        parent_archived -> Bool,
        /// Whether the node is archived through its parent.
        inherits_archive -> Bool,
        /// Whether the node is archived.
        archived -> Bool,
    }
}

const ARCHIVE: &str = "
CREATE TABLE nodes (
  id INT PRIMARY KEY,
  parent_id INT,
  archived_at TIMESTAMPTZ,
  parent_archived BOOLEAN NOT NULL DEFAULT FALSE,
  inherits_archive BOOLEAN NOT NULL DEFAULT FALSE,
  archived BOOLEAN GENERATED ALWAYS AS (archived_at IS NOT NULL OR inherits_archive) STORED NOT NULL,
  UNIQUE (id, archived),
  CHECK (inherits_archive = parent_archived),
  FOREIGN KEY (parent_id, parent_archived) REFERENCES nodes (id, archived)
    ON UPDATE CASCADE DEFERRABLE INITIALLY DEFERRED
);
CREATE FUNCTION inherit_archive() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  NEW.inherits_archive := NEW.parent_archived;
  RETURN NEW;
END
$$;
CREATE TRIGGER nodes_inherit_archive BEFORE UPDATE OF parent_archived ON nodes
  FOR EACH ROW WHEN (OLD.parent_archived IS DISTINCT FROM NEW.parent_archived)
  EXECUTE FUNCTION inherit_archive();
";

impl Replica {
    /// Runs `writes` in one transaction committed through the statements a
    /// `COMMIT` runs first.
    fn commit(
        &mut self,
        writes: impl FnOnce(&mut SqliteConnection) -> QueryResult<()>,
    ) -> QueryResult<()> {
        let before_commit = &self.before_commit;
        self.connection.transaction(|connection| {
            writes(connection)?;
            // The translator's own statements, which no typed query expresses.
            before_commit.iter().try_for_each(|statement| connection.batch_execute(statement))
        })
    }
}

/// Archives node 1 of the archive fixture and its descendants 2 and 3, and
/// answers the archive columns of each node.
fn archive_three_generations(replica: &mut Replica) -> Vec<(i32, bool, bool, bool)> {
    replica
        .commit(|connection| {
            diesel::insert_into(nodes::table)
                .values(&vec![
                    (nodes::id.eq(1), nodes::parent_id.eq(None)),
                    (nodes::id.eq(2), nodes::parent_id.eq(Some(1))),
                    (nodes::id.eq(3), nodes::parent_id.eq(Some(2))),
                ])
                .execute(connection)
                .map(drop)
        })
        .expect("seed");
    replica
        .commit(|connection| {
            diesel::update(nodes::table.find(1))
                .set(nodes::archived_at.eq("2000-01-01 00:00:00.000000+00:00"))
                .execute(connection)
                .map(drop)
        })
        .expect("PostgreSQL archives a node with children");
    nodes::table
        .select((nodes::id, nodes::parent_archived, nodes::inherits_archive, nodes::archived))
        .order(nodes::id)
        .load(&mut replica.connection)
        .expect("nodes")
}

const ARCHIVED: [(i32, bool, bool, bool); 3] =
    [(1, false, false, true), (2, true, true, true), (3, true, true, true)];

#[test]
fn a_cascade_into_a_generated_key_column_reaches_the_row_its_before_trigger_completes() {
    let mut replica = Replica::new(ARCHIVE, &replica_options());
    assert_eq!(archive_three_generations(&mut replica), ARCHIVED);
    assert_eq!(replica.depth.load(Ordering::Relaxed), 0);
}

#[test]
fn a_connection_running_only_the_script_cascades_through_a_merged_trigger_frame() {
    let rooted = ARCHIVE.replacen(
        "  id INT PRIMARY KEY,\n",
        "  id INT PRIMARY KEY,\n  root BOOLEAN GENERATED ALWAYS AS (parent_id IS NULL) STORED,\n",
        1,
    );
    assert_ne!(rooted, ARCHIVE);
    let audited = format!(
        "{rooted}
CREATE TABLE audit (id INTEGER PRIMARY KEY GENERATED ALWAYS AS IDENTITY, node INT NOT NULL);
CREATE FUNCTION record_audit() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  INSERT INTO audit (node) VALUES (NEW.id);
  RETURN NULL;
END
$$;
CREATE TRIGGER nodes_audit AFTER UPDATE ON nodes FOR EACH ROW EXECUTE FUNCTION record_audit();
"
    );
    let connection = SqliteConnection::establish(":memory:").expect("open the replica");
    let mut replica = Replica::on(connection, &audited, &replica_options());
    assert_eq!(archive_three_generations(&mut replica), ARCHIVED);
}
