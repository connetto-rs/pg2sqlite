//! An `INSERT`, `UPDATE` or `DELETE` naming an automatically updatable view
//! writes the table the view reads, each view column standing for what it
//! selects and the view's condition narrowing the rows an update or delete
//! reaches, as PostgreSQL rewrites it. The expected rows are PostgreSQL 18's.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::run_translated::run_translated_default;

/// A table and a view renaming, computing and filtering its columns.
const SCHEMA: &str = "CREATE TABLE base (id INTEGER PRIMARY KEY, name TEXT DEFAULT 'anon', score INTEGER);
    CREATE VIEW v AS SELECT id AS key, name, score * 2 AS doubled, score FROM base WHERE score > 0;";

fn run(statements: &str) -> Vec<Option<String>> {
    run_translated_default(&format!("{SCHEMA}\n{statements}"))
}

#[test]
fn writes_through_a_view_land_on_its_table() {
    assert_eq!(
        run("INSERT INTO v (key, score) VALUES (1, 5);
             INSERT INTO v (key, score) VALUES (3, -1);
             INSERT INTO v VALUES (2, 'b');
             UPDATE v SET score = score + 1 WHERE doubled > 10;
             UPDATE v SET name = 'z' WHERE key = 3;
             DELETE FROM v WHERE name = 'anon' AND key = 1;
             SELECT id || ' ' || name || ' ' || coalesce(score::text, 'null') FROM base ORDER BY id;"),
        [Some("2 b null".to_owned()), Some("3 anon -1".to_owned())]
    );
}

#[test]
fn returning_reads_the_view_columns() {
    assert_eq!(
        run("INSERT INTO base VALUES (1, 'a', 5), (2, 'b', 6);
             UPDATE v AS x SET name = x.name || '!' WHERE x.doubled > 10
                 RETURNING key || ' ' || name || ' ' || doubled;"),
        [Some("2 b! 12".to_owned())]
    );
    assert_eq!(
        run(
            "INSERT INTO v (key, score) VALUES (8, 4) RETURNING key || ' ' || name || ' ' || doubled;"
        ),
        [Some("8 anon 8".to_owned())]
    );
}

#[test]
fn an_upsert_through_a_view_reads_its_columns_on_both_rows() {
    assert_eq!(
        run("INSERT INTO base VALUES (1, 'a', 5);
             INSERT INTO v (key, name, score) VALUES (1, 'n', 9)
                 ON CONFLICT (key) DO UPDATE SET name = excluded.name, score = v.score + excluded.doubled
                 RETURNING key || ' ' || name || ' ' || score;"),
        [Some("1 n 23".to_owned())]
    );
}

/// An `INSTEAD OF` trigger created after a trigger writing the view takes
/// that trigger's write too.
#[test]
fn a_later_instead_of_trigger_takes_an_earlier_triggers_write() {
    assert_eq!(
        run("CREATE TABLE src (x INTEGER);
             CREATE FUNCTION g() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO v (key, score) VALUES (NEW.x, 3);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER t AFTER INSERT ON src FOR EACH ROW EXECUTE FUNCTION g();
             CREATE FUNCTION redirect() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
                 INSERT INTO base (id, name, score) VALUES (100, 'trigger', 7);
                 RETURN NEW;
             END $$;
             CREATE TRIGGER redirect INSTEAD OF INSERT ON v
                 FOR EACH ROW EXECUTE FUNCTION redirect();
             INSERT INTO src VALUES (4);
             SELECT id || ' ' || name || ' ' || score FROM base;"),
        [Some("100 trigger 7".to_owned())]
    );
}

/// PostgreSQL refuses a write to a column the view does not have.
#[test]
fn a_write_into_a_missing_view_column_is_refused() {
    crate::helpers::translate::assert_refused_parserdb(
        &format!("{SCHEMA} UPDATE v SET nope = 1;"),
        "nope",
    );
}

/// An `INSTEAD OF INSERT` trigger leaves a `DELETE` on the view to the view's
/// own rewrite onto its table.
#[test]
fn a_delete_on_a_view_whose_trigger_takes_inserts_writes_its_table() {
    let initial = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE invitations (id INT PRIMARY KEY);
             CREATE VIEW invitation_view AS SELECT id FROM invitations;
             CREATE FUNCTION insert_invitation() RETURNS TRIGGER LANGUAGE plpgsql AS $$
             BEGIN INSERT INTO invitations VALUES (NEW.id); RETURN NEW; END $$;
             CREATE TRIGGER invitation_insert INSTEAD OF INSERT ON invitation_view
               FOR EACH ROW EXECUTE FUNCTION insert_invitation();",
        )
        .expect("fixture parses")
        .build_schema()
        .expect("the starting schema builds");
    let emitted = Pg2Sqlite::default()
        .sql("DELETE FROM invitation_view WHERE id = 1;")
        .expect("write parses")
        .translate_to_sql_with_schema(&initial, &Pg2SqliteOptions::default())
        .expect("write translates")
        .into_vec();
    assert!(emitted.iter().any(|statement| statement.starts_with("DELETE FROM invitations ")));
}
