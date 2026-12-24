//! The replay of a parity case, whose schema runs on a database of its own.

use diesel::connection::SimpleConnection;
use pg2sqlite::{
    parity::{ParityError, Probe, case_options},
    postgres::Server,
    prelude::{Error, UuidRepresentation},
};
use sql_traits::parity::{Answer, Case, Shape, fixtures};

use crate::helpers::{catalogs::with_database, parity::replay};

/// The embedded case named `name`.
fn case(name: &str) -> Case {
    fixtures()
        .map(|fixture| fixture.expect("every embedded case reads").case)
        .find(|case| case.name == name)
        .expect("the case is embedded")
}

/// A probe naming a caller or a table the case does not declare is refused
/// before any answer, and a schema pg2sqlite refuses answers every probe
/// with its reason.
#[test]
fn probes_resolve_against_the_case() {
    let mut case = case("grant_without_update");
    let owner = case_options(&case).expect("the case has a deployment");
    let probe = |caller, row| Probe { caller, row, statement: r#"SELECT "id" FROM "docs""# };
    assert!(matches!(
        replay(&case, &owner, &[probe("nobody", "docs:1")]),
        Err(ParityError::UnknownCaller(caller)) if caller == "nobody"
    ));
    assert!(matches!(
        replay(&case, &owner, &[probe("alice", "nodocs:1")]),
        Err(ParityError::UnknownTable(row)) if row == "nodocs:1"
    ));
    case.schema = "INVALID SQL".into();
    let replay = replay(&case, &owner, &[probe("alice", "docs:1")]).expect("replays");
    assert!(replay.refusal.is_some(), "the schema is refused");
    assert!(matches!(&replay.answers[0].answer, Answer::Refused(_)));
}

/// A replica storing UUIDs as text mints them as text.
#[test]
fn a_text_replica_mints_hyphenated_uuids() {
    let case = Case::parse(
        "text_uuid_default",
        "CREATE ROLE r0 NOLOGIN;
         CREATE TABLE docs (id UUID PRIMARY KEY DEFAULT gen_random_uuid(), owner TEXT);
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON docs TO r0;
         CREATE POLICY p0 ON docs USING (owner = current_setting('app.user_id', true));",
        "INSERT INTO docs (owner) VALUES ('alice');",
        r#"
        [[settings]]
        name = "app.user_id"
        value = { caller = "text" }

        [[tables]]
        name = "docs"
        key = ["id"]
        columns = ["id", "owner"]

        [[callers]]
        name = "alice"
        role = "r0"
        settings = { "app.user_id" = "alice" }
        "#,
    )
    .expect("the case reads");
    let owner = case_options(&case)
        .expect("the case has a deployment")
        .with_uuid_representation(UuidRepresentation::Text);
    let probe = Probe {
        caller: "alice",
        row: "docs:00000000-0000-4000-8000-000000000001",
        statement: r#"SELECT "id" FROM "docs""#,
    };
    let replay = replay(&case, &owner, &[probe]).expect("replays");
    assert_eq!(replay.refusal, None);
    assert_eq!(replay.answers[0].answer, Answer::Visible);
}

/// The caller and row of every row the case's callers see on its one
/// table, three rows keyed 1 to 3, the replica refusing no acting role.
fn visible_rows(case: &Case) -> Vec<(String, String)> {
    let table = &case.config.tables[0];
    let statement = table.statement(Shape::Select);
    let rows: Vec<String> = (1..=3).map(|key| format!("{}:{key}", table.name)).collect();
    let probes: Vec<Probe<'_>> = case
        .config
        .callers
        .iter()
        .flat_map(|caller| {
            rows.iter().map(|row| Probe { caller: &caller.name, row, statement: &statement })
        })
        .collect();
    let owner = case_options(case).expect("the case has a deployment");
    let replay = replay(case, &owner, &probes).expect("replays");
    assert_eq!(replay.refusal, None);
    replay
        .answers
        .into_iter()
        .filter(|answer| answer.answer == Answer::Visible)
        .map(|answer| (answer.caller, answer.row))
        .collect()
}

/// Every setting the case declares is answered in its declared type, so
/// a `uuid` setting beside the text caller matches a blob-stored `uuid`
/// column and each caller sees the rows PostgreSQL shows it.
#[test]
fn every_declared_setting_is_answered() {
    let case = Case::parse(
        "uuid_setting_beside_text_caller",
        "CREATE ROLE r0 NOLOGIN;
         CREATE ROLE r1 NOLOGIN;
         CREATE TABLE t0 (id INTEGER PRIMARY KEY, owner TEXT NOT NULL, c0 UUID);
         ALTER TABLE t0 ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON t0 TO r0;
         GRANT SELECT ON t0 TO r1;
         CREATE POLICY p0 ON t0 USING (
             (c0 = current_setting('app.user_uuid', true)::uuid)
             OR (owner = current_setting('app.user_id', true))
         );",
        "INSERT INTO t0 (id, owner, c0) VALUES
             (1, '00000000-0000-0000-0000-000000000001', '00000000-0000-0000-0000-000000000002'),
             (2, '00000000-0000-0000-0000-000000000003', '00000000-0000-0000-0000-000000000003'),
             (3, '00000000-0000-0000-0000-000000000004', '00000000-0000-0000-0000-000000000001');",
        r#"
        [[settings]]
        name = "app.user_id"
        value = { caller = "text" }

        [[settings]]
        name = "app.user_uuid"
        value = { caller = "uuid" }

        [[settings]]
        name = "app.subjects"
        value = { set = { element = "text", packing = { delimited = "," } } }

        [[tables]]
        name = "t0"
        key = ["id"]
        columns = ["id", "owner", "c0"]

        [[callers]]
        name = "c0"
        role = "r0"
        settings = { "app.user_id" = "00000000-0000-0000-0000-000000000001", "app.user_uuid" = "00000000-0000-0000-0000-000000000001", "app.subjects" = "" }

        [[callers]]
        name = "c1"
        role = "r1"
        settings = { "app.user_id" = "00000000-0000-0000-0000-000000000002", "app.user_uuid" = "00000000-0000-0000-0000-000000000002", "app.subjects" = "red" }
        "#,
    )
    .expect("the case reads");
    assert_eq!(
        visible_rows(&case),
        [("c0".into(), "t0:1".into()), ("c0".into(), "t0:3".into()), ("c1".into(), "t0:1".into())]
    );
}

/// An uncast read of a `uuid` caller answers its text, as PostgreSQL
/// does, so a text column holding the hyphenated uuid matches it and an
/// empty setting matches the empty text.
#[test]
fn an_uncast_uuid_caller_read_answers_its_text() {
    let case = Case::parse(
        "uncast_uuid_caller",
        "CREATE ROLE r0 NOLOGIN;
         CREATE TABLE plain (id INTEGER PRIMARY KEY, owner TEXT);
         ALTER TABLE plain ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON plain TO r0;
         CREATE POLICY p0 ON plain USING (owner = current_setting('app.user_id', true));",
        "INSERT INTO plain (id, owner) VALUES
           (1, 'f7d8be13-2a72-5104-bd02-7a5964737a91'),
           (2, '0b5f3c1e-9d64-4a8e-b2c7-5e1f0a9d3b42'),
           (3, '');",
        r#"
        [[settings]]
        name = "app.user_id"
        value = { caller = "uuid" }
        may_be_unset = true
        absent_value = ""

        [[tables]]
        name = "plain"
        key = ["id"]
        columns = ["id"]

        [[callers]]
        name = "owner"
        role = "r0"
        settings = { "app.user_id" = "f7d8be13-2a72-5104-bd02-7a5964737a91" }

        [[callers]]
        name = "nobody"
        role = "r0"
        settings = { "app.user_id" = "" }
        "#,
    )
    .expect("the case reads");
    assert_eq!(
        visible_rows(&case),
        [("owner".into(), "plain:1".into()), ("nobody".into(), "plain:3".into())]
    );
}

/// An uncast read of an integer setting, a boolean setting and a `uuid`
/// field of a JSON setting answers the text PostgreSQL answers for each.
#[test]
fn uncast_reads_of_other_declared_types_answer_their_text() {
    let case = Case::parse(
        "uncast_typed_settings",
        "CREATE ROLE r0 NOLOGIN;
         CREATE TABLE t0 (id INTEGER PRIMARY KEY, level TEXT, flag TEXT, sub TEXT);
         ALTER TABLE t0 ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON t0 TO r0;
         CREATE POLICY p0 ON t0 USING (
           level = current_setting('app.level', true)
           AND flag = current_setting('app.flag', true)
           AND sub = current_setting('app.claims', true)::jsonb ->> 'sub');",
        "INSERT INTO t0 (id, level, flag, sub) VALUES
           (1, '7', 'true', 'f7d8be13-2a72-5104-bd02-7a5964737a91'),
           (2, '7', 'false', 'f7d8be13-2a72-5104-bd02-7a5964737a91'),
           (3, '7', 'true', '0b5f3c1e-9d64-4a8e-b2c7-5e1f0a9d3b42');",
        r#"
        [[settings]]
        name = "app.level"
        value = { scalar = "integer" }

        [[settings]]
        name = "app.flag"
        value = { scalar = "boolean" }

        [[settings]]
        name = "app.claims"
        json = [{ path = ["sub"], value = { caller = "uuid" } }]

        [[tables]]
        name = "t0"
        key = ["id"]
        columns = ["id"]

        [[callers]]
        name = "c0"
        role = "r0"
        settings = { "app.level" = "7", "app.flag" = "true", "app.claims" = '{"sub": "f7d8be13-2a72-5104-bd02-7a5964737a91"}' }
        "#,
    )
    .expect("the case reads");
    assert_eq!(visible_rows(&case), [("c0".into(), "t0:1".into())]);
}

/// One policy reading a `uuid` caller uncast over a text column and as
/// `NULLIF(<setting>, '')::uuid` over a `uuid` column answers the text in
/// the first and the stored bytes in the second.
#[test]
fn an_uncast_read_beside_a_nullif_uuid_read_keeps_each_form() {
    let case = Case::parse(
        "uncast_beside_nullif_uuid",
        "CREATE ROLE r0 NOLOGIN;
         CREATE TABLE docs (id INTEGER PRIMARY KEY, owner TEXT, uid UUID);
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         GRANT SELECT ON docs TO r0;
         CREATE POLICY p0 ON docs USING (
           owner = current_setting('app.user_id', true)
           AND uid = NULLIF(current_setting('app.user_id', true), '')::uuid);",
        "INSERT INTO docs (id, owner, uid) VALUES
           (1, 'f7d8be13-2a72-5104-bd02-7a5964737a91', 'f7d8be13-2a72-5104-bd02-7a5964737a91'),
           (2, 'f7d8be13-2a72-5104-bd02-7a5964737a91', '0b5f3c1e-9d64-4a8e-b2c7-5e1f0a9d3b42'),
           (3, '0b5f3c1e-9d64-4a8e-b2c7-5e1f0a9d3b42', 'f7d8be13-2a72-5104-bd02-7a5964737a91');",
        r#"
        [[settings]]
        name = "app.user_id"
        value = { caller = "uuid" }
        may_be_unset = true
        absent_value = ""

        [[tables]]
        name = "docs"
        key = ["id"]
        columns = ["id"]

        [[callers]]
        name = "owner"
        role = "r0"
        settings = { "app.user_id" = "f7d8be13-2a72-5104-bd02-7a5964737a91" }

        [[callers]]
        name = "nobody"
        role = "r0"
        settings = { "app.user_id" = "" }
        "#,
    )
    .expect("the case reads");
    assert_eq!(visible_rows(&case), [("owner".into(), "docs:1".into())]);
}

/// The answers of `app`, acting as `app_user` on the replica of `schema`,
/// to each row and statement of `probes`, `resource_moves` measured with
/// `key` over the rows of `resources` keyed 1 to 3.
fn view_writes(
    schema: &str,
    key: &str,
    probes: &[(&str, &str)],
) -> Result<Vec<Answer>, ParityError> {
    let case = Case::parse(
        "view_writes",
        format!(
            "CREATE ROLE app_user NOLOGIN;
             CREATE TABLE resources (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL);
             {schema}"
        ),
        "INSERT INTO resources (id, parent_id) VALUES (1, 1), (2, 2), (3, 3);",
        format!(
            r#"
            [[tables]]
            name = "resource_moves"
            key = ["{key}"]
            columns = ["{key}", "parent_id"]

            [[callers]]
            name = "app"
            role = "app_user"
            settings = {{ "app.user_id" = "1", "app.subjects" = "" }}
            "#
        ),
    )
    .expect("the case reads");
    let owner = case_options(&case).expect("the case has a deployment");
    let probes: Vec<Probe<'_>> =
        probes.iter().map(|&(row, statement)| Probe { caller: "app", row, statement }).collect();
    let replay = replay(&case, &owner, &probes)?;
    assert_eq!(replay.refusal, None);
    Ok(replay.answers.into_iter().map(|answer| answer.answer).collect())
}

const MOVE_ONE: &str = r#"UPDATE "resource_moves" SET "parent_id" = 2 WHERE "id" = 1"#;

const OWNER_RIGHTS: &str = "CREATE ROLE authz_writer NOLOGIN BYPASSRLS;
     ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
     GRANT SELECT ON resources TO app_user;
     GRANT SELECT, UPDATE (parent_id) ON resources TO authz_writer;
     CREATE POLICY resources_select ON resources FOR SELECT TO app_user USING (parent_id > 0);
     CREATE VIEW resource_moves WITH (check_option = cascaded) AS
         SELECT id, parent_id, id + 10 AS code FROM resources WHERE parent_id > 0;
     ALTER VIEW resource_moves OWNER TO authz_writer;
     GRANT SELECT, UPDATE (parent_id) ON resource_moves TO app_user;";

const NESTED: &str = "CREATE VIEW resource_parents AS SELECT parent_id, id FROM resources;
     CREATE VIEW resource_moves AS
         SELECT id + 10 AS code, parent_id, id FROM resource_parents WHERE parent_id > 0;
     GRANT SELECT, UPDATE ON resources, resource_parents, resource_moves TO app_user;";

/// A write through a measured view changes the rows of the table it
/// lands on, named under the view's key, through every view it reads,
/// leaves the rows it does not reach skipped, and a row the view's check
/// option refuses rejected.
#[test]
fn a_write_through_a_view_changes_its_rows() {
    let check_option = r#"UPDATE "resource_moves" SET "parent_id" = 0 WHERE "id" = 2"#;
    let probes = [
        ("resource_moves:1", MOVE_ONE),
        ("resource_moves:2", MOVE_ONE),
        ("resource_moves:2", check_option),
    ];
    assert_eq!(
        view_writes(OWNER_RIGHTS, "id", &probes).expect("replays"),
        [Answer::Changed, Answer::Skipped, Answer::Rejected("44000".into())]
    );
    assert_eq!(
        view_writes(NESTED, "id", &probes[..2]).expect("replays"),
        [Answer::Changed, Answer::Skipped]
    );
}

/// A write applied through a measured view whose key the replica cannot
/// trace to a column of the table the write lands on names no rows, so
/// the replay refuses it with the reason, and a write through such a view
/// that SQLite refuses answers that refusal.
#[test]
fn an_untraced_view_key_cannot_measure_writes() {
    let probe = [("resource_moves:1", MOVE_ONE)];
    let untraced = |schema: &str, key: &str| {
        match view_writes(schema, key, &probe) {
            Err(ParityError::UntracedView { view, reason }) if view == "resource_moves" => {
                reason.to_string()
            }
            other => panic!("{other:?}"),
        }
    };
    assert_eq!(untraced(OWNER_RIGHTS, "code"), "key column code computes its value");
    assert_eq!(untraced(NESTED, "code"), "key column code computes its value");
    assert_eq!(untraced(NESTED, "nope"), "the view outputs no column nope");
    let distinct = "CREATE VIEW resource_moves AS SELECT DISTINCT id, parent_id FROM resources;
         GRANT SELECT, UPDATE ON resources, resource_moves TO app_user;";
    assert_eq!(
        untraced(
            &format!(
                "{distinct}
                 CREATE FUNCTION move_resource() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN
                     UPDATE resources SET parent_id = NEW.parent_id WHERE id = OLD.id;
                     RETURN NEW;
                 END $$;
                 CREATE TRIGGER resource_moves_update INSTEAD OF UPDATE ON resource_moves
                     FOR EACH ROW EXECUTE FUNCTION move_resource();"
            ),
            "id"
        ),
        "an INSTEAD OF trigger takes the write for view resource_moves"
    );
    assert!(matches!(
        view_writes(distinct, "id", &probe).as_deref(),
        Ok([Answer::Rejected(sqlstate)]) if sqlstate == "55000"
    ));
}

/// A case of two callers acting as `reader` and `writer` over `docs`, built
/// by `schema` and holding `seed`.
fn two_role_case(schema: &str, seed: &str) -> Case {
    Case::parse(
        "two_roles",
        format!(
            "CREATE ROLE reader NOLOGIN;
             CREATE ROLE writer NOLOGIN;
             {schema}
             GRANT SELECT ON docs TO reader, writer;"
        ),
        seed,
        r#"
        [[tables]]
        name = "docs"
        key = ["id"]
        columns = ["id"]

        [[callers]]
        name = "alice"
        role = "reader"
        settings = { "app.user_id" = "alice", "app.subjects" = "" }

        [[callers]]
        name = "bob"
        role = "writer"
        settings = { "app.user_id" = "bob", "app.subjects" = "" }
        "#,
    )
    .expect("the case reads")
}

const READ_DOCS: &str = r#"SELECT "id" FROM "docs""#;

const READS: [Probe<'_>; 2] = [
    Probe { caller: "alice", row: "docs:1", statement: READ_DOCS },
    Probe { caller: "bob", row: "docs:1", statement: READ_DOCS },
];

/// Every role runs the one schema, so what refuses it for one role refuses it
/// for the others.
#[test]
fn a_schema_refused_for_one_role_refuses_every_role() {
    let case = two_role_case(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
         CREATE POLICY everyone ON docs TO reader USING (true);
         CREATE POLICY hashed ON docs TO writer USING (hashtext(body) > 0);",
        "INSERT INTO docs (id, body) VALUES (1, 'a');",
    );
    let owner = case_options(&case).expect("the case has a deployment");
    let replay = replay(&case, &owner, &READS).expect("replays");
    let refusal = replay.refusal.expect("the schema is refused");
    assert!(refusal.contains("hashtext"), "{refusal}");
    assert_eq!(
        replay.answers.into_iter().map(|answer| answer.answer).collect::<Vec<_>>(),
        [Answer::Refused(refusal.clone()), Answer::Refused(refusal)]
    );
}

/// A schema PostgreSQL refuses, and one pg2sqlite alone refuses, each answer
/// every role with the reason.
#[test]
fn a_refused_schema_refuses_every_role() {
    for (schema, seed, reason) in [
        (
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, body nosuchtype);",
            "INSERT INTO docs (id) VALUES (1);",
            "42704",
        ),
        (
            "CREATE TABLE docs (id INTEGER PRIMARY KEY, span INT4RANGE);",
            "INSERT INTO docs (id, span) VALUES (1, '[1,2)');",
            "int4range",
        ),
    ] {
        let case = two_role_case(schema, seed);
        let owner = case_options(&case).expect("the case has a deployment");
        let replay = replay(&case, &owner, &READS).expect("replays");
        let refusal = replay.refusal.expect("the schema is refused");
        assert!(refusal.contains(reason), "{refusal}");
        assert!(
            replay.answers.iter().all(|answer| matches!(answer.answer, Answer::Refused(_))),
            "{:?}",
            replay.answers
        );
    }
}

/// A seed pg2sqlite refuses fails the replay with the refusal.
#[test]
fn a_refused_seed_fails_the_replay() {
    let case = two_role_case("CREATE TABLE docs (id INTEGER PRIMARY KEY);", "DROP TABLE docs;");
    let owner = case_options(&case).expect("the case has a deployment");
    match replay(&case, &owner, &READS) {
        Err(ParityError::Seed(source)) => {
            assert!(source.to_string().contains("DROP TABLE"), "{source}");
        }
        other => panic!("{other:?}"),
    }
}

/// A server that stops answering fails the replay, and refuses no role.
#[test]
fn a_lost_server_fails_the_replay() {
    let case = two_role_case("CREATE TABLE docs (id INTEGER PRIMARY KEY);", "");
    let owner = case_options(&case).expect("the case has a deployment");
    let result = with_database(|connection| {
        connection
            .batch_execute("SELECT pg_terminate_backend(pg_backend_pid())")
            .expect_err("the backend ends");
        pg2sqlite::parity::replay(&case, &owner, &READS, &mut Server::new(connection, ["public"]))
    });
    assert!(
        matches!(&result, Err(ParityError::Server(source)) if matches!(**source, Error::Server(_))),
        "{result:?}"
    );
}

/// A trigger body's writes run between calls of the function the options name
/// for the writes the server derives.
#[test]
fn a_replica_answers_the_server_derived_write_function() {
    let case = two_role_case(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY, body TEXT NOT NULL);
         CREATE TABLE edits (doc INTEGER NOT NULL);
         GRANT UPDATE ON docs TO reader, writer;
         GRANT SELECT, INSERT ON edits TO reader, writer;
         CREATE FUNCTION log_edit() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN INSERT INTO edits VALUES (NEW.id); RETURN NULL; END $$;
         CREATE TRIGGER docs_logged AFTER UPDATE ON docs
           FOR EACH ROW EXECUTE FUNCTION log_edit();",
        "INSERT INTO docs (id, body) VALUES (1, 'a');",
    );
    let owner = case_options(&case)
        .expect("the case has a deployment")
        .with_server_derived_write_function("derived");
    let edit = Probe {
        caller: "alice",
        row: "docs:1",
        statement: r#"UPDATE "docs" SET "body" = 'b' WHERE "id" = 1"#,
    };
    let replay = replay(&case, &owner, &[edit]).expect("replays");
    assert_eq!(replay.refusal, None);
    assert_eq!(replay.answers[0].answer, Answer::Changed);
}

/// A read of a table the caller's role may not read answers PostgreSQL's
/// error.
#[test]
fn a_denied_read_answers_the_error_of_postgresql() {
    let case = two_role_case(
        "CREATE TABLE docs (id INTEGER PRIMARY KEY);
         CREATE TABLE orders (id INTEGER PRIMARY KEY);
         GRANT SELECT ON orders TO writer;",
        "INSERT INTO docs (id) VALUES (1); INSERT INTO orders (id) VALUES (1);",
    );
    let owner = case_options(&case).expect("the case has a deployment");
    let statement = r#"SELECT "id" FROM "orders""#;
    let probes = ["alice", "bob"].map(|caller| Probe { caller, row: "docs:1", statement });
    let replay = replay(&case, &owner, &probes).expect("replays");
    assert_eq!(replay.refusal, None);
    assert_eq!(
        replay.answers.into_iter().map(|answer| answer.answer).collect::<Vec<_>>(),
        [Answer::Error("permission denied for table orders".into()), Answer::Visible]
    );
}
