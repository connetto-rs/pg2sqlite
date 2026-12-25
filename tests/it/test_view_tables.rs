//! A view through which the acting role reaches a table it may not read with
//! the view owner's rights, held on the replica as a table of the view's
//! rows.
//!
//! The server delivers the rows the view shows the role, and the table
//! refuses the client's writes PostgreSQL refuses through the view. The
//! answers are PostgreSQL 18's for the same script and statements.

use diesel::{prelude::*, sql_types::Text};
use pg2sqlite::prelude::{ArrayRepresentation, Pg2SqliteOptions, WrapperKind, postgres_error};
use sqlstate::pg;

use crate::helpers::{
    self,
    acting::{ActingAs, authorize, denied},
    catalogs::BothCatalogs,
    deployment::deployment,
};

diesel::define_sql_function! {
    /// Whether the server is delivering rows past the generated guards.
    fn server_delivery() -> diesel::sql_types::Bool;
}

diesel::table! {
    /// `resources` through a view renaming the key and checking its rows.
    resource_moves (resource) {
        /// Primary key of the resource.
        resource -> Integer,
        /// The resource holding this one.
        parent_id -> Integer,
    }
}

diesel::table! {
    /// The table no acting role reads.
    resources (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Integer,
    }
}

diesel::table! {
    /// `resources` joined with `owners`.
    owned (resource, owner) {
        /// Primary key of the resource.
        resource -> Integer,
        /// Primary key of the owner.
        owner -> Integer,
        /// The owner's name.
        name -> Nullable<Text>,
    }
}

diesel::table! {
    /// `resources` counted per parent.
    children (parent_id) {
        /// The parent counted.
        parent_id -> Integer,
        /// How many resources it holds.
        members -> BigInt,
        /// The sum of their keys.
        total -> BigInt,
    }
}

/// The schema `app` reaches `resources` and `owners` through, owned by
/// `mover`, with `views` after it.
fn script(views: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE ROLE mover;
         CREATE TABLE resources (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL);
         CREATE TABLE owners (id INTEGER PRIMARY KEY, name TEXT);
         ALTER TABLE resources OWNER TO mover;
         ALTER TABLE owners OWNER TO mover;
         {views}"
    )
}

const MOVES: &str = "CREATE VIEW resource_moves WITH (check_option = cascaded) AS
       SELECT id AS resource, parent_id FROM resources WHERE parent_id > 0;
     ALTER VIEW resource_moves OWNER TO mover;
     GRANT SELECT, UPDATE (parent_id) ON resource_moves TO app;";

const OWNED: &str = "CREATE VIEW owned AS
       SELECT r.id AS resource, o.id AS owner, o.name
       FROM resources r JOIN owners o ON o.id = r.parent_id;
     ALTER VIEW owned OWNER TO mover;
     GRANT SELECT, INSERT, UPDATE, DELETE ON owned TO app;";

const CHILDREN: &str = "CREATE VIEW children AS
       SELECT parent_id, count(*) AS members, sum(id) AS total FROM resources GROUP BY parent_id;
     ALTER VIEW children OWNER TO mover;
     GRANT SELECT, INSERT ON children TO app;";

/// The options of `app`'s replica.
fn acting() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_delivery_function("server_delivery")
        .with_deployment(deployment(["app"], []))
        .acting_as("app")
        .with_array_representation(ArrayRepresentation::Json)
}

/// Applies `views` over the schema on `app`'s replica, then lands `seed`
/// past the guards, as the server delivers rows.
fn replica(views: &str, seed: impl FnOnce(&mut SqliteConnection)) -> SqliteConnection {
    let mut connection =
        helpers::apply_with_options(&script(views), &acting()).expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    seed(&mut connection);
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

/// `resource_moves` holding the rows the view shows `app`, `(1, 1)` and
/// `(3, 1)`.
fn moves_replica() -> SqliteConnection {
    replica(MOVES, |connection| {
        diesel::insert_into(resource_moves::table)
            .values(&[
                (resource_moves::resource.eq(1), resource_moves::parent_id.eq(1)),
                (resource_moves::resource.eq(3), resource_moves::parent_id.eq(1)),
            ])
            .execute(connection)
            .expect("deliver the moves");
    })
}

fn moves(connection: &mut SqliteConnection) -> Vec<(i32, i32)> {
    resource_moves::table.order(resource_moves::resource).load(connection).expect("the moves read")
}

/// The SQLSTATE PostgreSQL reports for the refusal `result` carries.
fn refusal(result: QueryResult<usize>) -> sqlstate::SqlState {
    match result {
        Err(diesel::result::Error::DatabaseError(_, information)) => {
            postgres_error(information.message())
                .unwrap_or_else(|| panic!("not a PostgreSQL refusal: {}", information.message()))
                .sqlstate()
        }
        other => panic!("expected a refusal, got {other:?}"),
    }
}

/// The refusal translating `views` over the schema for `app` answers.
fn refused(views: &str) -> String {
    BothCatalogs::default()
        .sql(&script(views))
        .expect("parse")
        .translate_to_sql(&acting())
        .expect_err("the translation is refused")
        .to_string()
}

#[derive(QueryableByName)]
struct Kind {
    #[diesel(sql_type = Text)]
    kind: String,
}

/// What `name` is on the replica, `None` when it holds nothing of the name.
fn kind(connection: &mut SqliteConnection, name: &str) -> Option<String> {
    diesel::sql_query("SELECT type AS kind FROM sqlite_master WHERE name = ?")
        .bind::<Text, _>(name)
        .get_result::<Kind>(connection)
        .optional()
        .expect("the catalog reads")
        .map(|kind| kind.kind)
}

#[derive(QueryableByName, Debug, PartialEq, Eq)]
struct Column {
    #[diesel(sql_type = Text)]
    name: String,
    #[diesel(sql_type = Text)]
    declared: String,
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pk: i32,
}

/// The columns of table `name` on the replica, with their declared types and
/// their positions in its primary key.
fn columns(connection: &mut SqliteConnection, name: &str) -> Vec<Column> {
    diesel::sql_query("SELECT name, type AS declared, pk FROM pragma_table_info(?) ORDER BY cid")
        .bind::<Text, _>(name)
        .load::<Column>(connection)
        .expect("the columns read")
}

/// Applies `views` over the schema on `app`'s replica, delivering nothing.
fn applied(views: &str) -> SqliteConnection {
    replica(views, |_| {})
}

#[test]
fn a_view_reaching_a_table_no_role_reads_holds_the_rows_the_server_delivers() {
    let mut connection = moves_replica();
    assert_eq!(moves(&mut connection), [(1, 1), (3, 1)]);
    assert_eq!(kind(&mut connection, "resource_moves").as_deref(), Some("table"));
    let resources = resources::table.count();
    assert_eq!(resources.get_result::<i64>(&mut connection).expect("the table reads"), 0);
    let authorizer = authorize(&mut connection, "app");
    assert_eq!(
        denied(&authorizer, resources.get_result::<i64>(&mut connection)),
        "permission denied for table resources"
    );
    assert_eq!(moves(&mut connection), [(1, 1), (3, 1)]);
}

#[test]
fn replicated_join_and_group_views_enforce_keys_and_refuse_writes() {
    type Scenario = (
        &'static str,
        &'static str,
        fn(&mut SqliteConnection, &str),
        fn(&mut SqliteConnection, &str),
    );
    let scenarios: &[Scenario] = &[
        (
            "a_join_view_is_keyed_by_every_joined_key_and_refuses_writes",
            OWNED,
            |connection, name| {
                diesel::insert_into(owned::table)
                    .values((owned::resource.eq(1), owned::owner.eq(1), owned::name.eq("a")))
                    .execute(connection)
                    .expect("deliver the row");
                let again = diesel::insert_into(owned::table)
                    .values((owned::resource.eq(1), owned::owner.eq(1), owned::name.eq("b")))
                    .execute(connection);
                assert!(again.is_err(), "{name} the key holds one row {again:?}");
                diesel::insert_into(owned::table)
                    .values((owned::resource.eq(3), owned::owner.eq(1), owned::name.eq("a")))
                    .execute(connection)
                    .expect("deliver a row of another resource");
            },
            |connection, name| {
                let inserted = diesel::insert_into(owned::table)
                    .values((owned::resource.eq(7), owned::owner.eq(1), owned::name.eq("x")))
                    .execute(&mut *connection);
                assert_eq!(refusal(inserted), pg::OBJECT_NOT_IN_PREREQUISITE_STATE, "{name}");
                let updated =
                    diesel::update(owned::table).set(owned::name.eq("y")).execute(&mut *connection);
                assert_eq!(refusal(updated), pg::OBJECT_NOT_IN_PREREQUISITE_STATE, "{name}");
                let deleted = diesel::delete(owned::table).execute(&mut *connection);
                assert_eq!(refusal(deleted), pg::OBJECT_NOT_IN_PREREQUISITE_STATE, "{name}");
            },
        ),
        (
            "an_aggregate_view_is_keyed_by_what_it_groups_by_and_refuses_inserts",
            CHILDREN,
            |connection, name| {
                diesel::insert_into(children::table)
                    .values((
                        children::parent_id.eq(1),
                        children::members.eq(2),
                        children::total.eq(4),
                    ))
                    .execute(connection)
                    .expect("deliver the count");
                let again = diesel::insert_into(children::table)
                    .values((
                        children::parent_id.eq(1),
                        children::members.eq(1),
                        children::total.eq(1),
                    ))
                    .execute(connection);
                assert!(again.is_err(), "{name} the key holds one row {again:?}");
            },
            |connection, name| {
                let inserted = diesel::insert_into(children::table)
                    .values((
                        children::parent_id.eq(5),
                        children::members.eq(1),
                        children::total.eq(1),
                    ))
                    .execute(&mut *connection);
                assert_eq!(refusal(inserted), pg::OBJECT_NOT_IN_PREREQUISITE_STATE, "{name}");
                assert_eq!(
                    children::table
                        .load::<(i32, i64, i64)>(&mut *connection)
                        .expect("the counts read"),
                    [(1, 2, 4)],
                    "{name}"
                );
            },
        ),
    ];
    for (name, definition, deliver, check) in scenarios {
        let mut connection = replica(definition, |connection| deliver(connection, name));
        check(&mut connection, name);
    }
}

#[test]
fn an_instead_of_trigger_on_a_view_held_as_a_table_is_refused() {
    let error = refused(&format!(
        "{MOVES}
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN
             RETURN NEW;
         END $$;
         CREATE TRIGGER keep INSTEAD OF UPDATE ON resource_moves
             FOR EACH ROW EXECUTE FUNCTION keep();"
    ));
    assert!(error.contains("INSTEAD OF trigger on view resource_moves"), "{error}");
}

#[test]
fn the_manifest_names_the_view_held_as_a_table() {
    let manifest = BothCatalogs::default()
        .sql(&script(&format!(
            "{MOVES}
             GRANT SELECT ON owners TO app;
             CREATE VIEW named AS SELECT id, name FROM owners;
             GRANT SELECT ON named TO app;"
        )))
        .expect("parse")
        .translation_manifest(&acting())
        .expect("manifest")
        .tables;
    let entry = manifest
        .iter()
        .find(|entry| entry.logical == "resource_moves")
        .expect("the view has an entry");
    assert_eq!(entry.wrapper, WrapperKind::ViewTable);
    assert_eq!(entry.physical, "resource_moves");
    let columns: Vec<&str> = entry.columns.iter().map(|column| column.name.as_str()).collect();
    assert_eq!(columns, ["resource", "parent_id"]);
    let unread = manifest
        .iter()
        .find(|entry| entry.logical == "resources")
        .expect("the table no role reads has an entry");
    assert!(unread.permissions.iter().all(|role| role.select.is_empty()));
    assert!(manifest.iter().all(|entry| entry.logical != "named"));
}

#[test]
fn a_check_option_the_table_cannot_check_is_refused() {
    for (views, reason) in [
        (
            "CREATE VIEW inner_moves AS
               SELECT id AS resource, parent_id FROM resources WHERE parent_id > 0;
             ALTER VIEW inner_moves OWNER TO mover;
             CREATE VIEW outer_hidden WITH (check_option = cascaded) AS
               SELECT resource FROM inner_moves;
             ALTER VIEW outer_hidden OWNER TO mover;
             GRANT SELECT, INSERT ON outer_hidden TO app;",
            "reads column parent_id, which view outer_hidden does not pass",
        ),
        (
            "CREATE VIEW owned_moves WITH (check_option = cascaded) AS
               SELECT id AS resource, parent_id FROM resources
               WHERE parent_id IN (SELECT id FROM owners);
             ALTER VIEW owned_moves OWNER TO mover;
             GRANT SELECT, INSERT ON owned_moves TO app;",
            "the check option of view owned_moves reads owners",
        ),
        (
            "CREATE VIEW inner_moves AS SELECT id AS resource, parent_id FROM resources;
             ALTER VIEW inner_moves OWNER TO mover;
             CREATE VIEW outer_hidden WITH (check_option = cascaded) AS
               SELECT resource FROM inner_moves WHERE parent_id > 0;
             ALTER VIEW outer_hidden OWNER TO mover;
             GRANT SELECT, INSERT ON outer_hidden TO app;",
            "reads column parent_id, which view outer_hidden does not pass",
        ),
    ] {
        let error = refused(views);
        assert!(error.contains(reason), "{error}");
    }
}

#[test]
fn a_view_whose_rows_the_table_cannot_key_is_refused() {
    for (views, reason) in [
        (
            "CREATE VIEW counted AS SELECT (SELECT count(*) FROM resources) AS n",
            "reads no relation",
        ),
        (
            "CREATE VIEW unioned AS
               SELECT id, parent_id FROM resources UNION SELECT id, 0 FROM owners",
            "is not a single SELECT without a WITH clause",
        ),
        (
            "CREATE VIEW counted AS SELECT s.id FROM (SELECT id FROM resources) AS s",
            "reads derived table s, which declares no primary key",
        ),
        (
            "CREATE VIEW counted AS SELECT id FROM (SELECT id FROM resources)",
            "reads derived table unnamed_subquery, which declares no primary key",
        ),
        (
            "CREATE TABLE notes (body TEXT);
             ALTER TABLE notes OWNER TO mover;
             CREATE VIEW counted AS SELECT body FROM notes",
            "reads table notes, which declares no primary key",
        ),
    ] {
        let name = if views.contains("unioned") { "unioned" } else { "counted" };
        let error = refused(&format!(
            "{views};
             ALTER VIEW {name} OWNER TO mover;
             GRANT SELECT ON {name} TO app;"
        ));
        assert!(error.contains(reason), "{views}: {error}");
    }
}

/// A view joining a function's rows reads a relation with no key, named as
/// written.
#[test]
fn a_view_joining_a_function_factor_is_refused_naming_it() {
    let error = refused(
        "CREATE VIEW counted AS SELECT r.id, u.n FROM resources r, unnest(ARRAY[1, 2]) AS u(n);
         ALTER VIEW counted OWNER TO mover;
         GRANT SELECT ON counted TO app;",
    );
    assert!(
        error.contains("reads UNNEST(ARRAY[1, 2]) AS u (n), which declares no primary key"),
        "{error}"
    );
}

#[test]
fn an_output_whose_modifier_the_replica_cannot_spell_is_refused() {
    let error = refused(
        "CREATE VIEW bits AS SELECT id, B'101'::bit(3) AS flags FROM resources;
         ALTER VIEW bits OWNER TO mover;
         GRANT SELECT ON bits TO app;",
    );
    assert!(error.contains("column flags of view bits is of type"), "{error}");
    assert!(error.contains("with modifier 3"), "{error}");
}

#[test]
fn each_column_of_the_view_table_is_typed_as_a_table_column_of_its_type() {
    let mut connection = applied(
        "CREATE SCHEMA kinds;
         CREATE TYPE kinds.mood AS ENUM ('calm', 'busy');
         CREATE TABLE events (id INTEGER PRIMARY KEY);
         ALTER TABLE events OWNER TO mover;
         CREATE VIEW typed AS SELECT
           e.id, e.id::numeric(10,2) AS amount, '{1}'::integer[] AS ids,
           now()::timestamptz(3) AS at_zone, now()::timestamp(3) AS at,
           localtime::time(2) AS clock, current_time::timetz(2) AS clock_zone,
           'x'::varchar(5) AS code, 'x'::char(2) AS letters, (e.id > 0) AS positive,
           e.id::float8 AS ratio, e.id::float4 AS half, e.id::int2 AS tiny, e.id::int8 AS wide,
           'calm'::kinds.mood AS mood
         FROM events e;
         ALTER VIEW typed OWNER TO mover;
         GRANT SELECT ON typed TO app;
         CREATE TABLE reference (
           id INTEGER PRIMARY KEY, amount numeric(10,2), ids integer[],
           at_zone timestamp(3) with time zone, at timestamp(3), clock time(2),
           clock_zone time(2) with time zone, code varchar(5), letters char(2),
           positive boolean, ratio double precision, half real, tiny smallint, wide bigint,
           mood kinds.mood
         );
         GRANT SELECT ON reference TO app;",
    );
    let declared = |columns: Vec<Column>| -> Vec<(String, String)> {
        columns.into_iter().map(|column| (column.name, column.declared)).collect()
    };
    let typed = declared(columns(&mut connection, "typed"));
    assert_eq!(typed.len(), 15);
    assert_eq!(typed, declared(columns(&mut connection, "reference")));
}

#[test]
fn a_view_replaced_to_read_only_tables_on_the_replica_moves_into_a_view() {
    let mut connection = applied(&format!(
        "{MOVES} GRANT SELECT ON owners TO app;
         CREATE OR REPLACE VIEW resource_moves (resource, parent_id) AS SELECT id, id FROM owners;"
    ));
    assert_eq!(kind(&mut connection, "resource_moves").as_deref(), Some("view"));
    let names: Vec<String> =
        diesel::sql_query("SELECT name FROM pragma_table_info('resource_moves')")
            .load::<Named>(&mut connection)
            .expect("the view's columns read")
            .into_iter()
            .map(|column| column.name)
            .collect();
    assert_eq!(names, ["resource", "parent_id"]);
}

#[derive(QueryableByName)]
struct Named {
    #[diesel(sql_type = Text)]
    name: String,
}

#[test]
fn a_write_granted_on_the_view_later_in_the_batch_lands() {
    let mut connection = applied(&format!("{MOVES} GRANT INSERT ON resource_moves TO app;"));
    diesel::insert_into(resource_moves::table)
        .values((resource_moves::resource.eq(5), resource_moves::parent_id.eq(1)))
        .execute(&mut connection)
        .expect("the insert lands");
    assert_eq!(moves(&mut connection), [(5, 1)]);
}
