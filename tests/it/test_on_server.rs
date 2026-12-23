//! Batches translated over the catalog of the PostgreSQL server they run on.

use diesel::{RunQueryDsl, connection::SimpleConnection, define_sql_function};
use pg_diesel::{PgDieselDatabase, database::PgDieselDatabaseBuilder};
use pg2sqlite::{
    postgres::{OnServer, Server},
    prelude::{Error, Pg2Sqlite, Pg2SqliteOptions, Script, Translator},
};

use crate::helpers::{catalogs::with_database, deployment::deployment};

define_sql_function! {
    /// The database the connection is using.
    fn current_database() -> diesel::sql_types::Text;
}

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

/// What `translate` answers for `sql` run on an empty database of a leased
/// cluster.
fn on_server<T>(sql: &str, translate: impl FnOnce(OnServer<'_, '_, '_>) -> T) -> T {
    on_server_in_schemas(sql, &["public"], translate)
}

/// Translates `sql` over the server catalog read from `schemas`.
fn on_server_in_schemas<T>(
    sql: &str,
    schemas: &[&str],
    translate: impl FnOnce(OnServer<'_, '_, '_>) -> T,
) -> T {
    with_database(|connection| {
        let batch = Pg2Sqlite::default().sql(sql).expect("the batch parses");
        translate(batch.on_server(&mut Server::new(connection, schemas.iter().copied())))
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

#[test]
fn batch_search_path_resolves_each_statement_over_both_catalogs() {
    let sql = "
        CREATE SCHEMA first;
        CREATE SCHEMA second;
        CREATE TABLE first.first_items (value INTEGER);
        CREATE TABLE second.second_items (value INTEGER);
        SET search_path TO first;
        INSERT INTO first_items VALUES (11);
        SET search_path TO second;
        INSERT INTO second_items VALUES (22);
        SELECT (SELECT value FROM first.first_items), (SELECT value FROM second.second_items);";
    let expected = with_database(|connection| {
        connection.batch_execute(sql).expect("the batch runs");
        diesel::select((
            diesel::dsl::sql::<diesel::sql_types::Integer>("(SELECT value FROM first.first_items)"),
            diesel::dsl::sql::<diesel::sql_types::Integer>(
                "(SELECT value FROM second.second_items)",
            ),
        ))
        .get_result::<(i32, i32)>(connection)
        .expect("the values read")
    });
    let options = Pg2SqliteOptions::default();
    for script in [
        local(sql).translate_to_sql(&options),
        on_server_in_schemas(sql, &["public", "first", "second"], |server| {
            server.translate_to_sql(&options)
        }),
    ] {
        let script = script.expect("the batch translates");
        let (position, query) = script
            .iter()
            .enumerate()
            .find(|(_, statement)| statement.starts_with("SELECT "))
            .expect("the translated query");
        let mut connection = crate::helpers::applied_script(&script, Some(position));
        let row = crate::helpers::raw_query::query_row(&mut connection, query, [])
            .expect("the values read");
        assert_eq!((row.get::<i32>(0), row.get::<i32>(1)), expected);
    }
}

#[test]
fn literal_text_casts_preserve_default_and_comparison_values() {
    with_database(|connection| {
        connection
            .batch_execute(
                "CREATE TABLE defaults (casted TEXT DEFAULT 'hello'::text, bare TEXT DEFAULT 'hello');
                 INSERT INTO defaults DEFAULT VALUES;",
            )
            .expect("the defaults run");
        let defaults_agree = diesel::select(diesel::dsl::sql::<diesel::sql_types::Bool>(
            "(SELECT casted = bare AND pg_typeof(casted) = pg_typeof(bare) FROM defaults)",
        ))
        .get_result::<bool>(connection)
        .expect("the default values and types are readable");
        assert!(defaults_agree);

        let comparisons_agree = diesel::select(diesel::dsl::sql::<diesel::sql_types::Bool>(
            "(SELECT bool_and(
                (owner::text = 'alice'::text) IS NOT DISTINCT FROM (owner::text = 'alice')
                AND pg_typeof(owner::text = 'alice'::text) = pg_typeof(owner::text = 'alice')
              ) FROM (VALUES ('alice'::text), ('bob'::text), (NULL::text)) AS owners(owner))",
        ))
        .get_result::<bool>(connection)
        .expect("the comparison values and types are readable");
        assert!(comparisons_agree);
    });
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
fn named_helper_arguments_preserve_parameter_order_over_both_catalogs() {
    for call in ["combine(last => 2, first => 7)", "combine(last := 2, first := 7)"] {
        let sql = format!(
            "CREATE FUNCTION combine(first INTEGER, last INTEGER) RETURNS INTEGER
             LANGUAGE sql IMMUTABLE AS $$ SELECT first * 10 + last $$;
             SELECT {call};"
        );
        let expected = with_database(|connection| {
            connection.batch_execute(&sql).expect("the batch runs");
            diesel::select(diesel::dsl::sql::<diesel::sql_types::Integer>(call))
                .get_result::<i32>(connection)
                .expect("the helper runs")
        });
        let options = Pg2SqliteOptions::default();
        for script in [
            local(&sql).translate_to_sql(&options),
            on_server(&sql, |server| server.translate_to_sql(&options)),
        ] {
            let script = script.expect("the named call translates");
            let (position, query) = script
                .iter()
                .enumerate()
                .find(|(_, statement)| statement.starts_with("SELECT "))
                .expect("the translated query");
            let mut connection = crate::helpers::applied_script(&script, Some(position));
            let row = crate::helpers::raw_query::query_row(&mut connection, query, [])
                .expect("the helper runs");
            assert_eq!(row.get::<i32>(0), expected);
        }
    }
}

/// A check calling a helper with its arguments named out of order and a
/// defaulted parameter left out keeps each argument on its parameter once the
/// literal cast in it is dropped. PostgreSQL 18 refuses `xz!` and admits `a`.
#[test]
fn reordered_named_arguments_with_a_literal_cast_keep_their_parameters() {
    use diesel::{Connection, sqlite::SqliteConnection};

    let schema = "CREATE FUNCTION label(prefix TEXT, body TEXT, suffix TEXT DEFAULT '!')
         RETURNS TEXT LANGUAGE sql IMMUTABLE AS $$ SELECT prefix || body || suffix $$;
         CREATE TABLE labels (id INT PRIMARY KEY,
             value TEXT CHECK (value <> label(body => 'z', prefix => 'x'::text)));";
    let inserts = ["INSERT INTO labels VALUES (1, 'xz!')", "INSERT INTO labels VALUES (2, 'a')"];
    let expected = with_database(|connection| {
        connection.batch_execute(schema).expect("the schema applies");
        inserts.map(|insert| connection.batch_execute(insert).is_ok())
    });
    assert_eq!(expected, [false, true]);
    for script in
        [local(schema).translate_to_sql(&Pg2SqliteOptions::default()), on_server_to_sql(schema)]
    {
        let script = script.expect("the check translates");
        let mut connection = SqliteConnection::establish(":memory:").expect("SQLite opens");
        script.register_functions(&mut connection).expect("the functions register");
        for statement in script.iter() {
            connection.batch_execute(statement).expect("the translated schema applies");
        }
        assert_eq!(inserts.map(|insert| connection.batch_execute(insert).is_ok()), expected);
    }
}

#[test]
fn an_immutable_helper_default_fills_a_policy_table_over_both_catalogs() {
    let sql = "
        CREATE FUNCTION pinned() RETURNS TEXT LANGUAGE sql IMMUTABLE AS $$ SELECT 'member' $$;
        CREATE TABLE notes (id INTEGER PRIMARY KEY, label TEXT NOT NULL DEFAULT pinned());
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY notes_all ON notes USING (true) WITH CHECK (label = pinned());
        INSERT INTO notes (id) VALUES (1);
        SELECT label FROM notes;";
    let expected = with_database(|connection| {
        connection.batch_execute(sql).expect("the batch runs");
        diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>("(SELECT label FROM notes)"))
            .get_result::<String>(connection)
            .expect("the default reads")
    });
    let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    for script in [
        local(sql).translate_to_sql(&options),
        on_server(sql, |server| server.translate_to_sql(&options)),
    ] {
        let script = script.expect("the default translates");
        let (position, query) = script
            .iter()
            .enumerate()
            .find(|(_, statement)| statement.starts_with("SELECT "))
            .expect("the translated query");
        let mut connection = crate::helpers::applied_script(&script, Some(position));
        let row = crate::helpers::raw_query::query_row(&mut connection, query, [])
            .expect("the default reads");
        assert_eq!(row.get::<String>(0), expected);
    }
}

mod overloaded_calls {
    use diesel::{ExpressionMethods, QueryDsl, RunQueryDsl, connection::SimpleConnection};

    use super::{local, on_server, with_database};

    const SQL: &str = "
CREATE FUNCTION pinned() RETURNS TEXT LANGUAGE sql IMMUTABLE AS $$ SELECT 'member' $$;
CREATE FUNCTION pinned(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;
CREATE TABLE chosen (name TEXT PRIMARY KEY DEFAULT pinned(), number INTEGER DEFAULT pinned(7));
CREATE TABLE guarded (name TEXT PRIMARY KEY, number INTEGER);
ALTER TABLE guarded ENABLE ROW LEVEL SECURITY;
CREATE POLICY guarded_read ON guarded USING (name = pinned() AND number = pinned(7));
SELECT pinned() AS name, pinned(7) AS number;
";

    diesel::table! {
        chosen (name) {
            name -> Text,
            number -> Integer,
        }
    }

    diesel::table! {
        guarded (name) {
            name -> Text,
            number -> Integer,
        }
    }

    #[test]
    fn overloaded_calls_reach_their_results_over_parser_catalog() {
        check_calls(false);
    }

    #[test]
    fn overloaded_calls_reach_their_results_over_server_catalog() {
        check_calls(true);
    }

    fn check_calls(server_catalog: bool) {
        let expected = with_database(|connection| {
            connection.batch_execute(SQL).expect("the declarations run");
            diesel::select((
                diesel::dsl::sql::<diesel::sql_types::Text>("pinned()"),
                diesel::dsl::sql::<diesel::sql_types::Integer>("pinned(7)"),
            ))
            .get_result::<(String, i32)>(connection)
            .expect("the calls run")
        });
        assert_eq!(expected, ("member".to_owned(), 7));
        let options =
            pg2sqlite::prelude::Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
        let script = if server_catalog {
            on_server(SQL, |server| server.translate_to_sql(&options))
                .expect("the server batch translates")
        } else {
            local(SQL).translate_to_sql(&options).expect("the parsed batch translates")
        };
        {
            let (position, query) = script
                .iter()
                .enumerate()
                .find(|(_, statement)| statement.starts_with("SELECT "))
                .expect("the translated query");
            let mut connection = crate::helpers::applied_script(&script, Some(position));
            let row = crate::helpers::raw_query::query_row(&mut connection, query, [])
                .expect("the translated query runs");
            assert_eq!((row.get::<String>(0), row.get::<i32>(1)), expected);
            diesel::insert_into(chosen::table)
                .default_values()
                .execute(&mut connection)
                .expect("the defaults run");
            diesel::insert_into(guarded::table)
                .values((guarded::name.eq(&expected.0), guarded::number.eq(expected.1)))
                .execute(&mut connection)
                .expect("the policy admits the row");
            assert_eq!(
                guarded::table
                    .select((guarded::name, guarded::number))
                    .get_result::<(String, i32)>(&mut connection)
                    .expect("the policy reads the row"),
                expected
            );
            assert_eq!(
                chosen::table
                    .select((chosen::name, chosen::number))
                    .get_result::<(String, i32)>(&mut connection)
                    .expect("the row reads"),
                expected
            );
        }
    }
}

#[test]
fn overloaded_calls_report_postgres_refusals() {
    let functions = "CREATE FUNCTION pick(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;
        CREATE FUNCTION pick(number BIGINT) RETURNS BIGINT LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;";
    for (argument, sqlstate, message) in [
        ("true", sqlstate::pg::UNDEFINED_FUNCTION, "function pick(boolean) does not exist"),
        ("", sqlstate::pg::UNDEFINED_FUNCTION, "function pick() does not exist"),
        (
            "true, true",
            sqlstate::pg::UNDEFINED_FUNCTION,
            "function pick(boolean, boolean) does not exist",
        ),
        ("NULL", sqlstate::pg::AMBIGUOUS_FUNCTION, "function pick(unknown) is not unique"),
    ] {
        let sql = format!("{functions} SELECT pick({argument});");
        let server = refusal(&sql);
        assert_eq!((server.sqlstate(), server.message()), (sqlstate, message));
        let error = local(&sql)
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect_err("the parsed call is refused");
        let parsed = error.postgres_error().expect("the refusal carries a SQLSTATE");
        assert_eq!((parsed.sqlstate(), parsed.message()), (sqlstate, message));
    }
}

#[test]
fn polymorphic_helper_requires_a_typed_argument() {
    let sql = "CREATE FUNCTION identity_value(anyelement) RETURNS anyelement LANGUAGE sql IMMUTABLE AS $$ SELECT $1 $$; SELECT identity_value(NULL);";
    let server = refusal(sql);
    let error = local(sql)
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("an unknown literal cannot bind anyelement");
    let parsed = error.postgres_error().expect("the refusal carries a SQLSTATE");
    assert_eq!(server.sqlstate(), sqlstate::pg::DATATYPE_MISMATCH);
    assert_eq!(
        server.message(),
        "could not determine polymorphic type because input has type unknown"
    );
    assert_eq!((parsed.sqlstate(), parsed.message()), (server.sqlstate(), server.message()));
}

#[test]
fn an_untyped_parameter_calls_the_only_declared_helper() {
    let declarations = "CREATE FUNCTION increment(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number + 1 $$;";
    #[derive(diesel::QueryableByName)]
    struct Answer {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        value: i32,
    }
    let expected = with_database(|connection| {
        connection.batch_execute(declarations).unwrap();
        connection.batch_execute("PREPARE incremented AS SELECT increment($1) AS value").unwrap();
        diesel::sql_query("EXECUTE incremented(7)").get_result::<Answer>(connection).unwrap().value
    });
    let script = local(&format!("{declarations} SELECT increment($1)"))
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap();
    let (position, query) =
        script.iter().enumerate().find(|(_, statement)| statement.starts_with("SELECT ")).unwrap();
    let mut connection = crate::helpers::applied_script(&script, Some(position));
    let row = crate::helpers::raw_query::query_row(&mut connection, query, [7.into()]).unwrap();
    assert_eq!(row.get::<i32>(0), expected);
}

#[test]
fn an_untyped_parameter_keeps_builtin_overloads_after_excluding_a_declared_one() {
    let declarations = "CREATE FUNCTION power(number BOOLEAN, exponent TEXT) RETURNS DOUBLE PRECISION LANGUAGE sql IMMUTABLE AS $$ SELECT 999.0 $$;";
    #[derive(diesel::QueryableByName)]
    struct Answer {
        #[diesel(sql_type = diesel::sql_types::Double)]
        value: f64,
    }
    let expected = with_database(|connection| {
        connection.batch_execute(declarations).unwrap();
        connection.batch_execute("PREPARE powered AS SELECT power(2, $1) AS value").unwrap();
        diesel::sql_query("EXECUTE powered(3)").get_result::<Answer>(connection).unwrap().value
    });
    let script = local(&format!("{declarations} SELECT power(2, $1)"))
        .translate_to_sql(&Pg2SqliteOptions::default().with_math_functions_available())
        .unwrap();
    let query = script.iter().find(|statement| statement.starts_with("SELECT ")).unwrap();
    assert_eq!(expected, 8.0);
    assert_eq!(query, "SELECT pow(2, ?1)");
}

#[test]
fn an_untyped_parameter_cannot_choose_between_integer_overloads() {
    let declarations = "CREATE FUNCTION pick(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;
        CREATE FUNCTION pick(number BIGINT) RETURNS BIGINT LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;";
    with_database(|connection| {
        connection.batch_execute(declarations).unwrap();
        let error = connection.batch_execute("PREPARE picked AS SELECT pick($1)").unwrap_err();
        let diesel::result::Error::DatabaseError(_, detail) = error else { panic!("{error}") };
        assert_eq!(detail.message(), "function pick(unknown) is not unique");
    });
    let error = local(&format!("{declarations} SELECT pick($1)"))
        .translate_to_sql(&Pg2SqliteOptions::default())
        .unwrap_err();
    assert!(
        error.to_string().contains("argument types do not select a single overload"),
        "{error}"
    );
}

#[test]
fn grammar_and_type_casts_do_not_call_declared_functions_of_the_same_name() {
    let sql = r#"
CREATE FUNCTION "coalesce"(number INTEGER, fallback INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT 999 $$;
CREATE FUNCTION date(value BOOLEAN) RETURNS DATE LANGUAGE sql IMMUTABLE AS $$ SELECT DATE '1999-01-01' $$;
CREATE FUNCTION default_number() RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT coalesce(7, 8) $$;
CREATE TABLE chosen (number INTEGER, raw TEXT DEFAULT '2020-01-01', day DATE);
CREATE FUNCTION fill_row() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.day := date(NEW.raw::text);
    NEW.number := coalesce(7, 8);
    RETURN NEW;
END $$;
CREATE TRIGGER fill_row BEFORE INSERT ON chosen FOR EACH ROW EXECUTE FUNCTION fill_row();
INSERT INTO chosen (number) VALUES (NULL);
SELECT number, default_number() AS helper, CAST(day AS TEXT) AS day FROM chosen;
"#;
    let expected = with_database(|connection| {
        connection.batch_execute(sql).unwrap();
        diesel::select((
            diesel::dsl::sql::<diesel::sql_types::Integer>("(SELECT number FROM chosen)"),
            diesel::dsl::sql::<diesel::sql_types::Integer>("default_number()"),
            diesel::dsl::sql::<diesel::sql_types::Text>("(SELECT day::text FROM chosen)"),
        ))
        .get_result::<(i32, i32, String)>(connection)
        .unwrap()
    });
    assert_eq!(expected, (7, 7, "2020-01-01".to_owned()));
    for script in [
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).unwrap(),
        on_server_to_sql(sql).unwrap(),
    ] {
        let (position, query) = script
            .iter()
            .enumerate()
            .find(|(_, statement)| statement.starts_with("SELECT number"))
            .unwrap();
        let mut connection = crate::helpers::applied_script(&script, Some(position));
        let row = crate::helpers::raw_query::query_row(&mut connection, query, []).unwrap();
        assert_eq!((row.get::<i32>(0), row.get::<i32>(1), row.get::<String>(2)), expected);
    }
}

#[test]
fn a_helper_call_cannot_hide_an_undeclared_body_parameter() {
    for overloaded in [false, true] {
        let overload = if overloaded {
            "CREATE FUNCTION inner_value(number BIGINT) RETURNS BIGINT LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;"
        } else {
            ""
        };
        let sql = format!("CREATE FUNCTION inner_value(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;
            {overload}
            CREATE FUNCTION outer_value(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT inner_value($2) $$;
            SELECT outer_value(1);");
        let server = refusal(&sql);
        assert_eq!(server.sqlstate(), sqlstate::pg::UNDEFINED_PARAMETER);
        assert_eq!(server.message(), "there is no parameter $2");
        let error = local(&sql).translate_to_sql(&Pg2SqliteOptions::default()).unwrap_err();
        assert!(error.to_string().contains("$2"), "{error}");
    }
}

#[test]
fn an_unreadable_uncalled_definer_keeps_unrelated_trigger_results() {
    let sql = "
CREATE ROLE unreadable_owner;
CREATE TABLE inputs (id INTEGER);
CREATE FUNCTION keep_id(number INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE AS $$ SELECT number $$;
CREATE FUNCTION unreadable() RETURNS INTEGER LANGUAGE plpgsql SECURITY DEFINER AS $$
BEGIN
    RETURN keep_id(other_database.public.missing());
END $$;
ALTER FUNCTION unreadable() OWNER TO unreadable_owner;
CREATE FUNCTION fill_row() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
    NEW.id := 7;
    RETURN NEW;
END $$;
CREATE TRIGGER fill_row BEFORE INSERT ON inputs FOR EACH ROW EXECUTE FUNCTION fill_row();
INSERT INTO inputs VALUES (1);
SELECT id FROM inputs;
";
    let expected = with_database(|connection| {
        connection.batch_execute(sql).unwrap();
        diesel::select(diesel::dsl::sql::<diesel::sql_types::Integer>("(SELECT id FROM inputs)"))
            .get_result::<i32>(connection)
            .unwrap()
    });
    assert_eq!(expected, 7);
    for script in [
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).unwrap(),
        on_server_to_sql(sql).unwrap(),
    ] {
        let (position, query) = script
            .iter()
            .enumerate()
            .find(|(_, statement)| statement.starts_with("SELECT id"))
            .unwrap();
        let mut connection = crate::helpers::applied_script(&script, Some(position));
        let row = crate::helpers::raw_query::query_row(&mut connection, query, []).unwrap();
        assert_eq!(row.get::<i32>(0), expected);
    }
}

#[test]
fn catalog_literal_text_policy_translates_alike() {
    let sql = "CREATE ROLE member;
               CREATE TABLE notes (id INT PRIMARY KEY, team TEXT);
               GRANT SELECT ON notes TO member;
               ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
               CREATE POLICY team_read ON notes TO member USING (team = 'eng');";
    let options = notes_options();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options)).expect("server translation"),
        local(sql).translate_to_sql(&options).expect("local translation")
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

mod check_removal {
    use super::{Pg2SqliteOptions, local, on_server};

    #[test]
    fn supported_clock_column_checks_keep_their_triggers_when_dropping_unsupported_checks() {
        let sql = "CREATE TABLE stamped (started_at TIMESTAMPTZ CHECK (started_at <= now()));";
        let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
        let parsed = local(sql).translate_to_sql(&options).expect("the parsed catalog translates");
        let server = on_server(sql, |server| server.translate_to_sql(&options))
            .expect("the server catalog translates");
        for script in [&parsed, &server] {
            for event in ["insert", "update"] {
                let trigger = format!("CREATE TRIGGER stamped_stamped_started_at_check_{event} ");
                assert!(script.iter().any(|statement| statement.starts_with(&trigger)));
            }
        }
    }

    #[test]
    fn only_unsupported_column_checks_are_dropped_over_both_catalogs() {
        let sql = "CREATE TABLE products (price INT CHECK (price > 0), \
                   label TEXT CHECK (starts_with(label, 'x')));";
        let options = Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
        let parsed = local(sql).translate_to_sql(&options).expect("the parsed catalog translates");
        let server = on_server(sql, |server| server.translate_to_sql(&options))
            .expect("the server catalog translates");
        for script in [&parsed, &server] {
            assert!(script.iter().any(|statement| statement.contains("price > 0")));
            assert!(script.iter().all(|statement| !statement.contains("starts_with")));
        }
        assert_eq!(server, parsed);
    }
}

mod check_identity {
    #[test]
    fn dropping_an_unsupported_filled_check_keeps_not_null_over_both_catalogs() {
        let sql = crate::test_replica_filled_constraints::required_slug_schema();
        let options =
            super::Pg2SqliteOptions::default().with_remove_unsupported_check_constraints();
        let parsed = super::local(&sql).translate_to_sql(&options).expect("parsed catalog");
        let server = super::on_server(&sql, |server| server.translate_to_sql(&options))
            .expect("server catalog");
        for script in [&parsed, &server] {
            assert!(script.iter().all(|statement| !statement.contains("starts_with")));
            for event in ["insert", "update"] {
                let prefix = format!("CREATE TRIGGER items_items_slug_not_null_{event} ");
                assert!(script.iter().any(|statement| statement.starts_with(&prefix)));
            }
        }
        let error = super::on_server_to_sql(&sql).expect_err("starts_with has no translation");
        assert!(error.to_string().contains("starts_with"), "{error}");
        super::with_database(|connection| {
            use diesel::connection::SimpleConnection;
            connection.batch_execute(&sql).expect("PostgreSQL accepts the schema");
            connection
                .batch_execute("INSERT INTO items (id, name) VALUES (1, 'item')")
                .expect("the trigger fills the required slug");
            let error = connection
                .batch_execute("UPDATE items SET slug = 'other'")
                .expect_err("PostgreSQL enforces the supported check");
            assert!(error.to_string().contains("items_check"), "{error}");
            let error = connection
                .batch_execute("UPDATE items SET slug = NULL")
                .expect_err("PostgreSQL enforces NOT NULL");
            assert!(error.to_string().contains("null value in column \"slug\""), "{error}");
        });
    }

    use super::{Pg2SqliteOptions, Script, local, on_server_to_sql};

    /// The names of the emitted clock-check triggers.
    fn trigger_names(script: &Script<String>) -> Vec<&str> {
        script
            .iter()
            .filter_map(|statement| {
                statement
                    .strip_prefix("CREATE TRIGGER ")?
                    .split_once(" BEFORE ")
                    .map(|(name, _)| name)
            })
            .collect()
    }

    #[test]
    fn duplicate_unnamed_clock_checks_keep_distinct_catalog_names() {
        let sql = "CREATE TABLE stamped (started_at TIMESTAMPTZ, \
                   CHECK (started_at <= now()), CHECK (started_at <= now()));";
        let parsed = local(sql)
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect("the parsed catalog translates");
        let server = on_server_to_sql(sql).expect("the server catalog translates");
        for script in [&parsed, &server] {
            for name in ["stamped_started_at_check", "stamped_started_at_check1"] {
                let message = format!("violates check constraint \"{name}\"");
                assert!(script.iter().any(|statement| statement.contains(&message)));
            }
        }
        let expected = [
            "stamped_stamped_started_at_check1_insert",
            "stamped_stamped_started_at_check1_update",
            "stamped_stamped_started_at_check_insert",
            "stamped_stamped_started_at_check_update",
        ];
        assert_eq!(trigger_names(&server), expected);
        assert_eq!(trigger_names(&parsed), expected);
    }

    #[test]
    fn a_named_clock_check_keeps_its_catalog_name() {
        let sql = "CREATE TABLE stamped (started_at TIMESTAMPTZ, \
                   CONSTRAINT bounded CHECK (started_at <= now()));";
        let parsed = local(sql)
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect("the parsed catalog translates");
        let server = on_server_to_sql(sql).expect("the server catalog translates");
        let expected = ["stamped_bounded_insert", "stamped_bounded_update"];
        assert_eq!(trigger_names(&server), expected);
        assert_eq!(trigger_names(&parsed), expected);
    }

    #[test]
    fn an_unenforced_clock_check_has_no_triggers_over_both_catalogs() {
        use diesel::{Connection, connection::SimpleConnection, sqlite::SqliteConnection};

        let sql = crate::test_clock_checks::UNENFORCED_CLOCK;
        let parsed =
            local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("parsed catalog");
        let server = on_server_to_sql(sql).expect("server catalog");
        let past = "INSERT INTO stamped (id, started_at) VALUES \
                    (1, '2000-01-01 00:00:00.000000+00:00')";
        let future = "INSERT INTO stamped (id, started_at) VALUES \
                      (2, '9999-01-01 00:00:00.000000+00:00')";
        super::with_database(|connection| {
            connection.batch_execute(sql).expect("PostgreSQL accepts the schema");
            connection.batch_execute(past).expect("PostgreSQL ignores the unenforced check");
            assert!(connection.batch_execute(future).is_err());
        });
        for script in [&parsed, &server] {
            assert_eq!(trigger_names(script), ["stamped_bounded_insert", "stamped_bounded_update"]);
            assert!(script.iter().all(|statement| !statement.contains("ignored")));
            let mut connection = SqliteConnection::establish(":memory:").expect("SQLite");
            script.register_functions(&mut connection).expect("register functions");
            for statement in script.iter() {
                connection.batch_execute(statement).expect("apply");
            }
            connection.batch_execute(past).expect("the unenforced check is ignored");
            assert!(connection.batch_execute(future).is_err());
        }
    }

    #[test]
    fn mixed_clock_plain_and_filled_checks_keep_their_enforcement_over_both_catalogs() {
        for (sql, relation, names) in [
            (crate::test_clock_checks::MIXED_CHECKS, "stamped", &["stamped_started_at_check"][..]),
            (
                crate::test_replica_filled_constraints::MIXED_CHECKS,
                "items",
                &["filled", "clock"][..],
            ),
        ] {
            let parsed = local(sql)
                .translate_to_sql(&Pg2SqliteOptions::default())
                .expect("the parsed catalog translates");
            let server = on_server_to_sql(sql).expect("the server catalog translates");
            for script in [&parsed, &server] {
                assert!(script.iter().any(|statement| statement.contains("CHECK (id > 0)")));
                for name in names {
                    for event in ["insert", "update"] {
                        let prefix = format!("CREATE TRIGGER {relation}_{name}_{event} ");
                        assert!(script.iter().any(|statement| statement.starts_with(&prefix)));
                    }
                }
            }
        }
    }

    #[test]
    fn an_unnamed_clock_check_keeps_its_catalog_name() {
        let sql = "CREATE TABLE stamped (id INT PRIMARY KEY, started_at TIMESTAMPTZ CHECK \
                   (started_at <= now() + interval '5 minutes'), note TEXT);";
        let parsed = local(sql)
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect("the parsed catalog translates");
        let server = on_server_to_sql(sql).expect("the server catalog translates");
        let expected =
            ["stamped_stamped_started_at_check_insert", "stamped_stamped_started_at_check_update"];
        assert_eq!(trigger_names(&server), expected);
        assert_eq!(trigger_names(&parsed), expected);
    }
}

mod view_owner {
    use super::*;

    #[test]
    fn an_altered_view_owner_reads_alike_over_both_catalogs() {
        let sql = r#"CREATE ROLE app;
                    CREATE ROLE mover;
                    CREATE TABLE "Resources" ("Id" INT PRIMARY KEY);
                    ALTER TABLE "Resources" ENABLE ROW LEVEL SECURITY;
                    CREATE POLICY mover_read ON "Resources" FOR SELECT TO mover USING (true);
                    CREATE VIEW "ResourceMoves" AS SELECT "Id" FROM "Resources";
                    ALTER VIEW "ResourceMoves" OWNER TO mover;
                    GRANT SELECT ON "Resources" TO mover, app;
                    GRANT SELECT ON "ResourceMoves" TO app;"#;
        let options = Pg2SqliteOptions::default()
            .with_rls_audit_table_name("rls_audit")
            .with_deployment(deployment(["app"], []))
            .with_acting_role("app");
        assert_eq!(
            on_server(sql, |server| server.translate_to_sql(&options))
                .expect("the server batch translates"),
            local(sql).translate_to_sql(&options).expect("the parsed batch translates")
        );
    }
}

#[test]
fn catalog_literal_text_default_translates_alike() {
    let sql = "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT DEFAULT '');
               INSERT INTO notes (id, body) VALUES (1, DEFAULT);";
    assert_eq!(
        on_server_to_sql(sql).expect("server translation"),
        local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("local translation")
    );
}

#[test]
fn catalog_literal_numeric_policy_translates_alike() {
    let sql = "CREATE ROLE member;
               CREATE TABLE notes (id INT PRIMARY KEY, luck FLOAT);
               GRANT SELECT ON notes TO member;
               ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
               CREATE POLICY lucky_read ON notes TO member USING (luck > 0.5);";
    let options = notes_options();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options)).expect("server translation"),
        local(sql).translate_to_sql(&options).expect("local translation")
    );
}

#[test]
fn catalog_literal_numeric_subquery_uses_its_own_scope() {
    let sql = "CREATE ROLE member;
               CREATE TABLE notes (id INT PRIMARY KEY, luck TEXT);
               CREATE TABLE charms (luck FLOAT);
               GRANT SELECT ON notes, charms TO member;
               ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
               CREATE POLICY lucky_read ON notes TO member
               USING (EXISTS (SELECT 1 FROM charms WHERE charms.luck > 0.5));";
    let options = notes_options();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options)).expect("server translation"),
        local(sql).translate_to_sql(&options).expect("local translation")
    );
}

/// Compares a subquery write policy over both catalogs.
fn catalog_literal_subquery_check(predicate: &str) {
    let sql = format!(
        "CREATE ROLE member;
         CREATE TABLE notes (id INT PRIMARY KEY, luck FLOAT DEFAULT random(), threshold FLOAT, team TEXT);
         CREATE TABLE charms (luck FLOAT, team TEXT);
         CREATE TABLE middle (luck TEXT);
         GRANT SELECT, INSERT ON notes TO member;
         GRANT SELECT ON charms, middle TO member;
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         CREATE POLICY notes_write ON notes FOR INSERT TO member WITH CHECK ({predicate});"
    );
    let options = notes_options();
    assert_eq!(
        on_server(&sql, |server| server.translate_to_sql(&options)).expect("server translation"),
        local(&sql).translate_to_sql(&options).expect("local translation")
    );
}

#[test]
fn literal_cast_beside_array_subquery_keeps_projection_type() {
    let policy = |predicate: &str| {
        format!(
            "CREATE ROLE member;
             CREATE TABLE projects (id TEXT PRIMARY KEY);
             CREATE TABLE orders (id TEXT PRIMARY KEY, project_id TEXT NOT NULL REFERENCES projects (id));
             GRANT SELECT ON projects, orders TO member;
             ALTER TABLE orders ENABLE ROW LEVEL SECURITY;
             CREATE POLICY orders_read ON orders FOR SELECT TO member USING ({predicate});"
        )
    };
    let options = notes_options();
    let canonical =
        policy("project_id = 'example' AND project_id IN (SELECT projects.id FROM projects)");
    let expected = local(&canonical).translate_to_sql(&options).expect("IN projection type");
    let sql = policy(
        "project_id = 'example'::text AND project_id = ANY (ARRAY(SELECT projects.id FROM projects))",
    );
    assert_eq!(
        local(&sql).translate_to_sql(&options).expect("local array projection type"),
        expected
    );
    assert_eq!(
        on_server(&sql, |server| server.translate_to_sql(&options))
            .expect("server array projection type"),
        expected
    );
}

#[test]
fn catalog_literal_subquery_numeric_check() {
    catalog_literal_subquery_check("EXISTS (SELECT 1 FROM charms WHERE charms.luck > 0.5)");
}

#[test]
fn catalog_literal_subquery_text_check() {
    catalog_literal_subquery_check("EXISTS (SELECT 1 FROM charms WHERE charms.team = 'eng')");
}

#[test]
fn catalog_literal_subquery_correlated_check() {
    catalog_literal_subquery_check(
        "EXISTS (SELECT 1 FROM charms WHERE charms.team = notes.team AND notes.threshold > 0.5)",
    );
}

#[test]
fn catalog_literal_subquery_shadowing_check() {
    catalog_literal_subquery_check("EXISTS (SELECT 1 FROM middle WHERE middle.luck = 'eng')");
}

#[test]
fn catalog_literal_subquery_middle_scope_check() {
    catalog_literal_subquery_check(
        "EXISTS (SELECT 1 FROM middle WHERE EXISTS (SELECT 1 FROM charms WHERE middle.luck = 'eng'))",
    );
}

#[test]
fn catalog_literal_value_changing_cast_stays() {
    let sql = "CREATE ROLE member;
               CREATE TABLE notes (id INT PRIMARY KEY, team TEXT);
               GRANT SELECT ON notes TO member;
               ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
               CREATE POLICY team_read ON notes TO member USING (team = 'writer'::varchar(3));";
    let options = notes_options();
    let written = local(sql).translate_to_sql(&options).expect("local translation");
    let stored =
        on_server(sql, |server| server.translate_to_sql(&options)).expect("server translation");
    assert_eq!(stored, written);
    assert!(stored.into_vec().iter().any(|statement| statement.contains("CAST('writer'")));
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

mod stored_expressions {
    use pg2sqlite::prelude::SessionVariableMapping;

    use super::*;
    use crate::helpers::deployment::caller;

    const POLICY: &str = "CREATE ROLE member;
        CREATE TABLE notes (id INT PRIMARY KEY, author INT NOT NULL);
        GRANT SELECT ON notes TO member;
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY own_notes ON notes TO member USING (author = 1);";

    const SETTING_POLICY: &str = "CREATE ROLE member;
        CREATE TABLE notes (id INT PRIMARY KEY, author INT NOT NULL);
        GRANT SELECT ON notes TO member;
        ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
        CREATE POLICY own_notes ON notes TO member
            USING (author = current_setting('app.user_id', true)::integer);";

    #[test]
    fn a_policy_predicate_translates_alike_over_both_catalogs() {
        let options = notes_options();
        assert_eq!(
            on_server(POLICY, |server| server.translate_to_sql(&options)).expect("server policy"),
            local(POLICY).translate_to_sql(&options).expect("parsed policy")
        );
    }

    #[test]
    fn compound_policy_predicates_translate_alike_over_both_catalogs() {
        let options = notes_options();
        for predicate in
            ["author = 1 AND id > 0", "(author = 1 OR author = 2) AND id > 0", "author + 1 = id"]
        {
            let sql = POLICY.replace("author = 1", predicate);
            assert_eq!(
                on_server(&sql, |server| server.translate_to_sql(&options)).expect("server policy"),
                local(&sql).translate_to_sql(&options).expect("parsed policy"),
                "{predicate}"
            );
        }
    }

    #[test]
    fn check_predicates_translate_alike_over_both_catalogs() {
        let sql = "CREATE TABLE notes (
            id INTEGER PRIMARY KEY,
            author INTEGER CONSTRAINT author_positive CHECK (author > 0 AND id > 0),
            CONSTRAINT author_matches CHECK ((author + 1) * 2 = id)
        );";
        assert_eq!(
            on_server_to_sql(sql).expect("server checks"),
            local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("parsed checks")
        );
    }

    #[test]
    fn trigger_conditions_translate_alike_over_both_catalogs() {
        let sql = r#"CREATE TABLE "notes" (id INTEGER PRIMARY KEY, author INTEGER);
            CREATE FUNCTION change_author() RETURNS trigger LANGUAGE plpgsql
                AS $$ BEGIN NEW.author := NEW.author + 1; RETURN NEW; END $$;
            CREATE TRIGGER change_author BEFORE UPDATE ON "notes" FOR EACH ROW
                WHEN (NEW.author > 0 AND NEW.id > 0) EXECUTE FUNCTION change_author();"#;
        assert_eq!(
            on_server_to_sql(sql).expect("server trigger"),
            local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("parsed trigger")
        );
    }

    #[test]
    fn defaults_translate_alike_over_both_catalogs() {
        let sql = "CREATE TABLE notes (
            id INTEGER PRIMARY KEY,
            author INTEGER DEFAULT ((1 + 2) * 3)
        );";
        assert_eq!(
            on_server_to_sql(sql).expect("server default"),
            local(sql).translate_to_sql(&Pg2SqliteOptions::default()).expect("parsed default")
        );
    }

    #[test]
    fn policy_operator_precedence_matches_postgres() {
        use diesel::{ExpressionMethods, QueryDsl};

        diesel::table! {
            precedence_rows (id) {
                id -> Integer,
            }
        }

        let mut predicates = Vec::new();
        for (operator, answer) in [("*", 10), ("/", 2), ("%", 1), ("+", 7), ("-", 3)] {
            predicates.push(format!("prefix || first {operator} second = '1{answer}'"));
            predicates.push(format!("first {operator} second || suffix = '{answer}5'"));
            // datafusion-sqlparser-rs#3156 binds + and - inside prefix ~
            if !matches!(operator, "+" | "-") {
                predicates.push(format!("~first {operator} second = {}", !answer));
            }
        }
        for operator in ["&", "|", "<<", ">>", "#"] {
            predicates.push(format!("first {operator} second || suffix = '05'"));
            predicates.push(format!("prefix || (first {operator} second) = '10'"));
        }
        for comparison in ["=", "<>", "<", ">", "<=", ">="] {
            for condition in [
                "prefix LIKE suffix",
                "prefix NOT LIKE suffix",
                "first BETWEEN second AND third",
                "first NOT BETWEEN second AND third",
                "first IN (second, third)",
                "first NOT IN (second, third)",
            ] {
                predicates.push(format!("flag {comparison} {condition}"));
                predicates.push(format!("{condition} {comparison} flag"));
            }
            for test in ["IS DISTINCT FROM", "IS NOT DISTINCT FROM"] {
                predicates.push(format!("flag {test} other {comparison} last"));
                predicates.push(format!("flag {comparison} other {test} last"));
            }
            for test in ["IS NULL", "IS NOT NULL", "IS TRUE", "IS FALSE"] {
                predicates.push(format!("flag {comparison} other {test}"));
                predicates.push(format!("flag {test} {comparison} other"));
            }
        }
        predicates.extend(
            [
                "NOT flag = other",
                "NOT flag AND other",
                "NOT (flag OR other)",
                "flag = (NOT other)",
                "NOT first BETWEEN second AND third",
                "NOT first IN (second, third)",
                "NOT prefix LIKE suffix",
                "NOT flag IS NULL",
            ]
            .into_iter()
            .map(str::to_owned),
        );

        let mut differences = Vec::new();
        with_database(|postgres| {
            for predicate in predicates {
                let sql = format!(
                "CREATE ROLE member;
                 CREATE TABLE precedence_rows (
                     id INT PRIMARY KEY, first INT, second INT, third INT,
                     prefix TEXT, suffix TEXT, flag BOOLEAN, other BOOLEAN, last BOOLEAN
                 );
                 GRANT SELECT, INSERT ON precedence_rows TO member;
                 INSERT INTO precedence_rows VALUES
                     (1, 5, 2, 3, '1', '5', true, false, true),
                     (2, 7, 3, 2, '2', '0', false, true, false),
                     (3, 0, 2, 1, '0', '%', NULL, false, true);
                 ALTER TABLE precedence_rows ENABLE ROW LEVEL SECURITY;
                 CREATE POLICY seed ON precedence_rows FOR INSERT TO member WITH CHECK (true);
                 CREATE POLICY visible ON precedence_rows FOR SELECT TO member USING ({predicate});"
            );
                postgres.batch_execute("BEGIN").expect("transaction");
                postgres.batch_execute(&sql).expect(&predicate);
                postgres.batch_execute("SET ROLE member").expect("acting role");
                let expected = precedence_rows::table
                    .select(precedence_rows::id)
                    .order(precedence_rows::id.asc())
                    .load::<i32>(postgres)
                    .expect("PostgreSQL visible rows");
                postgres.batch_execute("ROLLBACK").expect("reset database");
                let mut connection = crate::helpers::apply_translated_ddl(&sql, &notes_options());
                let actual = precedence_rows::table
                    .select(precedence_rows::id)
                    .order(precedence_rows::id.asc())
                    .load::<i32>(&mut connection)
                    .expect("SQLite visible rows");
                if actual != expected {
                    differences.push((predicate, expected, actual));
                }
            }
        });
        assert!(differences.is_empty(), "{differences:#?}");
    }

    #[test]
    fn a_setting_policy_translates_alike_over_both_catalogs() {
        let options = notes_options()
            .with_deployment(deployment(["member"], [caller("app.user_id", "integer")]))
            .with_session_variable(SessionVariableMapping::new("app.user_id", "current_app_user"));
        assert_eq!(
            on_server(SETTING_POLICY, |server| server.translate_to_sql(&options))
                .expect("server policy"),
            local(SETTING_POLICY).translate_to_sql(&options).expect("parsed policy")
        );
    }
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
fn array_type_refusals_agree_over_both_catalogs() {
    for (element, canonical) in [
        ("VARCHAR(3)", "CHARACTER VARYING(3)"),
        ("CHARACTER VARYING(3)", "CHARACTER VARYING(3)"),
        ("FLOAT8", "DOUBLE PRECISION"),
        ("DOUBLE PRECISION", "DOUBLE PRECISION"),
        ("BOOL", "BOOLEAN"),
        ("BOOLEAN", "BOOLEAN"),
        ("TIMESTAMPTZ(3)", "TIMESTAMP(3) WITH TIME ZONE"),
        ("TIMESTAMP(3) WITH TIME ZONE", "TIMESTAMP(3) WITH TIME ZONE"),
        ("INT", "INTEGER"),
        ("INTEGER", "INTEGER"),
        ("INT4", "INTEGER"),
        ("SMALLINT", "SMALLINT"),
        ("INT2", "SMALLINT"),
        ("BIGINT", "BIGINT"),
        ("INT8", "BIGINT"),
        ("INT[3]", "INTEGER"),
        ("NUMERIC(10,0)", "NUMERIC(10,0)"),
        ("DECIMAL(10,0)", "NUMERIC(10,0)"),
    ] {
        let sql = format!("CREATE TABLE arrays (elements {element}[]);");
        let served =
            on_server_to_sql(&sql).expect_err("an array representation is required").to_string();
        let parsed = local(&sql)
            .translate_to_sql(&Pg2SqliteOptions::default())
            .expect_err("an array representation is required")
            .to_string();
        assert_eq!(served, parsed, "{element}");
        assert!(parsed.contains(&format!("The array type {canonical}[] needs")), "{parsed}");
    }
}

#[test]
fn parameter_types_agree_over_both_catalogs() {
    let sql = "CREATE TABLE numbers (
        value INT, integer_alias INTEGER, regular_alias INT4,
        small_value SMALLINT, small_alias INT2, big_value BIGINT, big_alias INT8,
        amount NUMERIC(10,2), amount_alias DECIMAL(10,2),
        label VARCHAR(3), label_alias CHARACTER VARYING(3),
        measurement FLOAT8, measurement_alias DOUBLE PRECISION,
        enabled BOOL, enabled_alias BOOLEAN,
        moment TIMESTAMPTZ(3), moment_alias TIMESTAMP(3) WITH TIME ZONE
    );";
    let query = "INSERT INTO numbers VALUES (
        ?1, ?1, ?1, ?2, ?2, ?3, ?3, ?4, ?4, ?5, ?5, ?6, ?6, ?7, ?7, ?8, ?8
    );";
    let options = Pg2SqliteOptions::default();
    let batch = local(sql);
    let parsed = batch.build_schema().expect("the schema builds");
    let served = with_database(|connection| {
        connection.batch_execute(sql).expect("the server runs the batch");
        let database =
            diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>("current_database()"))
                .get_result::<String>(connection)
                .expect("the database name reads");
        connection
            .build_transaction()
            .repeatable_read()
            .read_only()
            .run(|connection| {
                PgDieselDatabase::try_from(
                    PgDieselDatabaseBuilder::default()
                        .connection(connection)
                        .catalog(&database)
                        .schemas(["public"]),
                )
            })
            .expect("the catalog reads")
    });
    let parsed = batch.reverse_sql(query, &parsed, &options).expect("the parsed catalog reverses");
    assert_eq!(
        batch.reverse_sql(query, &served, &options).expect("the server catalog reverses"),
        parsed
    );
    let types: Vec<_> =
        parsed[0].parameters.values().map(|parameter| parameter.data_type.to_string()).collect();
    assert_eq!(
        types,
        [
            "INTEGER",
            "SMALLINT",
            "BIGINT",
            "NUMERIC(10,2)",
            "CHARACTER VARYING(3)",
            "DOUBLE PRECISION",
            "BOOLEAN",
            "TIMESTAMP(3) WITH TIME ZONE",
        ]
    );
}

#[test]
fn a_table_on_the_search_path_is_named_bare_in_view_refusals() {
    view_refusal_name_on_path("archive, public", "items", false, "");
}

#[test]
fn a_table_on_the_search_path_is_named_alike_over_both_catalogs() {
    view_refusal_name_on_path("archive, public", "items", true, "");
}

#[test]
fn a_table_off_the_search_path_is_named_qualified_in_view_refusals() {
    view_refusal_name_on_path("public", "archive.items", true, "");
}

#[test]
fn a_written_view_without_a_key_is_named_as_postgres_names_it() {
    let sql = "CREATE ROLE member;
        CREATE ROLE mover;
        CREATE VIEW source AS SELECT 1 AS id UNION ALL SELECT 2;
        CREATE FUNCTION accept_update() RETURNS trigger LANGUAGE plpgsql
            AS $$ BEGIN RETURN NEW; END $$;
        CREATE TRIGGER accept_update INSTEAD OF UPDATE ON source
            FOR EACH ROW EXECUTE FUNCTION accept_update();
        GRANT SELECT ON source TO member;
        GRANT SELECT, UPDATE ON source TO mover;
        CREATE VIEW forwarded AS SELECT id FROM source;
        ALTER VIEW forwarded OWNER TO mover;
        GRANT SELECT, UPDATE ON forwarded TO member;";
    let schema =
        sql_traits::prelude::ParserDB::parse(&sqlparser::dialect::PostgreSqlDialect {}, sql)
            .expect("the catalog parses");
    let batch = local("CREATE VIEW forwarded AS SELECT id FROM source;");
    let statement = batch.source_statements().next().expect("the view exists");
    let translated =
        statement.statement().translate(&schema, &notes_options()).expect("the view translates");
    let printed = with_database(|connection| {
        connection.batch_execute(sql).expect("the server creates the views");
        diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>("'source'::regclass::text"))
            .get_result::<String>(connection)
            .expect("PostgreSQL prints the view name")
    });
    let diagnostic = format!("primary key of {printed} through");
    assert!(
        translated.iter().any(|statement| statement.to_string().contains(&diagnostic)),
        "{translated:?}"
    );
}

#[test]
fn a_table_shadowed_by_a_view_is_named_as_postgres_names_it() {
    view_refusal_name_on_path(
        "public, archive",
        "archive.items",
        true,
        "CREATE VIEW public.items AS SELECT 1 AS id;",
    );
}

#[test]
fn a_table_shadowed_by_a_materialized_view_is_named_as_postgres_names_it() {
    view_refusal_name_on_path(
        "public, archive",
        "archive.items",
        true,
        "CREATE MATERIALIZED VIEW public.items AS SELECT 1 AS id;",
    );
}

#[test]
fn a_table_shadowed_by_a_sequence_is_named_as_postgres_names_it() {
    view_refusal_name_on_path(
        "public, archive",
        "archive.items",
        true,
        "CREATE SEQUENCE public.items;",
    );
}

/// Checks the visible table name and optionally compares the server catalog.
fn view_refusal_name_on_path(path: &str, expected: &str, compare_server: bool, shadow: &str) {
    let sql = "CREATE ROLE member;
         CREATE ROLE mover;
         CREATE SCHEMA archive;
         GRANT USAGE ON SCHEMA archive TO member, mover;
         CREATE TABLE archive.items (id INT PRIMARY KEY);
         GRANT SELECT ON archive.items TO member;
         GRANT SELECT, UPDATE ON archive.items TO mover;
         CREATE VIEW public.doubled_ids AS SELECT id * 2 AS doubled FROM archive.items;
         ALTER VIEW public.doubled_ids OWNER TO mover;
         GRANT SELECT, UPDATE ON public.doubled_ids TO member;";
    let options = notes_options();
    let schema = sql_traits::prelude::ParserDB::parse(
        &sqlparser::dialect::PostgreSqlDialect {},
        &format!("{sql} {shadow} SET search_path TO {path};"),
    )
    .expect("the catalog parses");
    let batch = local(sql);
    let view = batch
        .source_statements()
        .find(|source| matches!(source.statement(), sqlparser::ast::Statement::CreateView(_)))
        .expect("the batch creates a view");
    let local_statements: Vec<String> = view
        .statement()
        .translate(&schema, &options)
        .expect("the local view translates")
        .iter()
        .map(ToString::to_string)
        .collect();
    let diagnostic = format!("primary key of {expected} through");
    assert!(
        local_statements.iter().any(|statement| statement.contains(&diagnostic)),
        "{local_statements:?}"
    );
    if !compare_server {
        return;
    }
    let server_statements = with_database(|connection| {
        connection.batch_execute(&format!("{sql} {shadow}")).expect("the server runs the batch");
        connection
            .batch_execute(&format!("SET search_path TO {path};"))
            .expect("the session path is set");
        let printed = diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(
            "'archive.items'::regclass::text",
        ))
        .get_result::<String>(connection)
        .expect("PostgreSQL prints the relation name");
        assert_eq!(printed, expected);
        let database: String =
            diesel::select(current_database()).get_result(connection).expect("the database name");
        let catalog = pg_diesel::PgDieselDatabase::try_from(
            pg_diesel::database::PgDieselDatabaseBuilder::default()
                .connection(connection)
                .catalog(&database)
                .schemas(["public", "archive"]),
        )
        .expect("the catalog is read");
        view.statement()
            .translate(&catalog, &options)
            .expect("the server view translates")
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
    });
    assert_eq!(server_statements, local_statements);
}

const SHADOWED_VIEW_TABLE: &str = "CREATE ROLE member;
    CREATE ROLE mover;
    CREATE TABLE public.items (id INT PRIMARY KEY);
    GRANT SELECT ON public.items TO member;
    GRANT SELECT, UPDATE ON public.items TO mover;
    CREATE VIEW public.doubled_ids AS SELECT id * 2 AS doubled FROM public.items;
    ALTER VIEW public.doubled_ids OWNER TO mover;
    GRANT SELECT, UPDATE ON public.doubled_ids TO member;
    CREATE TEMP TABLE items (id INT PRIMARY KEY);";

#[test]
fn a_shadowed_permanent_table_is_named_qualified_in_view_refusals() {
    let script = local(SHADOWED_VIEW_TABLE)
        .translate_to_sql(&notes_options())
        .expect("the local batch translates");
    assert!(format!("{script:?}").contains("primary key of public.items through"), "{script:?}");
}

#[test]
fn a_shadowed_permanent_table_is_named_alike_over_both_catalogs() {
    let options = notes_options();
    assert_eq!(
        on_server_in_schemas(SHADOWED_VIEW_TABLE, &["public", "pg_temp"], |server| {
            server.translate_to_sql(&options)
        })
        .expect("the server batch translates"),
        local(SHADOWED_VIEW_TABLE).translate_to_sql(&options).expect("the local batch translates")
    );
}

#[test]
fn a_helper_hidden_by_overloads_is_named_as_postgres_names_it() {
    let sql = "CREATE ROLE member;
        CREATE SCHEMA archive;
        GRANT USAGE ON SCHEMA archive TO member;
        CREATE FUNCTION archive.abs() RETURNS TEXT LANGUAGE sql IMMUTABLE
            AS $$ SELECT current_setting('application_name') $$;";
    let options = notes_options();
    let schema =
        sql_traits::prelude::ParserDB::parse(&sqlparser::dialect::PostgreSqlDialect {}, sql)
            .expect("the catalog parses");
    let batch = local("SELECT archive.abs();");
    let statement = batch.source_statements().next().expect("the call exists");
    let local_error =
        statement.statement().translate(&schema, &options).expect_err("the helper is refused");
    let (printed, server_error) = with_database(|connection| {
        connection.batch_execute(sql).expect("the server creates the helpers");
        let printed = diesel::select(diesel::dsl::sql::<diesel::sql_types::Text>(
            "'archive.abs()'::regprocedure::oid::regproc::text",
        ))
        .get_result::<String>(connection)
        .expect("PostgreSQL prints the function name");
        let database: String =
            diesel::select(current_database()).get_result(connection).expect("the database name");
        let catalog = pg_diesel::PgDieselDatabase::try_from(
            pg_diesel::database::PgDieselDatabaseBuilder::default()
                .connection(connection)
                .catalog(&database)
                .schemas(["public", "archive"]),
        )
        .expect("the catalog is read");
        let error =
            statement.statement().translate(&catalog, &options).expect_err("the helper is refused");
        (printed, error)
    });
    assert_eq!(printed, "archive.abs");
    assert!(local_error.to_string().contains(&format!("{printed}() cannot")), "{local_error}");
    assert!(local_error.to_string().contains("is IMMUTABLE"), "{local_error}");
    assert_eq!(server_error.to_string(), local_error.to_string());
}

#[test]
fn a_helper_argument_with_ties_is_refused_alike_over_both_catalogs() {
    let sql = "CREATE TABLE items (id INT PRIMARY KEY);
        CREATE FUNCTION lookup_id(wanted INT) RETURNS INT LANGUAGE sql STABLE
            AS $$ SELECT id FROM items WHERE id = wanted $$;
        SELECT lookup_id(id + (SELECT 1 ORDER BY 1 FETCH FIRST 1 ROW WITH TIES)) FROM items;";
    let options = Pg2SqliteOptions::default();
    let local_error = local(sql).translate_to_sql(&options).expect_err("the argument is refused");
    let server_error = on_server(sql, |server| server.translate_to_sql(&options))
        .expect_err("the argument is refused");
    assert!(local_error.to_string().contains("WITH TIES"), "{local_error}");
    assert_eq!(server_error.to_string(), local_error.to_string());
}

#[test]
fn a_role_setting_helper_is_refused_alike_over_both_catalogs() {
    let sql = "CREATE ROLE member;
               CREATE FUNCTION pinned() RETURNS TEXT LANGUAGE sql STABLE SET role = 'member'
                 AS $$ SELECT current_setting('role') $$;
               SELECT pinned();";
    let options = notes_options();
    let local_error = local(sql).translate_to_sql(&options).expect_err("the helper is refused");
    let server_error = on_server(sql, |server| server.translate_to_sql(&options))
        .expect_err("the helper is refused");
    assert!(local_error.to_string().contains("sets role"), "{local_error}");
    assert_eq!(server_error.to_string(), local_error.to_string());
}

#[test]
fn a_view_missing_its_table_key_translates_alike_over_both_catalogs() {
    let sql = "CREATE ROLE member;
               CREATE ROLE mover;
               CREATE TABLE items (id INT PRIMARY KEY);
               GRANT SELECT ON items TO member;
               GRANT SELECT, UPDATE ON items TO mover;
               CREATE VIEW doubled_ids AS SELECT id * 2 AS doubled FROM items;
               ALTER VIEW doubled_ids OWNER TO mover;
               GRANT SELECT, UPDATE ON doubled_ids TO member;";
    let options = notes_options();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options))
            .expect("the server batch translates"),
        local(sql).translate_to_sql(&options).expect("the local batch translates")
    );
}

#[test]
fn a_checked_view_missing_its_table_key_translates_alike_over_both_catalogs() {
    let sql = "CREATE ROLE member;
               CREATE ROLE mover;
               CREATE TABLE counters (id INT PRIMARY KEY, parent_id INT);
               GRANT SELECT ON counters TO member;
               GRANT SELECT, INSERT ON counters TO mover;
               CREATE VIEW counter_parents WITH (check_option = cascaded) AS
                 SELECT parent_id FROM counters WHERE parent_id > 0;
               ALTER VIEW counter_parents OWNER TO mover;
               GRANT SELECT, INSERT ON counter_parents TO member;";
    let options = notes_options();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options))
            .expect("the server batch translates"),
        local(sql).translate_to_sql(&options).expect("the local batch translates")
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
fn server_refusals_expose_location_diagnostics_and_optional_fields() {
    for (name, source, detail, hint, diagnostic) in [
        (
            "invalid integer",
            "CREATE TABLE t (id INT);\nINSERT INTO t VALUES ('x');",
            Some(None),
            Some(None),
            Some((
                sqlstate::pg::INVALID_TEXT_REPRESENTATION,
                r#"invalid input syntax for type integer: "x""#,
                "INSERT INTO t VALUES ('x')",
                25,
                r#"PostgreSQL refuses the statement at byte 25, `INSERT INTO t VALUES ('x')`, with 22P02: invalid input syntax for type integer: "x""#,
            )),
        ),
        (
            "foreign key",
            "CREATE TABLE p (id INT PRIMARY KEY);
         CREATE TABLE c (p INT REFERENCES p);
         INSERT INTO c VALUES (1);",
            Some(Some(r#"Key (p)=(1) is not present in table "p"."#)),
            None,
            None,
        ),
        (
            "unknown function",
            "CREATE TABLE t (id INT);
         CREATE INDEX ON t (abs(id, id));",
            None,
            Some(Some(
                "No function matches the given name and argument types. You might need to add explicit type casts.",
            )),
            None,
        ),
    ] {
        let refusal = refusal(source);
        if let Some(expected) = detail {
            assert_eq!(refusal.detail(), expected, "{name}");
        }
        if let Some(expected) = hint {
            assert_eq!(refusal.hint(), expected, "{name}");
        }
        if let Some((sqlstate, message, statement, offset, rendered)) = diagnostic {
            assert_eq!(refusal.sqlstate(), sqlstate, "{name}");
            assert_eq!(refusal.message(), message, "{name}");
            assert_eq!(refusal.statement(), statement, "{name}");
            assert_eq!(refusal.offset(), offset, "{name}");
            assert_eq!(refusal.to_string(), rendered, "{name}");
            let error = Error::ServerRefusal(Box::new(refusal));
            let postgres =
                error.postgres_error().unwrap_or_else(|| panic!("{name} has no SQLSTATE"));
            assert_eq!(postgres.sqlstate(), sqlstate, "{name}");
        }
    }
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

mod column_unique_nulls {
    use super::{Pg2SqliteOptions, SimpleConnection, local, on_server, with_database};

    /// The rows written one by one into `t (id, body)`.
    const WRITES: [&str; 4] = [
        "INSERT INTO t VALUES (1, NULL);",
        "INSERT INTO t VALUES (2, NULL);",
        "INSERT INTO t VALUES (3, 'calm');",
        "INSERT INTO t VALUES (4, 'busy');",
    ];

    /// Asserts that the replica of `body` accepts and refuses each of
    /// [`WRITES`] as PostgreSQL does, over both catalogs.
    fn assert_writes_like_postgres(body: &str) {
        let sql = format!("CREATE TABLE t (id INT PRIMARY KEY, body TEXT {body});");
        let expected: Vec<bool> = with_database(|connection| {
            connection.batch_execute(&sql).expect("PostgreSQL accepts the table");
            WRITES.iter().map(|write| connection.batch_execute(write).is_ok()).collect()
        });
        let options = Pg2SqliteOptions::default();
        for (catalog, script) in [
            ("the parsed catalog", local(&sql).translate_to_sql(&options)),
            ("the server catalog", on_server(&sql, |server| server.translate_to_sql(&options))),
        ] {
            let script = script.unwrap_or_else(|error| panic!("{catalog} refuses: {error:?}"));
            let mut replica = crate::helpers::applied_script(&script, None);
            let accepted: Vec<bool> = WRITES
                .iter()
                .map(|write| crate::helpers::raw_query::execute(&mut replica, write, []).is_ok())
                .collect();
            assert_eq!(accepted, expected, "{catalog}: {script:?}");
        }
    }

    #[test]
    fn an_unnamed_column_key_refuses_a_second_null() {
        assert_writes_like_postgres("UNIQUE NULLS NOT DISTINCT");
    }

    #[test]
    fn a_named_column_key_refuses_a_second_null() {
        assert_writes_like_postgres("CONSTRAINT body_once UNIQUE NULLS NOT DISTINCT");
    }

    #[test]
    fn a_nulls_distinct_column_key_admits_a_second_null() {
        assert_writes_like_postgres("UNIQUE NULLS DISTINCT");
    }
}

mod if_not_exists_under_search_path {
    use super::{
        Error, Pg2SqliteOptions, Script, SimpleConnection, local, on_server_in_schemas,
        with_database,
    };

    /// The relations PostgreSQL holds in `app`.
    fn app_relations(connection: &mut diesel::PgConnection) -> Vec<String> {
        #[derive(diesel::QueryableByName)]
        struct Relation {
            #[diesel(sql_type = diesel::sql_types::Text)]
            name: String,
        }
        diesel::RunQueryDsl::load::<Relation>(
            diesel::sql_query(
                "SELECT relname::text AS name FROM pg_class WHERE relnamespace = \
                 'app'::regnamespace ORDER BY 1",
            ),
            connection,
        )
        .expect("the relations read")
        .into_iter()
        .map(|relation| relation.name)
        .collect()
    }

    /// Asserts that `translated` skips the table exactly when PostgreSQL does,
    /// a created table being either emitted or refused for taking a name
    /// SQLite already holds.
    fn assert_skipped(
        catalog: &str,
        translated: Result<Script<String>, Error>,
        without_table: &Script<String>,
        created: bool,
    ) {
        match translated {
            Ok(script) => assert_eq!(&script != without_table, created, "{catalog}: {script:?}"),
            Err(Error::EmittedNameCollision { .. }) if created => {}
            Err(error) => panic!("{catalog} refuses the batch: {error:?}"),
        }
    }

    /// Asserts that both catalogs skip `CREATE TABLE IF NOT EXISTS t` under
    /// `SET search_path = app` after `existing` exactly when PostgreSQL does.
    fn assert_matches_postgres(existing: &str) {
        let prefix = format!("CREATE SCHEMA app; {existing} SET search_path = app;");
        let batch = format!("{prefix} CREATE TABLE IF NOT EXISTS t (id INT);");
        let created = with_database(|connection| {
            connection.batch_execute(&prefix).expect("PostgreSQL runs the prefix");
            let before = app_relations(connection);
            connection
                .batch_execute("CREATE TABLE IF NOT EXISTS t (id INT);")
                .expect("PostgreSQL runs the table");
            before != app_relations(connection)
        });
        let options = Pg2SqliteOptions::default();
        let parsed = |sql: &str| local(sql).translate_to_sql(&options);
        let server = |sql: &str| {
            on_server_in_schemas(sql, &["public", "app"], |server| {
                server.translate_to_sql(&options)
            })
        };
        assert_skipped(
            "the parsed catalog",
            parsed(&batch),
            &parsed(&prefix).expect("the parsed catalog translates the prefix"),
            created,
        );
        assert_skipped(
            "the server catalog",
            server(&batch),
            &server(&prefix).expect("the server catalog translates the prefix"),
            created,
        );
    }

    #[test]
    fn a_table_in_the_path_schema_skips_it() {
        assert_matches_postgres("CREATE TABLE app.t (id INT);");
    }

    #[test]
    fn a_table_outside_the_path_schema_lets_it_be_created() {
        assert_matches_postgres("CREATE TABLE t (id INT);");
    }

    #[test]
    fn an_index_in_the_path_schema_skips_it() {
        assert_matches_postgres(
            "CREATE TABLE app.notes (id INT, body TEXT); CREATE INDEX t ON app.notes (body);",
        );
    }

    #[test]
    fn an_index_outside_the_path_schema_lets_it_be_created() {
        assert_matches_postgres(
            "CREATE TABLE notes (id INT, body TEXT); CREATE INDEX t ON notes (body);",
        );
    }

    #[test]
    fn a_key_index_in_the_path_schema_skips_it() {
        assert_matches_postgres("CREATE TABLE app.notes (id INT CONSTRAINT t PRIMARY KEY);");
    }

    #[test]
    fn a_key_index_outside_the_path_schema_lets_it_be_created() {
        assert_matches_postgres("CREATE TABLE notes (id INT CONSTRAINT t PRIMARY KEY);");
    }

    #[test]
    fn a_composite_type_in_the_path_schema_skips_it() {
        assert_matches_postgres("CREATE TYPE app.t AS (id INT);");
    }

    #[test]
    fn a_composite_type_outside_the_path_schema_lets_it_be_created() {
        assert_matches_postgres("CREATE TYPE t AS (id INT);");
    }
}

mod search_path_placement {
    use super::{Pg2SqliteOptions, SimpleConnection, local, on_server_in_schemas, with_database};

    /// Asserts that a batch PostgreSQL runs, creating objects under
    /// `SET search_path = app` and reaching them qualified with `app`,
    /// translates over both catalogs into a script SQLite applies.
    fn assert_translates_like_postgres(body: &str) {
        let batch = format!("CREATE SCHEMA app; {body}");
        with_database(|connection| {
            connection.batch_execute(&batch).expect("PostgreSQL runs the batch");
        });
        let options = Pg2SqliteOptions::default();
        for (catalog, script) in [
            ("the parsed catalog", local(&batch).translate_to_sql(&options)),
            (
                "the server catalog",
                on_server_in_schemas(&batch, &["public", "app"], |server| {
                    server.translate_to_sql(&options)
                }),
            ),
        ] {
            let script = script.unwrap_or_else(|error| panic!("{catalog} refuses: {error:?}"));
            crate::helpers::applied_script(&script, None);
        }
    }

    #[test]
    fn a_table_lands_in_the_path_schema() {
        assert_translates_like_postgres(
            "SET search_path = app; CREATE TABLE t (id INT); INSERT INTO app.t VALUES (1);",
        );
    }

    #[test]
    fn a_table_keeps_the_path_in_force_where_it_was_declared() {
        assert_translates_like_postgres(
            "SET search_path = app; CREATE TABLE t (id INT PRIMARY KEY, body TEXT CHECK \
             (length(body) < 10), UNIQUE NULLS NOT DISTINCT (body)); SET search_path = public; \
             INSERT INTO app.t VALUES (1, 'short');",
        );
    }
}

/// A literal argument PostgreSQL stores cast to `text` is read bare beside an
/// argument it converts through a cast function, the `DATE` it passes to
/// `to_char(timestamp with time zone, text)`.
#[test]
fn a_literal_argument_beside_a_converted_one_translates_alike() {
    let sql = "CREATE TABLE events (id INT PRIMARY KEY, created_on DATE,
                 CHECK (to_char(created_on, 'YYYY') <> '1999'));";
    let options = Pg2SqliteOptions::default();
    assert_eq!(
        on_server(sql, |server| server.translate_to_sql(&options)).expect("server translation"),
        local(sql).translate_to_sql(&options).expect("local translation")
    );
}

/// A comparison whose operand is `NOT IN`, `IN`, `LIKE` or `BETWEEN` keeps
/// its grouping, which SQLite reads left to right at the comparison's
/// precedence where PostgreSQL binds the operand first.
#[test]
fn a_comparison_with_a_membership_or_pattern_operand_keeps_its_grouping() {
    use diesel::{Connection, sqlite::SqliteConnection};

    let views = [
        ("not_in_select", "ok = (code NOT IN (SELECT 1))"),
        ("in_list", "ok = (code IN (1, 3))"),
        ("pattern", "ok = (label LIKE 'a%')"),
        ("ranged", "ok = (code BETWEEN 2 AND 3)"),
        ("grouped_left", "(ok = (code = 2)) NOT IN (SELECT false)"),
    ];
    let schema = views.iter().fold(
        "CREATE TABLE flags (id INT PRIMARY KEY, ok BOOLEAN NOT NULL, code INT NOT NULL,
           label TEXT NOT NULL);"
            .to_owned(),
        |schema, (name, condition)| {
            format!("{schema}\nCREATE VIEW {name} AS SELECT id FROM flags WHERE {condition};")
        },
    );
    let rows =
        "INSERT INTO flags VALUES (1, true, 2, 'ab'), (2, false, 2, 'ba'), (3, false, 1, 'ab'),
                (4, true, 1, 'ba'), (5, true, 3, 'a'), (6, false, 3, 'b');";
    let read = |name: &str| format!("SELECT id FROM {name} ORDER BY id");
    let on_postgres: Vec<Vec<i32>> = with_database(|connection| {
        connection.batch_execute(&schema).expect("PostgreSQL runs the schema");
        connection.batch_execute(rows).expect("PostgreSQL inserts");
        views
            .iter()
            .map(|(name, _)| {
                #[derive(diesel::QueryableByName)]
                struct Kept {
                    #[diesel(sql_type = diesel::sql_types::Integer)]
                    id: i32,
                }
                diesel::sql_query(read(name))
                    .load::<Kept>(connection)
                    .expect("PostgreSQL reads the view")
                    .into_iter()
                    .map(|kept| kept.id)
                    .collect()
            })
            .collect()
    });
    let script = crate::helpers::catalogs::BothCatalogs::default()
        .sql(&schema)
        .expect("the schema parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("both catalogs translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        connection.batch_execute(statement).expect("SQLite runs the script");
    }
    connection.batch_execute(rows).expect("SQLite inserts");
    for ((name, condition), expected) in views.iter().zip(on_postgres) {
        let kept: Vec<i32> = crate::helpers::raw_query::query(&mut connection, &read(name), [])
            .expect("SQLite reads the view")
            .iter()
            .map(|row| row.get::<i32>(0))
            .collect();
        assert_eq!(kept, expected, "{condition}");
    }
}

/// A `CHECK` comparing with an `IN` list, a `LIKE` or a `BETWEEN` operand
/// accepts the rows PostgreSQL accepts, the operand bound first.
#[test]
fn a_check_comparing_with_a_membership_or_pattern_operand_keeps_its_grouping() {
    use diesel::{Connection, sqlite::SqliteConnection};

    let schema = "CREATE TABLE flags (id INT PRIMARY KEY, ok BOOLEAN NOT NULL, code INT NOT NULL,
                    label TEXT NOT NULL,
                    CHECK (ok = (code IN (1, 3)) OR id > 100),
                    CHECK (ok = (label LIKE 'a%') OR id BETWEEN 100 AND 200),
                    CHECK (ok = (code BETWEEN 2 AND 3) OR id > 200));";
    let rows = [
        "(1, true, 3, 'ab')",
        "(2, false, 2, 'ba')",
        "(3, true, 1, 'ab')",
        "(101, true, 2, 'ab')",
        "(102, false, 1, 'ba')",
        "(201, true, 1, 'ab')",
        "(202, false, 3, 'ba')",
        "(301, true, 2, 'ba')",
        "(302, false, 4, 'ab')",
    ];
    let on_postgres: Vec<bool> = with_database(|connection| {
        connection.batch_execute(schema).expect("PostgreSQL runs the schema");
        rows.iter()
            .map(|row| connection.batch_execute(&format!("INSERT INTO flags VALUES {row}")).is_ok())
            .collect()
    });
    assert!(on_postgres.contains(&true) && on_postgres.contains(&false), "{on_postgres:?}");
    let script = crate::helpers::catalogs::BothCatalogs::default()
        .sql(schema)
        .expect("the schema parses")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect("both catalogs translate");
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        connection.batch_execute(statement).expect("SQLite runs the script");
    }
    let on_sqlite: Vec<bool> = rows
        .iter()
        .map(|row| connection.batch_execute(&format!("INSERT INTO flags VALUES {row}")).is_ok())
        .collect();
    assert_eq!(on_sqlite, on_postgres);
}
