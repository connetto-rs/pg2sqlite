//! Parity for a permanent table and a temporary table sharing its name, each
//! with its own grants, on a replica serving the role the grants name.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, Placement, postgres_error};
use postgres_harness::{apply, fresh_database};

use super::harness::execute_ddl;
use crate::{
    helpers,
    helpers::{
        acting::{act_as, authorize, denial},
        catalogs::BothCatalogs,
        deployment::deployment,
        postgres as postgres_harness,
    },
};

diesel::table! {
    seen (step, id) {
        step -> Integer,
        id -> Integer,
        value -> Nullable<Text>,
    }
}

const DENIED: Option<&str> = Some("permission denied");

/// What each case declares besides its permanent `items`. `seen` holds what
/// the role reads of either table.
const TEMPORARY: &str = "
    CREATE TABLE seen (step INT, id INT, value TEXT, PRIMARY KEY (step, id));
    GRANT ALL ON seen TO app;
    CREATE TEMP TABLE items (id INTEGER PRIMARY KEY, body TEXT);
    GRANT SELECT ON pg_temp.items TO app;";

const PERMANENT: &str = "
    CREATE TABLE public.items (id INTEGER PRIMARY KEY, title TEXT);
    GRANT SELECT ON public.items TO app;";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment(["app"], []))
        .with_runtime_role_function("acting_role")
}

/// Holds PostgreSQL and the replica of `permanent`, [`TEMPORARY`] and `rest`,
/// both acting as `app`, to the refusal each of `statements` names, or to none,
/// and to the same rows of `seen` after.
fn agree(permanent: &str, rest: &str, statements: &[(&str, Option<&str>)]) {
    let batch = format!("{permanent}{TEMPORARY}{rest}");
    let mut postgres = fresh_database();
    apply(postgres.connection(), &batch).expect("PostgreSQL takes the batch");
    apply(postgres.connection(), "SET ROLE app").expect("act as app");

    let batch = format!("CREATE ROLE app;{batch}");
    let translated = BothCatalogs::default().sql(&batch).expect("parse").translate(&options());
    act_as("app");
    let mut sqlite = helpers::establish_connection();
    execute_ddl(&mut sqlite, &translated.expect("translate").into_vec());
    let authorizer = authorize(&mut sqlite, "app");
    let schema = Pg2Sqlite::default().sql(&batch).expect("parse").build_schema().expect("schema");

    for (statement, refusal) in statements {
        let server = apply(postgres.connection(), statement).err().map(|error| error.to_string());
        let translated = Pg2Sqlite::default()
            .sql(statement)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &options());
        let replica = match translated {
            Err(error) => Some(error.to_string()),
            Ok(translated) => {
                let translated = translated.into_vec().join(";\n");
                sqlite.batch_execute(&translated).err().map(|error| {
                    let message = denial(&authorizer, &error).unwrap_or_else(|| error.to_string());
                    postgres_error(&message)
                        .map_or(message.clone(), |error| error.message().to_owned())
                })
            }
        };
        for (engine, answer) in [("PostgreSQL", server), ("the replica", replica)] {
            match (refusal, &answer) {
                (None, None) => {}
                (Some(refusal), Some(answer)) if answer.contains(refusal) => {}
                _ => panic!("{engine} answers {answer:?} to {statement}, not {refusal:?}"),
            }
        }
    }
    let rows = seen::table.order((seen::step, seen::id));
    let held: Vec<(i32, i32, Option<String>)> = rows.load(&mut sqlite).expect("read the replica");
    assert_eq!(held, rows.load(postgres.connection()).expect("read PostgreSQL"), "{permanent}");
    assert!(!held.is_empty(), "the role read nothing");
}

#[test]
fn each_table_refuses_the_writes_its_own_grants_leave_out() {
    agree(
        &format!("{PERMANENT} GRANT INSERT ON public.items TO app;"),
        "GRANT INSERT ON pg_temp.items TO app;",
        &[
            ("INSERT INTO public.items VALUES (1, 'permanent')", None),
            ("INSERT INTO items VALUES (7, 'temporary')", None),
            ("UPDATE public.items SET title = 'a'", DENIED),
            ("DELETE FROM public.items", DENIED),
            ("UPDATE items SET body = 'a'", DENIED),
            ("DELETE FROM items", DENIED),
            ("INSERT INTO seen SELECT 1, id, title FROM public.items", None),
            ("INSERT INTO seen SELECT 2, id, body FROM items", None),
        ],
    );
    agree(
        PERMANENT,
        "",
        &[
            ("INSERT INTO public.items VALUES (1, 'permanent')", DENIED),
            ("INSERT INTO items VALUES (7, 'temporary')", DENIED),
            ("INSERT INTO seen VALUES (1, 1, 'done')", None),
        ],
    );
}

#[test]
fn a_temporary_table_shadows_a_table_under_row_level_security() {
    agree(
        "CREATE TABLE public.items (id INTEGER PRIMARY KEY, title TEXT, note TEXT);
         CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.note := 'noted'; RETURN NEW; END $$;
         CREATE TRIGGER noted BEFORE INSERT ON public.items
             FOR EACH ROW EXECUTE FUNCTION noted();
         GRANT SELECT, INSERT, UPDATE, DELETE ON public.items TO app;
         ALTER TABLE public.items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY shown ON public.items USING (title <> 'hidden');
         CREATE VIEW public.titles WITH (security_invoker = true) AS
             SELECT id, title FROM public.items;
         GRANT SELECT ON public.titles TO app;",
        "GRANT INSERT ON pg_temp.items TO app;",
        &[
            ("INSERT INTO public.items (id, title) VALUES (1, 'a'), (2, 'b'), (3, 'c')", None),
            (
                "INSERT INTO public.items (id, title) VALUES (4, 'hidden')",
                Some("new row violates row-level security policy"),
            ),
            ("INSERT INTO items VALUES (7, 'temporary')", None),
            ("DELETE FROM items", DENIED),
            ("UPDATE public.items SET title = 'd' WHERE id = 2", None),
            ("DELETE FROM public.items WHERE id = 3", None),
            ("INSERT INTO seen SELECT 1, id, title FROM public.items", None),
            ("INSERT INTO seen SELECT 2, id, note FROM public.items", None),
            ("INSERT INTO seen SELECT 3, id, title FROM public.titles", None),
            ("INSERT INTO seen SELECT 4, id, body FROM items", None),
        ],
    );
}

#[test]
fn the_manifest_places_each_table_in_its_database() {
    let manifest = Pg2Sqlite::default()
        .sql(&format!("CREATE ROLE app;{PERMANENT}{TEMPORARY}"))
        .expect("parse")
        .translate_with_manifest(&options())
        .expect("translate")
        .1;
    let mut placements: Vec<Placement> = manifest
        .tables
        .iter()
        .filter(|table| table.logical == "items")
        .map(|table| table.physical_placement)
        .collect();
    placements.sort_by_key(|placement| *placement == Placement::Temp);
    assert_eq!(placements, [Placement::Main, Placement::Temp]);
}
