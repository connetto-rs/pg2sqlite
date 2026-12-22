//! A client writing through an automatically updatable view on the replica.
//!
//! The view writes the table it reads with its owner's rights, the acting
//! role needs the privileges on the view alone, and a view declared `WITH
//! CHECK OPTION` refuses a row it would not show with `44000`. The answers
//! are PostgreSQL 18's for the same script and statements.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};
use sqlstate::pg;

use crate::helpers::{self, deployment::deployment};

diesel::define_sql_function! {
    /// Whether the server is delivering rows past the generated guards.
    fn server_delivery() -> diesel::sql_types::Bool;
}

diesel::table! {
    /// The storage behind `resources`.
    resources_rls (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
        /// Whether the resource is archived.
        archived -> Bool,
    }
}

diesel::table! {
    /// The moves the acting role may make.
    resource_moves (id) {
        /// Primary key.
        id -> Integer,
        /// The resource holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// A table without row-level security the acting role may read.
    items (id) {
        /// Primary key.
        id -> Integer,
        /// The item holding this one.
        parent_id -> Nullable<Integer>,
        /// A note with a default.
        note -> Nullable<Text>,
    }
}

diesel::table! {
    /// `items` through a view passing `id` through as `item`.
    item_moves (item) {
        /// Primary key of the item.
        item -> Integer,
        /// The item holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// `items` through a view passing the key and computing a column.
    doubled_items (id) {
        /// Primary key.
        id -> Integer,
        /// Twice the key.
        doubled -> Integer,
    }
}

diesel::table! {
    /// `items` through a view computing its one column.
    doubled_ids (doubled) {
        /// Twice the key.
        doubled -> Integer,
    }
}

diesel::table! {
    /// A table keyed by a serial.
    counters (id) {
        /// Primary key, drawn by the serial.
        id -> Integer,
        /// The counter holding this one.
        parent_id -> Nullable<Integer>,
    }
}

diesel::table! {
    /// `counters` through a view leaving the key out.
    counter_parents (parent_id) {
        /// The counter holding a counter.
        parent_id -> Nullable<Integer>,
    }
}

/// `resources` under forced row-level security, which `app` may archive and
/// may move only through `resource_moves`, owned by `mover`, which bypasses
/// the policies. `view_options` follows the view's name and `grants` hands
/// `app` its privileges on the view.
fn script(view_options: &str, grants: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE ROLE mover BYPASSRLS;
         CREATE TABLE resources (id INT PRIMARY KEY, parent_id INT, archived BOOLEAN NOT NULL DEFAULT FALSE);
         ALTER TABLE resources ENABLE ROW LEVEL SECURITY;
         ALTER TABLE resources FORCE ROW LEVEL SECURITY;
         CREATE POLICY resources_read ON resources FOR SELECT USING (true);
         CREATE POLICY resources_archive ON resources FOR UPDATE USING (true) WITH CHECK (true);
         CREATE VIEW resource_moves {view_options} AS
           SELECT id, parent_id FROM resources WHERE parent_id > 0;
         ALTER VIEW resource_moves OWNER TO mover;
         GRANT SELECT, INSERT, UPDATE (parent_id) ON resources TO mover;
         GRANT SELECT, UPDATE (archived) ON resources TO app;
         {grants}"
    )
}

const CHECKED: &str = "WITH (check_option = cascaded)";

const MOVES: &str = "GRANT SELECT, UPDATE (parent_id) ON resource_moves TO app;";

/// The replica `app` writes, holding `(1, 1, false)` and `(2, 0, false)`.
fn replica(view_options: &str, grants: &str) -> SqliteConnection {
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_delivery_function("server_delivery")
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app");
    let mut connection = helpers::apply_with_options(&script(view_options, grants), &options)
        .expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    diesel::insert_into(resources_rls::table)
        .values(&[
            (resources_rls::id.eq(1), resources_rls::parent_id.eq(Some(1))),
            (resources_rls::id.eq(2), resources_rls::parent_id.eq(Some(0))),
        ])
        .execute(&mut connection)
        .expect("seed the storage");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

fn move_to(connection: &mut SqliteConnection, id: i32, parent: i32) -> QueryResult<usize> {
    diesel::update(resource_moves::table.filter(resource_moves::id.eq(id)))
        .set(resource_moves::parent_id.eq(parent))
        .execute(connection)
}

fn parent(connection: &mut SqliteConnection, id: i32) -> Option<i32> {
    resources_rls::table
        .filter(resources_rls::id.eq(id))
        .select(resources_rls::parent_id)
        .first(connection)
        .expect("the row is stored")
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

/// PostgreSQL fires the table's `BEFORE` row triggers on the rewritten
/// update before it tests the row against the view's check option.
#[test]
fn a_table_trigger_refusing_the_move_answers_before_the_check_option() {
    let mut connection = replica(
        CHECKED,
        &format!(
            "{MOVES}
             CREATE FUNCTION refuse_negative_parent() RETURNS trigger
             LANGUAGE plpgsql SET search_path = '' AS $$
             BEGIN
               IF NEW.parent_id < 0 THEN
                 RAISE EXCEPTION 'resource % cannot move under %', NEW.id, NEW.parent_id
                   USING ERRCODE = 'check_violation';
               END IF;
               RETURN NEW;
             END
             $$;
             CREATE TRIGGER resources_parent BEFORE UPDATE OF parent_id ON resources
               FOR EACH ROW EXECUTE FUNCTION refuse_negative_parent();"
        ),
    );
    assert_eq!(refusal(move_to(&mut connection, 1, -1)), pg::CHECK_VIOLATION);
    assert_eq!(parent(&mut connection, 1), Some(1));
}

/// Without the check option PostgreSQL moves the row out of the view.
#[test]
fn an_unchecked_view_moves_the_row_out_of_itself() {
    let mut connection = replica("", MOVES);
    move_to(&mut connection, 1, -1).expect("the move runs");
    assert_eq!(parent(&mut connection, 1), Some(-1));
}

/// SQLite runs no `RETURNING` on a view, and only the view's trigger applies
/// the check option, so the translation refuses the clause.
#[test]
fn a_translated_move_returning_rows_is_refused() {
    let error = crate::helpers::catalogs::BothCatalogs::default()
        .sql(&format!(
            "{} UPDATE resource_moves SET parent_id = 2 WHERE id = 1 RETURNING id;",
            script(CHECKED, MOVES)
        ))
        .expect("parse")
        .translate_to_sql(
            &Pg2SqliteOptions::default()
                .with_rls_audit_table_name("rls_audit")
                .with_deployment(deployment(["app"], []))
                .with_acting_role("app"),
        )
        .expect_err("the write is refused")
        .to_string();
    assert!(error.contains("check option of view resource_moves"), "{error}");
}

/// The options of `app`'s replica.
fn acting() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("server_delivery")
        .with_delivery_function("server_delivery")
        .with_deployment(deployment(["app"], []))
        .with_acting_role("app")
}

/// Applies `script` under `options`, then lands `seed` past the guards, as
/// the server delivers rows.
fn delivered(
    script: &str,
    options: &Pg2SqliteOptions,
    seed: impl FnOnce(&mut SqliteConnection),
) -> SqliteConnection {
    let mut connection = helpers::apply_with_options(script, options).expect("the script applies");
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || true)
        .expect("exempt the delivery");
    seed(&mut connection);
    server_delivery_utils::register_nondeterministic_impl(&mut connection, || false)
        .expect("end the exemption");
    connection
}

/// `items` holding `(1, 1)` and `(2, 0)`, which `app` reads, owned by the
/// schema, with `views` and their grants after it.
fn items_replica(views: &str, options: &Pg2SqliteOptions) -> SqliteConnection {
    delivered(
        &format!(
            "CREATE ROLE app;
             CREATE ROLE mover;
             CREATE ROLE curator;
             CREATE TABLE items (id INT PRIMARY KEY, parent_id INT, note TEXT DEFAULT 'fresh');
             GRANT SELECT ON items TO app;
             {views}"
        ),
        options,
        |connection| {
            diesel::insert_into(items::table)
                .values(&[
                    (items::id.eq(1), items::parent_id.eq(Some(1))),
                    (items::id.eq(2), items::parent_id.eq(Some(0))),
                ])
                .execute(connection)
                .expect("seed the items");
        },
    )
}

fn item(connection: &mut SqliteConnection, id: i32) -> Option<(Option<i32>, Option<String>)> {
    items::table
        .filter(items::id.eq(id))
        .select((items::parent_id, items::note))
        .first(connection)
        .optional()
        .expect("the items read")
}

/// PostgreSQL checks only the outer view's condition under `LOCAL`, and the
/// replica, reading the row back through the outer view, would apply an inner
/// view's condition too.
#[test]
fn local_over_an_unchecked_filtering_view_is_refused() {
    let error = crate::helpers::catalogs::BothCatalogs::default()
        .sql(
            "CREATE ROLE app;
             CREATE TABLE items (id INT PRIMARY KEY, parent_id INT);
             GRANT SELECT ON items TO app;
             CREATE VIEW positive_items AS SELECT id, parent_id FROM items WHERE parent_id > 0;
             CREATE VIEW small_items WITH (check_option = local) AS
               SELECT id, parent_id FROM positive_items WHERE parent_id < 10;",
        )
        .expect("parse")
        .translate_to_sql(&acting())
        .expect_err("the view is refused")
        .to_string();
    assert!(error.contains("WITH LOCAL CHECK OPTION over view positive_items"), "{error}");
}

/// `curator` owns a checked view over `mover`'s view and writes it with its
/// own privileges on that view, which lack `DELETE`.
#[test]
fn a_checked_view_over_an_owner_s_view_writes_with_its_owner_s_privileges() {
    let mut connection = items_replica(
        "GRANT SELECT, INSERT, UPDATE ON items TO mover;
         CREATE VIEW inner_items AS SELECT id, parent_id FROM items WHERE parent_id > 0;
         ALTER VIEW inner_items OWNER TO mover;
         GRANT SELECT, INSERT, UPDATE (parent_id) ON inner_items TO curator;
         CREATE VIEW item_moves WITH (check_option = cascaded) AS
           SELECT id AS item, parent_id FROM inner_items WHERE parent_id < 10;
         ALTER VIEW item_moves OWNER TO curator;
         GRANT SELECT, INSERT, UPDATE (parent_id), DELETE ON item_moves TO app;",
        &acting(),
    );
    diesel::update(item_moves::table.filter(item_moves::item.eq(1)))
        .set(item_moves::parent_id.eq(5))
        .execute(&mut connection)
        .expect("the move runs");
    let outside = diesel::update(item_moves::table.filter(item_moves::item.eq(1)))
        .set(item_moves::parent_id.eq(-1))
        .execute(&mut connection);
    assert_eq!(refusal(outside), pg::WITH_CHECK_OPTION_VIOLATION);
    diesel::insert_into(item_moves::table)
        .values((item_moves::item.eq(3), item_moves::parent_id.eq(Some(1))))
        .execute(&mut connection)
        .expect("the insert runs");
    let deleted =
        diesel::delete(item_moves::table.filter(item_moves::item.eq(1))).execute(&mut connection);
    assert_eq!(refusal(deleted), pg::INSUFFICIENT_PRIVILEGE);
    assert_eq!(item(&mut connection, 1), Some((Some(5), Some("fresh".to_owned()))));
    assert_eq!(item(&mut connection, 3), Some((Some(1), Some("fresh".to_owned()))));
}

#[test]
fn computed_view_column_writes_report_whether_any_column_is_writable() {
    struct Case {
        name: &'static str,
        script: &'static str,
        writes: &'static [fn(&mut SqliteConnection) -> QueryResult<usize>],
        expected: sqlstate::SqlState,
        unchanged: bool,
    }
    for case in &[
        Case {
            name: "computed column",
            script: "GRANT SELECT, INSERT ON items TO mover;
                CREATE VIEW doubled_items WITH (check_option = cascaded) AS
                  SELECT id, id * 2 AS doubled FROM items WHERE parent_id > 0;
                ALTER VIEW doubled_items OWNER TO mover;
                GRANT SELECT, INSERT ON doubled_items TO app;",
            writes: &[|connection| {
                diesel::insert_into(doubled_items::table)
                    .values((doubled_items::id.eq(3), doubled_items::doubled.eq(6)))
                    .execute(connection)
            }],
            expected: pg::FEATURE_NOT_SUPPORTED,
            unchanged: false,
        },
        Case {
            name: "no writable columns",
            script: "GRANT SELECT, INSERT, UPDATE, DELETE ON items TO mover;
                CREATE VIEW doubled_ids AS SELECT id * 2 AS doubled FROM items;
                ALTER VIEW doubled_ids OWNER TO mover;
                GRANT SELECT, UPDATE ON doubled_ids TO app;",
            writes: &[
                |connection| {
                    diesel::insert_into(doubled_ids::table)
                        .values(doubled_ids::doubled.eq(4))
                        .execute(connection)
                },
                |connection| {
                    diesel::insert_into(doubled_ids::table).default_values().execute(connection)
                },
                |connection| {
                    diesel::update(doubled_ids::table.filter(doubled_ids::doubled.eq(2)))
                        .set(doubled_ids::doubled.eq(8))
                        .execute(connection)
                },
            ],
            expected: pg::OBJECT_NOT_IN_PREREQUISITE_STATE,
            unchanged: true,
        },
    ] {
        let mut connection = items_replica(case.script, &acting());
        for (index, write) in case.writes.iter().enumerate() {
            assert_eq!(
                refusal(write(&mut connection)),
                case.expected,
                "{} write {index}",
                case.name
            );
        }
        if case.unchanged {
            assert_eq!(
                item(&mut connection, 1),
                Some((Some(1), Some("fresh".to_owned()))),
                "{}",
                case.name
            );
        }
    }
}

/// An `INSTEAD OF` trigger takes the inserts into a view computing every
/// column, which PostgreSQL then runs in place of refusing them.
#[test]
fn an_instead_of_trigger_takes_inserts_into_a_view_computing_every_column() {
    let mut connection = items_replica(
        "GRANT SELECT, INSERT, UPDATE, DELETE ON items TO mover;
         CREATE VIEW doubled_ids AS SELECT id * 2 AS doubled FROM items;
         ALTER VIEW doubled_ids OWNER TO mover;
         GRANT SELECT, INSERT ON doubled_ids TO app;
         CREATE FUNCTION halve() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             INSERT INTO items (id) VALUES (NEW.doubled / 2);
             RETURN NEW;
         END $$;
         ALTER FUNCTION halve() OWNER TO mover;
         CREATE TRIGGER halve INSTEAD OF INSERT ON doubled_ids
             FOR EACH ROW EXECUTE FUNCTION halve();",
        &acting(),
    );
    diesel::insert_into(doubled_ids::table)
        .values(doubled_ids::doubled.eq(6))
        .execute(&mut connection)
        .expect("the trigger takes the insert");
    assert_eq!(item(&mut connection, 3), Some((None, Some("fresh".to_owned()))));
}

/// `counters` holding `(1, 1)`, with `views` over it owned by `mover`.
fn counters_replica(views: &str) -> SqliteConnection {
    delivered(
        &format!(
            "CREATE ROLE app;
             CREATE ROLE mover;
             CREATE TABLE counters (id SERIAL PRIMARY KEY, parent_id INT);
             GRANT USAGE ON SEQUENCE counters_id_seq TO app, mover;
             GRANT SELECT ON counters TO app;
             GRANT SELECT, INSERT, UPDATE ON counters TO mover;
             {views}"
        ),
        &acting(),
        |connection| {
            diesel::insert_into(counters::table)
                .values((counters::id.eq(1), counters::parent_id.eq(Some(1))))
                .execute(connection)
                .expect("seed the counters");
        },
    )
}

/// A view leaving the table's key out gives the replica no row to update and
/// no row to check an insert against.
#[test]
fn a_checked_view_leaving_the_key_out_refuses_its_writes() {
    let mut connection = counters_replica(
        "CREATE VIEW counter_parents WITH (check_option = cascaded) AS
           SELECT parent_id FROM counters WHERE parent_id > 0;
         ALTER VIEW counter_parents OWNER TO mover;
         GRANT SELECT, INSERT, UPDATE ON counter_parents TO app;",
    );
    let updated = diesel::update(counter_parents::table)
        .set(counter_parents::parent_id.eq(Some(2)))
        .execute(&mut connection);
    assert_eq!(refusal(updated), pg::FEATURE_NOT_SUPPORTED);
    let inserted = diesel::insert_into(counter_parents::table)
        .values(counter_parents::parent_id.eq(Some(2)))
        .execute(&mut connection);
    assert_eq!(refusal(inserted), pg::FEATURE_NOT_SUPPORTED);
}
