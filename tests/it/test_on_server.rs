//! Batches translated over the catalog of the PostgreSQL server they run on.

use std::sync::LazyLock;

use diesel::{PgConnection, RunQueryDsl, connection::SimpleConnection, define_sql_function};
use pg_diesel::test_support::Pool;
use pg2sqlite::{
    postgres::{OnServer, Server},
    prelude::{Error, Pg2Sqlite, Pg2SqliteOptions, Script},
};

use crate::helpers::deployment::deployment;

static POOL: LazyLock<Pool> =
    LazyLock::new(|| Pool::from_env(std::env::temp_dir()).expect("the pool's variables parse"));

define_sql_function! {
    /// The value of the run-time setting `name`.
    fn current_setting(name: diesel::sql_types::Text) -> diesel::sql_types::Text;
}

define_sql_function! {
    /// The relation `name` reaches on the search path, or `NULL` when none.
    fn to_regclass(
        name: diesel::sql_types::Text,
    ) -> diesel::sql_types::Nullable<diesel::sql_types::Oid>;
}

/// What `run` answers over a connection to an empty database of a leased
/// cluster, its roles dropped when the lease closes.
fn with_database<T>(run: impl FnOnce(&mut PgConnection) -> T) -> T {
    let lease = POOL.lease().expect("a cluster comes free");
    let answer = {
        let database = lease.create_database().expect("the database is created");
        run(&mut database.connect().expect("the database accepts"))
    };
    lease.close().expect("the cluster resets");
    answer
}

/// What `translate` answers for `sql` run on an empty database of a leased
/// cluster.
fn on_server<T>(sql: &str, translate: impl FnOnce(OnServer<'_, '_, '_>) -> T) -> T {
    with_database(|connection| {
        let batch = Pg2Sqlite::default().sql(sql).expect("the batch parses");
        translate(batch.on_server(&mut Server::new(connection, ["public"])))
    })
}

/// The SQL `sql` translates to when run on an empty database of a leased
/// cluster.
fn on_server_to_sql(sql: &str) -> Result<Script<String>, Error> {
    on_server(sql, |server| server.translate_to_sql(&Pg2SqliteOptions::default()))
}

/// The batch `sql` over the catalog parsed from it.
fn local(sql: &str) -> Pg2Sqlite {
    Pg2Sqlite::default().sql(sql).expect("the batch parses")
}

/// The refusal the server answers for `sql`.
fn refusal(sql: &str) -> pg2sqlite::postgres::ServerRefusal {
    match on_server_to_sql(sql) {
        Err(Error::ServerRefusal(refusal)) => *refusal,
        other => panic!("the server refuses the batch, not {other:?}"),
    }
}

mod helper_projection_alias {
    use diesel::{RunQueryDsl, connection::SimpleConnection};

    use super::{local, on_server, with_database};

    const SQL: &str = "
CREATE ROLE helper_owner NOLOGIN BYPASSRLS;
CREATE TABLE docs (id TEXT PRIMARY KEY);
CREATE TABLE doc_grants (doc_id TEXT NOT NULL REFERENCES docs (id), principal_id TEXT NOT NULL);
CREATE FUNCTION docs_with() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT doc_id FROM doc_grants WHERE principal_id = current_setting('app.user_id', true)
$$;
ALTER FUNCTION docs_with() OWNER TO helper_owner;
GRANT SELECT ON doc_grants TO helper_owner;
ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
CREATE POLICY docs_read ON docs FOR SELECT USING (id IN (SELECT docs_with()));
";

    #[test]
    fn postgres_stores_the_function_name_as_the_projection_alias() {
        with_database(|connection| {
            connection.batch_execute(SQL).expect("the batch runs");
            let stored = diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(
                "(SELECT pg_get_expr(polqual, polrelid) FROM pg_policy WHERE polname = 'docs_read')",
            ))
            .get_result::<String>(connection)
            .expect("the policy reads");
            assert!(stored.contains("SELECT docs_with() AS docs_with"), "{stored}");
        });
    }

    #[test]
    fn a_set_returning_projection_reads_the_helper_over_both_catalogs() {
        let options = crate::test_definer_helper_inlining::options();
        let parsed = local(SQL).translate_to_sql(&options).expect("the batch translates");
        let server = on_server(SQL, |server| server.translate_to_sql(&options))
            .expect("the server batch translates");
        for script in [parsed, server] {
            let view = script
                .iter()
                .find(|statement| statement.starts_with("CREATE VIEW docs "))
                .expect("the guarded view");
            assert!(view.contains("id IN (SELECT docs_with FROM docs_with_"), "{view}");
            let helper = crate::helpers::called_function(&script, view, "docs_with");
            assert_eq!(helper.columns, ["docs_with"]);
            assert!(helper.body.contains("doc_id"), "{}", helper.body);
            assert!(helper.body.contains("doc_grants"), "{}", helper.body);
            assert!(helper.body.contains("principal_id"), "{}", helper.body);
            assert!(helper.body.ends_with(" = app_user()"), "{}", helper.body);
        }
    }
}

#[test]
fn stored_catalog_names_print_alike_over_both_catalogs() {
    let sql = "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT);
        SELECT * FROM notes AS renamed (note_id);";
    assert_eq!(
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("local translation"),
        on_server_to_sql(sql).expect("server translation"),
    );
}

#[test]
fn not_enforced_checks_accept_violating_rows_over_both_catalogs() {
    use diesel::{Connection, sqlite::SqliteConnection};

    for schema in [
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0), value INT CHECK (value > 0) NOT ENFORCED)",
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0), value INT, CHECK (value > 0) NOT ENFORCED)",
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0), value INT); ALTER TABLE checks ADD CONSTRAINT positive CHECK (value > 0) NOT ENFORCED",
    ] {
        with_database(|connection| {
            connection.batch_execute(schema).unwrap();
            connection.batch_execute("INSERT INTO checks VALUES (1, -1)").unwrap();
            let unenforced = diesel::select(diesel::dsl::sql::<diesel::sql_types::BigInt>(
                "(SELECT count(*) FROM pg_constraint WHERE conrelid = 'checks'::regclass AND contype = 'c' AND NOT conenforced)",
            ))
            .get_result::<i64>(connection)
            .unwrap();
            assert_eq!(unenforced, 1);
        });
        for script in [
            local(schema).translate_to_sql(&Pg2SqliteOptions::default()).unwrap(),
            on_server_to_sql(schema).unwrap(),
        ] {
            let mut connection = SqliteConnection::establish(":memory:").unwrap();
            script.register_functions(&mut connection).unwrap();
            for statement in script.iter() {
                connection.batch_execute(statement).unwrap();
            }
            connection.batch_execute("INSERT INTO checks VALUES (1, -1)").unwrap();
            connection.batch_execute("UPDATE checks SET value = -2").unwrap();
            let value: i64 = crate::helpers::raw_query::query_value(
                &mut connection,
                "SELECT value FROM checks",
                [],
            )
            .unwrap();
            assert_eq!(value, -2);
            assert!(connection.batch_execute("INSERT INTO checks VALUES (-1, 1)").is_err());
        }
    }
}

#[test]
fn not_enforced_checks_survive_catalog_reconstruction_and_trigger_paths() {
    use diesel::{Connection, sqlite::SqliteConnection};

    let schemas = [
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0),
           value TIMESTAMPTZ CHECK (value <= now()) NOT ENFORCED,
           CHECK (value >= now() + interval '1 day') NOT ENFORCED);",
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0), value TEXT
           CHECK (value = 'forbidden') NOT ENFORCED);
         CREATE FUNCTION fill_value() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.value := 'filled'; RETURN NEW; END $$;
         CREATE TRIGGER fill_value BEFORE INSERT ON checks
           FOR EACH ROW EXECUTE FUNCTION fill_value();",
        "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0),
           value TEXT CHECK (value = 'forbidden') NOT ENFORCED);
         ALTER TABLE checks ENABLE ROW LEVEL SECURITY;
         CREATE POLICY all_rows ON checks USING (true) WITH CHECK (true);",
    ];
    for (index, schema) in schemas.into_iter().enumerate() {
        let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
        for script in [
            local(schema).translate_to_sql(&options).unwrap(),
            on_server(schema, |server| server.translate_to_sql(&options)).unwrap(),
        ] {
            let mut connection = SqliteConnection::establish(":memory:").unwrap();
            script.register_functions(&mut connection).unwrap();
            for statement in script.iter() {
                connection.batch_execute(statement).unwrap();
            }
            let value = if index == 0 { "2099-01-01 00:00:00.000000+00:00" } else { "accepted" };
            connection.batch_execute(&format!("INSERT INTO checks VALUES (1, '{value}')")).unwrap();
            let stored: String = crate::helpers::raw_query::query_value(
                &mut connection,
                "SELECT value FROM checks",
                [],
            )
            .unwrap();
            assert_eq!(stored, if index == 1 { "filled" } else { value });
            connection.batch_execute(&format!("UPDATE checks SET value = '{value}'")).unwrap();
            assert!(
                connection
                    .batch_execute(&format!("INSERT INTO checks VALUES (-1, '{value}')"))
                    .is_err()
            );
        }
    }
}

#[test]
fn not_enforced_checks_on_withheld_columns_accept_violating_writes() {
    use diesel::{Connection, sqlite::SqliteConnection};

    let schema = "CREATE ROLE app;
        CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0),
          value TEXT DEFAULT 'accepted' CHECK (value = 'forbidden') NOT ENFORCED);
        GRANT SELECT (id), INSERT (id), UPDATE (id) ON checks TO app;";
    with_database(|connection| {
        connection.batch_execute(schema).unwrap();
        connection
            .batch_execute(
                "SET ROLE app; INSERT INTO checks (id) VALUES (1); UPDATE checks SET id = 2",
            )
            .unwrap();
        assert!(connection.batch_execute("INSERT INTO checks (id) VALUES (-1)").is_err());
    });
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app");
    for script in [
        local(schema).translate_to_sql(&options).unwrap(),
        on_server(schema, |server| server.translate_to_sql(&options)).unwrap(),
    ] {
        let mut connection = SqliteConnection::establish(":memory:").unwrap();
        script.register_functions(&mut connection).unwrap();
        for statement in script.iter() {
            connection.batch_execute(statement).unwrap();
        }
        connection.batch_execute("INSERT INTO checks (id) VALUES (1)").unwrap();
        connection.batch_execute("UPDATE checks SET id = 2 WHERE id = 1").unwrap();
        let identifier: i64 =
            crate::helpers::raw_query::query_value(&mut connection, "SELECT id FROM checks", [])
                .unwrap();
        assert_eq!(identifier, 2);
        assert!(connection.batch_execute("INSERT INTO checks (id) VALUES (-1)").is_err());
    }
}

#[test]
fn key_enforcement_clauses_report_postgres_refusals() {
    for clause in ["ENFORCED", "NOT ENFORCED"] {
        for kind in ["PRIMARY KEY", "UNIQUE"] {
            for inline in [true, false] {
                let schema = if inline {
                    format!("CREATE TABLE checks (id INT {kind} {clause});")
                } else {
                    format!("CREATE TABLE checks (id INT, {kind} (id) {clause});")
                };
                let (state, expected) = if inline {
                    (sqlstate::pg::SYNTAX_ERROR, format!("misplaced {clause} clause"))
                } else {
                    (
                        sqlstate::pg::FEATURE_NOT_SUPPORTED,
                        format!("{kind} constraints cannot be marked {clause}"),
                    )
                };
                let server = refusal(&schema);
                assert_eq!(server.sqlstate(), state);
                assert_eq!(server.message(), expected);
                let error = local(&schema).translate(&Pg2SqliteOptions::default()).unwrap_err();
                let postgres = error.postgres_error().expect("a PostgreSQL refusal");
                assert_eq!(postgres.sqlstate(), state);
                assert_eq!(postgres.message(), expected);
            }
        }
    }
}

#[test]
fn exclusion_enforcement_clauses_report_postgres_refusals() {
    for clause in ["ENFORCED", "NOT ENFORCED"] {
        let schema =
            format!("CREATE TABLE checks (id INT, EXCLUDE USING btree (id WITH =) {clause});");
        let expected = format!("EXCLUDE constraints cannot be marked {clause}");
        let server = refusal(&schema);
        assert_eq!(server.sqlstate(), sqlstate::pg::FEATURE_NOT_SUPPORTED);
        assert_eq!(server.message(), expected);
        let error = local(&schema).translate(&Pg2SqliteOptions::default()).unwrap_err();
        let postgres = error.postgres_error().expect("a PostgreSQL refusal");
        assert_eq!(postgres.sqlstate(), sqlstate::pg::FEATURE_NOT_SUPPORTED);
        assert_eq!(postgres.message(), expected);
    }
}

#[test]
fn constraint_trigger_enforcement_clauses_report_postgres_refusals() {
    for clause in ["ENFORCED", "NOT ENFORCED"] {
        let schema = format!(
            "CREATE TABLE checks (id INT PRIMARY KEY);
            CREATE FUNCTION check_row() RETURNS trigger LANGUAGE plpgsql AS $$
            BEGIN RETURN NEW; END $$;
            CREATE CONSTRAINT TRIGGER check_row AFTER INSERT ON checks {clause}
            FOR EACH ROW EXECUTE FUNCTION check_row();"
        );
        let expected = format!("TRIGGER constraints cannot be marked {clause}");
        let server = refusal(&schema);
        assert_eq!(server.sqlstate(), sqlstate::pg::FEATURE_NOT_SUPPORTED);
        assert_eq!(server.message(), expected);
        let error = local(&schema).translate(&Pg2SqliteOptions::default()).unwrap_err();
        let postgres = error.postgres_error().expect("a PostgreSQL refusal");
        assert_eq!(postgres.sqlstate(), sqlstate::pg::FEATURE_NOT_SUPPORTED);
        assert_eq!(postgres.message(), expected);
    }
}

const NOTES: &str = "CREATE ROLE member;
CREATE TABLE notes (id INT PRIMARY KEY, author INT NOT NULL);
GRANT SELECT, INSERT ON notes TO member;
ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
CREATE POLICY all_notes ON notes TO member USING (true);";

/// Options translating [`NOTES`] for `member`.
fn notes_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["member"], []))
        .with_rls_audit_table_name("rls_audit")
        .with_acting_role("member")
}

#[test]
fn an_unnamed_cascade_names_its_writer_alike_over_both_catalogs() {
    let sql = "CREATE TABLE parents (id INT PRIMARY KEY);
               CREATE TABLE children (id INT PRIMARY KEY,
                 parent_id INT REFERENCES parents ON DELETE CASCADE);";
    let options = Pg2SqliteOptions::default().with_foreign_keys_omitted();
    assert_eq!(
        on_server(sql, |server| server.translate_with_report(&options)).expect("server report"),
        local(sql).translate_with_report(&options).expect("local report")
    );
}

#[test]
fn an_unnamed_foreign_key_reader_is_named_alike_over_both_catalogs() {
    let sql = "CREATE ROLE member;
               CREATE TABLE parents (id INT PRIMARY KEY, handle INT UNIQUE);
               CREATE TABLE children (id INT PRIMARY KEY,
                 parent_id INT REFERENCES parents (handle) ON DELETE SET NULL,
                 FOREIGN KEY (parent_id) REFERENCES parents (id));
               GRANT SELECT (id) ON parents TO member;
               GRANT SELECT ON children TO member;";
    let options = Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_deployment(deployment(["member"], []))
        .with_acting_role("member");
    assert_eq!(
        on_server(sql, |server| server.translate_with_report(&options)).expect("server report"),
        local(sql).translate_with_report(&options).expect("local report")
    );
}

#[test]
fn an_unnamed_index_in_a_transaction_block_translates_alike_over_both_catalogs() {
    let sql = r#"CREATE TABLE t (id INT, "Name" TEXT);
                 BEGIN;
                 CREATE INDEX ON t ("Name");
                 ALTER TABLE t ADD COLUMN extra INT;
                 COMMIT;"#;
    assert_eq!(
        on_server_to_sql(sql).expect("the server runs the batch"),
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("the batch translates")
    );
}

#[test]
fn a_transaction_block_left_open_rolls_back_alike_over_both_catalogs() {
    let sql = "CREATE TABLE kept (id INT);
               BEGIN;
               CREATE TABLE gone (id INT);";
    assert_eq!(
        on_server_to_sql(sql).expect("the server runs the batch"),
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("the batch translates")
    );
}

#[test]
fn each_translation_over_the_server_answers_what_the_local_one_answers() {
    let options = notes_options();
    assert_eq!(
        on_server(NOTES, |server| server.translate_with_report(&options)).expect("report"),
        local(NOTES).translate_with_report(&options).expect("local report")
    );
    assert_eq!(
        on_server(NOTES, |server| server.translate_with_manifest(&options)).expect("manifest"),
        local(NOTES).translate_with_manifest(&options).expect("local manifest")
    );
    assert_eq!(
        on_server(NOTES, |server| server.translation_manifest(&options)).expect("manifest"),
        local(NOTES).translation_manifest(&options).expect("local manifest")
    );
    assert_eq!(
        on_server(NOTES, |server| server.translate_with_manifest_as(&options, ["member"]))
            .expect("manifests"),
        local(NOTES).translate_with_manifest_as(&options, ["member"]).expect("local manifests")
    );
}

#[test]
fn the_session_keeps_the_schema_owner_role_and_the_default_time_zone() {
    let (role, zone) = with_database(|connection| {
        connection.batch_execute("CREATE ROLE migrator SUPERUSER;").expect("the role is created");
        let options =
            Pg2SqliteOptions::default().with_schema_owner_role("migrator").with_deployment(
                deployment([], []).with_default_time_zone("Europe/Rome").expect("a zone"),
            );
        local("CREATE TABLE t (id INT);")
            .on_server(&mut Server::new(connection, ["public"]))
            .translate(&options)
            .expect("the server runs the batch");
        diesel::select((current_setting("role"), current_setting("TimeZone")))
            .get_result::<(String, String)>(connection)
            .expect("the settings read")
    });
    assert_eq!((role.as_str(), zone.as_str()), ("migrator", "Europe/Rome"));
}

#[test]
fn a_schema_owner_role_the_server_lacks_fails_before_any_statement_runs() {
    let options = Pg2SqliteOptions::default().with_schema_owner_role("absent");
    let Err(Error::Server(error)) =
        on_server("CREATE TABLE t (id INT);", |server| server.translate(&options))
    else {
        panic!("the server refuses the role");
    };
    assert_eq!(error.to_string(), r#"role "absent" does not exist"#);
}

#[test]
fn a_statement_the_server_refuses_reports_its_sqlstate_text_and_offset() {
    let refusal = refusal("CREATE TABLE t (id INT);\nINSERT INTO t VALUES ('x');");
    assert_eq!(refusal.sqlstate(), sqlstate::pg::INVALID_TEXT_REPRESENTATION);
    assert_eq!(refusal.message(), r#"invalid input syntax for type integer: "x""#);
    assert_eq!(refusal.statement(), "INSERT INTO t VALUES ('x')");
    assert_eq!(refusal.offset(), 25);
    assert_eq!((refusal.detail(), refusal.hint()), (None, None));
    assert_eq!(
        refusal.to_string(),
        r#"PostgreSQL refuses the statement at byte 25, `INSERT INTO t VALUES ('x')`, with 22P02: invalid input syntax for type integer: "x""#
    );
    let error = Error::ServerRefusal(Box::new(refusal));
    let postgres = error.postgres_error().expect("a refusal carries its SQLSTATE");
    assert_eq!(postgres.sqlstate(), sqlstate::pg::INVALID_TEXT_REPRESENTATION);
}

#[test]
fn a_refusal_reports_the_detail_and_hint_the_server_gives() {
    let foreign_key = refusal(
        "CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (p INT REFERENCES p);
         INSERT INTO c VALUES (1);",
    );
    assert_eq!(foreign_key.detail(), Some(r#"Key (p)=(1) is not present in table "p"."#));
    let unknown_function = refusal(
        "CREATE TABLE t (id INT);
         CREATE INDEX ON t (abs(id, id));",
    );
    assert_eq!(
        unknown_function.hint(),
        Some(
            "No function matches the given name and argument types. You might need to add explicit type casts."
        )
    );
}

#[test]
fn a_refusal_inside_a_transaction_block_rolls_the_block_back() {
    let gone = with_database(|connection| {
        let refused = local(
            "BEGIN;
             CREATE TABLE gone (id INT);
             INSERT INTO gone VALUES ('x');",
        )
        .on_server(&mut Server::new(connection, ["public"]))
        .translate(&Pg2SqliteOptions::default());
        assert!(matches!(refused, Err(Error::ServerRefusal(_))), "{refused:?}");
        diesel::select(to_regclass("gone"))
            .get_result::<Option<u32>>(connection)
            .expect("the session left no aborted block open")
    });
    assert_eq!(gone, None);
}
