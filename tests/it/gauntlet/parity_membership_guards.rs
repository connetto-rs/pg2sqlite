//! Parity for membership tests in the policies judging a written row, which
//! the guards look up by key.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;

use super::{harness::execute_ddl, parity_filled_policies::Engines};
use crate::helpers::{self, catalogs::BothCatalogs};

const VIOLATION: Option<&str> = Some("new row violates row-level security policy");

/// The rows of `parents` the policies admit, all of kind `k`.
const HELD: &str = "(tag, note) IN (SELECT p.kind, p.name FROM parents p WHERE NOT p.archived)";

/// `items` whose inserts answer to `check` and updates to `using` and `check`,
/// beside `parents`, a keyed table read through a policy hiding one row.
fn batch(using: &str, check: &str) -> String {
    format!(
        "CREATE TABLE parents (
             kind TEXT, name TEXT, archived BOOLEAN NOT NULL, hidden BOOLEAN NOT NULL,
             PRIMARY KEY (kind, name));
         CREATE TABLE items (id INT PRIMARY KEY, tag TEXT, note TEXT);
         GRANT SELECT, INSERT ON parents TO app;
         GRANT SELECT, INSERT, UPDATE, DELETE ON items TO app;
         INSERT INTO parents VALUES
             ('k', 'open', false, false), ('k', 'old', true, false), ('k', 'dark', false, true);
         ALTER TABLE parents ENABLE ROW LEVEL SECURITY;
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         CREATE POLICY shown ON parents FOR SELECT USING (NOT hidden);
         CREATE POLICY filled ON parents FOR INSERT WITH CHECK (true);
         CREATE POLICY seen ON items FOR SELECT USING (true);
         CREATE POLICY put ON items FOR INSERT WITH CHECK ({check});
         CREATE POLICY change ON items FOR UPDATE USING ({using}) WITH CHECK ({check});
         CREATE POLICY drop ON items FOR DELETE USING ({using});"
    )
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
}

fn engines(using: &str, check: &str) -> Engines {
    Engines::new(&batch(using, check), options())
}

#[derive(QueryableByName)]
struct Trigger {
    #[diesel(sql_type = diesel::sql_types::Text)]
    sql: String,
}

#[derive(QueryableByName)]
struct Step {
    #[diesel(sql_type = diesel::sql_types::Text)]
    detail: String,
}

/// SQLite's plan for the condition of the backing table's guard `name`.
fn guard_plan(using: &str, check: &str, name: &str) -> Vec<String> {
    let mut sqlite: SqliteConnection = helpers::establish_connection();
    let batch = format!("CREATE ROLE app;{}", batch(using, check));
    let translated = BothCatalogs::default().sql(&batch).expect("parse").translate(&options());
    execute_ddl(&mut sqlite, &translated.expect("translate").into_vec());
    let Trigger { sql } =
        diesel::sql_query(format!("SELECT sql FROM sqlite_master WHERE name = 'items_rls_{name}'"))
            .get_result(&mut sqlite)
            .expect("the guard");
    let (_, condition) = sql.split_once(" WHEN ").expect("a condition");
    let (condition, _) = condition.rsplit_once(" BEGIN ").expect("a body");
    diesel::sql_query(format!(
        "EXPLAIN QUERY PLAN SELECT 1 FROM items_rls AS new, items_rls AS old WHERE {condition}"
    ))
    .load::<Step>(&mut sqlite)
    .unwrap_or_else(|error| panic!("{condition}: {error}"))
    .into_iter()
    .map(|step| step.detail)
    .collect()
}

fn searches_by_key(plan: &[String]) -> bool {
    plan.iter()
        .any(|step| step.starts_with("SEARCH parents_rls") && step.contains("(kind=? AND name=?)"))
        && !plan.iter().any(|step| step.contains("SCAN parents_rls"))
}

#[test]
fn a_guard_finds_the_member_by_key() {
    for (using, check, guard) in [
        ("true", HELD, "insert_check"),
        ("true", HELD, "update_check"),
        (HELD, "true", "update_check"),
    ] {
        let plan = guard_plan(using, check, guard);
        assert!(searches_by_key(&plan), "{guard}: {plan:?}");
    }
}

/// Every form of the condition, whether a guard looks it up by key or builds
/// the list, admits the rows PostgreSQL admits.
#[test]
fn guards_admit_the_rows_postgres_admits() {
    // Whether the condition admits a present key, an absent one, and a key
    // holding a NULL, with `note` naming the present parent in the last.
    for (check, present, absent, null) in [
        (HELD, true, false, false),
        (
            "id > 0 AND (id > 90 OR (tag, note) IN (SELECT kind, name FROM parents))",
            true,
            false,
            false,
        ),
        ("note IN (SELECT name FROM parents WHERE kind = items.tag)", true, false, false),
        ("(tag, note) IN (SELECT DISTINCT kind, name FROM parents)", true, false, false),
        ("(tag, note) = ANY (SELECT kind, name FROM parents)", true, false, false),
        ("NOT (tag, note) IN (SELECT kind, name FROM parents)", false, true, false),
        ("(tag, note) NOT IN (SELECT kind, name FROM parents)", false, true, false),
        ("((tag, note) IN (SELECT kind, name FROM parents)) IS NULL", false, false, true),
        ("((tag, note) IN (SELECT kind, name FROM parents)) IS NOT TRUE", false, true, true),
        (
            "CASE WHEN (tag, note) IN (SELECT kind, name FROM parents) THEN false ELSE true END",
            false,
            true,
            true,
        ),
        (
            "note IN (SELECT name FROM parents ORDER BY parents.name DESC LIMIT 1)",
            true,
            false,
            true,
        ),
        ("note IN (SELECT name AS held FROM parents)", true, false, true),
        ("(note = 'none') IN (SELECT hidden FROM parents)", true, false, true),
        ("(note = 'open') IN (SELECT kind = 'k' FROM parents)", true, false, true),
        ("note IN (SELECT max(name) FROM parents)", true, false, true),
        ("note IN (SELECT name FROM parents GROUP BY name HAVING count(*) = 1)", true, false, true),
        ("note IN (SELECT name FROM parents UNION SELECT kind FROM parents)", true, false, true),
        ("note IN (SELECT note.name FROM parents note)", true, false, true),
        ("note IN (SELECT new.name FROM parents new)", true, false, true),
        ("note IN (SELECT \"NEW\".name FROM parents \"NEW\")", true, false, true),
    ] {
        let mut engines = engines("true", check);
        for (id, row, admitted) in
            [(1, "'k', 'open'", present), (2, "'k', 'none'", absent), (3, "NULL, 'open'", null)]
        {
            let refusal = if admitted { None } else { VIOLATION };
            engines.agree(&format!("INSERT INTO items VALUES ({id}, {row})"), refusal);
        }
    }
}

/// A guard sees the parent rows the acting role reads.
#[test]
fn a_guard_refuses_a_parent_the_role_does_not_read() {
    let mut engines = engines("true", HELD);
    engines.agree("INSERT INTO items VALUES (1, 'k', 'dark')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (1, 'k', 'old')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (1, 'k', 'open')", None);
    engines.agree("UPDATE items SET note = 'dark'", VIOLATION);
    engines.agree("UPDATE items SET note = NULL", VIOLATION);
}

/// `USING` hides the rows it does not admit from an `UPDATE` and a `DELETE`.
#[test]
fn an_update_and_a_delete_reach_the_rows_postgres_reaches() {
    let mut engines = engines(HELD, "true");
    engines.agree(
        "INSERT INTO items VALUES (1, 'k', 'open'), (2, 'k', 'none'), (3, NULL, 'open')",
        None,
    );
    engines.agree("UPDATE items SET id = id + 10", None);
    engines.agree("DELETE FROM items", None);
}
