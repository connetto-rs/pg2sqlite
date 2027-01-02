//! Parity for the refusals a query raises where the acting role is read at run
//! time, read on the replica through `postgres_error`.

use diesel::{
    ExpressionMethods, QueryDsl, QueryResult, RunQueryDsl, SqliteConnection,
    result::Error as DieselError,
};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2Sqlite, SqlState, postgres_error};
use sqlstate::pg;

use crate::{
    helpers::postgres::{ServerDatabase, apply, fresh_database},
    test_runtime_role::{
        act_as, authorize, batch, count, deliver, options, refusal, replica, replica_with,
    },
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
    let options = options().with_array_representation(ArrayRepresentation::Json);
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

/// What `has_large` answers a client.
#[derive(diesel::QueryableByName, Debug, PartialEq)]
struct Called {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    has_large: bool,
}

/// The view `shown`, which calls a function reading `entries`, and the
/// function `has_large` reading the view as `keeper`. `bob` holds no privilege
/// on any of them.
const SHOWN: &str = "
    CREATE ROLE keeper BYPASSRLS;
    CREATE TABLE entries (id INT PRIMARY KEY);
    GRANT SELECT, INSERT ON entries TO alice;
    GRANT SELECT ON entries TO keeper;
    CREATE FUNCTION is_large(entry INT) RETURNS BOOLEAN LANGUAGE sql STABLE
        SET search_path = pg_catalog, pg_temp
        AS $$ SELECT EXISTS (SELECT 1 FROM public.entries WHERE id = entry AND id > 3) $$;
    REVOKE ALL ON FUNCTION is_large(INT) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION is_large(INT) TO alice, keeper;
    CREATE VIEW shown WITH (security_invoker = true) AS
        SELECT id, public.is_large(id) AS large FROM public.entries;
    GRANT SELECT ON shown TO alice, keeper;
    CREATE FUNCTION has_large(entry INT) RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER
        SET search_path = pg_catalog, pg_temp
        AS $$ SELECT EXISTS (SELECT 1 FROM public.shown WHERE id = entry AND large) $$;
    ALTER FUNCTION has_large(INT) OWNER TO keeper;
    REVOKE ALL ON FUNCTION has_large(INT) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION has_large(INT) TO alice, keeper;";

/// [`SHOWN`] with a trigger on `entries` raising for a large one, which it
/// reads from the view as `keeper` or from `has_large`.
fn judged(definer: bool) -> String {
    let (security, condition, owner) = if definer {
        (
            "SECURITY DEFINER SET search_path = pg_catalog, pg_temp",
            "EXISTS (SELECT 1 FROM public.shown WHERE id = NEW.id AND large)",
            "ALTER FUNCTION judge() OWNER TO keeper;",
        )
    } else {
        ("", "public.has_large(NEW.id)", "")
    };
    format!(
        "{SHOWN}
         CREATE FUNCTION judge() RETURNS trigger LANGUAGE plpgsql {security} AS $$
         BEGIN IF {condition} THEN RAISE EXCEPTION 'large'; END IF; RETURN NULL; END $$;
         {owner}
         CREATE TRIGGER judge AFTER INSERT ON entries FOR EACH ROW EXECUTE FUNCTION judge();"
    )
}

#[test]
fn a_trigger_reading_a_view_as_its_owner_spares_a_role_never_firing_it() {
    for definer in [true, false] {
        let (mut postgres, mut sqlite) = both(&judged(definer));
        for (role, id, expected) in [
            ("alice", 1, Ok(())),
            ("alice", 9, Err((pg::RAISE_EXCEPTION, "large".to_owned()))),
            (
                "bob",
                2,
                Err((pg::INSUFFICIENT_PRIVILEGE, "permission denied for table entries".to_owned())),
            ),
        ] {
            let row = diesel::insert_into(entries::table).values(entries::id.eq(id));
            let written = answered!(postgres, sqlite, role, |connection| {
                row.execute(connection).map(drop)
            });
            assert_eq!(written, expected, "{role} writes {id}, definer: {definer}");
        }
        let ids = answered!(postgres, sqlite, "alice", |connection| {
            entries::table.select(entries::id).load::<i32>(connection)
        });
        assert_eq!(ids, Ok(vec![1]));
    }
}

/// `bob` may write `entries` and read none of its rows, so the replica lacks
/// what `keeper` reads when he does, and the server judges his writes.
#[test]
fn a_trigger_reading_a_view_as_its_owner_is_left_to_the_server_for_a_role_lacking_its_rows() {
    for definer in [true, false] {
        let schema = format!("{} GRANT INSERT ON entries TO bob;", judged(definer));
        let mut sqlite = replica(&schema);
        let large = Err((pg::RAISE_EXCEPTION, "large".to_owned()));
        for (role, expected) in [("alice", large), ("bob", Ok(()))] {
            act_as(Some(role));
            let row = diesel::insert_into(entries::table).values(entries::id.eq(9));
            let written = on_replica(row.execute(&mut sqlite).map(drop));
            assert_eq!(written, expected, "{role}, definer: {definer}");
        }
    }
}

#[test]
fn a_function_reading_a_view_as_its_owner_is_refused_for_a_role_calling_it_without_its_rows() {
    let refused = refusal(
        &format!(
            "{SHOWN}
             GRANT EXECUTE ON FUNCTION has_large(INT) TO bob;
             CREATE TABLE tags (id INT PRIMARY KEY);
             GRANT SELECT ON tags TO alice, bob;
             ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
             CREATE POLICY large ON tags USING (public.has_large(id));"
        ),
        &options(),
    );
    assert!(refused.contains("on which bob holds no privilege"), "{refused}");
}

#[test]
fn a_function_reading_a_view_as_its_owner_spares_a_role_never_calling_it() {
    let (mut postgres, mut sqlite) = both(&format!(
        "{SHOWN}
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags FOR INSERT WITH CHECK (true);
         CREATE POLICY large ON tags FOR SELECT TO alice USING (public.has_large(id));
         CREATE POLICY shown ON tags FOR SELECT TO bob USING (true);
         CREATE VIEW computed WITH (security_invoker = true) AS
             SELECT id, CASE WHEN public.has_large(id) THEN 'large' END AS value FROM entries;
         GRANT SELECT ON computed TO alice;"
    ));
    for id in [1, 9] {
        let entry = diesel::insert_into(entries::table).values(entries::id.eq(id));
        let written = answered!(postgres, sqlite, "alice", |connection| {
            entry.execute(connection).map(drop)
        });
        assert_eq!(written, Ok(()));
    }
    let tag = (tags::id.eq(9), tags::label.eq("x"), tags::scalar.eq("y"));
    let tag = diesel::insert_into(tags::table).values(tag);
    let written =
        answered!(postgres, sqlite, "alice", |connection| tag.execute(connection).map(drop));
    assert_eq!(written, Ok(()));

    let ids = tags::table.select(tags::id).order(tags::id);
    for (role, expected) in [("alice", vec![9]), ("bob", vec![1, 9])] {
        let read = answered!(postgres, sqlite, role, |connection| ids.load::<i32>(connection));
        assert_eq!(read, Ok(expected), "{role}");
    }
    let values = computed::table.order(computed::id);
    assert_eq!(
        answered!(postgres, sqlite, "alice", |connection| {
            values.load::<(i32, Option<String>)>(connection)
        }),
        Ok(vec![(1, None), (9, Some("large".to_owned()))])
    );
    // The query DSL has no form for a function called in `FROM`.
    let refused = "permission denied for function has_large".to_owned();
    for (role, expected) in [
        ("alice", Ok(Called { has_large: true })),
        ("bob", Err((pg::INSUFFICIENT_PRIVILEGE, refused))),
    ] {
        let called = answered!(postgres, sqlite, role, |connection| {
            diesel::sql_query("SELECT has_large FROM has_large(9)").get_result::<Called>(connection)
        });
        assert_eq!(called, expected, "{role}");
    }
}

diesel::table! {
    biggest (id) {
        id -> Integer,
    }
}

/// `biggest` and the view `sized` it reads both run as `keeper`, no acting
/// role may read `sized`, and `bob` may read neither.
#[test]
fn an_owners_view_calling_a_function_spares_a_role_that_cannot_read_it() {
    let (mut postgres, mut sqlite) = both(&format!(
        "{SHOWN}
         CREATE VIEW sized AS SELECT id, public.is_large(id) AS large FROM public.entries;
         ALTER VIEW sized OWNER TO keeper;
         CREATE VIEW biggest AS SELECT id FROM public.sized WHERE large;
         ALTER VIEW biggest OWNER TO keeper;
         GRANT SELECT ON biggest TO alice;"
    ));
    for id in [1, 9] {
        let entry = diesel::insert_into(entries::table).values(entries::id.eq(id));
        let written = answered!(postgres, sqlite, "alice", |connection| {
            entry.execute(connection).map(drop)
        });
        assert_eq!(written, Ok(()));
    }
    let ids = biggest::table.select(biggest::id);
    let read = answered!(postgres, sqlite, "alice", |connection| ids.load::<i32>(connection));
    assert_eq!(read, Ok(vec![9]));

    let authorizer = authorize(&mut sqlite, "bob");
    let error = ids.load::<i32>(&mut sqlite).expect_err("bob may not read the view");
    assert_eq!(
        authorizer.refusal(&error).as_deref(),
        Some("42501: permission denied for view biggest"),
        "{error}"
    );
}

/// `totals` reads a table no acting role receives, so the replica holds the
/// view as a table, which `has_total` reads as `keeper`.
const TOTALS: &str = "
    CREATE ROLE keeper BYPASSRLS;
    CREATE TABLE sealed (id INT PRIMARY KEY);
    GRANT SELECT ON sealed TO keeper;
    CREATE VIEW totals AS SELECT id FROM public.sealed;
    ALTER VIEW totals OWNER TO keeper;
    GRANT SELECT ON totals TO alice, keeper;
    CREATE FUNCTION has_total(total INTEGER) RETURNS BOOLEAN LANGUAGE sql STABLE SECURITY DEFINER
        SET search_path = pg_catalog, pg_temp
        AS $$ SELECT EXISTS (SELECT 1 FROM public.totals WHERE id = total) $$;
    ALTER FUNCTION has_total(INTEGER) OWNER TO keeper;
    REVOKE ALL ON FUNCTION has_total(INTEGER) FROM PUBLIC;
    GRANT EXECUTE ON FUNCTION has_total(INTEGER) TO alice;";

/// What `has_total` answers a client.
#[derive(diesel::QueryableByName, Debug, PartialEq)]
struct Totalled {
    #[diesel(sql_type = diesel::sql_types::Bool)]
    has_total: bool,
}

#[test]
fn a_function_reading_a_delivered_view_as_its_owner_spares_a_role_never_calling_it() {
    let (mut postgres, mut sqlite) = both(TOTALS);
    apply(postgres.connection(), "INSERT INTO sealed VALUES (1)").expect("seed PostgreSQL");
    act_as(Some("alice"));
    deliver(&mut sqlite, "INSERT INTO totals (id) VALUES (1)");
    let refused = "permission denied for function has_total".to_owned();
    for (role, total, expected) in [
        ("alice", 1, Ok(Totalled { has_total: true })),
        ("alice", 2, Ok(Totalled { has_total: false })),
        ("bob", 1, Err((pg::INSUFFICIENT_PRIVILEGE, refused))),
    ] {
        // The query DSL has no form for a function called in `FROM`.
        let call = format!("SELECT has_total FROM has_total({total})");
        let called = answered!(postgres, sqlite, role, |connection| {
            diesel::sql_query(&call).get_result::<Totalled>(connection)
        });
        assert_eq!(called, expected, "{role} asks for {total}");
    }
}

#[test]
fn a_function_reading_a_delivered_view_as_its_owner_is_refused_for_a_role_calling_it() {
    let refused = refusal(
        &format!(
            "{TOTALS}
             GRANT EXECUTE ON FUNCTION has_total(INTEGER) TO bob;
             CREATE TABLE tags (id INT PRIMARY KEY);
             GRANT SELECT ON tags TO alice, bob;
             ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
             CREATE POLICY total ON tags USING (public.has_total(id));"
        ),
        &options(),
    );
    assert!(refused.contains("the acting role 'bob' may not SELECT every column"), "{refused}");
}

/// `bob` receives `tags` and not `entries`, so a body writing `large` as its
/// owner would miss on the replica a row PostgreSQL writes when he runs it.
#[test]
fn an_unread_view_calling_a_function_is_refused_for_a_role_receiving_its_table_alone() {
    let refused = refusal(
        &format!(
            "{SHOWN}
             CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
             GRANT SELECT ON tags TO alice, bob;
             GRANT SELECT, UPDATE ON tags TO keeper;
             CREATE VIEW large AS SELECT id, label FROM public.tags WHERE public.is_large(id);
             ALTER VIEW large OWNER TO keeper;"
        ),
        &options(),
    );
    assert!(refused.contains("on which bob holds no privilege"), "{refused}");
}

diesel::table! {
    renames (id) {
        id -> Integer,
    }
}

/// The policies of `tags` bind `keeper`, so PostgreSQL refuses `bob` the view,
/// which the trigger his insert fires still writes as `keeper`. His replica
/// holds no row of `entries` to tell a large tag from.
#[test]
fn a_body_writing_an_owners_view_never_skips_a_row_the_replica_cannot_judge() {
    let bound = SHOWN.replace("CREATE ROLE keeper BYPASSRLS", "CREATE ROLE keeper");
    let mut sqlite = replica(&format!(
        "{bound}
         CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         GRANT SELECT ON tags TO alice, bob;
         GRANT SELECT, UPDATE ON tags TO keeper;
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY every ON tags USING (id > 0);
         CREATE VIEW large AS SELECT id, label FROM public.tags WHERE public.is_large(id);
         ALTER VIEW large OWNER TO keeper;
         GRANT SELECT ON large TO alice;
         CREATE TABLE renames (id INT PRIMARY KEY);
         GRANT SELECT, INSERT ON renames TO bob;
         CREATE FUNCTION rename_tag() RETURNS TRIGGER LANGUAGE plpgsql SECURITY DEFINER
             SET search_path = pg_catalog, pg_temp
             AS $$ BEGIN
                 UPDATE public.large SET label = 'renamed' WHERE id = NEW.id;
                 RETURN NEW;
             END $$;
         ALTER FUNCTION rename_tag() OWNER TO keeper;
         CREATE TRIGGER renamed AFTER INSERT ON renames
             FOR EACH ROW EXECUTE FUNCTION rename_tag();"
    ));
    deliver(&mut sqlite, "INSERT INTO tags (id, label) VALUES (9, 'named')");
    act_as(Some("bob"));
    let written =
        diesel::insert_into(renames::table).values(renames::id.eq(9)).execute(&mut sqlite);
    let renamed = count(&mut sqlite, "SELECT count(*) FROM tags WHERE label = 'renamed'");
    assert!(written.is_err() || renamed == 1, "the insert left the tag as it was");
}
