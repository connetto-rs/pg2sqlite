//! Parity for policy operands that may fail, written after an operand holding
//! a subquery that decides the row.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{apply, fresh_database};
use sql_traits::structs::Deployment;

use crate::{
    helpers::postgres as postgres_harness,
    test_runtime_role::{batch, deliver, hosting},
};

diesel::table! {
    tags (id) {
        id -> Integer,
        label -> Nullable<Text>,
    }
}

diesel::table! {
    tags_rls (id) {
        id -> Integer,
        label -> Nullable<Text>,
    }
}

diesel::table! {
    sqlite_schema (name) {
        name -> Text,
        #[sql_name = "type"]
        type_ -> Text,
    }
}

type Tags = Vec<(i32, Option<String>)>;

/// A tag a locking read answers.
#[derive(QueryableByName)]
#[diesel(table_name = tags)]
struct Tag {
    id: i32,
    label: Option<String>,
}

const LOCKING: &str = "SELECT * FROM tags FOR UPDATE";

/// `LOCKING` as the replica of `schema` runs it.
pub(crate) fn locking_read(schema: &str, options: &Pg2SqliteOptions) -> String {
    let script = batch(&format!("{schema} {LOCKING};")).translate(options).expect("translate");
    script.iter().last().expect("the read is translated").to_string()
}

/// The tags `query` locks on the replica and [`LOCKING`] locks on PostgreSQL.
pub(crate) fn locked(
    sqlite: &mut SqliteConnection,
    query: &str,
    postgres: &mut PgConnection,
) -> (QueryResult<Tags>, QueryResult<Tags>) {
    let sorted = |tags: Vec<Tag>| {
        let mut tags: Tags = tags.into_iter().map(|tag| (tag.id, tag.label)).collect();
        tags.sort_unstable();
        tags
    };
    (
        diesel::sql_query(query).load(sqlite).map(sorted),
        diesel::sql_query(LOCKING).load(postgres).map(sorted),
    )
}

const MAY_FAIL: &str = "label::json -> 'k' IS NOT NULL";
const LISTED: &str = "id IN (SELECT id FROM marks)";
const MARKED: &str = "EXISTS (SELECT 1 FROM marks WHERE marks.id = tags.id)";

const SEED: &str = "(1, '{\"k\": 1}'), (2, 'x')";

const WRITES: [&str; 9] = [
    "UPDATE tags SET label = '{\"k\": 2}'",
    "UPDATE tags SET label = 'z' WHERE id = 1",
    "UPDATE tags SET id = 5 WHERE id = 1",
    "UPDATE tags SET label = '{\"k\": 2}' WHERE abs(id) > 0",
    "DELETE FROM tags",
    "DELETE FROM tags WHERE abs(id) > 0",
    "UPDATE tags SET id = 5, label = 'z' WHERE id = 1",
    "INSERT INTO tags VALUES (3, 'y')",
    "INSERT INTO tags VALUES (0, '{\"k\": 3}')",
];

/// What a statement did, a refusal by the policies apart from any other
/// failure.
#[derive(Debug, PartialEq)]
enum Answer {
    Rows(Tags),
    Violation,
    Failure,
}

fn answer(result: QueryResult<Tags>) -> Answer {
    match result {
        Ok(rows) => Answer::Rows(rows),
        Err(error) if error.to_string().contains("violates row-level security") => {
            Answer::Violation
        }
        Err(_) => Answer::Failure,
    }
}

/// Holds PostgreSQL and a replica serving `alice` alone to the same answers
/// under `policies` on `tags`, `marks` listing the tags `marked`.
pub(crate) fn agree(policies: &str, marked: &str) {
    let schema = format!(
        "CREATE TABLE tags (id INT PRIMARY KEY, label TEXT);
         CREATE TABLE marks (id INT PRIMARY KEY);
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         {policies}
         GRANT SELECT, INSERT, UPDATE, DELETE ON tags TO alice;
         GRANT SELECT ON marks TO alice;"
    );
    let mut database = fresh_database();
    let postgres = database.connection();
    apply(postgres, &schema).expect("PostgreSQL takes the schema");
    apply(
        postgres,
        &format!(
            "INSERT INTO tags VALUES {SEED}; INSERT INTO marks VALUES {marked}; SET ROLE alice"
        ),
    )
    .expect("seed PostgreSQL");

    let unexempted = Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("gateway", ["alice"], []).expect("a valid deployment"))
        .with_rls_audit_table_name("rls_audit");
    let exempting = unexempted.clone().with_rls_exemption_function("write_is_exempt");
    let replica = |options: &Pg2SqliteOptions| {
        hosting(&batch(&schema).translate(options).expect("translate"))
    };
    let seed = |sqlite: &mut SqliteConnection| {
        deliver(sqlite, &format!("INSERT INTO tags_rls VALUES {SEED}"));
        deliver(sqlite, &format!("INSERT INTO marks VALUES {marked}"));
    };
    // Its triggers hold the seed to the policies, so it is read without them.
    let mut bare = replica(&unexempted);
    let triggers: Vec<String> = sqlite_schema::table
        .filter(sqlite_schema::type_.eq("trigger"))
        .select(sqlite_schema::name)
        .load(&mut bare)
        .expect("the triggers");
    for trigger in triggers {
        bare.batch_execute(&format!("DROP TRIGGER \"{trigger}\"")).expect("drop the trigger");
    }
    seed(&mut bare);
    let mut sqlite = replica(&exempting);
    seed(&mut sqlite);

    let mut differing = Vec::new();
    let server = answer(tags::table.order(tags::id).load(postgres));
    for (kind, connection) in [("exempting", &mut sqlite), ("bare", &mut bare)] {
        let read = answer(tags::table.order(tags::id).load(connection));
        if read != server {
            differing.push(format!("SELECT, {kind}: ({read:?}, {server:?})"));
        }
    }
    let query = locking_read(&schema, &exempting);
    let (replica, server) = locked(&mut sqlite, &query, postgres);
    let (replica, server) = (answer(replica), answer(server));
    if replica != server {
        differing.push(format!("{LOCKING}: ({replica:?}, {server:?})"));
    }
    for write in WRITES {
        sqlite.batch_execute("BEGIN").expect("begin on the replica");
        let replica = sqlite
            .batch_execute(write)
            .and_then(|()| tags_rls::table.order(tags_rls::id).load(&mut sqlite));
        sqlite.batch_execute("ROLLBACK").expect("roll the replica back");
        apply(postgres, "BEGIN").expect("begin on PostgreSQL");
        let server = apply(postgres, write)
            .and_then(|()| apply(postgres, "RESET ROLE"))
            .and_then(|()| tags::table.order(tags::id).load(postgres));
        apply(postgres, "ROLLBACK").expect("roll PostgreSQL back");
        let (replica, server) = (answer(replica), answer(server));
        if replica != server {
            differing.push(format!("{write}: ({replica:?}, {server:?})"));
        }
    }
    assert!(differing.is_empty(), "{policies}\n(replica, PostgreSQL)\n{}", differing.join("\n"));
}

fn holding(condition: &str) -> String {
    format!("CREATE POLICY tagged ON tags USING ({condition}) WITH CHECK ({condition});")
}

#[test]
fn an_operand_that_may_fail_follows_a_subquery_ruling_the_row_out() {
    for queried in [LISTED, MARKED] {
        agree(&holding(&format!("id < 2 AND {queried} AND {MAY_FAIL}")), "(1), (2)");
        agree(&holding(&format!("({queried} AND {MAY_FAIL}) OR id = 2")), "(1)");
    }
}

#[test]
fn an_operand_that_may_fail_follows_a_subquery_admitting_the_row() {
    for queried in [LISTED, MARKED] {
        agree(&holding(&format!("{queried} OR {MAY_FAIL}")), "(2)");
        agree(&holding(&format!("id > 0 AND ({queried} OR {MAY_FAIL})")), "(2)");
    }
}

/// An updated row is held to the `UPDATE` policy before the `SELECT` one.
#[test]
fn a_read_back_that_may_fail_follows_a_failed_check() {
    for queried in [LISTED, MARKED] {
        agree(
            &format!(
                "CREATE POLICY added ON tags FOR INSERT WITH CHECK ({queried});
                 CREATE POLICY shown ON tags FOR SELECT USING (id <> 2 AND {MAY_FAIL});
                 CREATE POLICY kept ON tags FOR UPDATE USING (id < 2) WITH CHECK ({queried});"
            ),
            "(1)",
        );
    }
}

/// PostgreSQL evaluates a hashed set before the operand beside it.
#[test]
fn an_operand_that_may_fail_follows_a_set_beside_it_alone() {
    agree(&holding(&format!("{LISTED} AND {MAY_FAIL}")), "(1)");
}
