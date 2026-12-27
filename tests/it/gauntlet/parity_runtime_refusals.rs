//! Parity for the refusals a query raises where the acting role is read at run
//! time, read on the replica through `postgres_error`.

use diesel::{
    ExpressionMethods, QueryDsl, QueryResult, RunQueryDsl, SqliteConnection,
    result::Error as DieselError,
};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2Sqlite, SqlState, postgres_error};
use sqlstate::pg;

use crate::{
    helpers::{
        jsonb_functions::with_functions,
        postgres::{ServerDatabase, apply, fresh_database},
    },
    test_runtime_role::{act_as, batch, deliver, options, replica, replica_with},
};

/// `alice` may lock no row of either table and `bob` those of both.
const SCHEMA: &str = r#"
    CREATE TABLE tags (id INT PRIMARY KEY);
    CREATE TABLE "o'tags" (id INT PRIMARY KEY);
    ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
    ALTER TABLE "o'tags" ENABLE ROW LEVEL SECURITY;
    CREATE POLICY every ON tags USING (true);
    CREATE POLICY every ON "o'tags" USING (true);
    GRANT SELECT ON tags, "o'tags" TO alice;
    GRANT SELECT, UPDATE ON tags, "o'tags" TO bob;"#;

#[test]
fn a_locking_read_is_refused_with_the_error_postgresql_reports() {
    let mut postgres = fresh_database();
    apply(postgres.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    let mut sqlite = replica(SCHEMA);
    let schema = batch(SCHEMA).batch().build_schema().expect("schema");
    for table in ["tags", "o'tags"] {
        apply(postgres.connection(), &format!(r#"INSERT INTO "{table}" VALUES (1)"#))
            .expect("the owner writes");
        act_as(Some("bob"));
        deliver(&mut sqlite, &format!(r#"INSERT INTO "{table}_rls" (id) VALUES (1)"#));

        let query = format!(r#"SELECT id FROM "{table}" FOR UPDATE"#);
        let script = Pg2Sqlite::default()
            .sql(&query)
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .expect("translate");
        let translated = script.iter().last().expect("a query").to_string();
        for (role, refused) in [("alice", true), ("bob", false)] {
            apply(postgres.connection(), &format!("SET ROLE {role}")).expect("act as the role");
            act_as(Some(role));
            // The translated text is under test, so no typed query stands in
            // for it.
            let on_postgres = diesel::sql_query(&query).execute(postgres.connection());
            let on_replica = diesel::sql_query(&translated).execute(&mut sqlite);
            apply(postgres.connection(), "RESET ROLE").expect("act as the owner");
            if !refused {
                on_postgres.expect("PostgreSQL locks the row");
                on_replica.expect("the replica reads the row");
                continue;
            }
            let Err(DieselError::DatabaseError(_, expected)) = on_postgres else {
                panic!("PostgreSQL answers {on_postgres:?} to {query}");
            };
            let error = on_replica.expect_err(&query).to_string();
            let refusal = postgres_error(&error).unwrap_or_else(|| panic!("not read: {error}"));
            assert_eq!(refusal.message(), expected.message());
            assert_eq!(Some(refusal.sqlstate()), expected.sqlstate());
        }
    }
}

diesel::table! {
    tags (id) {
        id -> Integer,
        label -> Text,
        scalar -> Text,
    }
}

diesel::table! {
    computed (id) {
        id -> Integer,
        value -> Nullable<Text>,
    }
}

diesel::table! {
    entries (id) {
        id -> Integer,
    }
}

diesel::table! {
    log (id) {
        id -> Integer,
        who -> Nullable<Text>,
    }
}

/// What a statement answers, or the SQLSTATE and the message it fails with.
type Answer<T> = Result<T, (SqlState, String)>;

fn on_postgres<T>(answer: QueryResult<T>) -> Answer<T> {
    answer.map_err(|error| {
        let DieselError::DatabaseError(_, information) = error else {
            panic!("PostgreSQL fails with {error}");
        };
        let sqlstate = information.sqlstate().expect("PostgreSQL reports a SQLSTATE");
        (sqlstate, information.message().to_owned())
    })
}

fn on_replica<T>(answer: QueryResult<T>) -> Answer<T> {
    answer.map_err(|error| {
        let error = error.to_string();
        let refusal = postgres_error(&error).unwrap_or_else(|| panic!("not read: {error}"));
        (refusal.sqlstate(), refusal.message().to_owned())
    })
}

/// `schema` on PostgreSQL and on a replica, `tags` holding one row in both.
fn both(schema: &str) -> (ServerDatabase, SqliteConnection) {
    let schema = format!(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT NOT NULL, scalar TEXT NOT NULL);
         GRANT SELECT, INSERT ON tags TO alice, bob;
         {schema}"
    );
    let mut postgres = fresh_database();
    apply(postgres.connection(), &schema).expect("PostgreSQL takes the schema");
    let options = with_functions(options()).with_array_representation(ArrayRepresentation::Json);
    let mut sqlite = replica_with(&schema, &options);
    act_as(Some("alice"));
    let row = (tags::id.eq(1), tags::label.eq(r#"{"a":[1]}"#), tags::scalar.eq("1"));
    diesel::insert_into(tags::table)
        .values(row)
        .execute(postgres.connection())
        .expect("seed PostgreSQL");
    diesel::insert_into(tags::table).values(row).execute(&mut sqlite).expect("seed the replica");
    (postgres, sqlite)
}

/// Runs `$statement` over `$connection` as `$role` on both engines, which
/// answer alike.
macro_rules! answered {
    ($postgres:expr, $sqlite:expr, $role:expr, |$connection:ident| $statement:expr) => {{
        // Taking on a role is a session command the query DSL has no form for.
        apply($postgres.connection(), &format!("SET ROLE {}", $role)).expect("act as the role");
        act_as(Some($role));
        let $connection = $postgres.connection();
        let expected = on_postgres($statement);
        apply($postgres.connection(), "RESET ROLE").expect("act as the owner");
        let $connection = &mut $sqlite;
        assert_eq!(on_replica($statement), expected, "{}", $role);
        expected
    }};
}

#[test]
fn a_policy_calling_what_the_role_may_not_is_refused_with_the_error_postgresql_reports() {
    for (schema, message) in [
        (
            "CREATE FUNCTION past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE AS $$ SELECT n > 0 $$;
             REVOKE EXECUTE ON FUNCTION past(INT) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION past(INT) TO alice;",
            "permission denied for function past",
        ),
        (
            "CREATE SCHEMA authz;
             GRANT USAGE ON SCHEMA authz TO alice;
             CREATE FUNCTION authz.past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
                 AS $$ SELECT n > 0 $$;
             CREATE FUNCTION past(n INT) RETURNS BOOLEAN LANGUAGE sql STABLE
                 AS $$ SELECT authz.past(n) $$;",
            "permission denied for schema authz",
        ),
    ] {
        let (mut postgres, mut sqlite) = both(&format!(
            "{schema}
             CREATE POLICY every ON tags FOR INSERT WITH CHECK (true);
             CREATE POLICY own ON tags FOR SELECT USING (past(id));
             ALTER TABLE tags ENABLE ROW LEVEL SECURITY;"
        ));
        let ids = tags::table.select(tags::id);
        assert_eq!(
            answered!(postgres, sqlite, "alice", |connection| ids.load::<i32>(connection)),
            Ok(vec![1])
        );
        let refused = Err((pg::INSUFFICIENT_PRIVILEGE, message.to_owned()));
        assert_eq!(
            answered!(postgres, sqlite, "bob", |connection| ids.load::<i32>(connection)),
            refused
        );
    }
}

#[test]
fn a_value_postgresql_cannot_compute_fails_with_the_error_it_reports() {
    for (expression, sqlstate) in [
        ("jsonb_set(scalar::jsonb, '{a}', '1')", pg::INVALID_PARAMETER_VALUE),
        ("scalar::jsonb #- '{a}'", pg::INVALID_PARAMETER_VALUE),
        ("jsonb_set(label::jsonb, '{a,b}', '1')", pg::INVALID_TEXT_REPRESENTATION),
        ("label::jsonb #- '{a,b}'", pg::INVALID_TEXT_REPRESENTATION),
        ("jsonb_object(ARRAY[label])", pg::ARRAY_SUBSCRIPT_ERROR),
        ("jsonb_object(ARRAY[[label, '1', '2']])", pg::ARRAY_SUBSCRIPT_ERROR),
        ("jsonb_object(ARRAY[label, 'b'], ARRAY['1'])", pg::ARRAY_SUBSCRIPT_ERROR),
        ("jsonb_object(ARRAY[[label, 'b']], ARRAY[['1', '2']])", pg::ARRAY_SUBSCRIPT_ERROR),
        ("jsonb_object(ARRAY[NULL, label])", pg::NULL_VALUE_NOT_ALLOWED),
    ] {
        let (mut postgres, mut sqlite) = both(&format!(
            "CREATE VIEW computed WITH (security_invoker = true) AS
                 SELECT id, {expression} AS value FROM tags;
             GRANT SELECT ON computed TO alice, bob;"
        ));
        let ids = computed::table.filter(computed::value.is_not_null()).select(computed::id);
        let (reported, _) =
            answered!(postgres, sqlite, "alice", |connection| ids.load::<i32>(connection))
                .expect_err("PostgreSQL refuses the value");
        assert_eq!(reported, sqlstate, "{expression}");
    }
}

/// `stamp()` runs as `denied_writer`, as the owner of the body whose write
/// fires it or as its own.
#[test]
fn a_trigger_calling_what_its_role_may_not_is_refused_with_the_error_postgresql_reports() {
    let function = (
        "CREATE FUNCTION signer() RETURNS TEXT LANGUAGE sql STABLE AS $$ SELECT 'x'::TEXT $$;
         REVOKE EXECUTE ON FUNCTION signer() FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION signer() TO alice, bob;",
        "signer()",
        "permission denied for function signer",
    );
    let schema = (
        "CREATE SCHEMA authz;
         GRANT USAGE ON SCHEMA authz TO alice, bob;
         CREATE FUNCTION authz.signer() RETURNS TEXT LANGUAGE sql STABLE
             AS $$ SELECT 'x'::TEXT $$;",
        "authz.signer()",
        "permission denied for schema authz",
    );
    for (denied, call, message) in [function, schema] {
        for definer in [false, true] {
            let (security, owner) = if definer {
                ("SECURITY DEFINER", "ALTER FUNCTION stamp() OWNER TO denied_writer;")
            } else {
                ("", "")
            };
            let (mut postgres, mut sqlite) = both(&format!(
                "CREATE ROLE denied_writer BYPASSRLS;
                 CREATE TABLE entries (id INT PRIMARY KEY);
                 CREATE TABLE log (id INT PRIMARY KEY, who TEXT);
                 GRANT SELECT, INSERT ON entries, log TO alice, bob, denied_writer;
                 {denied}
                 CREATE FUNCTION record() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
                 BEGIN INSERT INTO log (id) VALUES (NEW.id); RETURN NULL; END $$;
                 ALTER FUNCTION record() OWNER TO denied_writer;
                 CREATE TRIGGER record AFTER INSERT ON entries
                     FOR EACH ROW EXECUTE FUNCTION record();
                 CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql {security} AS $$
                 BEGIN NEW.who := {call}; RETURN NEW; END $$;
                 {owner}
                 CREATE TRIGGER stamp BEFORE INSERT ON log
                     FOR EACH ROW EXECUTE FUNCTION stamp();"
            ));
            let refused = Err((pg::INSUFFICIENT_PRIVILEGE, message.to_owned()));
            let entry = diesel::insert_into(entries::table).values(entries::id.eq(1));
            let fired =
                answered!(postgres, sqlite, "alice", |connection| entry.execute(connection));
            assert_eq!(fired, refused, "{call} {security}");
            let row = diesel::insert_into(log::table).values(log::id.eq(2));
            let direct = answered!(postgres, sqlite, "alice", |connection| row.execute(connection));
            assert_eq!(direct, if definer { refused } else { Ok(1) }, "{call} {security}");
        }
    }
}
