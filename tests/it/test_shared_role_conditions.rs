//! Policy conditions several acting roles share in one script.

use diesel::SqliteConnection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::structs::Deployment;

use crate::{
    helpers::raw_query::{execute, query, query_value},
    test_runtime_role::{act_as, batch, deliver, hosting, options},
};

/// Items granted to the role a connection acts as, directly or through the
/// parent of a stored one, `fill` declaring what the row's triggers do.
fn granted(roles: &[&str], fill: &str, policies: &str) -> String {
    let declared = roles
        .iter()
        .filter(|role| !["alice", "bob"].contains(role))
        .map(|role| format!("CREATE ROLE {role};"))
        .collect::<Vec<_>>()
        .join(" ");
    let roles = roles.join(", ");
    format!(
        "{declared}
         CREATE ROLE keeper BYPASSRLS;
         CREATE FUNCTION caller_kind() RETURNS TEXT LANGUAGE sql STABLE
             SET search_path = pg_catalog, pg_temp AS $$ SELECT current_setting('role') $$;
         CREATE TABLE items (id INT PRIMARY KEY, parent INT REFERENCES items (id),
             label TEXT, tag TEXT);
         CREATE TABLE grants (id INT PRIMARY KEY, kind TEXT NOT NULL,
             item INT NOT NULL REFERENCES items (id));
         ALTER TABLE grants OWNER TO keeper;
         GRANT SELECT ON items TO keeper;
         GRANT SELECT ON grants TO {roles};
         CREATE FUNCTION granted_to(kind TEXT) RETURNS SETOF INT LANGUAGE sql STABLE
             SECURITY DEFINER SET search_path = pg_catalog, pg_temp
             AS $$ SELECT g.item FROM public.grants g WHERE g.kind = granted_to.kind $$;
         CREATE FUNCTION nested_for(kind TEXT) RETURNS SETOF INT LANGUAGE sql STABLE
             SECURITY DEFINER SET search_path = pg_catalog, pg_temp
             AS $$ SELECT i.id FROM public.items i
                   WHERE i.parent IN (SELECT * FROM public.granted_to(nested_for.kind)) $$;
         CREATE FUNCTION granted_items() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
             SET search_path = pg_catalog, pg_temp
             AS $$ SELECT * FROM public.granted_to(public.caller_kind()) $$;
         CREATE FUNCTION nested_items() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
             SET search_path = pg_catalog, pg_temp
             AS $$ SELECT * FROM public.nested_for(public.caller_kind()) $$;
         ALTER FUNCTION granted_to(TEXT) OWNER TO keeper;
         ALTER FUNCTION nested_for(TEXT) OWNER TO keeper;
         REVOKE EXECUTE ON FUNCTION granted_to(TEXT), nested_for(TEXT) FROM PUBLIC;
         ALTER FUNCTION granted_items() OWNER TO keeper;
         ALTER FUNCTION nested_items() OWNER TO keeper;
         {fill}
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         {policies}
         GRANT SELECT, INSERT, UPDATE, DELETE ON items TO {roles};"
    )
}

/// A trigger filling `tag`, so the replica judges the row it stored.
const FILLED: &str = "
CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN NEW.tag := NEW.label; RETURN NEW; END $$;
CREATE TRIGGER items_fill BEFORE INSERT OR UPDATE ON items FOR EACH ROW EXECUTE FUNCTION fill();";

/// One policy per command for each of `roles`, holding a row to `condition`.
fn each(roles: &[&str], condition: impl Fn(&str) -> String) -> String {
    roles
        .iter()
        .map(|role| {
            let condition = condition(role);
            format!(
                "CREATE POLICY {role}_items ON items TO {role} USING ({condition}) \
                 WITH CHECK ({condition});"
            )
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) fn serving(roles: &[&str]) -> Pg2SqliteOptions {
    options().with_deployment(
        Deployment::new("gateway", roles.iter().copied(), []).expect("a valid deployment"),
    )
}

fn replica(sql: &str, roles: &[&str]) -> SqliteConnection {
    let script =
        batch(sql).translate(&serving(roles)).unwrap_or_else(|error| panic!("{error}\n{sql}"));
    let mut connection = hosting(&script);
    act_as(Some(roles[0]));
    for row in [
        "items_rls (id, parent, label) VALUES \
         (1, NULL, '{\"k\": 1}'), (2, NULL, '2'), (3, 1, 'x'), (4, 2, 'x'), (5, 3, 'y')",
        "grants VALUES (1, 'alice', 1), (2, 'bob', 2), (3, 'carol', 2)",
    ] {
        deliver(&mut connection, &format!("INSERT INTO {row}"));
    }
    connection
}

/// The cursors SQLite numbers in the program of `statement`, its triggers'
/// included.
pub(crate) fn cursors(connection: &mut SqliteConnection, statement: &str) -> i64 {
    query(connection, &format!("EXPLAIN {statement}"), [])
        .unwrap_or_else(|error| panic!("{statement}: {error}"))
        .iter()
        .filter(|row| row.get::<String>(1).starts_with("Open"))
        .map(|row| row.get::<i64>(2))
        .max()
        .expect("a cursor")
}

const WRITES: [&str; 2] = [
    "INSERT INTO items (id, parent, label) VALUES (10, 1, 'n')",
    "UPDATE items SET parent = 2 WHERE id = 3",
];

const TWO: [&str; 2] = ["alice", "bob"];
const FIVE: [&str; 5] = ["alice", "bob", "carol", "dave", "erin"];

/// The cursors of each write under policies holding `condition`.
fn cursors_for(roles: &[&str], fill: &str, condition: impl Fn(&str) -> String) -> Vec<i64> {
    let mut connection = replica(&granted(roles, fill, &each(roles, condition)), roles);
    WRITES.iter().map(|write| cursors(&mut connection, write)).collect()
}

const GRANTED: &str = "parent IN (SELECT granted_items()) OR id IN (SELECT granted_items()) OR \
                       id IN (SELECT nested_items())";

/// SQLite before 3.55.0 refuses a program numbering a cursor past 1000.
#[test]
fn a_condition_alike_for_every_role_opens_the_cursors_of_one() {
    for fill in ["", FILLED] {
        let condition = |_: &str| {
            if fill.is_empty() {
                GRANTED.to_owned()
            } else {
                format!("({GRANTED}) AND tag IS NOT NULL")
            }
        };
        let two = cursors_for(&TWO, fill, condition);
        assert_eq!(cursors_for(&FIVE, fill, condition), two, "{fill}");
    }
}

#[test]
fn a_condition_one_role_adds_leaves_the_others_shared() {
    for (one, all) in [("AND", "AND"), ("OR", "OR")] {
        let shared = |_: &str| format!("({GRANTED}) {all} tag IS NOT NULL");
        let adding = |role: &str| {
            if role == "erin" {
                format!("label <> 'z' {one} ({GRANTED}) {all} tag IS NOT NULL")
            } else {
                shared(role)
            }
        };
        let alike = cursors_for(&TWO, FILLED, shared);
        let added = cursors_for(&FIVE, FILLED, adding);
        for (added, alike) in added.iter().zip(&alike) {
            assert!(*added <= alike + 12, "{one}: {added} cursors beside {alike}");
        }
    }
}

/// What `role` reads and may write, each write undone.
fn answers(connection: &mut SqliteConnection, role: &str) -> Vec<String> {
    act_as(Some(role));
    let mut answers = vec![
        query_value::<String>(
            connection,
            "SELECT coalesce(group_concat(id), '') FROM (SELECT id FROM items ORDER BY id)",
            [],
        )
        .unwrap_or_else(|error| error.to_string()),
    ];
    for write in [
        "INSERT INTO items (id, parent, label) VALUES (10, 1, '3')",
        "INSERT INTO items (id, parent, label) VALUES (10, 2, 'x')",
        "INSERT INTO items (id, parent, label) VALUES (1, 3, 'z')",
        "INSERT INTO items (id, parent, label) VALUES (10, 3, 'y')",
        "UPDATE items SET label = '7' WHERE id < 3",
        "UPDATE items SET parent = 2 WHERE id > 2",
        "UPDATE items SET parent = 3",
        "DELETE FROM items WHERE id > 2",
    ] {
        execute(connection, "SAVEPOINT attempt", []).expect("savepoint");
        let answer = match execute(connection, write, []) {
            Ok(_) => {
                query_value::<String>(
                    connection,
                    "SELECT group_concat(id || ':' || coalesce(parent, '') || ':' || label) \
                     FROM (SELECT * FROM items_rls ORDER BY id)",
                    [],
                )
                .expect("the stored rows")
            }
            Err(error) => error.to_string(),
        };
        execute(connection, "ROLLBACK TO attempt", []).expect("rollback");
        execute(connection, "RELEASE attempt", []).expect("release");
        answers.push(answer);
    }
    answers
}

/// Each role reads and writes what a replica serving it alone answers.
fn answers_as_alone(policies: &str) {
    answer_as_alone(&FIVE[..3], policies);
}

/// [`answers_as_alone`] for each role of `compared`.
fn answer_as_alone(compared: &[&str], policies: &str) {
    for fill in ["", FILLED] {
        let roles = &FIVE[..3];
        let sql = granted(roles, fill, policies);
        let mut together = replica(&sql, roles);
        for role in compared {
            let mut alone = replica(&sql, &[role]);
            assert_eq!(
                answers(&mut together, role),
                answers(&mut alone, role),
                "{role}: {policies}\n{fill}"
            );
        }
    }
}

/// `condition` for `carol`, `other` for `alice` and `bob`.
fn carol_apart(condition: &str, other: &str) -> String {
    each(&FIVE[..3], |role| if role == "carol" { condition } else { other }.to_owned())
}

#[test]
fn each_role_keeps_its_answers_under_alike_conditions() {
    answers_as_alone(&each(&FIVE[..3], |_| GRANTED.to_owned()));
    answers_as_alone(&each(&FIVE[..3], |_| format!("({GRANTED}) AND tag IS DISTINCT FROM 'x'")));
}

#[test]
fn a_condition_one_role_holds_binds_it_alone() {
    for (carol, others) in [
        (format!("({GRANTED}) AND label <> 'x'"), format!("({GRANTED}) AND id < 9")),
        (format!("label <> 'x' AND ({GRANTED})"), format!("({GRANTED}) AND id < 9")),
        (format!("{GRANTED} OR label = 'y'"), GRANTED.to_owned()),
        (format!("label = 'y' OR {GRANTED}"), format!("{GRANTED} OR label = 'z'")),
        (
            format!("id > 0 AND ({GRANTED} OR label = 'y')"),
            format!("id > 0 AND (id = 5 OR {GRANTED})"),
        ),
        ("id = 1 OR label = 'x'".to_owned(), "id = 1 AND label = 'x'".to_owned()),
        ("id = 1".to_owned(), "id = 2".to_owned()),
    ] {
        answers_as_alone(&carol_apart(&carol, &others));
    }
}

/// SQLite picks which operand of an `AND` it evaluates first, so the roles
/// holding the failing one are asked for a read that has to evaluate it.
#[test]
fn a_condition_that_may_fail_fails_the_roles_holding_it_alone() {
    const FAILING: &str = "label::json -> 'k' IS NOT NULL";
    for (failing, other) in [
        (format!("({GRANTED}) AND {FAILING}"), format!("({GRANTED}) AND id < 9")),
        (format!("{GRANTED} OR {FAILING}"), GRANTED.to_owned()),
    ] {
        for (policies, held, free) in [
            (carol_apart(&failing, &other), &FIVE[2..3], &FIVE[..2]),
            (carol_apart(&other, &failing), &FIVE[..2], &FIVE[2..3]),
        ] {
            answer_as_alone(free, &policies);
            let mut together = replica(&granted(&FIVE[..3], FILLED, &policies), &FIVE[..3]);
            for role in held {
                assert_eq!(answers(&mut together, role)[0], "malformed JSON", "{role}: {policies}");
            }
        }
    }
}

#[test]
fn a_restrictive_condition_binds_the_roles_it_names() {
    let every = "CREATE POLICY every ON items USING (id > 0) WITH CHECK (id > 0);";
    for (carol, others) in [
        (GRANTED.to_owned(), GRANTED.to_owned()),
        (format!("({GRANTED}) AND label <> 'x'"), GRANTED.to_owned()),
        (format!("({GRANTED}) AND label <> 'x'"), format!("({GRANTED}) AND id < 9")),
    ] {
        let restrictive = carol_apart(&carol, &others).replace(" TO ", " AS RESTRICTIVE TO ");
        answers_as_alone(&format!("{every} {restrictive}"));
    }
}

/// A role two permissive policies bind passes a row either admits, whatever
/// the roles sharing one of them hold.
#[test]
fn a_role_bound_by_several_policies_passes_either() {
    answers_as_alone(&format!(
        "{} CREATE POLICY also ON items TO bob USING (label = 'y') WITH CHECK (label = 'y');
         CREATE POLICY nested ON items TO alice, bob
             USING (({GRANTED}) AND id > 2) WITH CHECK (({GRANTED}) AND id > 2);",
        each(&FIVE[..3], |_| format!("({GRANTED}) AND id < 9")),
    ));
}

/// A policy that may fail is evaluated after the one `bob` alone holds, as it
/// is on a replica serving `bob` alone.
#[test]
fn a_shared_policy_that_may_fail_follows_the_one_a_role_holds_alone() {
    const FAILING: &str = "label::json -> 'k' IS NOT NULL";
    answer_as_alone(
        &["bob"],
        &format!(
            "CREATE POLICY also ON items TO bob USING (id > 2) WITH CHECK (id > 2);
             CREATE POLICY shared ON items USING ({FAILING}) WITH CHECK ({FAILING});"
        ),
    );
}
