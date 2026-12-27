//! Constraints reading a column that only a `BEFORE` row trigger the replica
//! leaves to the server fills.
//!
//! PostgreSQL checks the row after its `BEFORE` triggers fill it, and the
//! replica runs no trigger it leaves to the server, so such a constraint
//! leaves the replica's table, is enforced on the writes that trigger does
//! not fire on, and is reported.

use core::sync::atomic::{AtomicBool, Ordering};

use diesel::{
    QueryResult, RunQueryDsl, SqliteConnection, prelude::*, result::Error as DieselError,
    sql_types::Bool,
};
use pg2sqlite::prelude::{Pg2SqliteOptions, SqlState, TranslationWarning, postgres_error};
use sqlstate::pg;

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
};

diesel::table! {
    children (id) {
        id -> Integer,
        parent_id -> Integer,
        parent_kind -> Nullable<Text>,
        parent_archived -> Bool,
        note -> Nullable<Text>,
        previous_kind -> Text,
    }
}

/// The tables and trigger functions of the `children` schemas, ahead of their
/// triggers.
macro_rules! tables {
    () => {
        "
CREATE ROLE app;
CREATE ROLE archivist BYPASSRLS;
CREATE TABLE parents (id INT PRIMARY KEY, kind TEXT NOT NULL, archived BOOLEAN NOT NULL,
  owner_id INT NOT NULL);
ALTER TABLE parents ENABLE ROW LEVEL SECURITY;
CREATE POLICY parents_own ON parents TO app USING (owner_id = 1);
CREATE TABLE children (
  id INT PRIMARY KEY,
  parent_id INT NOT NULL,
  parent_kind TEXT NOT NULL CHECK (parent_kind <> 'ownable'),
  parent_archived BOOLEAN NOT NULL DEFAULT FALSE,
  note TEXT CHECK (note <> ''),
  previous_kind TEXT NOT NULL,
  CONSTRAINT children_open CHECK (NOT children.parent_archived OR note IS NULL),
  CONSTRAINT children_moved CHECK (previous_kind <> 'archive'),
  UNIQUE (parent_id, id)
);
ALTER TABLE children ENABLE ROW LEVEL SECURITY;
CREATE POLICY children_all ON children TO app USING (true) WITH CHECK (true);
GRANT SELECT ON parents TO app, archivist;
GRANT SELECT, INSERT, UPDATE ON children TO app;
CREATE FUNCTION copy_parent() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  SELECT parent.kind, parent.archived INTO NEW.parent_kind, NEW.parent_archived
    FROM public.parents parent WHERE parent.id = NEW.parent_id;
  RETURN NEW;
END $$;
CREATE FUNCTION remember_kind() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  NEW.previous_kind := (SELECT parent.kind FROM public.parents parent WHERE parent.id = OLD.parent_id);
  RETURN NEW;
END $$;
CREATE FUNCTION require_parent() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM public.parents parent WHERE parent.id = NEW.parent_id) THEN
    RAISE EXCEPTION 'no parent';
  END IF;
  RETURN NEW;
END $$;
ALTER FUNCTION copy_parent() OWNER TO archivist;
ALTER FUNCTION remember_kind() OWNER TO archivist;
ALTER FUNCTION require_parent() OWNER TO archivist;
"
    };
}

const SCHEMA: &str = concat!(
    tables!(),
    "
CREATE TRIGGER children_guard BEFORE INSERT ON children
  FOR EACH ROW EXECUTE FUNCTION require_parent();
CREATE TRIGGER children_copy BEFORE INSERT ON children
  FOR EACH ROW EXECUTE FUNCTION copy_parent();
CREATE TRIGGER children_move BEFORE UPDATE ON children
  FOR EACH ROW WHEN (OLD.parent_id IS DISTINCT FROM NEW.parent_id)
  EXECUTE FUNCTION remember_kind();
"
);

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .with_rls_audit_table_name("rls_audit")
        .acting_as("app")
}

fn insert(connection: &mut SqliteConnection, note: Option<&str>) -> QueryResult<usize> {
    diesel::insert_into(children::table)
        .values((
            children::id.eq(1),
            children::parent_id.eq(7),
            children::note.eq(note),
            children::previous_kind.eq(""),
        ))
        .execute(connection)
}

/// The reports of the constraints on `table` left to the server, by
/// construct, name and reason, from translating `schema` with `options`.
fn left(schema: &str, table: &str, options: &Pg2SqliteOptions) -> Vec<(String, String, String)> {
    BothCatalogs::default()
        .sql(schema)
        .expect("parse")
        .translate_with_report(options)
        .expect("translate")
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { construct, name, table: left, reason }
                    if left == table && construct != "TRIGGER" =>
                {
                    Some((construct, name, reason))
                }
                _ => None,
            }
        })
        .collect()
}

/// The report of a constraint on `table` left to the server with the trigger
/// filling `column` on `events`, which the replica enforces `enforced`.
fn filling(table: &str, trigger: &str, column: &str, events: &str, enforced: &str) -> String {
    format!(
        "TRIGGER {trigger} on {table} fills {column} on {events} before PostgreSQL checks the \
         row, and the replica leaves it to the server, so it enforces the constraint {enforced}"
    )
}

/// The reports `expected`, each a construct, a name and a reason.
fn reports(expected: &[(&str, &str, &str)]) -> Vec<(String, String, String)> {
    expected
        .iter()
        .map(|(construct, name, reason)| {
            ((*construct).to_owned(), (*name).to_owned(), (*reason).to_owned())
        })
        .collect()
}

#[test]
fn the_report_names_each_constraint_left_with_the_trigger_filling_its_column() {
    let filling = |trigger: &str, column: &str, events: &str, enforced: &str| {
        filling("children", trigger, column, events, enforced)
    };
    let kind = filling("children_copy", "parent_kind", "INSERT", "on UPDATE changing parent_kind");
    let archived = filling(
        "children_copy",
        "parent_archived",
        "INSERT",
        "on UPDATE changing parent_archived or note",
    );
    let moved = filling(
        "children_move",
        "previous_kind",
        "UPDATE where its WHEN holds",
        "on INSERT and on UPDATE changing previous_kind unless TRIGGER children_move fires",
    );
    assert_eq!(
        left(SCHEMA, "children", &options()),
        reports(&[
            ("CHECK", "children_moved", &moved),
            ("CHECK", "children_open", &archived),
            ("CHECK", "children_parent_kind_check", &kind),
            ("NOT NULL", "parent_kind", &kind),
        ])
    );
}

/// The SQLSTATE and message PostgreSQL reports for the replica's refusal of
/// `result`.
fn refusal(result: QueryResult<usize>) -> (SqlState, String) {
    let Err(DieselError::DatabaseError(_, information)) = result else {
        panic!("expected a refusal, got {result:?}");
    };
    let refusal = postgres_error(information.message())
        .unwrap_or_else(|| panic!("{:?} is no replica refusal", information.message()));
    (refusal.sqlstate(), refusal.message().to_owned())
}

fn update_kind(connection: &mut SqliteConnection, kind: Option<&str>) -> QueryResult<usize> {
    diesel::update(children::table).set(children::parent_kind.eq(kind)).execute(connection)
}

#[test]
fn an_update_changing_a_column_filled_on_insert_alone_is_checked() {
    let mut connection =
        helpers::apply_with_options(SCHEMA, &options()).expect("apply the replica");
    insert(&mut connection, Some("first")).expect("PostgreSQL fills parent_kind before its checks");
    assert_eq!(
        refusal(update_kind(&mut connection, Some("ownable"))),
        (
            pg::CHECK_VIOLATION,
            "new row for relation \"children\" violates check constraint \
             \"children_parent_kind_check\""
                .to_owned()
        ),
        "children_copy does not fire on UPDATE, so PostgreSQL checks the kind"
    );
    update_kind(&mut connection, Some("folder")).expect("a folder child passes the check");
    assert_eq!(
        refusal(update_kind(&mut connection, None)),
        (
            pg::NOT_NULL_VIOLATION,
            "null value in column \"parent_kind\" of relation \"children\" violates not-null \
             constraint"
                .to_owned()
        ),
        "parent_kind is NOT NULL on UPDATE"
    );
    let stored: Option<String> =
        children::table.select(children::parent_kind).first(&mut connection).expect("stored");
    assert_eq!(stored.as_deref(), Some("folder"));
}

/// The `children` schema with `children_copy` firing on `UPDATE OF parent_id`
/// too, which the replica cannot tell apart from any other update.
const COPIED_ON_MOVE: &str = concat!(
    tables!(),
    "
CREATE TRIGGER children_copy BEFORE INSERT OR UPDATE OF parent_id ON children
  FOR EACH ROW EXECUTE FUNCTION copy_parent();
"
);

#[test]
fn a_server_trigger_firing_on_update_of_columns_leaves_its_constraints_on_every_write() {
    let filling = |column: &str| {
        filling("children", "children_copy", column, "INSERT or UPDATE OF parent_id", "on no write")
    };
    let (kind, archived) = (filling("parent_kind"), filling("parent_archived"));
    assert_eq!(
        left(COPIED_ON_MOVE, "children", &options()),
        reports(&[
            ("CHECK", "children_open", &archived),
            ("CHECK", "children_parent_kind_check", &kind),
            ("NOT NULL", "parent_kind", &kind),
        ])
    );
    let mut connection =
        helpers::apply_with_options(COPIED_ON_MOVE, &options()).expect("apply the replica");
    insert(&mut connection, None).expect("children_copy fills parent_kind on INSERT");
    update_kind(&mut connection, Some("ownable"))
        .expect("the replica cannot tell whether the update moves the child");
    update_kind(&mut connection, None).expect("nor whether children_copy fills parent_kind");
}

#[test]
fn a_filled_check_marked_not_enforced_accepts_violating_updates() {
    let schema = SCHEMA.replacen(
        "CHECK (parent_kind <> 'ownable')",
        "CHECK (parent_kind <> 'ownable') NOT ENFORCED",
        1,
    );
    assert_ne!(schema, SCHEMA);
    let mut connection =
        helpers::apply_with_options(&schema, &options()).expect("apply the replica");
    diesel::insert_into(children::table)
        .values((
            children::id.eq(1),
            children::parent_id.eq(7),
            children::parent_kind.eq("ownable"),
            children::previous_kind.eq(""),
        ))
        .execute(&mut connection)
        .unwrap();
    diesel::update(children::table)
        .set(children::parent_kind.eq("ownable"))
        .execute(&mut connection)
        .unwrap();
    assert_eq!(
        children::table
            .select(children::parent_kind)
            .first::<Option<String>>(&mut connection)
            .unwrap(),
        Some("ownable".to_owned())
    );
    assert!(
        diesel::update(children::table)
            .set(children::note.eq(""))
            .execute(&mut connection)
            .is_err()
    );
}

diesel::table! {
    moves (id) {
        id -> Integer,
        parent_id -> Integer,
        moved_at -> Nullable<Text>,
        created_at -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

#[declare_sql_function]
extern "SQL" {
    /// The function marking a statement as one applying the server's rows.
    fn write_exempt() -> Bool;
}

/// A table whose `moved_at` check reads the clock and a column a trigger left
/// to the server fills when a move changes the parent, beside a `created_at`
/// check reading the clock alone.
const MOVES: &str = "
CREATE ROLE app;
CREATE ROLE archivist BYPASSRLS;
CREATE TABLE parents (id INT PRIMARY KEY, owner_id INT NOT NULL);
ALTER TABLE parents ENABLE ROW LEVEL SECURITY;
CREATE POLICY parents_own ON parents TO app USING (owner_id = 1);
CREATE TABLE moves (
  id INT PRIMARY KEY,
  parent_id INT NOT NULL,
  moved_at TIMESTAMPTZ CHECK (moved_at <= now()),
  created_at TIMESTAMPTZ CHECK (created_at <= now()),
  note TEXT
);
GRANT SELECT ON parents TO app, archivist;
GRANT SELECT, INSERT, UPDATE ON moves TO app;
CREATE FUNCTION stamp_move() RETURNS TRIGGER
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  SELECT now() INTO NEW.moved_at FROM public.parents parent WHERE parent.id = NEW.parent_id;
  RETURN NEW;
END $$;
ALTER FUNCTION stamp_move() OWNER TO archivist;
CREATE TRIGGER moves_stamp BEFORE UPDATE ON moves
  FOR EACH ROW WHEN (OLD.parent_id IS DISTINCT FROM NEW.parent_id)
  EXECUTE FUNCTION stamp_move();
";

/// A `timestamptz` the clock has not reached.
const AHEAD: &str = "2999-01-01 00:00:00.000000+00:00";

/// Whether the statement applies the server's rows.
static EXEMPT: AtomicBool = AtomicBool::new(true);

/// Asserts that `result` is a write `constraint` on `moves` refused.
fn refused_by(result: QueryResult<usize>, constraint: &str) {
    let error: DieselError = result.expect_err("the write must be refused");
    let violation =
        format!("new row for relation \"moves\" violates check constraint \"{constraint}\"");
    assert!(error.to_string().contains(&violation), "{error}");
}

/// PostgreSQL judges a check reading the clock on every update, so the
/// replica does on every update the server-filling trigger does not fire on.
#[test]
fn a_filled_check_reading_the_clock_is_judged_on_every_update_its_trigger_skips() {
    let enforced = "on INSERT and on UPDATE unless TRIGGER moves_stamp fires";
    let moved =
        filling("moves", "moves_stamp", "moved_at", "UPDATE where its WHEN holds", enforced);
    let options = options().with_delivery_function("write_exempt");
    assert_eq!(
        left(MOVES, "moves", &options),
        reports(&[("CHECK", "moves_moved_at_check", &moved)])
    );
    let mut connection = helpers::apply_with_options(MOVES, &options).expect("apply the replica");
    write_exempt_utils::register_nondeterministic_impl(&mut connection, || {
        EXEMPT.load(Ordering::Relaxed)
    })
    .expect("register the delivery function");
    diesel::insert_into(moves::table)
        .values((moves::id.eq(1), moves::parent_id.eq(7), moves::moved_at.eq(AHEAD)))
        .execute(&mut connection)
        .expect("the server's row is not judged");
    EXEMPT.store(false, Ordering::Relaxed);
    refused_by(
        diesel::update(moves::table).set(moves::note.eq("x")).execute(&mut connection),
        "moves_moved_at_check",
    );
    diesel::update(moves::table)
        .set((moves::parent_id.eq(8), moves::note.eq("x")))
        .execute(&mut connection)
        .expect("moves_stamp stamps the move before PostgreSQL checks it");
    refused_by(
        diesel::insert_into(moves::table)
            .values((moves::id.eq(2), moves::parent_id.eq(7), moves::created_at.eq(AHEAD)))
            .execute(&mut connection),
        "moves_created_at_check",
    );
}
