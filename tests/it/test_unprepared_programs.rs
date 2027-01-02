//! Every trigger, view and helper function body a loaded connection holds that
//! SQLite refuses to prepare is listed, and nothing SQLite prepares.
//!
//! SQLite refuses to expand a `WITH` query in a program already holding
//! `SQLITE_LIMIT_CTES` table cursors. A helper PostgreSQL inlines is
//! written at each call site as its own copy of the helper's set, so a schema
//! whose inlined helpers read one another repeatedly loads and then fails on
//! the first write. A helper PostgreSQL calls is a table-valued function,
//! costing its call site one cursor, with its body a program of its own.

use core::fmt::Write as _;

use diesel::{ExpressionMethods, RunQueryDsl, connection::SimpleConnection};
use pg2sqlite::{
    prelude::{HelperFunction, Pg2SqliteOptions, Script},
    programs::unprepared_programs,
};
use sql_traits::structs::{Deployment, SessionSetting, SettingValue};
use sqlparser::ast::DataType;

use crate::{helpers, helpers::acting::ActingAs};

/// The answer of a helper reading `ids_<previous>` twice, as its rows and as
/// their parents.
fn doubling(previous: usize) -> String {
    format!(
        "SELECT item.id FROM public.items item WHERE item.id IN (SELECT public.ids_{previous}())
  UNION
  SELECT item.id FROM public.items item WHERE item.parent_id IN (SELECT public.ids_{previous}())"
    )
}

/// The attributes of a `SECURITY DEFINER` helper pinning its search path,
/// which PostgreSQL calls.
const DEFINER: &str = "SECURITY DEFINER SET search_path = pg_catalog, pg_temp";

/// The items schema with `STABLE` helpers `<name>_0` to `<name>_<levels>`
/// declared with `attributes` and returning `returns`, the first answering
/// `first` and each next one answering `body(previous)`, and an update policy
/// using `using`.
fn chain_schema(
    name: &str,
    returns: &str,
    first: &str,
    levels: usize,
    body: impl Fn(usize) -> String,
    attributes: &str,
    using: &str,
) -> String {
    let mut sql = String::from(
        "CREATE ROLE app;
CREATE ROLE authenticator LOGIN NOINHERIT;
GRANT app TO authenticator;
CREATE ROLE helper_owner NOLOGIN BYPASSRLS;
CREATE TABLE items (id UUID PRIMARY KEY, owner_id UUID NOT NULL, parent_id UUID REFERENCES items (id), value INTEGER NOT NULL);
ALTER TABLE items ENABLE ROW LEVEL SECURITY;
GRANT SELECT, UPDATE (value) ON items TO app;
GRANT SELECT ON items TO helper_owner;
",
    );
    for level in 0..=levels {
        let answer = if level == 0 { first.to_owned() } else { body(level - 1) };
        write!(
            sql,
            "CREATE FUNCTION {name}_{level}() RETURNS {returns} LANGUAGE sql STABLE {attributes} AS $$
  {answer}
$$;
ALTER FUNCTION {name}_{level}() OWNER TO helper_owner;
"
        )
        .expect("writing to a string");
    }
    write!(
        sql,
        "CREATE POLICY read_items ON items FOR SELECT TO app USING (true);
CREATE POLICY update_items ON items FOR UPDATE TO app USING ({using});
"
    )
    .expect("writing to a string");
    sql
}

fn options() -> Pg2SqliteOptions {
    let caller = SessionSetting::value("app.user_id", SettingValue::Caller(DataType::Uuid))
        .expect("a custom setting name");
    let deployment =
        Deployment::new("authenticator", ["app"], [caller]).expect("a valid deployment");
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_uuid_representation(pg2sqlite::prelude::UuidRepresentation::Blob)
        .with_session_variable(pg2sqlite::prelude::SessionVariableMapping::new(
            "app.user_id",
            "current_app_user",
        ))
        .with_deployment(deployment)
        .acting_as("app")
}

/// A connection registering the helper functions of `translated` and
/// holding it.
fn loaded(translated: &Script<String>) -> diesel::SqliteConnection {
    let mut connection = helpers::establish_connection();
    translated.register_functions(&mut connection).expect("register helper functions");
    connection
        .batch_execute(&translated.iter().map(String::as_str).collect::<Vec<_>>().join(";\n"))
        .expect("the script loads");
    connection
}

const CURSOR_LIMIT: i32 = 1000;

/// Makes `connection` refuse a `WITH` query in a program holding
/// `CURSOR_LIMIT` cursors, which the sweeps cross in a few seconds where
/// SQLite's default needs scripts fifty times larger.
fn limit_cursors(connection: &mut diesel::SqliteConnection) {
    // SAFETY: `handle` is the open connection diesel lends for the call, and
    // `sqlite3_limit` neither closes nor replaces it nor touches its
    // statements.
    unsafe {
        connection.with_raw_connection(|handle| {
            libsqlite3_sys::sqlite3_limit(handle, libsqlite3_sys::SQLITE_LIMIT_CTES, CURSOR_LIMIT)
        })
    };
}

/// A `parent` hiding rows from `app`, `children` tables each holding two keys
/// into it, and an `AFTER UPDATE` trigger on it whose body reads a `WITH`
/// query.
fn referenced_parent(children: usize) -> String {
    let mut sql = String::from(
        "CREATE ROLE app;
CREATE ROLE authenticator LOGIN;
GRANT app TO authenticator;
CREATE TABLE parent (id INTEGER PRIMARY KEY, owner TEXT NOT NULL);
ALTER TABLE parent ENABLE ROW LEVEL SECURITY;
CREATE POLICY parent_read ON parent FOR SELECT TO app USING (owner = current_user);
GRANT SELECT ON parent TO app;
",
    );
    for child in 0..children {
        writeln!(
            sql,
            "CREATE TABLE child_{child} (id INTEGER PRIMARY KEY, parent_id INTEGER NOT NULL REFERENCES parent (id) ON DELETE CASCADE, other_id INTEGER REFERENCES parent (id) ON DELETE SET NULL);
REVOKE ALL ON child_{child} FROM PUBLIC;
GRANT SELECT, INSERT, UPDATE, DELETE ON child_{child} TO app;"
        )
        .expect("writing to a string");
    }
    sql.push_str(
        "CREATE TABLE audit (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);
GRANT SELECT, INSERT ON audit TO app;
CREATE FUNCTION parent_touch() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO audit (n) WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x + 1 FROM c WHERE x < 3) SELECT count(*) FROM c; RETURN NULL; END $$;
CREATE TRIGGER zz_parent_touch AFTER UPDATE ON parent FOR EACH ROW EXECUTE FUNCTION parent_touch();
",
    );
    sql
}

diesel::table! {
    parent_rls (id) {
        id -> Integer,
        owner -> Text,
    }
}

/// The merged `AFTER UPDATE` trigger of a table 560 keys reference passes
/// 1000 cursors before it expands the `WITH` query of its last member.
#[test]
fn a_merged_slot_trigger_past_a_thousand_cursors_prepares() {
    let deployment =
        Deployment::new("authenticator", ["app"], core::iter::empty()).expect("a valid deployment");
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_deployment(deployment)
        .acting_as("app");
    let translated = helpers::translate_script(&referenced_parent(280), &options)
        .unwrap_or_else(|error| panic!("the schema fails to translate: {error}"));
    let mut connection = loaded(&translated);
    let unprepared =
        unprepared_programs(&mut connection, &translated.functions).expect("the schema reads");
    assert!(unprepared.is_empty(), "{unprepared:?}");
    diesel::update(parent_rls::table)
        .set(parent_rls::owner.eq(parent_rls::owner))
        .execute(&mut connection)
        .expect("the update prepares and runs");
}

/// Views `v0` to `v<levels>` over `t`, `v0` reading a `WITH` query and each
/// next one reading the previous one twice, so SQLite expands `2^levels`
/// copies of it.
fn doubling_views(levels: usize) -> String {
    let mut sql = String::from(
        "CREATE TABLE t (x);
CREATE VIEW v0 AS WITH c (x) AS (SELECT x FROM t) SELECT x FROM c;
",
    );
    for level in 1..=levels {
        let previous = level - 1;
        writeln!(
            sql,
            "CREATE VIEW v{level} AS SELECT x FROM v{previous} UNION ALL SELECT x FROM v{previous};"
        )
        .expect("writing to a string");
    }
    sql
}

#[test]
fn every_refused_program_is_listed_with_the_write_compiling_it() {
    let mut connection = helpers::establish_connection();
    limit_cursors(&mut connection);
    connection
        .batch_execute(&format!(
            "{}CREATE TABLE a (x);
CREATE TRIGGER a_deleted AFTER DELETE ON a BEGIN SELECT x FROM v10; END;
CREATE TRIGGER a_inserted AFTER INSERT ON a BEGIN SELECT x FROM v1; END;
CREATE TABLE b (x, y, z AS (x + 1));
CREATE TRIGGER \"update\" AFTER INSERT ON b BEGIN SELECT x FROM v10; END;
CREATE TRIGGER b_updated AFTER UPDATE OF y ON b BEGIN SELECT x FROM v10; END;
CREATE TRIGGER \"q\"\" AFTER INSERT\" -- AFTER INSERT
 BEFORE DELETE ON b BEGIN SELECT x FROM v10; END;
CREATE TRIGGER 's AFTER INSERT' /* INSERT */ DELETE ON b BEGIN SELECT x FROM v10; END;
CREATE TRIGGER `t AFTER INSERT` AFTER DELETE ON b BEGIN SELECT x FROM v10; END;
CREATE TRIGGER [u AFTER INSERT] AFTER DELETE ON b BEGIN SELECT x FROM v10; END;
CREATE VIEW w AS SELECT x FROM t;
CREATE TRIGGER w_inserted INSTEAD OF INSERT ON w BEGIN INSERT INTO t VALUES (NEW.x); END;
CREATE TEMP TRIGGER /* DELETE */ t_updated AFTER UPDATE OF x ON t BEGIN SELECT x FROM v10; END;
CREATE VIEW deep AS SELECT x FROM v10;
CREATE TRIGGER deep_updated INSTEAD OF UPDATE ON deep BEGIN SELECT 1; END;
CREATE VIEW shut AS SELECT x FROM v10;
CREATE TRIGGER shut_deleted INSTEAD OF DELETE ON shut BEGIN SELECT RAISE(ABORT, 'cannot delete'); END;
CREATE TRIGGER shut_updated INSTEAD OF UPDATE ON shut FOR EACH ROW
 BEGIN SELECT raise ( FAIL , 'it''s; END' ) ; SELECT RAISE(IGNORE); END;
CREATE VIEW guarded AS SELECT x FROM v10;
CREATE TRIGGER guarded_deleted INSTEAD OF DELETE ON guarded WHEN OLD.x > 0
 BEGIN SELECT RAISE(ABORT, 'cannot delete'); END;
",
            doubling_views(10)
        ))
        .expect("the script loads");
    let unprepared = unprepared_programs::<String>(&mut connection, &[]).expect("the schema reads");
    let mut listed: Vec<(&str, Vec<&str>)> = unprepared
        .iter()
        .map(|unprepared| {
            (
                unprepared.statement.as_str(),
                unprepared.programs.iter().map(String::as_str).collect(),
            )
        })
        .collect();
    listed.sort_unstable();
    let view_reads: Vec<(String, String)> = ["v8", "v9", "v10", "deep", "shut", "guarded"]
        .into_iter()
        .map(|view| (format!("SELECT * FROM \"main\".\"{view}\""), view.to_owned()))
        .collect();
    let mut expected: Vec<(&str, Vec<&str>)> = vec![
        ("DELETE FROM \"main\".\"a\"", vec!["a_deleted"]),
        ("INSERT INTO \"main\".\"b\" DEFAULT VALUES", vec!["update"]),
        (
            "DELETE FROM \"main\".\"b\"",
            vec!["q\" AFTER INSERT", "s AFTER INSERT", "t AFTER INSERT", "u AFTER INSERT"],
        ),
        ("UPDATE \"main\".\"b\" SET \"x\" = \"x\", \"y\" = \"y\"", vec!["b_updated"]),
        ("UPDATE \"main\".\"t\" SET \"x\" = \"x\"", vec!["t_updated"]),
        ("UPDATE \"main\".\"deep\"", vec!["deep_updated"]),
        ("DELETE FROM \"main\".\"guarded\"", vec!["guarded_deleted"]),
    ];
    expected.extend(view_reads.iter().map(|(read, view)| (read.as_str(), vec![view.as_str()])));
    expected.sort_unstable();
    assert_eq!(listed, expected);
    for unprepared in &unprepared {
        let shown = unprepared.to_string();
        assert!(
            shown.contains(&unprepared.statement) && shown.contains("too many CTEs"),
            "the statement is shown with SQLite's own refusal: {shown}"
        );
    }
}

/// A helper whose parameter repeats a column name in another case is refused.
#[test]
fn a_helper_function_whose_parameter_repeats_a_column_is_refused() {
    let function = HelperFunction {
        name: "echo".to_owned(),
        parameters: vec!["Value".to_owned()],
        columns: vec!["value".to_owned()],
        body: "SELECT ?1",
    };
    let error = function
        .register(&mut helpers::establish_connection())
        .expect_err("SQLite compares column names case-insensitively");
    assert!(error.to_string().contains("duplicate column"), "{error}");
}

/// Helpers `ids_0` to `ids_<levels>`, the first answering the root items and
/// each next one calling the previous one twice, so `ids_<level>` holds the
/// items at most `level` levels below a root.
fn doubled_chain(levels: usize) -> String {
    chain_schema(
        "ids",
        "SETOF UUID",
        "SELECT item.id FROM public.items item WHERE item.parent_id IS NULL",
        levels,
        doubling,
        DEFINER,
        &format!("id IN (SELECT ids_{levels}())"),
    )
}

#[test]
fn a_helper_reading_another_twice_keeps_the_rows_postgresql_keeps() {
    const LEVELS: u8 = 8;
    let script = helpers::translate_script(&doubled_chain(LEVELS.into()), &options())
        .unwrap_or_else(|error| panic!("the chain translates: {error}"));
    let blob = |byte: u8| format!("X'{}'", format!("{byte:02x}").repeat(16));
    let mut connection = helpers::establish_connection();
    script.register_functions(&mut connection).expect("register helper functions");
    for statement in script.iter() {
        diesel::sql_query(statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("emitted statement failed: {error}\n{statement}"));
        if !statement.starts_with("CREATE TABLE items_rls ") {
            continue;
        }
        // Stored before the triggers refusing writes outside a helper exist.
        // Item `depth + 1` sits `depth` levels below the root item 1.
        for depth in 0..LEVELS + 4 {
            let parent = if depth == 0 { "NULL".to_owned() } else { blob(depth) };
            let owned_by = blob(0xaa);
            diesel::sql_query(format!(
                "INSERT INTO items_rls (id, owner_id, parent_id, value) VALUES ({}, {owned_by}, {parent}, 0)",
                blob(depth + 1)
            ))
            .execute(&mut connection)
            .expect("the item is stored");
        }
    }
    helpers::set_session_user_id(&rosetta_uuid::Uuid::from([0xaa; 16]));
    diesel::sql_query("UPDATE items SET value = 1")
        .execute(&mut connection)
        .expect("the caller updates the items it reaches");
    let updated = diesel::sql_query("SELECT count(*) AS count FROM items_rls WHERE value = 1")
        .get_result::<helpers::Count>(&mut connection)
        .expect("the items are counted");
    assert_eq!(updated.count, i64::from(LEVELS) + 1, "ids_{LEVELS} reaches {LEVELS} levels down");
}
