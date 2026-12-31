//! One translation serving every acting role of the deployment, the role read
//! from a function each connection registers.

use core::cell::{Cell, RefCell};

use diesel::{SqliteConnection, connection::SimpleConnection};
use pg2sqlite::prelude::{
    Error, Pg2Sqlite, Pg2SqliteOptions, Placement, RolePermissions, Script, TranslationManifest,
    Translator, UuidRepresentation,
};
use pg2sqlite_runtime::statement_refusals::Authorizer;
use sql_traits::structs::Deployment;
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::{
    helpers::{
        self,
        acting::ActingAs,
        catalogs::BothCatalogs,
        raw_query::{execute, query_row, query_value},
    },
    support::transaction::transaction,
};

diesel::define_sql_function! {
    /// The role the connection acts as.
    fn request_role() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::define_sql_function! {
    /// Whether the current write is exempt from the policies.
    fn write_is_exempt() -> diesel::sql_types::Bool;
}

thread_local! {
    static ROLE: RefCell<Option<String>> = const { RefCell::new(None) };
    static EXEMPT: Cell<bool> = const { Cell::new(false) };
}

const ROLES: &str = "CREATE ROLE gateway; CREATE ROLE alice; CREATE ROLE bob;";

const NOTES: &str = "
CREATE TABLE notes (id INT PRIMARY KEY, author TEXT NOT NULL, body TEXT NOT NULL);
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY notes_own ON notes USING (author = current_user) WITH CHECK (author = current_user);
GRANT SELECT, INSERT, UPDATE, DELETE ON notes TO alice, bob;";

/// A deployment logging in as `gateway` and acting as `alice` or `bob`.
fn served_roles() -> Deployment {
    Deployment::new("gateway", ["alice", "bob"], []).expect("a valid deployment")
}

pub(crate) fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(served_roles())
        .with_runtime_role_function("request_role")
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("write_is_exempt")
}

/// The batch declaring the roles and running `sql`.
pub(crate) fn batch(sql: &str) -> BothCatalogs {
    BothCatalogs::default().sql(ROLES).and_then(|batch| batch.sql(sql)).expect("parse")
}

/// The refusal translating `sql` raises over both catalogs.
pub(crate) fn refusal(sql: &str, options: &Pg2SqliteOptions) -> String {
    match batch(sql).translate(options) {
        Ok(script) => panic!("translated to {}", joined(&script)),
        Err(error) => error.to_string(),
    }
}

fn joined(script: &Script) -> String {
    script.iter().map(ToString::to_string).collect::<Vec<_>>().join(";\n")
}

/// A replica of `sql`, whose connection answers its role from [`act_as`].
pub(crate) fn replica(sql: &str) -> SqliteConnection {
    replica_with(sql, &options())
}

/// [`replica`] translated under `options`.
pub(crate) fn replica_with(sql: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    hosting(&batch(sql).translate(options).unwrap_or_else(|error| panic!("{error}")))
}

/// A connection having run `script` with its functions registered.
pub(crate) fn hosting(script: &Script) -> SqliteConnection {
    let mut connection = helpers::establish_connection();
    script.register_functions(&mut connection).expect("register the client functions");
    register(&mut connection);
    for statement in script.iter() {
        let statement = statement.to_string();
        execute(&mut connection, &statement, [])
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Registers on `connection` the functions [`options`] name.
pub(crate) fn register(connection: &mut SqliteConnection) {
    request_role_utils::register_nondeterministic_impl(connection, || {
        ROLE.with_borrow(Clone::clone)
    })
    .expect("register request_role");
    write_is_exempt_utils::register_nondeterministic_impl(connection, || EXEMPT.get())
        .expect("register write_is_exempt");
}

/// Makes the connections of this thread act as `role`.
pub(crate) fn act_as(role: Option<&str>) {
    ROLE.set(role.map(str::to_owned));
}

/// Makes `connection` act as `role` under the authorizer of its refusals.
pub(crate) fn authorize(connection: &mut SqliteConnection, role: &str) -> Authorizer {
    act_as(Some(role));
    connection.remove_authorizer();
    let authorizer = Authorizer::load(connection, role).expect("a declared role");
    authorizer.install(connection);
    authorizer
}

/// Exempts the writes of this thread's connections from the policies, or not.
pub(crate) fn exempt(exempt: bool) {
    EXEMPT.set(exempt);
}

/// Runs `sql` as a delivery the policies do not bind.
pub(crate) fn deliver(connection: &mut SqliteConnection, sql: &str) {
    EXEMPT.set(true);
    let written = execute(connection, sql, []);
    EXEMPT.set(false);
    written.unwrap_or_else(|error| panic!("{error}\n{sql}"));
}

pub(crate) fn count(connection: &mut SqliteConnection, sql: &str) -> i64 {
    query_value(connection, sql, []).unwrap_or_else(|error| panic!("{error}\n{sql}"))
}

/// A replica of [`NOTES`] holding a note of each acting role and one of a role
/// the deployment does not declare.
fn notes() -> SqliteConnection {
    let mut connection = replica(NOTES);
    act_as(Some("alice"));
    deliver(
        &mut connection,
        "INSERT INTO notes_rls (id, author, body) \
         VALUES (1, 'alice', 'a'), (2, 'bob', 'b'), (3, 'mallory', 'm')",
    );
    connection
}

#[test]
fn one_script_serves_every_acting_role() {
    let mut connection = notes();
    for (role, own, other, new) in [("alice", 1, 2, 10), ("bob", 2, 1, 11)] {
        act_as(Some(role));
        assert_eq!(count(&mut connection, "SELECT count(*) FROM notes"), 1, "{role}");
        assert_eq!(count(&mut connection, "SELECT id FROM notes"), own, "{role}");
        execute(&mut connection, "UPDATE notes SET body = 'by ' || author", []).expect("update");
        execute(&mut connection, &format!("DELETE FROM notes WHERE id = {other}"), [])
            .expect("the delete skips the row the policy hides");
        execute(
            &mut connection,
            &format!("INSERT INTO notes (id, author, body) VALUES ({new}, '{role}', 'n')"),
            [],
        )
        .expect("a note of its own");
        let error = execute(
            &mut connection,
            "INSERT INTO notes (id, author, body) VALUES (20, 'mallory', 'n')",
            [],
        )
        .expect_err("a note of another author");
        assert!(error.to_string().contains("row-level security"), "{role}: {error}");
    }
    assert_eq!(count(&mut connection, "SELECT count(*) FROM notes_rls"), 5);
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM notes_rls WHERE body = 'by ' || author"),
        2
    );
}

#[test]
fn an_unknown_role_reads_and_writes_nothing() {
    let mut connection = notes();
    for role in [Some("mallory"), Some("gateway"), Some("ALICE"), Some(""), None] {
        act_as(role);
        for statement in [
            "SELECT count(*) FROM notes",
            "UPDATE notes SET body = 'taken'",
            "DELETE FROM notes",
            "INSERT INTO notes (id, author, body) VALUES (30, 'mallory', 'n')",
        ] {
            let error = query_value::<i64>(&mut connection, statement, [])
                .expect_err("an unknown role is refused");
            assert!(
                error.to_string().contains("request_role() answers no acting role"),
                "{role:?} running {statement}: {error}"
            );
        }
    }
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM notes_rls WHERE length(body) = 1"),
        3,
        "no write went through"
    );
}

#[test]
fn a_negated_policy_hides_every_row_from_an_unknown_role() {
    let mut connection = replica(
        "CREATE TABLE reviews (id INT PRIMARY KEY, author TEXT);
         ALTER TABLE reviews ENABLE ROW LEVEL SECURITY;
         CREATE POLICY others ON reviews USING (author IS DISTINCT FROM current_user);
         GRANT SELECT ON reviews TO alice, bob;",
    );
    act_as(Some("alice"));
    deliver(
        &mut connection,
        "INSERT INTO reviews_rls (id, author) VALUES (1, 'alice'), (2, 'bob')",
    );
    assert_eq!(count(&mut connection, "SELECT id FROM reviews"), 2);
    act_as(None);
    query_value::<i64>(&mut connection, "SELECT id FROM reviews", [])
        .expect_err("a connection answering no role is refused");
}

#[test]
fn every_spelling_of_the_acting_role_reads_the_function() {
    let mut connection = replica(
        "CREATE TABLE marks (id INT PRIMARY KEY);
         GRANT SELECT ON marks TO alice, bob;
         CREATE VIEW readings AS SELECT current_user::text AS a, current_role::text AS b,
           user::text AS c, current_setting('role') AS d, session_user::text AS e;
         GRANT SELECT ON readings TO alice, bob;",
    );
    for role in ["alice", "bob"] {
        act_as(Some(role));
        for column in ["a", "b", "c", "d"] {
            let read: String =
                query_value(&mut connection, &format!("SELECT {column} FROM readings"), [])
                    .unwrap_or_else(|error| panic!("{column}: {error}"));
            assert_eq!(read, role, "{column}");
        }
        let login: String =
            query_value(&mut connection, "SELECT e FROM readings", []).expect("the login role");
        assert_eq!(login, "gateway");
    }
}

#[test]
fn a_definer_body_reads_its_owner_and_the_selected_role() {
    let mut connection = replica(
        "CREATE ROLE keeper;
         CREATE TABLE posts (id INT PRIMARY KEY, author TEXT NOT NULL);
         CREATE TABLE audit (post INT PRIMARY KEY, actor TEXT NOT NULL, requester TEXT NOT NULL);
         CREATE FUNCTION audit_post() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
         BEGIN
           INSERT INTO public.audit VALUES (NEW.id, current_user, current_setting('role'));
           RETURN NULL;
         END
         $$;
         ALTER FUNCTION audit_post() OWNER TO keeper;
         CREATE TRIGGER posts_audited AFTER INSERT ON posts
           FOR EACH ROW EXECUTE FUNCTION audit_post();
         CREATE FUNCTION requester() RETURNS text LANGUAGE sql STABLE SECURITY DEFINER
           SET search_path = '' AS $$ SELECT current_setting('role') $$;
         ALTER TABLE posts ENABLE ROW LEVEL SECURITY;
         CREATE POLICY own ON posts USING (author = requester());
         GRANT INSERT ON audit TO keeper;
         GRANT SELECT, INSERT ON posts TO alice, bob;
         GRANT SELECT ON audit TO alice, bob;",
    );
    for (id, role) in [(1, "alice"), (2, "bob")] {
        act_as(Some(role));
        execute(
            &mut connection,
            &format!("INSERT INTO posts (id, author) VALUES ({id}, '{role}')"),
            [],
        )
        .unwrap_or_else(|error| panic!("{role}: {error}"));
        assert_eq!(count(&mut connection, "SELECT id FROM posts"), id, "{role}");
        let audited: String = query_value(
            &mut connection,
            &format!("SELECT actor || ' for ' || requester FROM audit WHERE post = {id}"),
            [],
        )
        .expect("the audited post");
        assert_eq!(audited, format!("keeper for {role}"));
    }
}

#[test]
fn statements_over_a_schema_read_the_function() {
    let schema = batch(NOTES).batch().build_schema().expect("schema");
    let script = Pg2Sqlite::default()
        .sql("INSERT INTO notes VALUES (1, current_user, 'n'); SELECT id FROM notes;")
        .expect("parse")
        .translate_with_schema(&schema, &options())
        .expect("translates");
    let sql = joined(&script);
    assert!(sql.contains("request_role()"), "{sql}");
}

/// The replica of `members_keep_admin`'s table holds the rows a role reads, so
/// the server checks what the trigger's owner reads past them.
#[test]
fn a_commit_over_a_schema_drains_the_checks_the_replica_queues() {
    let left_to_server = "
        CREATE ROLE checker BYPASSRLS;
        CREATE TABLE members (org INT, member TEXT, admin BOOLEAN, PRIMARY KEY (org, member));
        ALTER TABLE members ENABLE ROW LEVEL SECURITY;
        CREATE POLICY members_own ON members USING (member = current_user);
        GRANT SELECT, DELETE ON members TO alice, bob;
        GRANT SELECT ON members TO checker;
        CREATE FUNCTION keep_an_admin() RETURNS trigger
        LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
        BEGIN
          IF NOT EXISTS (SELECT 1 FROM public.members WHERE org = OLD.org AND admin) THEN
            RAISE EXCEPTION 'organization % would lose its last admin', OLD.org;
          END IF;
          RETURN NULL;
        END $$;
        ALTER FUNCTION keep_an_admin() OWNER TO checker;
        CREATE CONSTRAINT TRIGGER members_keep_admin AFTER DELETE ON members
          DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION keep_an_admin();";
    let kept = "
        CREATE FUNCTION admins_stay() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN
          IF OLD.admin THEN RAISE EXCEPTION 'an admin stays'; END IF;
          RETURN NULL;
        END $$;
        CREATE CONSTRAINT TRIGGER members_stay AFTER DELETE ON members
          DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION admins_stay();";
    for (triggers, drains) in
        [(left_to_server.to_owned(), false), (format!("{left_to_server}{kept}"), true)]
    {
        let schema = batch(&triggers).batch().build_schema().expect("schema");
        let script = Pg2Sqlite::default()
            .sql("BEGIN; DELETE FROM members WHERE org = 1; DELETE FROM members; COMMIT;")
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .expect("translates");
        assert_eq!(!script.before_commit.is_empty(), drains, "{}", joined(&script));
    }
}

#[test]
fn the_manifest_is_the_one_each_role_gets() {
    let sql = format!(
        "{NOTES} CREATE TABLE tags (id INT PRIMARY KEY); GRANT SELECT ON tags TO alice, bob;"
    );
    let (_, mut together) = batch(&sql).translate_with_manifest(&options()).expect("translates");
    assert_eq!(batch(&sql).translation_manifest(&options()).expect("a manifest"), together);
    let clear_permissions = |manifest: &mut TranslationManifest| {
        manifest.tables.iter_mut().for_each(|table| table.permissions.clear());
    };
    clear_permissions(&mut together);
    for role in ["alice", "bob"] {
        let alone = Pg2SqliteOptions::default()
            .with_deployment(served_roles())
            .acting_as(role)
            .with_rls_audit_table_name("rls_audit")
            .with_rls_exemption_function("write_is_exempt");
        let mut alone = batch(&sql).translation_manifest(&alone).expect("a manifest");
        clear_permissions(&mut alone);
        assert_eq!(alone, together, "{role}");
    }
}

#[test]
fn the_manifest_lists_what_each_role_holds() {
    let source = format!(
        "{CODED}
         CREATE TABLE sealed (id INT PRIMARY KEY);
         GRANT INSERT ON sealed TO alice;
         CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         GRANT SELECT ON tags TO alice, bob;
         CREATE VIEW shown AS SELECT id, label FROM tags;
         GRANT SELECT, UPDATE (label) ON shown TO alice;
         GRANT SELECT (id), DELETE ON shown TO bob;"
    );
    let manifest = batch(&source).translation_manifest(&options()).expect("a manifest");
    let held = |role: &str, [select, insert, update]: [&[&str]; 3], delete| {
        let names = |columns: &[&str]| columns.iter().map(ToString::to_string).collect();
        RolePermissions {
            role: role.to_owned(),
            select: names(select),
            insert: names(insert),
            update: names(update),
            delete,
            truncate: false,
        }
    };
    let table = |name: &str| {
        manifest.tables.iter().find(|table| table.logical == name).expect("the table is listed")
    };
    let every: &[&str] = &["id", "code", "slug"];
    let coded = table("coded");
    assert_eq!(coded.markers, ["pg2sqlite_unbound:bob"]);
    assert_eq!(
        coded.permissions,
        [
            held("alice", [every, every, every], true),
            held("bob", [&["id", "slug"], every, every], true)
        ]
    );
    let sealed = table("sealed");
    assert_eq!((sealed.physical.as_str(), sealed.markers.len()), ("sealed_rls", 0));
    assert_eq!(
        sealed.permissions,
        [held("alice", [&[], &["id"], &[]], false), held("bob", [&[], &[], &[]], false)]
    );
    let [shown] = manifest.views.as_slice() else { panic!("one view: {:?}", manifest.views) };
    assert_eq!((shown.name.as_str(), shown.placement), ("shown", Placement::Main));
    assert_eq!(
        shown.permissions,
        [
            held("alice", [&["id", "label"], &[], &["label"]], false),
            held("bob", [&["id"], &[], &[]], true)
        ]
    );
}

#[test]
fn a_generated_column_needs_its_inputs_read() {
    let priced = |key: &str, columns: &str| {
        format!(
            "CREATE TABLE priced (id INT PRIMARY KEY, price INT, note TEXT,
                                  doubled INT GENERATED ALWAYS AS (price * 2) STORED {key});
             GRANT SELECT ON priced TO alice;
             GRANT SELECT ({columns}) ON priced TO bob;"
        )
    };
    let indexed =
        format!("{} CREATE UNIQUE INDEX priced_doubled ON priced (doubled);", priced("", "id"));
    for sql in [priced("", "id, doubled"), priced("UNIQUE", "id"), indexed] {
        let refused = refusal(&sql, &options());
        assert!(refused.contains("generated column doubled of priced"), "{refused}");
        assert!(refused.contains("GRANT SELECT (price) ON priced TO bob"), "{refused}");
    }
    replica(&priced("", "id"));
    let mut connection = replica(&priced("UNIQUE", "id, price, doubled"));
    act_as(Some("bob"));
    deliver(&mut connection, "INSERT INTO priced_rls (id, price) VALUES (1, 4)");
    assert_eq!(count(&mut connection, "SELECT doubled FROM priced"), 8);
}

#[test]
fn roles_holding_different_grants_read_their_own_columns() {
    let mut connection = replica(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         GRANT SELECT ON tags TO alice;
         GRANT SELECT (id) ON tags TO bob;",
    );
    act_as(Some("alice"));
    deliver(&mut connection, "INSERT INTO tags_rls (id, label) VALUES (1, 'a')");
    assert_eq!(count(&mut connection, "SELECT count(label) FROM tags"), 1);
    act_as(Some("bob"));
    assert_eq!(count(&mut connection, "SELECT count(id) FROM tags"), 1);
    let refused = |role: &str, column: &str| {
        format!(
            "SELECT count(*) FROM pg2sqlite_statement_refusals WHERE role = '{role}' AND relation \
             = 'tags' AND command = 'SELECT' AND only_column = '{column}'"
        )
    };
    assert_eq!(count(&mut connection, &refused("bob", "label")), 1);
    assert_eq!(count(&mut connection, &refused("bob", "id")), 0);
    assert_eq!(count(&mut connection, &refused("alice", "label")), 0);
}

const LABELLED: &str = "
CREATE TABLE tags (id INT PRIMARY KEY, label TEXT NOT NULL CHECK (length(label) > 2));
GRANT SELECT, INSERT, UPDATE ON tags TO alice;
GRANT SELECT (id), INSERT, UPDATE ON tags TO bob;";

/// `users`, whose handles `alice` alone reads, and `posts` referencing them
/// by `key`.
fn authored(key: &str) -> String {
    format!(
        "CREATE TABLE users (id INT PRIMARY KEY, handle TEXT UNIQUE);
         GRANT SELECT, INSERT, UPDATE, DELETE ON users TO alice;
         GRANT SELECT (id) ON users TO bob;
         CREATE TABLE posts (id INT PRIMARY KEY, author TEXT REFERENCES users (handle) {key});
         GRANT SELECT, INSERT, UPDATE, DELETE ON posts TO alice, bob;"
    )
}

/// `users`, whose rows `alice` alone reads in full, and `posts` referencing
/// them.
const FOLLOWED: &str = "
CREATE TABLE users (id INT PRIMARY KEY, handle TEXT UNIQUE);
ALTER TABLE users ENABLE ROW LEVEL SECURITY;
CREATE POLICY every ON users TO alice USING (true);
CREATE POLICY own ON users TO bob USING (handle = 'bob');
GRANT SELECT, INSERT, UPDATE, DELETE ON users TO alice, bob;
CREATE TABLE posts (id INT PRIMARY KEY, author TEXT REFERENCES users (handle));
GRANT SELECT, INSERT, UPDATE, DELETE ON posts TO alice, bob;";

/// [`FOLLOWED`] with the rows `bob` misses kept from him by a restrictive
/// policy.
const RESTRICTED: &str = "
CREATE TABLE users (id INT PRIMARY KEY, handle TEXT UNIQUE);
ALTER TABLE users ENABLE ROW LEVEL SECURITY;
CREATE POLICY every ON users TO alice, bob USING (true);
CREATE POLICY own ON users AS RESTRICTIVE TO bob USING (handle = 'bob');
GRANT SELECT, INSERT, UPDATE, DELETE ON users TO alice, bob;
CREATE TABLE posts (id INT PRIMARY KEY, author TEXT REFERENCES users (handle));
GRANT SELECT, INSERT, UPDATE, DELETE ON posts TO alice, bob;";

const NO_AUTHOR: &str = "23503: insert or update on table \"posts\" violates foreign key \
                         constraint \"posts_author_fkey\"";

/// The error `sql` fails with, run as `role`.
fn failure(connection: &mut SqliteConnection, role: Option<&str>, sql: &str) -> String {
    act_as(role);
    match execute(connection, sql, []) {
        Ok(_) => panic!("{role:?} ran {sql}"),
        Err(error) => error.to_string(),
    }
}

/// What `role` reads under the authorizer, or the message refusing it.
fn read_as(connection: &mut SqliteConnection, role: &str, sql: &str) -> Result<i64, String> {
    let authorizer = authorize(connection, role);
    let read = query_value(connection, sql, [])
        .map_err(|error| authorizer.refusal(&error).unwrap_or_else(|| error.to_string()));
    connection.remove_authorizer();
    read
}

/// PostgreSQL checks the privileges of the policies binding the role alone.
#[test]
fn a_role_reads_past_what_another_roles_policy_reads() {
    const LINKS: &str = "CREATE TABLE links (id INT PRIMARY KEY, secret INT);";
    const OWN: &str = "CREATE POLICY own ON docs FOR SELECT TO bob USING (id > 1);";
    let secured = "ALTER TABLE links ENABLE ROW LEVEL SECURITY;
                   CREATE POLICY linked ON links FOR SELECT TO alice USING (id < 3);";
    let exists = "EXISTS (SELECT 1 FROM links WHERE links.id = docs.id)";
    let counted = "(SELECT count(*) AS count FROM links AS l) > 0";
    let hidden = "EXISTS (SELECT 1 FROM links l WHERE l.id = docs.id AND l.secret = 1)";
    for (grant, security, condition, alice) in [
        ("SELECT ON links TO alice", "", exists, 3),
        ("SELECT ON links TO alice", secured, exists, 2),
        ("SELECT ON links TO alice", secured, counted, 3),
        ("SELECT ON links TO alice; GRANT SELECT (id) ON links TO bob", "", hidden, 1),
    ] {
        let mut connection = replica(&format!(
            "{LINKS} {security} GRANT {grant};
             CREATE TABLE docs (id INT PRIMARY KEY);
             ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
             GRANT SELECT ON docs TO alice, bob;
             CREATE POLICY through ON docs FOR SELECT TO alice USING ({condition});
             {OWN}
             CREATE TABLE notes (id INT PRIMARY KEY);
             ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
             GRANT SELECT ON notes TO alice, bob;
             CREATE POLICY noted ON notes FOR SELECT USING (id IN (SELECT id FROM docs));"
        ));
        act_as(Some("alice"));
        deliver(
            &mut connection,
            "INSERT INTO links_rls (id, secret) VALUES (1, 1), (2, 2), (3, 3)",
        );
        deliver(&mut connection, "INSERT INTO docs_rls (id) VALUES (1), (2), (3)");
        deliver(&mut connection, "INSERT INTO notes_rls (id) VALUES (1), (2), (3)");
        for read in ["SELECT count(*) FROM docs", "SELECT count(id) FROM docs"] {
            assert_eq!(read_as(&mut connection, "alice", read), Ok(alice), "{condition} {read}");
            assert_eq!(read_as(&mut connection, "bob", read), Ok(2), "{condition} {read}");
        }
        assert_eq!(read_as(&mut connection, "bob", "SELECT count(id) FROM notes"), Ok(2));
        assert_eq!(
            read_as(&mut connection, "bob", "SELECT count(secret) FROM links"),
            Err("42501: permission denied for table links".to_owned())
        );
    }
}

/// An invoker view and an invoker function read as the role the policy binds,
/// and another view as its owner.
#[test]
fn a_policy_reads_through_a_view_or_function_as_its_role() {
    const FUNCTION: &str = "CREATE FUNCTION linked(wanted INT) RETURNS boolean
         LANGUAGE sql STABLE AS $$ SELECT EXISTS (SELECT 1 FROM links WHERE links.id = wanted) $$;";
    const VIEW: &str = "CREATE VIEW shown WITH (security_invoker = true) AS SELECT id FROM links;";
    const NESTED: &str = "CREATE VIEW inner_shown WITH (security_invoker = true) AS
             SELECT id FROM links;
         CREATE VIEW shown WITH (security_invoker = true) AS SELECT id FROM inner_shown;
         GRANT SELECT ON inner_shown TO alice, bob;";
    let exists = "EXISTS (SELECT 1 FROM shown WHERE shown.id = docs.id)";
    for (declared, condition, refusal) in [
        (
            "CREATE VIEW shown AS SELECT id FROM links; GRANT SELECT ON shown TO alice;".to_owned(),
            exists,
            "permission denied for view shown",
        ),
        (FUNCTION.to_owned(), "linked(id)", "permission denied for table links"),
        (
            format!("{VIEW} GRANT SELECT ON shown TO alice;"),
            exists,
            "permission denied for view shown",
        ),
        (
            format!("{VIEW} GRANT SELECT ON shown TO alice, bob;"),
            exists,
            "permission denied for table links",
        ),
        (
            format!("{NESTED} GRANT SELECT ON shown TO alice, bob;"),
            exists,
            "permission denied for table links",
        ),
    ] {
        for bound in ["alice", "alice, bob"] {
            let mut connection = replica(&format!(
                "CREATE TABLE links (id INT PRIMARY KEY, secret INT);
                 GRANT SELECT ON links TO alice;
                 {declared}
                 CREATE TABLE docs (id INT PRIMARY KEY);
                 ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
                 GRANT SELECT ON docs TO alice, bob;
                 CREATE POLICY through ON docs FOR SELECT TO {bound} USING ({condition});
                 CREATE POLICY own ON docs FOR SELECT TO bob USING (id > 1);"
            ));
            act_as(Some("alice"));
            deliver(&mut connection, "INSERT INTO links_rls (id, secret) VALUES (1, 1)");
            deliver(&mut connection, "INSERT INTO docs_rls (id) VALUES (1), (2), (3)");
            let read = "SELECT count(id) FROM docs";
            assert_eq!(read_as(&mut connection, "alice", read), Ok(1), "{declared} {bound}");
            let seen = read_as(&mut connection, "bob", read);
            if bound == "alice" {
                assert_eq!(seen, Ok(2), "{declared}");
            } else {
                let error = seen.expect_err("bob may not read what his policy reads");
                assert!(error.contains(refusal), "{declared}: {error}");
            }
        }
    }
}

#[test]
fn a_role_is_refused_what_its_own_policy_may_not_read() {
    let mut connection = replica(
        "CREATE TABLE links (id INT PRIMARY KEY, secret INT);
         GRANT SELECT ON links TO alice;
         CREATE TABLE docs (id INT PRIMARY KEY, owner TEXT);
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON docs TO alice;
         GRANT SELECT (id) ON docs TO bob;
         CREATE POLICY through ON docs FOR SELECT USING (EXISTS (SELECT 1 FROM links));
         CREATE POLICY every ON docs FOR SELECT TO bob USING (true);
         CREATE TABLE notes (id INT PRIMARY KEY);
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON notes TO alice, bob;
         CREATE POLICY noted ON notes FOR SELECT USING (id IN (SELECT id FROM docs));
         CREATE TABLE plain (id INT PRIMARY KEY, owner TEXT);
         ALTER TABLE plain ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON plain TO alice;
         GRANT SELECT (id) ON plain TO bob;
         CREATE POLICY own ON plain FOR SELECT USING (owner IS NULL);",
    );
    for read in ["SELECT count(*) FROM docs", "SELECT count(id) FROM notes"] {
        assert_eq!(read_as(&mut connection, "alice", read), Ok(0), "{read}");
        assert_eq!(
            read_as(&mut connection, "bob", read),
            Err("42501: permission denied for table links".to_owned()),
            "{read}"
        );
    }
    // A policy reads its own row whatever the role may read.
    assert_eq!(read_as(&mut connection, "bob", "SELECT count(id) FROM plain"), Ok(0));
}

#[test]
fn a_policy_reading_a_filled_column_is_judged_before_the_constraints() {
    let mut connection = replica(
        "CREATE TABLE filled (id INT PRIMARY KEY, size INT NOT NULL CHECK (size > 0), owner TEXT);
         ALTER TABLE filled ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, INSERT ON filled TO alice, bob;
         CREATE POLICY seen ON filled FOR SELECT USING (true);
         CREATE POLICY put ON filled FOR INSERT WITH CHECK (owner = 'server' AND id > 10);
         CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.owner := 'server'; RETURN NEW; END $$;
         CREATE TRIGGER fill BEFORE INSERT ON filled FOR EACH ROW EXECUTE FUNCTION fill();",
    );
    for role in [Some("alice"), Some("bob")] {
        for (values, refusal) in [
            ("1, 0", "row-level security policy"),
            ("1, NULL", "row-level security policy"),
            ("11, 0", "check constraint"),
            ("11, NULL", "null value in column"),
        ] {
            let sql = format!("INSERT INTO filled (id, size) VALUES ({values})");
            let error = failure(&mut connection, role, &sql);
            assert!(error.contains(refusal), "{role:?} {values}: {error}");
        }
    }
    execute(&mut connection, "INSERT INTO filled (id, size) VALUES (11, 1)", []).expect("admitted");
}

#[test]
fn a_constraint_over_a_hidden_column_binds_the_roles_reading_it() {
    let mut connection =
        replica_with(LABELLED, &options().with_delivery_function("write_is_exempt"));
    act_as(Some("bob"));
    deliver(&mut connection, "INSERT INTO tags_rls (id) VALUES (1)");
    act_as(Some("alice"));
    deliver(&mut connection, "INSERT INTO tags_rls (id, label) VALUES (2, 'long')");
    for role in [Some("alice"), None] {
        let missing = failure(&mut connection, role, "INSERT INTO tags_rls (id) VALUES (3)");
        assert!(missing.contains("null value in column \"label\""), "{role:?}: {missing}");
        let short =
            failure(&mut connection, role, "INSERT INTO tags_rls (id, label) VALUES (3, 'a')");
        assert!(short.contains("CHECK constraint failed"), "{role:?}: {short}");
    }
    let cleared =
        failure(&mut connection, Some("alice"), "UPDATE tags SET label = NULL WHERE id = 2");
    assert!(cleared.contains("null value in column \"label\""), "{cleared}");
}

#[test]
fn hidden_not_null_columns_test_the_role_once_where_the_same_roles_read_them() {
    for (alice, bob, tests, alice_missing, bob_missing) in [
        ("id, first, second", "id", 1, &["first", "second"][..], &[][..]),
        ("id, first", "id, second", 2, &["first"][..], &["second"][..]),
    ] {
        let mut connection = replica_with(
            &format!(
                "CREATE TABLE pairs (id INT PRIMARY KEY, first TEXT NOT NULL, second TEXT NOT NULL);
                 GRANT SELECT ({alice}), INSERT, UPDATE ON pairs TO alice;
                 GRANT SELECT ({bob}), INSERT, UPDATE ON pairs TO bob;"
            ),
            &options().with_delivery_function("write_is_exempt"),
        );
        for event in ["insert", "update"] {
            let trigger: String = query_value(
                &mut connection,
                &format!(
                    "SELECT sql FROM sqlite_master WHERE name = 'pairs_rls_withheld_not_null_{event}'"
                ),
                [],
            )
            .expect("the trigger");
            assert_eq!(trigger.matches("request_role()").count(), tests, "{trigger}");
        }
        exempt(true);
        act_as(Some("alice"));
        execute(
            &mut connection,
            "INSERT INTO pairs_rls (id, first, second) VALUES (1, 'a', 'b')",
            [],
        )
        .expect("a whole row");
        let writes = ["first", "second"].map(|column| {
            let values = if column == "first" { "NULL, 'b'" } else { "'a', NULL" };
            let insert = format!("INSERT INTO pairs_rls (id, first, second) VALUES (2, {values})");
            (column, [format!("UPDATE pairs_rls SET {column} = NULL"), insert])
        });
        for (role, missing) in [
            (Some("alice"), alice_missing),
            (Some("bob"), bob_missing),
            (None, &["first", "second"][..]),
        ] {
            for (column, sqls) in &writes {
                for sql in sqls {
                    act_as(role);
                    execute(&mut connection, "SAVEPOINT tried", []).expect("a savepoint");
                    let written = execute(&mut connection, sql, []);
                    if missing.contains(column) {
                        let error = written.expect_err("a NOT NULL binds the role").to_string();
                        let expected = format!("null value in column \"{column}\"");
                        assert!(error.contains(&expected), "{role:?} {sql}: {error}");
                    } else {
                        written.unwrap_or_else(|error| panic!("{role:?} {sql}: {error}"));
                    }
                    execute(&mut connection, "ROLLBACK TO tried", []).expect("rolled back");
                }
            }
        }
        exempt(false);
    }
}

#[test]
fn hidden_columns_test_the_role_once_where_the_same_roles_miss_them() {
    for (alice, bob, insert_tests, passing) in [
        ("id, first, second", "id", 1, [Some("bob"); 2]),
        ("id, first", "id, second", 3, [Some("bob"), Some("alice")]),
    ] {
        let mut connection = replica_with(
            &format!(
                "CREATE TABLE pairs (id INT PRIMARY KEY, first TEXT NOT NULL, second TEXT NOT NULL,
                    CHECK (first <> second));
                 GRANT SELECT ({alice}), INSERT, UPDATE ON pairs TO alice;
                 GRANT SELECT ({bob}), INSERT, UPDATE ON pairs TO bob;"
            ),
            &options().with_delivery_function("write_is_exempt"),
        );
        for (event, tests) in [("insert", insert_tests), ("update", 1)] {
            let trigger: String = query_value(
                &mut connection,
                &format!("SELECT sql FROM sqlite_master WHERE name = 'pairs_rls_withheld_{event}'"),
                [],
            )
            .expect("the trigger");
            assert_eq!(trigger.matches("request_role()").count(), tests, "{trigger}");
        }
        exempt(true);
        act_as(Some("alice"));
        execute(
            &mut connection,
            "INSERT INTO pairs_rls (id, first, second) VALUES (1, 'a', 'b')",
            [],
        )
        .expect("a whole row");
        let insert = "INSERT INTO pairs_rls (id, first, second) VALUES";
        let null = |column: &str| format!("null value in column \"{column}\"");
        for ((sql, expected), delivered) in [
            (format!("{insert} (2, NULL, 'b')"), null("first")),
            (format!("{insert} (2, 'a', NULL)"), null("second")),
        ]
        .into_iter()
        .zip(passing)
        {
            for role in ["alice", "bob"] {
                act_as(Some(role));
                exempt(false);
                let error = execute(&mut connection, &sql, []).expect_err("a client's write");
                assert!(error.to_string().contains(&expected), "{role} {sql}: {error}");
                if delivered == Some(role) {
                    exempt(true);
                    execute(&mut connection, "SAVEPOINT tried", []).expect("a savepoint");
                    execute(&mut connection, &sql, [])
                        .unwrap_or_else(|error| panic!("{role} {sql}: {error}"));
                    execute(&mut connection, "ROLLBACK TO tried", []).expect("rolled back");
                }
            }
        }
        for sql in
            [format!("{insert} (2, 'b', 'b')"), "UPDATE pairs_rls SET first = 'b'".to_owned()]
        {
            for role in ["alice", "bob"] {
                act_as(Some(role));
                exempt(false);
                let error = execute(&mut connection, &sql, []).expect_err("a client's write");
                assert!(
                    error.to_string().to_lowercase().contains("check constraint"),
                    "{role} {sql}: {error}"
                );
            }
        }
    }
}

#[test]
fn a_role_writing_a_column_it_cannot_read_is_held_to_its_constraints() {
    let mut connection =
        replica_with(LABELLED, &options().with_delivery_function("write_is_exempt"));
    let missing = failure(&mut connection, Some("bob"), "INSERT INTO tags (id) VALUES (1)");
    assert!(missing.contains("null value in column \"label\""), "{missing}");
    let short =
        failure(&mut connection, Some("bob"), "INSERT INTO tags (id, label) VALUES (1, 'a')");
    assert!(short.contains("violates check constraint"), "{short}");
    execute(&mut connection, "INSERT INTO tags (id, label) VALUES (1, 'long')", [])
        .expect("bob writes the label");
    act_as(Some("alice"));
    assert_eq!(count(&mut connection, "SELECT count(*) FROM tags WHERE label = 'long'"), 1);
}

#[test]
fn a_check_over_columns_hidden_from_different_roles_binds_neither() {
    let mut connection = replica_with(
        "CREATE TABLE halves (id INT PRIMARY KEY, a TEXT, b TEXT,
                              CONSTRAINT apart CHECK (coalesce(a, '') <> coalesce(b, '')));
         GRANT SELECT (id, a), INSERT ON halves TO alice;
         GRANT SELECT (id, b), INSERT ON halves TO bob;",
        &options().with_delivery_function("write_is_exempt"),
    );
    for (base, role, column) in [(10, "alice", "a"), (20, "bob", "b")] {
        act_as(Some(role));
        deliver(
            &mut connection,
            &format!("INSERT INTO halves_rls (id, {column}) VALUES ({base}, 'x'), ({base}1, '')"),
        );
    }
    let alike =
        failure(&mut connection, None, "INSERT INTO halves_rls (id, a, b) VALUES (31, 'x', 'x')");
    assert!(alike.contains("apart"), "{alike}");
}

#[test]
fn an_unsupported_check_of_a_hidden_column_is_dropped_when_asked() {
    let sql = "CREATE TABLE sized (id INT PRIMARY KEY, body TEXT CHECK (pg_column_size(body) > 9));
         GRANT SELECT, INSERT ON sized TO alice;
         GRANT SELECT (id), INSERT ON sized TO bob;";
    let refused = refusal(sql, &options());
    assert!(refused.contains("pg_column_size"), "{refused}");
    let mut connection = replica_with(sql, &options().with_remove_unsupported_check_constraints());
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO sized (id, body) VALUES (1, 'a')", [])
        .expect("the server checks the size");
}

#[test]
fn a_column_no_role_reads_is_written_by_the_roles_granted_it() {
    let sql = "CREATE TABLE sealed (id INT PRIMARY KEY, code TEXT);
         GRANT SELECT (id), INSERT, UPDATE (code) ON sealed TO alice;
         GRANT SELECT (id) ON sealed TO bob;";
    let schema = batch(sql).batch().build_schema().expect("schema");
    let mut connection = replica(sql);
    for (statement, code) in [
        ("INSERT INTO sealed (id, code) VALUES (1, 'a')", "a"),
        ("UPDATE sealed SET code = 'b' WHERE id = 1", "b"),
    ] {
        let script = Pg2Sqlite::default()
            .sql(statement)
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .unwrap_or_else(|error| panic!("{statement}: {error}"));
        let translated = joined(&script);
        let bob = authorize(&mut connection, "bob");
        let error =
            connection.batch_execute(&translated).expect_err("bob holds no privilege on code");
        let refused = bob.refusal(&error).unwrap_or_else(|| panic!("{statement}: {error}"));
        assert!(refused.contains("42501"), "{statement}: {refused}");
        authorize(&mut connection, "alice");
        connection.batch_execute(&translated).unwrap_or_else(|error| panic!("{error}"));
        connection.remove_authorizer();
        let stored = query_value::<String>(&mut connection, "SELECT code FROM sealed_rls", [])
            .expect("the row alice wrote");
        assert_eq!(stored, code, "{statement}");
    }
}

#[test]
fn an_insert_returning_what_no_role_reads_is_refused() {
    let refused = refusal(
        "CREATE TABLE sealed (id INT PRIMARY KEY, code TEXT);
         GRANT SELECT (id), INSERT ON sealed TO alice, bob;
         INSERT INTO sealed (id, code) VALUES (1, 'a') RETURNING code;",
        &options(),
    );
    assert!(refused.contains("permission denied for table sealed"), "{refused}");
}

#[test]
fn a_table_no_role_reads_is_created_empty() {
    let mut connection = replica(
        "CREATE TABLE kept (id INT PRIMARY KEY);
         CREATE TABLE secrets (id INT PRIMARY KEY, word TEXT NOT NULL, rank SERIAL);
         INSERT INTO secrets VALUES (1, 'w');
         ALTER TABLE secrets ADD COLUMN hint TEXT;
         CREATE INDEX secrets_word ON secrets (word);
         GRANT SELECT ON kept TO alice, bob;",
    );
    act_as(Some("alice"));
    assert_eq!(count(&mut connection, "SELECT count(hint) + count(*) FROM secrets"), 0);
    let whole = "SELECT count(*) FROM pg2sqlite_statement_refusals WHERE relation = 'secrets' \
                 AND command = 'SELECT' AND only_column IS NULL";
    assert_eq!(count(&mut connection, whole), 2);
}

/// Tables whose unique keys judge `code`, which `alice` alone reads.
const CODED: &str = "
CREATE TABLE coded (id INT PRIMARY KEY, code TEXT, slug TEXT,
                    UNIQUE NULLS NOT DISTINCT (code));
CREATE UNIQUE INDEX coded_folded ON coded (coalesce(code, ''));
CREATE UNIQUE INDEX coded_slug ON coded (slug) WHERE code IS NULL;
GRANT SELECT, INSERT, UPDATE, DELETE ON coded TO alice;
GRANT SELECT (id, slug), INSERT, UPDATE, DELETE ON coded TO bob;";

#[test]
fn a_unique_key_binds_the_roles_reading_what_it_judges() {
    let options = options().with_delivery_function("write_is_exempt").with_strict_rls_validation();
    let indexed = CODED.replace(
        ",\n                    UNIQUE NULLS NOT DISTINCT (code));",
        ");\nCREATE UNIQUE INDEX coded_code ON coded (code) NULLS NOT DISTINCT;",
    );
    assert_ne!(indexed, CODED);
    for source in [CODED.to_owned(), indexed] {
        let mut connection = replica_with(&source, &options);
        act_as(Some("bob"));
        deliver(&mut connection, "INSERT INTO coded_rls (id, slug) VALUES (1, 'a'), (2, 'a')");
        execute(&mut connection, "INSERT INTO coded (id, slug) VALUES (3, 'a')", [])
            .expect("the server checks the code bob cannot read");
        for (base, role) in [(10, Some("alice")), (20, None)] {
            act_as(Some("alice"));
            deliver(&mut connection, "DELETE FROM coded_rls WHERE id > 9");
            act_as(role);
            deliver(
                &mut connection,
                &format!("INSERT INTO coded_rls (id, code, slug) VALUES ({base}, NULL, 'a')"),
            );
            for values in ["NULL, 'b'", "'', 'b'", "NULL, 'a'"] {
                let error = failure(
                    &mut connection,
                    role,
                    &format!("INSERT INTO coded_rls (id, code, slug) VALUES (99, {values})"),
                );
                assert!(error.contains("UNIQUE constraint failed"), "{role:?} {values}: {error}");
            }
        }
    }
}

#[test]
fn a_unique_key_over_a_generated_column_binds_a_role_reading_no_column() {
    let options = options().with_delivery_function("write_is_exempt");
    for (constraint, index) in [
        (", UNIQUE (flag)", ""),
        (", CONSTRAINT judged UNIQUE (flag)", ""),
        ("", "CREATE UNIQUE INDEX judged ON flagged (flag);"),
    ] {
        let source = format!(
            "CREATE TABLE flagged (id INT PRIMARY KEY, secret INT,
                 flag INT GENERATED ALWAYS AS (coalesce(secret, 0)) STORED{constraint});
             {index}
             GRANT SELECT, INSERT ON flagged TO alice;
             GRANT INSERT ON flagged TO bob;"
        );
        let mut connection = replica_with(&source, &options);
        act_as(Some("bob"));
        execute(&mut connection, "INSERT INTO flagged (id) VALUES (1)", []).expect("the first");
        for role in ["alice", "bob"] {
            let error = failure(
                &mut connection,
                Some(role),
                "INSERT INTO flagged (id, secret) VALUES (2, 0)",
            );
            assert!(
                error.contains("UNIQUE constraint failed"),
                "{role} {constraint}{index}: {error}"
            );
        }
    }
}

#[test]
fn an_upsert_meets_the_key_of_the_roles_it_binds() {
    let options = options().with_delivery_function("write_is_exempt").with_strict_rls_validation();
    let source = CODED.replace("UNIQUE NULLS NOT DISTINCT (code)", "UNIQUE (code)").replace(
        "CREATE UNIQUE INDEX coded_folded ON coded (coalesce(code, ''));",
        "CREATE INDEX coded_folded ON coded (coalesce(code, ''));",
    );
    let mut connection = replica_with(&source, &options);
    let translated = batch(&format!(
        "{source}
         INSERT INTO coded VALUES (5, NULL, 'a')
             ON CONFLICT (slug) WHERE code IS NULL DO UPDATE SET slug = 'z' RETURNING *;"
    ))
    .translate(&options)
    .unwrap_or_else(|error| panic!("{error}"));
    let upsert = translated.iter().last().expect("the upsert").to_string();
    assert!(upsert.ends_with("RETURNING id, code, slug"), "the marker is returned: {upsert}");
    act_as(Some("bob"));
    deliver(&mut connection, "INSERT INTO coded_rls (id, slug) VALUES (1, 'a')");
    act_as(Some("alice"));
    deliver(&mut connection, "INSERT INTO coded_rls (id, slug) VALUES (2, 'a')");
    execute(&mut connection, &upsert, []).expect("the row alice wrote is updated");
    assert_eq!(count(&mut connection, "SELECT id FROM coded_rls WHERE slug = 'z'"), 2);
    assert_eq!(count(&mut connection, "SELECT count(*) FROM coded_rls"), 2);
}

#[test]
fn a_unique_key_over_columns_hidden_from_different_roles_binds_neither() {
    let mut connection = replica_with(
        "CREATE TABLE halves (id INT PRIMARY KEY, a TEXT, b TEXT);
         CREATE UNIQUE INDEX halves_folded ON halves (coalesce(a, ''), coalesce(b, ''));
         GRANT SELECT (id, a), INSERT ON halves TO alice;
         GRANT SELECT (id, b), INSERT ON halves TO bob;",
        &options().with_delivery_function("write_is_exempt"),
    );
    for (base, role, column) in [(10, "alice", "a"), (20, "bob", "b")] {
        act_as(Some(role));
        deliver(
            &mut connection,
            &format!("INSERT INTO halves_rls (id, {column}) VALUES ({base}, 'x'), ({base}1, 'x')"),
        );
    }
    let alike = failure(
        &mut connection,
        None,
        "INSERT INTO halves_rls (id, a, b) VALUES (31, 'm', 'n'), (32, 'm', 'n')",
    );
    assert!(alike.contains("UNIQUE"), "{alike}");
}

#[test]
fn a_write_returns_the_declared_columns() {
    for write in ["UPDATE coded SET slug = 'z' WHERE id = 1", "DELETE FROM coded WHERE id = 1"] {
        let translated = batch(&format!("{CODED} {write} RETURNING *;"))
            .translate(&options())
            .unwrap_or_else(|error| panic!("{error}"));
        let write = translated.iter().last().expect("the write").to_string();
        let mut connection = replica(CODED);
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO coded (id, code, slug) VALUES (1, 'a', 'b')", [])
            .expect("the row");
        let row = query_row(&mut connection, &write, []).expect("the row written");
        assert_eq!(row.column_names().collect::<Vec<_>>(), ["id", "code", "slug"], "{write}");
    }
}

#[test]
fn an_owner_reads_and_writes_the_declared_columns() {
    let source = format!(
        "{CODED}
         CREATE TABLE kept (id INT, code TEXT, slug TEXT);
         GRANT SELECT, INSERT ON kept TO alice, bob;
         CREATE TABLE asked (id INT PRIMARY KEY);
         GRANT SELECT, INSERT ON asked TO alice, bob;
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO coded VALUES (NEW.id, 'made', 'made');
             INSERT INTO kept SELECT * FROM coded;
             INSERT INTO kept SELECT c.* FROM coded AS c JOIN asked ON asked.id = c.id;
             INSERT INTO kept SELECT c.* FROM (coded AS c JOIN asked ON asked.id = c.id);
             RETURN NEW;
         END $$;
         CREATE TRIGGER keep AFTER INSERT ON asked FOR EACH ROW EXECUTE FUNCTION keep();"
    );
    let mut connection = replica(&source);
    act_as(Some("bob"));
    execute(&mut connection, "INSERT INTO asked (id) VALUES (7)", []).expect("the owner's body");
    assert_eq!(
        count(&mut connection, "SELECT count(*) FROM kept WHERE id = 7 AND code = 'made'"),
        3
    );
}

#[test]
fn a_key_binds_the_roles_holding_what_it_references() {
    let written = |key: &str| authored("").replace("author TEXT REFERENCES users (handle) )", key);
    let of_the_table = written("author TEXT, FOREIGN KEY (author) REFERENCES users (handle))");
    let added = format!(
        "{} ALTER TABLE posts ADD FOREIGN KEY (author) REFERENCES users (handle);",
        written("author TEXT)")
    );
    for source in [authored(""), of_the_table, added, FOLLOWED.to_owned(), RESTRICTED.to_owned()] {
        let options = options().with_delivery_function("write_is_exempt");
        let mut connection = replica_with(&source, &options);
        act_as(Some("alice"));
        deliver(&mut connection, "INSERT INTO users_rls (id, handle) VALUES (1, 'ann')");
        for (id, role) in [(1, Some("alice")), (2, None)] {
            let absent =
                failure(&mut connection, role, "INSERT INTO posts (id, author) VALUES (9, 'zoe')");
            assert!(absent.contains(NO_AUTHOR), "{role:?}: {absent}");
            execute(
                &mut connection,
                &format!("INSERT INTO posts (id, author) VALUES ({id}, 'ann'), ({id}0, NULL)"),
                [],
            )
            .expect("an author held and none");
            let moved =
                failure(&mut connection, role, "UPDATE posts SET author = 'zoe' WHERE id = 1");
            assert!(moved.contains(NO_AUTHOR), "{role:?}: {moved}");
            let upserted = failure(
                &mut connection,
                role,
                "INSERT INTO posts (id, author) VALUES (1, 'ann') \
                 ON CONFLICT (id) DO UPDATE SET author = 'zoe'",
            );
            assert!(upserted.contains(NO_AUTHOR), "{role:?}: {upserted}");
        }
        deliver(&mut connection, "INSERT INTO posts (id, author) VALUES (3, 'zoe')");
        act_as(Some("bob"));
        execute(&mut connection, "INSERT INTO posts (id, author) VALUES (4, 'yan')", [])
            .expect("the server checks the author bob cannot read");
        execute(&mut connection, "UPDATE posts SET author = 'xia' WHERE id = 4", [])
            .expect("the server checks the author bob cannot read");
        let referenced = failure(&mut connection, Some("alice"), "DELETE FROM users WHERE id = 1");
        assert!(referenced.contains("23503: update or delete on table \"users\""), "{referenced}");
    }
}

#[test]
fn a_constraint_no_reading_role_is_lifted_from_carries_no_role_test() {
    let source = format!("{LABELLED}{CODED}")
        .replace("GRANT SELECT (id), ", "GRANT ")
        .replace("GRANT SELECT (id, slug), ", "GRANT ");
    let options = options().with_delivery_function("write_is_exempt");
    let mut connection = replica_with(&source, &options);
    for lifted in [
        "name LIKE '%withheld%'",
        "name IN ('tags_rls', 'coded_rls') AND sql LIKE '%request_role%'",
        "name IN ('tags_rls', 'coded_rls') AND sql LIKE '%pg2sqlite_unbound%'",
    ] {
        let held = format!("SELECT count(*) FROM sqlite_master WHERE {lifted}");
        assert_eq!(count(&mut connection, &held), 0, "{lifted}");
    }
}

#[test]
fn a_key_spares_a_role_reading_no_column_of_the_referenced_table() {
    let unread = authored("").replace("GRANT SELECT (id) ON users TO bob;", "");
    let mut connection = replica(&unread);
    let orphan = "INSERT INTO posts (id, author) VALUES (1, 'zoe')";
    let absent = failure(&mut connection, Some("alice"), orphan);
    assert!(absent.contains(NO_AUTHOR), "{absent}");
    act_as(Some("bob"));
    execute(&mut connection, orphan, []).expect("the server checks the author bob cannot read");

    // No role reads the referenced column, so the server keeps both sides.
    let mut connection = replica(&unread.replace(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON users",
        "GRANT SELECT (id), INSERT, DELETE ON users",
    ));
    act_as(Some("alice"));
    for write in [
        "INSERT INTO users (id, handle) VALUES (1, 'ann')",
        "INSERT INTO posts (id, author) VALUES (1, 'ann'), (2, 'zoe')",
        "DELETE FROM users WHERE id = 1",
    ] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
}

#[test]
fn a_key_cascades_to_the_rows_it_checks() {
    let mut connection = replica(&authored("ON UPDATE CASCADE ON DELETE SET NULL"));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO users (id, handle) VALUES (1, 'ann')", []).expect("user");
    execute(&mut connection, "INSERT INTO posts (id, author) VALUES (1, 'ann')", []).expect("post");
    execute(&mut connection, "UPDATE users SET handle = 'eve'", []).expect("rename");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM posts WHERE author = 'eve'"), 1);
    execute(&mut connection, "DELETE FROM users", []).expect("delete");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM posts WHERE author IS NULL"), 1);
}

#[test]
fn a_deferred_key_is_checked_at_commit_for_the_roles_holding_its_rows() {
    let source = authored("DEFERRABLE INITIALLY DEFERRED");
    let mut connection = replica(&source);
    let script = batch(&source).translate_to_sql(&options()).expect("translate");
    let post = "INSERT INTO posts (id, author) VALUES (1, 'ann');";
    for role in [Some("alice"), None] {
        act_as(role);
        let error = transaction(&mut connection, &script.before_commit, post)
            .expect_err("no such author at commit");
        assert!(error.to_string().contains(NO_AUTHOR), "{role:?}: {error}");
        transaction(
            &mut connection,
            &script.before_commit,
            &format!("{post} UPDATE posts SET author = NULL; DELETE FROM posts;"),
        )
        .expect("no post left to check");
    }
    act_as(Some("alice"));
    transaction(
        &mut connection,
        &script.before_commit,
        &format!("{post} INSERT INTO users (id, handle) VALUES (1, 'ann');"),
    )
    .expect("the author is written before the commit");
    act_as(Some("bob"));
    transaction(
        &mut connection,
        &script.before_commit,
        "INSERT INTO posts (id, author) VALUES (2, 'zoe');",
    )
    .expect("the server checks the author bob cannot read");
}

#[test]
fn a_key_judges_the_value_a_before_trigger_fills() {
    let source = format!(
        "{}
         CREATE FUNCTION sign() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.author := 'ann'; RETURN NEW; END $$;
         CREATE TRIGGER sign BEFORE INSERT ON posts FOR EACH ROW EXECUTE FUNCTION sign();",
        authored("")
    );
    let mut connection = replica(&source);
    act_as(Some("alice"));
    let absent =
        failure(&mut connection, Some("alice"), "INSERT INTO posts (id, author) VALUES (1, 'zoe')");
    assert!(absent.contains(NO_AUTHOR), "{absent}");
    execute(&mut connection, "INSERT INTO users (id, handle) VALUES (1, 'ann')", []).expect("user");
    execute(&mut connection, "INSERT INTO posts (id, author) VALUES (1, 'zoe')", [])
        .expect("the trigger signs the post");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM posts WHERE author = 'ann'"), 1);
}

#[test]
fn a_mixed_key_into_its_own_table_is_left_to_the_server() {
    let mut connection = replica(
        "CREATE TABLE replies (id INT PRIMARY KEY, slug TEXT UNIQUE,
                               parent TEXT REFERENCES replies (slug));
         GRANT SELECT, INSERT, UPDATE, DELETE ON replies TO alice;
         GRANT SELECT (id, parent), INSERT ON replies TO bob;",
    );
    act_as(Some("alice"));
    execute(
        &mut connection,
        "INSERT INTO replies (id, slug, parent) VALUES (2, 'b', 'a'), (1, 'a', NULL)",
        [],
    )
    .expect("a reply ahead of its parent");
    let referenced = failure(&mut connection, Some("alice"), "DELETE FROM replies WHERE id = 1");
    assert!(referenced.contains("23503"), "{referenced}");
}

#[test]
fn an_omitted_key_checks_no_role() {
    let mut connection = replica_with(&authored(""), &options().with_foreign_keys_omitted());
    for (id, role) in [(1, "alice"), (2, "bob")] {
        act_as(Some(role));
        execute(
            &mut connection,
            &format!("INSERT INTO posts (id, author) VALUES ({id}, 'zoe')"),
            [],
        )
        .expect("the server checks the author");
    }
}

#[test]
fn a_key_over_columns_hidden_from_different_roles_is_left_to_the_server() {
    let mut connection = replica(
        "CREATE TABLE halves (id INT PRIMARY KEY, a TEXT, b TEXT, UNIQUE (a, b));
         GRANT SELECT (id, a) ON halves TO alice;
         GRANT SELECT (id, b) ON halves TO bob;
         CREATE TABLE wholes (id INT PRIMARY KEY, a TEXT, b TEXT,
                              FOREIGN KEY (a, b) REFERENCES halves (a, b));
         GRANT SELECT, INSERT ON wholes TO alice, bob;",
    );
    for (id, role) in [(1, "alice"), (2, "bob")] {
        act_as(Some(role));
        execute(&mut connection, &format!("INSERT INTO wholes VALUES ({id}, 'p', 'q')"), [])
            .expect("the server checks the half the role cannot read");
    }
}

#[test]
fn roles_bound_by_different_policies_read_their_own_rows() {
    let mut connection = replica(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY everything ON tags TO alice USING (true);
         CREATE POLICY labelled ON tags TO bob USING (label IS NOT NULL);
         GRANT SELECT ON tags TO alice, bob;",
    );
    act_as(Some("alice"));
    deliver(&mut connection, "INSERT INTO tags_rls (id, label) VALUES (1, 'a'), (2, NULL)");
    for (role, rows) in [("alice", 2), ("bob", 1)] {
        act_as(Some(role));
        assert_eq!(count(&mut connection, "SELECT count(*) FROM tags"), rows, "{role}");
    }
}

#[test]
fn a_policy_naming_every_role_binds_them_alike() {
    batch(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY labelled ON tags TO bob, alice USING (label IS NOT NULL);
         GRANT SELECT ON tags TO alice, bob;",
    )
    .translate(&options())
    .unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn roles_in_different_time_zones_are_refused() {
    const ZONES: &str = "
        ALTER ROLE alice SET TimeZone = 'Europe/Rome';
        ALTER ROLE bob SET TimeZone = 'Asia/Tokyo';
        CREATE TABLE events (id INT PRIMARY KEY, happened TIMESTAMPTZ NOT NULL);
        GRANT SELECT ON events TO alice, bob;";
    let zoned = options().with_deployment(
        served_roles()
            .with_default_time_zone("UTC")
            .expect("PostgreSQL accepts UTC")
            .with_acting_role_settings(),
    );
    let recent = format!(
        "{ZONES}
         CREATE VIEW recent AS
           SELECT id FROM events WHERE happened > '2024-06-01 00:00'::timestamptz;
         GRANT SELECT ON recent TO alice, bob;"
    );
    for sql in [ZONES, &recent] {
        let error = refusal(sql, &zoned);
        assert!(
            error.contains(
                "'alice' and 'bob' run in different time zones, 'Europe/Rome' and 'Asia/Tokyo'"
            ),
            "{error}"
        );
        let manifest = batch(sql).translation_manifest(&zoned).expect_err("the zones differ");
        assert_eq!(manifest.to_string(), error);
    }
    // PostgreSQL applies no setting of a role reached through `SET ROLE`.
    let unapplied = options().with_deployment(
        served_roles().with_default_time_zone("UTC").expect("PostgreSQL accepts UTC"),
    );
    batch(&recent).translate(&unapplied).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn zones_keeping_one_offset_are_shared() {
    let script = batch(
        "ALTER ROLE alice SET TimeZone = 'Etc/UTC';
         CREATE TABLE events (id INT PRIMARY KEY, happened TIMESTAMPTZ NOT NULL);
         CREATE VIEW recent AS
           SELECT id FROM events WHERE happened > '2024-06-01 00:00'::timestamptz;
         GRANT SELECT ON events, recent TO alice, bob;",
    )
    .translate(
        &options().with_deployment(
            served_roles()
                .with_default_time_zone("UTC")
                .expect("PostgreSQL accepts UTC")
                .with_acting_role_settings(),
        ),
    );
    script.unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn a_zone_beside_an_undeclared_default_is_refused() {
    let error = refusal(
        "ALTER ROLE alice SET TimeZone = 'Europe/Rome';
         CREATE TABLE tags (id INT PRIMARY KEY);
         GRANT SELECT ON tags TO alice, bob;",
        &options().with_deployment(served_roles().with_acting_role_settings()),
    );
    assert!(
        error.contains(
            "'alice' and 'bob' run in different time zones, 'Europe/Rome' and one that does not \
             resolve"
        ),
        "{error}"
    );
}

#[test]
fn an_expression_translated_on_its_own_reads_the_zone_the_acting_roles_share() {
    let read = |settings: &str| {
        let deployment = served_roles()
            .with_default_time_zone("UTC")
            .expect("PostgreSQL accepts UTC")
            .with_acting_role_settings();
        let schema = batch(settings).batch().build_schema().expect("schema");
        Parser::new(&PostgreSqlDialect {})
            .try_with_sql("'2024-06-01 00:00'::timestamptz")
            .and_then(|mut parser| parser.parse_expr())
            .expect("parse")
            .translate(&schema, &options().with_deployment(deployment))
            .map(|expression| expression.to_string())
    };
    let shared = read(
        "ALTER ROLE gateway SET TimeZone = 'Asia/Tokyo';
         ALTER ROLE alice SET TimeZone = 'Europe/Rome';
         ALTER ROLE bob SET TimeZone = 'Europe/Rome';",
    )
    .expect("one zone");
    assert_eq!(shared, "'2024-05-31 22:00:00.000000+00:00'");

    let error = read("ALTER ROLE bob SET TimeZone = 'Europe/Rome';").expect_err("two zones");
    assert!(error.to_string().contains("run in different time zones"), "{error}");
}

#[test]
fn an_index_and_a_generated_column_calling_the_function_are_refused() {
    const ROLE: &str = "
        CREATE FUNCTION request_role() RETURNS text LANGUAGE plpgsql IMMUTABLE
          AS $$ BEGIN RETURN 'alice'; END $$;
        GRANT EXECUTE ON FUNCTION request_role() TO alice, bob;";
    for (sql, place) in [
        (
            "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
             CREATE INDEX labelled ON tags ((label || request_role()));",
            "The expression of index labelled",
        ),
        (
            "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
             CREATE UNIQUE INDEX own ON tags (label) WHERE label = request_role();",
            "The predicate of index own",
        ),
        (
            "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT,
               own BOOLEAN GENERATED ALWAYS AS (label = request_role()) STORED);",
            "The generated column own",
        ),
    ] {
        let error =
            refusal(&format!("{ROLE}{sql} GRANT SELECT ON tags TO alice, bob;"), &options());
        assert!(error.contains(place) && error.contains("request_role()"), "{error}");
    }
}

#[test]
fn a_role_keyword_in_an_index_is_refused() {
    // PostgreSQL refuses these itself, since the keyword is not immutable.
    for (index, place) in [
        ("((label = current_user))", "The expression of index own"),
        ("(id) WHERE label = current_user", "The predicate of index own"),
    ] {
        let error = Pg2Sqlite::default()
            .sql(&format!(
                "{ROLES} CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
                 GRANT SELECT ON tags TO alice, bob; CREATE INDEX own ON tags {index};"
            ))
            .expect("parse")
            .translate(&options())
            .expect_err("SQLite computes it alike for every connection");
        assert!(error.to_string().contains(place), "{error}");
    }
}

#[test]
fn a_check_reads_the_role_of_the_writing_connection() {
    let mut connection = replica(
        "CREATE TABLE marks (id INT PRIMARY KEY, author TEXT CHECK (author = current_user));
         GRANT SELECT, INSERT ON marks TO alice, bob;",
    );
    for (id, role, other) in [(1, "alice", "bob"), (2, "bob", "alice")] {
        act_as(Some(role));
        execute(&mut connection, &format!("INSERT INTO marks VALUES ({id}, '{role}')"), [])
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        execute(&mut connection, &format!("INSERT INTO marks VALUES (9, '{other}')"), [])
            .expect_err("the mark of another role");
    }
}

#[test]
fn a_runtime_role_needs_a_deployment() {
    let error = batch(NOTES)
        .translate(&Pg2SqliteOptions::default().with_runtime_role_function("request_role"))
        .expect_err("no deployment declares the roles");
    assert!(
        matches!(&error, Error::DeploymentRequired { reading } if reading.contains("request_role")),
        "{error}"
    );
}

#[test]
fn an_acting_role_the_schema_does_not_declare_is_refused() {
    let deployment =
        Deployment::new("gateway", ["alice", "carol"], []).expect("a valid deployment");
    let error =
        batch(NOTES).translate(&options().with_deployment(deployment)).expect_err("no role carol");
    assert!(matches!(&error, Error::DeploymentRoleNotDeclared { .. }), "{error}");
}

#[test]
fn the_selected_role_is_refused_when_requests_may_act_as_the_login_role() {
    let deployment = Deployment::new("alice", ["alice", "bob"], []).expect("a valid deployment");
    let error = refusal(
        "CREATE VIEW selected AS SELECT current_setting('role') AS role;
         GRANT SELECT ON selected TO alice, bob;",
        &options().with_deployment(deployment),
    );
    assert!(error.contains("SET ROLE"), "{error}");
}

#[test]
fn a_statement_translated_on_its_own_reads_as_in_a_batch() {
    let schema = batch(NOTES).batch().build_schema().expect("schema");
    for sql in ["SELECT current_user", "SELECT id FROM notes", "DELETE FROM notes"] {
        let statement = Parser::parse_sql(&PostgreSqlDialect {}, sql).expect("parse").remove(0);
        let alone = statement
            .translate(&schema, &options())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        let in_batch = Pg2Sqlite::default()
            .sql(sql)
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .unwrap_or_else(|error| panic!("{sql}: {error}"));
        assert_eq!(
            alone.iter().collect::<Vec<_>>(),
            in_batch.files.iter().collect::<Vec<_>>(),
            "{sql}"
        );
    }
}

#[test]
fn a_view_only_one_role_reads_is_delivered_to_it() {
    let sql = "CREATE ROLE mover;
         CREATE TABLE resources (id INT PRIMARY KEY, parent_id INT NOT NULL);
         ALTER TABLE resources OWNER TO mover;
         CREATE VIEW resource_moves AS SELECT id, parent_id FROM resources WHERE parent_id > 0;
         ALTER VIEW resource_moves OWNER TO mover;";
    let shared = format!("{sql} GRANT SELECT ON resource_moves TO alice, bob;");
    batch(&shared).translate(&options()).unwrap_or_else(|error| panic!("{error}"));

    let split = format!("{sql} GRANT SELECT ON resource_moves TO alice;");
    let mut connection = replica(&split);
    deliver(&mut connection, "INSERT INTO resource_moves (id, parent_id) VALUES (1, 4)");
    act_as(Some("alice"));
    assert_eq!(count(&mut connection, "SELECT parent_id FROM resource_moves"), 4);
    let authorizer = authorize(&mut connection, "bob");
    let error = execute(&mut connection, "SELECT parent_id FROM resource_moves", [])
        .expect_err("bob holds no privilege on the view");
    let denied = authorizer.refusal(&error).expect("a recorded refusal");
    assert!(denied.contains("permission denied for view resource_moves"), "{denied}");
    let manifest = batch(&split).translation_manifest(&options()).expect("the manifest");
    assert!(manifest.tables.iter().any(|entry| entry.logical == "resource_moves"));
}

#[test]
fn a_written_call_of_the_function_may_repeat() {
    let mut connection = replica(NOTES);
    let schema = batch(NOTES).batch().build_schema().expect("schema");
    act_as(Some("alice"));
    let script = Pg2Sqlite::default()
        .sql("SELECT right(request_role(), -1);")
        .expect("parse")
        .translate_with_schema(&schema, &options())
        .unwrap_or_else(|error| panic!("{error}"));
    let query = script.iter().last().expect("the query").to_string();
    let read: String = query_value(&mut connection, &query, []).expect("a row");
    assert_eq!(read, "lice");
}

/// Options drawn at random carry no deployment, which the function needs.
#[cfg(feature = "arbitrary")]
#[test]
fn random_options_name_no_runtime_role_function() {
    use arbitrary::{Arbitrary, Unstructured};

    let options = Pg2SqliteOptions::arbitrary(&mut Unstructured::new(&[1; 512])).expect("options");
    assert_eq!(options.get_runtime_role_function(), None);
}

/// A table `t` whose `SECURITY DEFINER` trigger, running as `own`, writes
/// `log`, which `alice` and `bob` write themselves too.
const LOG_WRITTEN_BY_A_DEFINER_BODY: &str = "
CREATE ROLE own BYPASSRLS;
CREATE TABLE t (id INT PRIMARY KEY);
CREATE TABLE log (id INT PRIMARY KEY);
CREATE TABLE audit (id INT, who TEXT);
GRANT SELECT, INSERT ON t, log, audit TO alice, bob, own;
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN INSERT INTO log (id) VALUES (NEW.id); RETURN NULL; END $$;
ALTER FUNCTION f() OWNER TO own;
CREATE TRIGGER go AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();";

/// A trigger `name` on `log` under `condition`, whose function notes its name
/// and the role it runs as. The function runs as `owner` where one is given.
fn noting(name: &str, condition: &str, owner: Option<&str>) -> String {
    let security = if owner.is_some() { "SECURITY DEFINER" } else { "" };
    let handover =
        owner.map(|owner| format!("ALTER FUNCTION {name}() OWNER TO {owner};")).unwrap_or_default();
    format!(
        "CREATE FUNCTION {name}() RETURNS trigger LANGUAGE plpgsql {security} AS $$
         BEGIN INSERT INTO audit VALUES (NEW.id, '{name} ' || current_user); RETURN NULL; END $$;
         {handover}
         CREATE TRIGGER {name} AFTER INSERT ON log FOR EACH ROW
             WHEN ({condition}) EXECUTE FUNCTION {name}();"
    )
}

/// What the triggers on `log` recorded once `alice` wrote row 1 through the
/// definer body and row 2 herself, in the order they ran.
fn recorded(triggers: &str) -> String {
    let mut connection = replica(&format!("{LOG_WRITTEN_BY_A_DEFINER_BODY}{triggers}"));
    act_as(Some("alice"));
    for write in ["INSERT INTO t VALUES (1)", "INSERT INTO log VALUES (2)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    query_value(&mut connection, "SELECT group_concat(id || ' ' || who, ', ') FROM audit", [])
        .expect("read the records")
}

#[test]
fn a_trigger_condition_reads_the_role_making_the_write() {
    assert_eq!(recorded(&noting("by_owner", "current_user = 'own'", None)), "1 by_owner own");
    assert_eq!(recorded(&noting("by_caller", "current_user = 'alice'", None)), "2 by_caller alice");
}

#[test]
fn triggers_sharing_an_event_each_read_the_role_making_the_write() {
    let by_caller = noting("by_caller", "current_user = 'alice'", None);
    let by_owner = noting("by_owner", "current_user = 'own'", None);
    assert_eq!(recorded(&format!("{by_caller}{by_owner}")), "1 by_owner own, 2 by_caller alice");
}

/// The condition is read ahead of the fired body, which runs as an owner of
/// its own.
#[test]
fn a_definer_trigger_reads_its_condition_as_the_role_making_the_write() {
    let other = "CREATE ROLE other BYPASSRLS; GRANT SELECT, INSERT ON audit TO other;";
    let by_owner = noting("by_owner", "current_user = 'own'", Some("other"));
    assert_eq!(recorded(&format!("{other}{by_owner}")), "1 by_owner other");
    let by_caller = noting("by_caller", "current_user = 'alice'", Some("other"));
    let by_other = noting("by_other", "current_user = 'other'", Some("other"));
    assert_eq!(
        recorded(&format!("{other}{by_caller}{by_other}{by_owner}")),
        "1 by_owner other, 2 by_caller other"
    );
}

/// A definer body looping runs the work of each row from a trigger of its own.
#[test]
fn a_looping_definer_trigger_sharing_an_event_reads_its_condition_as_the_writer() {
    let looping =
        "CREATE FUNCTION looping() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         DECLARE i INT;
         BEGIN
             FOR i IN SELECT id FROM t LOOP
                 IF i = 1 THEN RAISE EXCEPTION 'looped over %', i; END IF;
             END LOOP;
             RETURN NULL;
         END $$;
         ALTER FUNCTION looping() OWNER TO own;
         CREATE TRIGGER looping AFTER INSERT ON log FOR EACH ROW
             WHEN (current_user = 'alice') EXECUTE FUNCTION looping();";
    let by_owner = noting("by_owner", "current_user = 'own'", None);
    let mut connection = replica(&format!("{LOG_WRITTEN_BY_A_DEFINER_BODY}{looping}{by_owner}"));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO t VALUES (1)", []).expect("own runs no loop");
    let raised = execute(&mut connection, "INSERT INTO log VALUES (2)", [])
        .expect_err("alice runs the loop")
        .to_string();
    assert!(raised.contains("looped over"), "{raised}");
}

/// PostgreSQL refuses the write whose condition calls a function the writer
/// may not call, and lets the other roles' writes through.
#[test]
fn a_trigger_condition_denies_the_writer_the_function_it_may_not_call() {
    let record = noting("record", "wanted()", None);
    let mut connection = replica(&format!(
        "{LOG_WRITTEN_BY_A_DEFINER_BODY}
         CREATE FUNCTION wanted() RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT true $$;
         REVOKE EXECUTE ON FUNCTION wanted() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION wanted() TO alice, bob;
         {record}"
    ));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO log VALUES (2)", []).expect("alice may call wanted");
    let denied = execute(&mut connection, "INSERT INTO t VALUES (1)", [])
        .expect_err("own may not call wanted")
        .to_string();
    assert!(denied.contains("permission denied for function wanted"), "{denied}");
}

/// A foreign key action writes as the owner of the referencing table.
#[test]
fn a_key_action_fires_a_trigger_condition_as_the_table_owner() {
    let mut connection = replica(
        "CREATE ROLE own BYPASSRLS;
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE CASCADE);
         ALTER TABLE c OWNER TO own;
         CREATE TABLE audit (id INT, who TEXT);
         GRANT SELECT, INSERT, DELETE ON p, c, audit TO alice, bob, own;
         CREATE FUNCTION by_caller() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO audit VALUES (OLD.id, 'by_caller'); RETURN NULL; END $$;
         CREATE FUNCTION by_owner() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO audit VALUES (OLD.id, 'by_owner'); RETURN NULL; END $$;
         CREATE TRIGGER by_caller AFTER DELETE ON c FOR EACH ROW
             WHEN (current_user = 'alice') EXECUTE FUNCTION by_caller();
         CREATE TRIGGER by_owner AFTER DELETE ON c FOR EACH ROW
             WHEN (current_user = 'own') EXECUTE FUNCTION by_owner();",
    );
    act_as(Some("alice"));
    for write in [
        "INSERT INTO p VALUES (1)",
        "INSERT INTO c VALUES (1, 1), (2, 1)",
        "DELETE FROM c WHERE id = 2",
        "DELETE FROM p WHERE id = 1",
    ] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let seen: String =
        query_value(&mut connection, "SELECT group_concat(id || ' ' || who, ', ') FROM audit", [])
            .expect("read the records");
    assert_eq!(seen, "2 by_caller, 1 by_owner");
}

/// Only `own`, which the definer body on `t` runs as, writes `log`, and only
/// `own` may call `only_own` and `wanted`.
const LOG_WRITTEN_BY_ITS_OWNER_ALONE: &str = "
CREATE ROLE own BYPASSRLS;
CREATE TABLE t (id INT PRIMARY KEY);
CREATE TABLE log (id INT PRIMARY KEY);
CREATE TABLE audit (id INT, who TEXT);
GRANT SELECT, INSERT ON t TO alice, bob;
GRANT SELECT ON log, audit TO alice, bob;
GRANT SELECT, INSERT ON log, audit TO own;
CREATE FUNCTION only_own() RETURNS TEXT LANGUAGE sql STABLE AS $$ SELECT 'only'::TEXT $$;
CREATE FUNCTION wanted() RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT true $$;
REVOKE EXECUTE ON FUNCTION only_own(), wanted() FROM PUBLIC;
GRANT EXECUTE ON FUNCTION only_own(), wanted() TO own;
CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN INSERT INTO log (id) VALUES (NEW.id); RETURN NULL; END $$;
ALTER FUNCTION f() OWNER TO own;
CREATE TRIGGER go AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN INSERT INTO audit VALUES (NEW.id, only_own()); RETURN NULL; END $$;";

/// The acting roles never run the trigger as themselves, so what they may not
/// call there refuses nothing.
#[test]
fn a_trigger_only_a_definer_body_fires_calls_what_its_owner_may() {
    for condition in ["", "WHEN (wanted())"] {
        let mut connection = replica(&format!(
            "{LOG_WRITTEN_BY_ITS_OWNER_ALONE}
             CREATE TRIGGER record AFTER INSERT ON log FOR EACH ROW {condition}
                 EXECUTE FUNCTION g();"
        ));
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO t VALUES (1)", []).expect("own writes log");
        let who: String =
            query_value(&mut connection, "SELECT who FROM audit", []).expect("one record");
        assert_eq!(who, "only", "{condition}");
    }
}

/// A role writing the table itself runs the trigger as itself, and the
/// translation still refuses the call no such role may make.
#[test]
fn a_trigger_an_acting_role_fires_itself_is_still_judged_for_it() {
    let refused = refusal(
        &format!(
            "{LOG_WRITTEN_BY_ITS_OWNER_ALONE}
             GRANT INSERT ON log TO bob;
             CREATE TRIGGER record AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION g();"
        ),
        &options(),
    );
    assert!(refused.contains("only_own() cannot be translated"), "{refused}");
    assert!(refused.contains("bob"), "{refused}");
}

/// `t`, which `alice` writes, the view `w` showing `who` of it as `own`, whose
/// rows a body of `own` copies into `audit`, and a function each of `own` and
/// `alice` alone may call.
fn viewing(who: &str, rest: &str) -> String {
    format!(
        "CREATE ROLE own BYPASSRLS;
         CREATE TABLE t (id INT PRIMARY KEY, a TEXT);
         CREATE TABLE audit (id INT, who TEXT);
         GRANT SELECT, INSERT ON t TO alice, bob;
         GRANT SELECT ON t, audit TO own;
         GRANT INSERT ON audit TO own;
         GRANT SELECT ON audit TO alice, bob;
         CREATE FUNCTION only_own() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT 'secret'::TEXT $$;
         CREATE FUNCTION only_alice() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT 'hers'::TEXT $$;
         REVOKE EXECUTE ON FUNCTION only_own(), only_alice() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION only_own() TO own;
         GRANT EXECUTE ON FUNCTION only_alice() TO alice;
         CREATE VIEW w AS SELECT id, {who} AS who FROM t;
         ALTER VIEW w OWNER TO own;
         {rest}"
    )
}

/// The trigger running `body` as `own` when `t` is written.
fn as_own(body: &str) -> String {
    format!(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN {body} RETURN NULL; END $$;
         ALTER FUNCTION f() OWNER TO own;
         CREATE TRIGGER go AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();"
    )
}

const COPY: &str = "INSERT INTO audit SELECT id, who FROM w;";
const VIEWED: &str = "GRANT SELECT ON w TO alice, bob;";

/// What the body of `own` records once `alice` writes `t`.
fn copied(sql: &str) -> String {
    let mut connection = replica(sql);
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO t VALUES (1, 'x')", [])
        .unwrap_or_else(|error| panic!("{error}\n{sql}"));
    query_value(&mut connection, "SELECT group_concat(id || ' ' || who, ', ') FROM audit", [])
        .expect("read the records")
}

#[test]
fn a_view_read_in_a_definer_body_reads_the_owner_as_the_role() {
    let role = "current_user::TEXT";
    assert_eq!(copied(&viewing(role, &as_own(COPY))), "1 own");
    assert_eq!(copied(&viewing(role, &format!("{VIEWED}{}", as_own(COPY)))), "1 own");
    let nested = format!(
        "{VIEWED} CREATE VIEW x AS SELECT DISTINCT id, who FROM w; ALTER VIEW x OWNER TO own;
         GRANT SELECT ON x TO alice, bob;{}",
        as_own("INSERT INTO audit SELECT id, who FROM x;")
    );
    assert_eq!(copied(&viewing(role, &nested)), "1 own");
}

#[test]
fn a_view_read_in_a_definer_helper_reads_the_owner_as_the_role() {
    let helper = "CREATE FUNCTION h() RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER
           AS $$ SELECT EXISTS (SELECT 1 FROM w WHERE who = 'own') $$;
         ALTER FUNCTION h() OWNER TO own;";
    let recorded = "CASE WHEN h() THEN 'own' ELSE 'other' END";
    let body = as_own(&format!("INSERT INTO audit VALUES (NEW.id, {recorded});"));
    let sql = viewing("current_user::TEXT", &format!("{VIEWED}{helper}{body}"));
    assert_eq!(copied(&sql), "1 own");
}

#[test]
fn a_view_read_in_a_definer_body_calls_what_the_owner_may() {
    assert_eq!(copied(&viewing("public.only_own()", &as_own(COPY))), "1 secret");
    for (called, denied) in [("public.only_alice()", "own"), ("public.only_own()", "alice")] {
        let sql = viewing(called, &format!("{VIEWED}{}", as_own(COPY)));
        let refused = refusal(&sql, &options());
        assert!(refused.contains(&format!("called by {denied}, which lacks EXECUTE")), "{refused}");
    }
}

/// The view `w` of `own` over `log`, which both acting roles write.
const LOG_VIEW: &str = "CREATE VIEW w AS SELECT id FROM log;
    ALTER VIEW w OWNER TO own;
    GRANT SELECT, INSERT ON w TO alice, bob;";

/// A definer trigger of `own` on `t` writing `log` through `w`.
const THROUGH_THE_VIEW: &str = "
CREATE TABLE u (id INT PRIMARY KEY);
GRANT SELECT, INSERT ON u TO alice, bob;
GRANT INSERT ON w TO own;
CREATE FUNCTION through() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN INSERT INTO w (id) VALUES (NEW.id); RETURN NULL; END $$;
ALTER FUNCTION through() OWNER TO own;
CREATE TRIGGER through AFTER INSERT ON u FOR EACH ROW EXECUTE FUNCTION through();";

#[test]
fn a_trigger_fired_through_a_view_runs_as_the_caller() {
    let named = noting("record", "true", None);
    let chosen = noting("by_owner", "current_user = 'own'", None);
    for (triggers, expected) in
        [(named, "3 record alice, 4 record own"), (chosen, "4 by_owner own")]
    {
        let mut connection = replica(&format!(
            "{LOG_WRITTEN_BY_A_DEFINER_BODY}{LOG_VIEW}{THROUGH_THE_VIEW}{triggers}"
        ));
        act_as(Some("alice"));
        for write in ["INSERT INTO w VALUES (3)", "INSERT INTO u VALUES (4)"] {
            execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
        }
        let records: String = query_value(
            &mut connection,
            "SELECT group_concat(id || ' ' || who, ', ') FROM audit",
            [],
        )
        .expect("read the records");
        assert_eq!(records, expected);
    }
}

#[test]
fn a_view_still_writes_what_its_owner_alone_may() {
    let sql = "CREATE ROLE own BYPASSRLS;
        CREATE TABLE log (id INT PRIMARY KEY);
        GRANT SELECT ON log TO alice, bob;
        GRANT SELECT, INSERT ON log TO own;";
    let mut connection = replica(&format!("{sql}{LOG_VIEW}"));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO w VALUES (3)", []).expect("own may write log");
    execute(&mut connection, "INSERT INTO log VALUES (4)", []).expect_err("alice may not");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), 1);
}

/// `log`, whose `who` takes `default`, written through `w` of `own`, a body of
/// `own` on `u` writing `w` too.
fn defaulted_through_the_view(default: &str, rest: &str) -> String {
    format!(
        "CREATE ROLE own BYPASSRLS;
         CREATE FUNCTION only_alice() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT 'hers'::TEXT $$;
         REVOKE EXECUTE ON FUNCTION only_alice() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION only_alice() TO alice, bob;
         CREATE TABLE log (id INT PRIMARY KEY, who TEXT DEFAULT {default});
         GRANT SELECT, INSERT ON log TO own;
         GRANT SELECT ON log TO alice, bob;
         CREATE VIEW w AS SELECT id, who FROM log;
         ALTER VIEW w OWNER TO own;
         GRANT SELECT, INSERT ON w TO alice, bob;
         {THROUGH_THE_VIEW}
         {rest}"
    )
}

/// What `log` holds once `alice` makes `writes`.
fn logged(sql: &str, writes: &[&str]) -> String {
    let mut connection = replica(sql);
    act_as(Some("alice"));
    for write in writes {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    query_value(
        &mut connection,
        "SELECT group_concat(id || ' ' || who, ', ') FROM (SELECT * FROM log ORDER BY id)",
        [],
    )
    .expect("read the log")
}

#[test]
fn a_default_drawn_through_a_view_reads_the_caller_as_the_role() {
    let views = "CREATE VIEW x AS SELECT id, who FROM w; ALTER VIEW x OWNER TO own;
        CREATE VIEW unowned AS SELECT id, who FROM log;
        GRANT SELECT, INSERT ON x, unowned TO alice, bob;";
    let sql = defaulted_through_the_view("current_user", views);
    let writes = [
        "INSERT INTO w (id) VALUES (1)",
        "INSERT INTO w (id, who) VALUES (2, 'given')",
        "INSERT INTO x (id) VALUES (3)",
        "INSERT INTO u VALUES (4)",
        "INSERT INTO unowned (id) VALUES (5)",
    ];
    assert_eq!(logged(&sql, &writes), "1 alice, 2 given, 3 alice, 4 own, 5 alice");
}

#[test]
fn a_default_drawn_through_a_view_calls_what_the_caller_may() {
    let sql = defaulted_through_the_view("only_alice()", "");
    let writes = ["INSERT INTO w (id) VALUES (1)", "INSERT INTO w (id, who) VALUES (2, 'given')"];
    assert_eq!(logged(&sql, &writes), "1 hers, 2 given");
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    let refused = execute(&mut connection, "INSERT INTO u VALUES (4)", [])
        .expect_err("own may not call only_alice")
        .to_string();
    assert!(refused.contains("permission denied for function only_alice"), "{refused}");
}

#[test]
fn a_default_drawn_through_a_view_raises_for_the_role_denied_its_function() {
    let sql = defaulted_through_the_view("only_alice()", "")
        .replace("only_alice() TO alice, bob;", "only_alice() TO alice, own;");
    let mut connection = replica(&sql);
    act_as(Some("bob"));
    let refused = execute(&mut connection, "INSERT INTO w (id) VALUES (1)", [])
        .expect_err("bob may not call only_alice")
        .to_string();
    assert!(refused.contains("permission denied for function only_alice"), "{refused}");
    for (role, write) in [
        ("bob", "INSERT INTO w (id, who) VALUES (2, 'given')"),
        ("bob", "INSERT INTO u VALUES (3)"),
        ("alice", "INSERT INTO w (id) VALUES (4)"),
    ] {
        act_as(Some(role));
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let log: String = query_value(
        &mut connection,
        "SELECT group_concat(id || ' ' || who, ', ') FROM (SELECT * FROM log ORDER BY id)",
        [],
    )
    .expect("read the log");
    assert_eq!(log, "2 given, 3 hers, 4 hers");
}

#[test]
fn a_uuid_default_drawn_through_a_view_is_stored_as_the_table_stores_it() {
    let nil = "00000000-0000-0000-0000-00000000000";
    let sql = format!(
        "CREATE ROLE own BYPASSRLS;
         CREATE TABLE log (id INT PRIMARY KEY, v UUID DEFAULT
           CASE WHEN current_user = 'own' THEN '{nil}1'::uuid ELSE '{nil}2'::uuid END);
         GRANT SELECT, INSERT ON log TO own, alice, bob;
         {LOG_VIEW}"
    )
    .replace("SELECT id FROM log", "SELECT id, v FROM log");
    let options = options().with_uuid_representation(UuidRepresentation::Blob);
    let mut connection = hosting(&batch(&sql).translate(&options).expect("translate"));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO w (id) VALUES (1)", []).expect("write the view");
    let stored: String = query_value(&mut connection, "SELECT hex(v) FROM log", []).expect("read");
    assert_eq!(stored, format!("{nil}2").replace('-', ""));
}

/// The invoker trigger `record` running `body` after a write of `log`, and the
/// tables it writes, one `alice` may only read and one a policy guards.
fn recording(body: &str) -> String {
    format!(
        "CREATE ROLE own BYPASSRLS;
         CREATE TABLE log (id INT PRIMARY KEY);
         CREATE TABLE audit (id INT, who TEXT);
         CREATE TABLE secured (id INT PRIMARY KEY, who TEXT);
         ALTER TABLE secured ENABLE ROW LEVEL SECURITY;
         CREATE POLICY low ON secured USING (true) WITH CHECK (id < 10);
         GRANT SELECT ON log, audit TO alice, bob;
         GRANT SELECT, INSERT ON log, audit, secured TO own;
         GRANT SELECT, INSERT ON secured TO alice, bob;
         {LOG_VIEW}
         CREATE VIEW x AS SELECT id FROM w;
         ALTER VIEW x OWNER TO own;
         GRANT SELECT, INSERT ON x TO alice, bob;
         CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {body} RETURN NULL; END $$;
         CREATE TRIGGER record AFTER INSERT ON log
           FOR EACH ROW WHEN (NEW.id < 100) EXECUTE FUNCTION g();
         {THROUGH_THE_VIEW}"
    )
}

#[test]
fn a_trigger_fired_through_a_view_writes_with_the_callers_grants() {
    for (body, denied) in [
        ("INSERT INTO audit VALUES (NEW.id, current_user);", "audit"),
        ("INSERT INTO log VALUES (NEW.id + 100);", "log"),
    ] {
        let mut connection = replica(&recording(body));
        act_as(Some("alice"));
        for view in ["w", "x"] {
            let refused = execute(&mut connection, &format!("INSERT INTO {view} VALUES (3)"), [])
                .expect_err("alice may not write the table")
                .to_string();
            assert!(refused.contains("permission denied") && refused.contains(denied), "{refused}");
        }
        assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), 0);
        execute(&mut connection, "INSERT INTO u VALUES (4)", []).expect("own may write it");
        assert_eq!(count(&mut connection, "SELECT count(*) FROM log WHERE id = 4"), 1);
        execute(&mut connection, "INSERT INTO log VALUES (5)", []).expect_err("alice may not");
    }
}

#[test]
fn a_trigger_fired_through_a_view_writes_under_the_callers_policies() {
    let mut connection = replica(&recording("INSERT INTO secured VALUES (NEW.id, current_user);"));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO w VALUES (4)", []).expect("the policy lets 4 through");
    let refused = execute(&mut connection, "INSERT INTO w VALUES (40)", [])
        .expect_err("the policy refuses 40")
        .to_string();
    assert!(refused.contains("row-level security policy"), "{refused}");
    execute(&mut connection, "INSERT INTO u VALUES (50)", []).expect("own bypasses the policy");
    let stored: String = query_value(
        &mut connection,
        "SELECT group_concat(id || ' ' || who, ', ') FROM (SELECT * FROM secured ORDER BY id)",
        [],
    )
    .expect("read the rows");
    assert_eq!(stored, "4 alice, 50 own");
}

#[test]
fn a_definer_body_writing_a_view_stays_its_owner_in_the_triggers_it_fires() {
    for selected in ["SELECT id", "SELECT DISTINCT id"] {
        let mut connection = replica(&format!(
            "CREATE ROLE own BYPASSRLS;
             CREATE TABLE log (id INT PRIMARY KEY);
             CREATE TABLE audit (id INT, who TEXT);
             CREATE TABLE u (id INT PRIMARY KEY);
             GRANT SELECT, INSERT ON log, audit, u TO alice, bob, own;
             CREATE VIEW v AS {selected} FROM log;
             ALTER VIEW v OWNER TO own;
             GRANT SELECT, INSERT ON v TO alice, bob, own;
             CREATE FUNCTION took() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN INSERT INTO log VALUES (NEW.id); RETURN NEW; END $$;
             CREATE TRIGGER took INSTEAD OF INSERT ON v FOR EACH ROW EXECUTE FUNCTION took();
             CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS
                 $$ BEGIN INSERT INTO audit VALUES (NEW.id, current_user); RETURN NULL; END $$;
             CREATE TRIGGER record AFTER INSERT ON log FOR EACH ROW EXECUTE FUNCTION g();
             CREATE FUNCTION through() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS
                 $$ BEGIN INSERT INTO v (id) VALUES (NEW.id); RETURN NULL; END $$;
             ALTER FUNCTION through() OWNER TO own;
             CREATE TRIGGER through AFTER INSERT ON u FOR EACH ROW EXECUTE FUNCTION through();"
        ));
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO u VALUES (1)", []).expect("the body writes the view");
        execute(&mut connection, "INSERT INTO v (id) VALUES (2)", [])
            .expect("alice writes the view");
        let recorded: String = query_value(
            &mut connection,
            "SELECT group_concat(id || who) FROM (SELECT id, who FROM audit ORDER BY id)",
            [],
        )
        .expect("the audit reads");
        assert_eq!(recorded, "1own,2alice", "{selected}");
    }
}

/// [`LOG_WRITTEN_BY_A_DEFINER_BODY`] with the columns `columns` added to
/// `log`, whose body runs `body`, and `only_own()`, which `own` alone may call.
fn drawing(columns: &str, body: &str) -> String {
    let log = LOG_WRITTEN_BY_A_DEFINER_BODY
        .replace(
            "CREATE TABLE log (id INT PRIMARY KEY);",
            &format!(
                "CREATE FUNCTION only_own() RETURNS TEXT LANGUAGE sql STABLE
                   AS $$ SELECT 'only'::TEXT $$;
                 REVOKE EXECUTE ON FUNCTION only_own() FROM PUBLIC;
                 GRANT EXECUTE ON FUNCTION only_own() TO own;
                 CREATE TABLE log (id INT PRIMARY KEY, {columns});"
            ),
        )
        .replace("INSERT INTO log (id) VALUES (NEW.id);", body);
    format!("{log} GRANT UPDATE ON log TO alice, bob, own;")
}

const LOG_THE_ID: &str = "INSERT INTO log (id) VALUES (NEW.id);";

#[test]
fn a_definer_body_draws_the_defaults_of_its_owner() {
    for body in [
        LOG_THE_ID,
        "INSERT INTO log (id, who) VALUES (NEW.id, DEFAULT);",
        "INSERT INTO log VALUES (NEW.id);",
        "INSERT INTO log (id) SELECT NEW.id;",
        "INSERT INTO log (id) SELECT id FROM t WHERE id = NEW.id;",
        "INSERT INTO log (id) SELECT NEW.id UNION SELECT NEW.id;",
        "INSERT INTO log (id) (SELECT id FROM t WHERE id = NEW.id ORDER BY id LIMIT 1);",
        "INSERT INTO log (id, who) VALUES (NEW.id, 'given')
           ON CONFLICT (id) DO NOTHING;
         UPDATE log SET who = DEFAULT WHERE id = NEW.id;",
        "INSERT INTO log (id, who) VALUES (NEW.id, 'given');
         INSERT INTO log (id) VALUES (NEW.id)
           ON CONFLICT (id) DO UPDATE SET who = EXCLUDED.who;",
    ] {
        let sql = drawing("who TEXT DEFAULT current_user", body);
        let writes = ["INSERT INTO t VALUES (1)", "INSERT INTO log (id) VALUES (2)"];
        assert_eq!(logged(&sql, &writes), "1 own, 2 alice", "{body}");
    }
}

#[test]
fn a_row_of_defaults_is_drawn_as_the_owner_of_the_body() {
    let sql = drawing("who TEXT DEFAULT current_user", "INSERT INTO log DEFAULT VALUES;")
        .replace("log (id INT PRIMARY KEY", "log (id INT DEFAULT 7 UNIQUE");
    assert_eq!(logged(&sql, &["INSERT INTO t VALUES (1)"]), "7 own");
}

#[test]
fn a_secured_table_holds_the_defaults_of_the_body_owner() {
    let sql = format!(
        "{} ALTER TABLE log ENABLE ROW LEVEL SECURITY;
         CREATE POLICY mine ON log USING (true) WITH CHECK (who = current_user);",
        drawing("who TEXT DEFAULT current_user", LOG_THE_ID)
    );
    let writes = ["INSERT INTO t VALUES (1)", "INSERT INTO log (id) VALUES (2)"];
    assert_eq!(logged(&sql, &writes), "1 own, 2 alice");
}

/// The refusal of `write` made by `alice` on `connection`.
fn refused_write(connection: &mut SqliteConnection, write: &str) -> String {
    execute(connection, write, []).expect_err(write).to_string()
}

#[test]
fn a_default_an_acting_role_may_not_call_raises_when_it_draws_it() {
    let secured = "ALTER TABLE log ENABLE ROW LEVEL SECURITY;
        CREATE POLICY every ON log USING (true);";
    for security in ["", secured] {
        let sql = format!("{}{security}", drawing("who TEXT DEFAULT only_own()", LOG_THE_ID));
        let mut connection = replica(&sql);
        act_as(Some("alice"));
        for write in ["INSERT INTO t VALUES (1)", "INSERT INTO log (id, who) VALUES (2, 'given')"] {
            execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
        }
        let refused = refused_write(&mut connection, "INSERT INTO log (id) VALUES (3)");
        assert!(refused.contains("permission denied for function only_own"), "{refused}");
        let log: String =
            query_value(&mut connection, "SELECT group_concat(id || ' ' || who) FROM log", [])
                .expect("read the log");
        assert_eq!(log, "1 only,2 given");
    }
}

#[test]
fn a_default_one_acting_role_may_not_call_answers_the_other() {
    let sql = format!(
        "{} GRANT EXECUTE ON FUNCTION only_own() TO bob;",
        drawing("who TEXT DEFAULT only_own()", LOG_THE_ID)
    );
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    let refused = refused_write(&mut connection, "INSERT INTO log (id) VALUES (1)");
    assert!(refused.contains("permission denied for function only_own"), "{refused}");
    act_as(Some("bob"));
    execute(&mut connection, "INSERT INTO log (id) VALUES (2)", []).expect("bob may call it");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log WHERE who = 'only'"), 1);
}

#[test]
fn a_check_judges_a_definer_body_as_its_owner() {
    let violated = "new row for relation \"log\" violates check constraint";
    let body = "INSERT INTO t VALUES (1)";
    let own_write = "INSERT INTO log (id) VALUES (2)";
    // The column `owner` shares its name with one of the replica's own.
    for (check, accepted, refused) in [
        ("owner TEXT, CHECK (current_user = 'own')", body, own_write),
        ("owner TEXT CHECK (current_user = 'own')", body, own_write),
        ("owner TEXT, CHECK (current_user = 'alice')", own_write, body),
        ("owner TEXT, CHECK (id > 0 AND current_user <> 'own')", own_write, body),
    ] {
        let mut connection = replica(&drawing(check, LOG_THE_ID));
        act_as(Some("alice"));
        execute(&mut connection, accepted, []).unwrap_or_else(|error| panic!("{error}\n{check}"));
        let message = refused_write(&mut connection, refused);
        assert!(message.contains(violated), "{check}: {message}");
        assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), 1, "{check}");
    }
}

/// [`drawing`] with the functions `acting()`, reading the current role, and
/// `outer_acting()`, calling it.
fn drawing_the_role(columns: &str, body: &str) -> String {
    format!(
        "CREATE FUNCTION acting() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT current_user::TEXT $$;
         CREATE FUNCTION outer_acting() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT acting() $$;
         {}",
        drawing(columns, body)
    )
}

#[test]
fn a_check_calling_a_function_that_reads_the_role_judges_the_writer() {
    let body = "INSERT INTO t VALUES (1)";
    let own_write = "INSERT INTO log (id) VALUES (2)";
    for (check, accepted, refused) in [
        ("who TEXT, CHECK (acting() = 'own')", body, own_write),
        ("who TEXT CHECK (outer_acting() = 'own')", body, own_write),
        ("who TEXT, CHECK (acting() = 'alice')", own_write, body),
    ] {
        let mut connection = replica(&drawing_the_role(check, LOG_THE_ID));
        act_as(Some("alice"));
        execute(&mut connection, accepted, []).unwrap_or_else(|error| panic!("{error}\n{check}"));
        let message = refused_write(&mut connection, refused);
        assert!(message.contains("violates check constraint"), "{check}: {message}");
        assert_eq!(count(&mut connection, "SELECT count(*) FROM log"), 1, "{check}");
    }
}

#[test]
fn a_definer_body_calling_a_function_that_reads_the_role_reads_its_owner() {
    for (columns, body) in [
        ("who TEXT", "INSERT INTO log VALUES (NEW.id, acting());"),
        ("who TEXT", "INSERT INTO log VALUES (NEW.id, outer_acting());"),
        ("who TEXT DEFAULT acting()", LOG_THE_ID),
    ] {
        let mut connection = replica(&drawing_the_role(columns, body));
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO t VALUES (1)", [])
            .unwrap_or_else(|error| panic!("{error}\n{body}"));
        let who: String = query_value(&mut connection, "SELECT who FROM log", []).expect("a row");
        assert_eq!(who, "own", "{columns} {body}");
    }
}

#[test]
fn a_definer_body_calling_a_function_that_counts_the_rows_of_the_role_counts_its_owners() {
    let sql = format!(
        "{} CREATE TABLE held (id INT PRIMARY KEY, owned_by TEXT);
         GRANT SELECT, INSERT ON held TO alice, bob, own;
         CREATE FUNCTION held_rows() RETURNS BIGINT LANGUAGE sql STABLE
           AS $$ SELECT count(*) FROM held WHERE owned_by = current_user $$;",
        drawing("who TEXT", "INSERT INTO log VALUES (NEW.id, held_rows()::TEXT);")
    );
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    for write in
        ["INSERT INTO held VALUES (1, 'own'), (2, 'own'), (3, 'alice')", "INSERT INTO t VALUES (1)"]
    {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log WHERE who = '2'"), 1);
}

#[test]
fn a_key_action_checks_a_function_that_reads_the_role_as_the_table_owner() {
    let sql = format!(
        "CREATE FUNCTION acting() RETURNS TEXT LANGUAGE sql STABLE
           AS $$ SELECT current_user::TEXT $$;
         {}",
        checked_action("ON DELETE SET NULL", "coalesce(p, 0) = 1 OR acting() = 'own'")
    );
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    for write in ["INSERT INTO p VALUES (1)", "INSERT INTO c VALUES (1, 1)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let refused = refused_write(&mut connection, "UPDATE c SET p = NULL");
    assert!(refused.contains("violates check constraint"), "{refused}");
    execute(&mut connection, "DELETE FROM p", []).expect("the action writes as own");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM c WHERE p IS NULL"), 1);
}

#[test]
fn a_check_added_with_a_column_is_refused_where_a_body_writes_as_its_owner() {
    let added = |check: &str| {
        format!(
            "{} ALTER TABLE log ADD COLUMN extra TEXT CHECK ({check});",
            drawing("who TEXT", LOG_THE_ID)
        )
    };
    let refused = refusal(&added("current_user = 'own'"), &options());
    assert!(
        refused.contains("CHECK (current_user = 'own') on the added column extra"),
        "{refused}"
    );
    let sql = added("extra <> 'no'").replace(
        "log ADD COLUMN extra TEXT CHECK",
        "log ADD COLUMN extra TEXT DEFAULT current_user CHECK",
    );
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO t VALUES (1)", []).expect("the body writes");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM log WHERE extra = 'own'"), 1);
}

#[test]
fn a_domain_check_is_refused_where_a_body_writes_as_its_owner() {
    let domain = "CREATE DOMAIN owned AS TEXT CONSTRAINT by_owner CHECK (current_user = 'own');";
    for sql in [
        format!("{domain} {}", drawing("who owned", LOG_THE_ID)),
        format!(
            "{domain} {} ALTER TABLE log ADD COLUMN extra owned;",
            drawing("who TEXT", LOG_THE_ID)
        ),
    ] {
        let refused = refusal(&sql, &options());
        assert!(refused.contains("The check by_owner of domain owned reads the role"), "{refused}");
    }
}

#[test]
fn a_check_on_an_update_is_judged_as_the_role_writing() {
    let body = "UPDATE log SET who = 'own' WHERE id = NEW.id;";
    let mut connection = replica(&drawing("who TEXT CHECK (who = current_user)", body));
    act_as(Some("alice"));
    for write in ["INSERT INTO log VALUES (1, 'alice')", "INSERT INTO t VALUES (1)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let refused = refused_write(&mut connection, "UPDATE log SET id = 3");
    assert!(refused.contains("violates check constraint"), "{refused}");
    execute(&mut connection, "UPDATE log SET who = 'alice'", []).expect("alice names herself");
}

#[test]
fn a_check_an_acting_role_may_not_call_lets_the_body_write() {
    let mut connection = replica(&drawing("who TEXT, CHECK (only_own() = 'only')", LOG_THE_ID));
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO t VALUES (1)", []).expect("own may call it");
    let refused = refused_write(&mut connection, "INSERT INTO log (id) VALUES (2)");
    assert!(refused.contains("permission denied for function only_own"), "{refused}");
}

#[test]
fn a_check_reading_the_clock_or_a_filled_column_is_judged_as_the_writer() {
    let clocked =
        drawing("who TEXT, CHECK (now() IS NOT NULL AND current_user = 'own')", LOG_THE_ID);
    let filled = format!(
        "{} CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS
              $$ BEGIN NEW.who := 'filled'; RETURN NEW; END $$;
            CREATE TRIGGER fill BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION fill();",
        drawing("who TEXT, CHECK (who = 'filled' AND current_user = 'own')", LOG_THE_ID)
    );
    for sql in [clocked, filled] {
        let mut connection = replica(&sql);
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO t VALUES (1)", [])
            .unwrap_or_else(|error| panic!("{error}\n{sql}"));
        let refused = refused_write(&mut connection, "INSERT INTO log (id) VALUES (2)");
        assert!(refused.contains("violates check constraint"), "{refused}");
    }
}

#[test]
fn a_key_action_is_checked_as_the_table_owner() {
    let mut connection = replica(
        "CREATE ROLE own BYPASSRLS;
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT REFERENCES p ON DELETE SET NULL,
           CHECK (p IS NOT NULL OR current_user = 'own'));
         ALTER TABLE p OWNER TO own;
         ALTER TABLE c OWNER TO own;
         CREATE TABLE audit (id INT, who TEXT);
         GRANT INSERT ON audit TO own, alice, bob;
         CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS
           $$ BEGIN INSERT INTO audit VALUES (NEW.id, current_user); RETURN NULL; END $$;
         CREATE TRIGGER g AFTER UPDATE ON c FOR EACH ROW EXECUTE FUNCTION g();
         GRANT SELECT, INSERT, UPDATE, DELETE ON p, c TO alice, bob;",
    );
    act_as(Some("alice"));
    for write in ["INSERT INTO p VALUES (1)", "INSERT INTO c VALUES (1, 1)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let refused = refused_write(&mut connection, "UPDATE c SET p = NULL");
    assert!(refused.contains("violates check constraint"), "{refused}");
    execute(&mut connection, "DELETE FROM p", []).expect("the action writes as own");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM c WHERE p IS NULL"), 1);
}

/// `p` and the table `c` referencing it with `key` under `check`, both owned
/// by `own`.
fn checked_action(key: &str, check: &str) -> String {
    format!(
        "CREATE ROLE own BYPASSRLS;
         CREATE FUNCTION only_own() RETURNS text LANGUAGE sql STABLE AS $$ SELECT 'only' $$;
         REVOKE ALL ON FUNCTION only_own() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION only_own() TO own;
         CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (id INT PRIMARY KEY, p INT DEFAULT 9 REFERENCES p {key}, CHECK ({check}));
         ALTER TABLE p OWNER TO own;
         ALTER TABLE c OWNER TO own;
         GRANT SELECT, INSERT, UPDATE, DELETE ON p, c TO alice, bob;"
    )
}

#[test]
fn a_key_action_firing_no_trigger_is_checked_as_the_table_owner() {
    for (key, check, action, kept) in [
        (
            "ON DELETE SET NULL",
            "coalesce(p, 0) = 1 OR current_user = 'own'",
            "DELETE FROM p WHERE id = 1",
            "",
        ),
        (
            "ON DELETE SET DEFAULT",
            "coalesce(p, 0) = 1 OR current_user = 'own'",
            "DELETE FROM p WHERE id = 1",
            "9",
        ),
        (
            "ON UPDATE CASCADE",
            "coalesce(p, 0) = 1 OR current_user = 'own'",
            "UPDATE p SET id = 5 WHERE id = 1",
            "5",
        ),
    ] {
        let mut connection = replica(&checked_action(key, check));
        act_as(Some("alice"));
        for write in ["INSERT INTO p VALUES (1), (9)", "INSERT INTO c VALUES (1, 1)"] {
            execute(&mut connection, write, [])
                .unwrap_or_else(|error| panic!("{error}\n{write}\n{check}"));
        }
        let refused = refused_write(&mut connection, "UPDATE c SET p = 9");
        assert!(refused.contains("violates check constraint"), "{key} {check}: {refused}");
        execute(&mut connection, action, [])
            .unwrap_or_else(|error| panic!("{error}\n{key} {check}"));
        let held: String = query_value(&mut connection, "SELECT coalesce(p, '') || '' FROM c", [])
            .expect("read c");
        assert_eq!(held, kept, "{key} {check}");
    }
}

#[test]
fn a_key_action_calls_what_the_table_owner_may_call() {
    let sql = format!(
        "{} CREATE FUNCTION refer() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS
              $$ BEGIN INSERT INTO c VALUES (NEW.id, NEW.id); RETURN NULL; END $$;
            ALTER FUNCTION refer() OWNER TO own;
            CREATE TRIGGER refer AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION refer();",
        checked_action("ON DELETE SET NULL", "only_own() = 'only'")
    );
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    execute(&mut connection, "INSERT INTO p VALUES (1)", []).expect("own refers to it");
    let refused = refused_write(&mut connection, "INSERT INTO c VALUES (2, 1)");
    assert!(refused.contains("permission denied for function only_own"), "{refused}");
    execute(&mut connection, "DELETE FROM p", []).expect("own may call it");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM c WHERE p IS NULL"), 1);
}

#[test]
fn a_key_action_the_table_owner_may_not_make_is_refused() {
    let sql = checked_action("ON DELETE SET NULL", "coalesce(p, 0) = 1 OR current_user <> 'own'");
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    for write in ["INSERT INTO p VALUES (1)", "INSERT INTO c VALUES (1, 1), (2, NULL)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    let refused = refused_write(&mut connection, "DELETE FROM p");
    assert!(refused.contains("violates check constraint"), "{refused}");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM p"), 1);
    execute(&mut connection, "UPDATE c SET p = NULL", []).expect("alice may");
}

#[test]
fn a_key_action_every_role_checks_alike_stays_the_key_of_sqlite() {
    for (key, check) in [
        ("ON DELETE SET NULL", "id > 0"),
        ("ON DELETE CASCADE", "p IS NOT NULL OR current_user = 'own'"),
    ] {
        let translated =
            joined(&batch(&checked_action(key, check)).translate(&options()).expect("translate"));
        assert!(translated.contains(key), "{translated}");
    }
}

/// `log` with the column `who`, `only_own()` as [`drawing`] has it, and the
/// function `s()` running `body` for each row `event` writes on `log`. `s()`
/// runs as `own` where `definer` is true.
fn stamping(event: &str, body: &str, definer: bool) -> String {
    let (security, handover) =
        if definer { ("SECURITY DEFINER", "ALTER FUNCTION s() OWNER TO own;") } else { ("", "") };
    format!(
        "{} CREATE FUNCTION s() RETURNS trigger LANGUAGE plpgsql {security} AS $$ {body} $$;
         {handover}
         CREATE TRIGGER stamp BEFORE {event} ON log FOR EACH ROW EXECUTE FUNCTION s();",
        drawing("who TEXT", LOG_THE_ID)
    )
}

const STAMP: &str = "BEGIN NEW.who := current_user; RETURN NEW; END";

/// What `log` holds after `alice` writes row 1 through the body of `own` and
/// row 2 herself.
fn stamped(sql: &str) -> String {
    let mut connection = replica(sql);
    act_as(Some("alice"));
    for write in ["INSERT INTO t VALUES (1)", "INSERT INTO log (id) VALUES (2)"] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
    }
    query_value(
        &mut connection,
        "SELECT group_concat(id || ' ' || who) FROM (SELECT id, who FROM log ORDER BY id)",
        [],
    )
    .expect("the log reads")
}

#[test]
fn a_stamp_reads_the_role_making_the_write() {
    let captured = "BEGIN NEW.who := current_user || (random() * 0)::INT;
        NEW.who := NEW.who || NEW.who; RETURN NEW; END";
    let secured = "ALTER TABLE log ENABLE ROW LEVEL SECURITY;
        CREATE POLICY everyone ON log USING (true) WITH CHECK (true);";
    for event in ["INSERT", "INSERT OR UPDATE"] {
        let invoker = stamping(event, STAMP, false);
        assert_eq!(stamped(&invoker), "1 own,2 alice", "{event}");
        assert_eq!(stamped(&format!("{invoker}{secured}")), "1 own,2 alice", "secured {event}");
        assert_eq!(
            stamped(&stamping(event, captured, false)),
            "1 own0own0,2 alice0alice0",
            "{event}"
        );
        assert_eq!(stamped(&stamping(event, STAMP, true)), "1 own,2 own", "definer {event}");
    }
}

#[test]
fn a_stamp_on_an_update_reads_the_role_making_the_write() {
    let sql = stamping("UPDATE", STAMP, false).replace(LOG_THE_ID, "UPDATE log SET id = id;");
    let mut connection = replica(&sql);
    act_as(Some("alice"));
    let who = "SELECT who FROM log";
    for (write, expected) in [
        ("INSERT INTO log VALUES (1, 'none')", "none"),
        ("INSERT INTO t VALUES (1)", "own"),
        ("UPDATE log SET id = 2", "alice"),
    ] {
        execute(&mut connection, write, []).unwrap_or_else(|error| panic!("{error}\n{write}"));
        assert_eq!(query_value::<String>(&mut connection, who, []).unwrap(), expected, "{write}");
    }
}

/// `alice` sees no row of `secret`, and `own` bypasses its policies.
#[test]
fn a_stamp_reads_a_secured_table_as_the_role_it_runs_as() {
    let body = "BEGIN NEW.who := (SELECT count(*) FROM secret)::TEXT; RETURN NEW; END";
    let sql = format!(
        "CREATE TABLE secret (id INT PRIMARY KEY);
         ALTER TABLE secret ENABLE ROW LEVEL SECURITY;
         CREATE POLICY nobody ON secret FOR SELECT USING (id < 0);
         CREATE FUNCTION hide() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS
           $$ BEGIN INSERT INTO secret VALUES (7); RETURN NEW; END $$;
         {}
         GRANT SELECT, INSERT ON secret TO alice, bob, own;
         ALTER FUNCTION hide() OWNER TO own;
         CREATE TRIGGER a_hide BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION hide();",
        stamping("INSERT", body, false)
    );
    assert_eq!(stamped(&sql), "1 1,2 0");
}

#[test]
fn a_stamp_calls_what_the_role_it_runs_as_may() {
    let body = "BEGIN NEW.who := only_own(); RETURN NEW; END";
    assert_eq!(stamped(&stamping("INSERT", body, true)), "1 only,2 only");
    let only_alice = "GRANT EXECUTE ON FUNCTION only_own() TO alice, bob;
        REVOKE EXECUTE ON FUNCTION only_own() FROM own;";
    let mut connection = replica(&format!("{}{only_alice}", stamping("INSERT", body, false)));
    act_as(Some("alice"));
    let refused = refused_write(&mut connection, "INSERT INTO t VALUES (1)");
    assert!(refused.contains("permission denied for function only_own"), "{refused}");
    execute(&mut connection, "INSERT INTO log (id) VALUES (2)", []).expect("alice may call it");
}

/// PostgreSQL asks no `UPDATE` privilege for what a `BEFORE` trigger assigns
/// to `NEW`. `alice` holds `granted` on `stamped`, and `bob` every privilege.
#[test]
fn a_stamp_needs_no_update_privilege() {
    let secured = "ALTER TABLE stamped ENABLE ROW LEVEL SECURITY;
        CREATE POLICY everyone ON stamped USING (true) WITH CHECK (true);";
    for (granted, security, updates_id) in [
        ("SELECT, INSERT", "", false),
        ("SELECT, INSERT", secured, false),
        ("SELECT, INSERT, UPDATE (id)", "", true),
        ("SELECT, INSERT, UPDATE (id)", secured, true),
    ] {
        let case = format!("{granted} {security}");
        let mut connection = replica(&format!(
            "CREATE TABLE stamped (id INT PRIMARY KEY, who TEXT);
             GRANT {granted} ON stamped TO alice;
             GRANT SELECT, INSERT, UPDATE ON stamped TO bob;
             CREATE FUNCTION s() RETURNS trigger LANGUAGE plpgsql AS $$ {STAMP} $$;
             CREATE TRIGGER stamp BEFORE INSERT OR UPDATE ON stamped
               FOR EACH ROW EXECUTE FUNCTION s();
             {security}"
        ));
        let who = "SELECT who FROM stamped";
        act_as(Some("alice"));
        execute(&mut connection, "INSERT INTO stamped (id) VALUES (5)", [])
            .unwrap_or_else(|error| panic!("{error}\n{case}"));
        assert_eq!(query_value::<String>(&mut connection, who, []).unwrap(), "alice", "{case}");
        let refused = refused_write(&mut connection, "UPDATE stamped SET who = 'bob'");
        assert!(refused.contains("permission denied for table stamped"), "{case}: {refused}");
        act_as(Some("bob"));
        execute(&mut connection, "UPDATE stamped SET who = 'x'", []).expect("bob updates");
        assert_eq!(query_value::<String>(&mut connection, who, []).unwrap(), "bob", "{case}");
        act_as(Some("alice"));
        let moved = execute(&mut connection, "UPDATE stamped SET id = 6", []);
        assert_eq!(moved.is_ok(), updates_id, "{case}: {moved:?}");
        let expected = if updates_id { "alice" } else { "bob" };
        assert_eq!(query_value::<String>(&mut connection, who, []).unwrap(), expected, "{case}");
    }
}
