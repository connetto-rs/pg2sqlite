//! A trigger the replica runs for some acting roles and leaves to the server
//! for the others, behind one translation serving all of them.

use diesel::SqliteConnection;
use pg2sqlite::prelude::{Pg2SqliteOptions, TranslationWarning};

use crate::{
    helpers::{
        catalogs::BothCatalogs,
        raw_query::{execute, query_value},
    },
    support::transaction::transaction,
    test_runtime_role::{authorize, batch, count, deliver, hosting, options, refusal},
};

/// `members`, every row of which `alice` reads and `bob` his own, and
/// `keep_an_admin()`, which `checker` runs over the organization of each
/// member who leaves.
const MEMBERS: &str = "
CREATE ROLE checker BYPASSRLS;
CREATE TABLE members (org INT NOT NULL, member INT NOT NULL, admin BOOLEAN NOT NULL,
  PRIMARY KEY (org, member));
ALTER TABLE members ENABLE ROW LEVEL SECURITY;
CREATE POLICY members_all ON members TO alice USING (true);
CREATE POLICY members_own ON members TO bob USING (member = 1);
GRANT SELECT, INSERT, DELETE ON members TO alice, bob;
GRANT SELECT ON members TO checker;
CREATE FUNCTION keep_an_admin() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM public.members WHERE org = OLD.org AND admin) THEN
    RAISE EXCEPTION 'organization % would lose its last admin', OLD.org
      USING ERRCODE = 'check_violation';
  END IF;
  RETURN NULL;
END
$$;
ALTER FUNCTION keep_an_admin() OWNER TO checker;
CREATE TRIGGER members_keep_admin AFTER DELETE ON members
  FOR EACH ROW EXECUTE FUNCTION keep_an_admin();";

/// `seats`, which both roles write, and `limits`, which `alice` reads and
/// `bob` does not, with `guard()` running `BODY` as `checker`.
const SEATS: &str = "
CREATE ROLE checker BYPASSRLS;
CREATE TABLE limits (org INT PRIMARY KEY, seats INT NOT NULL);
CREATE TABLE seats (id INT PRIMARY KEY, org INT NOT NULL, label TEXT NOT NULL);
CREATE TABLE marks (seat INT);
GRANT SELECT, INSERT, UPDATE, DELETE ON seats TO alice, bob;
GRANT SELECT ON limits TO alice;
GRANT SELECT ON marks TO alice, bob;
GRANT SELECT, INSERT ON limits, seats, marks TO checker;
CREATE FUNCTION guard() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN BODY RETURN NEW; END $$;
ALTER FUNCTION guard() OWNER TO checker;
";

/// Raises where the organization of the seat has no limit.
const CHECK: &str = "IF NOT EXISTS (SELECT 1 FROM public.limits WHERE org = NEW.org) THEN
  RAISE EXCEPTION 'no limit' USING ERRCODE = 'check_violation'; END IF;";

/// Raises on a negative seat, as whoever writes it.
const POSITIVE: &str = "
CREATE FUNCTION positive() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN IF NEW.id < 0 THEN RAISE EXCEPTION 'negative seat'; END IF; RETURN NULL; END $$;
";

const GUARD: &str =
    "CREATE TRIGGER seats_guard AFTER INSERT ON seats FOR EACH ROW EXECUTE FUNCTION guard();";

/// [`SEATS`] with `body` in `guard()`, then `rest`.
fn seats(body: &str, rest: &str) -> BothCatalogs {
    batch(&(SEATS.replace("BODY", body) + rest))
}

fn delivering() -> Pg2SqliteOptions {
    options().with_delivery_function("write_is_exempt")
}

/// The replica of `batch`, holding the limit of organization 1.
fn limited(batch: &BothCatalogs) -> SqliteConnection {
    let script = batch.translate(&delivering());
    let mut connection = hosting(&script.unwrap_or_else(|error| panic!("{error}")));
    deliver(&mut connection, "INSERT INTO limits_rls VALUES (1, 5)");
    connection
}

/// Runs `sql` as `role`, answering the message it fails with.
fn run_as(connection: &mut SqliteConnection, role: &str, sql: &str) -> Result<(), String> {
    authorize(connection, role);
    execute(connection, sql, []).map(|_| ()).map_err(|error| error.to_string())
}

/// Asserts `sql` run as `role` fails with `message`.
fn refused_as(connection: &mut SqliteConnection, role: &str, sql: &str, message: &str) {
    let error = run_as(connection, role, sql).expect_err(sql);
    assert!(error.contains(message), "{error}");
}

/// The reasons the report of `batch` leaves `name` to the server for.
fn left(batch: &BothCatalogs, name: &str) -> Vec<String> {
    batch
        .translate_with_report(&delivering())
        .unwrap_or_else(|error| panic!("{error}"))
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { name: left, reason, .. } if left == name => {
                    Some(reason)
                }
                _ => None,
            }
        })
        .collect()
}

/// A replica of [`MEMBERS`] holding a plain member of organization 1, whose
/// admin the server holds alone.
fn replica() -> SqliteConnection {
    let script = batch(MEMBERS).translate(&delivering());
    let mut connection = hosting(&script.unwrap_or_else(|error| panic!("{error}")));
    deliver(&mut connection, "INSERT INTO members_rls (org, member, admin) VALUES (1, 1, false)");
    connection
}

#[test]
fn a_role_reading_every_row_is_checked_and_the_other_left_to_the_server() {
    const LEAVE: &str = "DELETE FROM members WHERE member = 1";
    let mut connection = replica();
    authorize(&mut connection, "alice");
    let refused = execute(&mut connection, LEAVE, []).expect_err("alice reads every member");
    assert!(refused.to_string().contains("would lose its last admin"), "{refused}");
    authorize(&mut connection, "bob");
    execute(&mut connection, LEAVE, []).expect("the server holds the admin");
}

#[test]
fn the_report_names_the_role_left_to_the_server() {
    let reasons = left(&batch(MEMBERS), "members_keep_admin");
    let [reason] = reasons.as_slice() else { panic!("one report: {reasons:?}") };
    assert!(reason.contains("'bob'") && reason.contains("members_own"), "{reason}");
    assert!(!reason.contains("'alice'"), "{reason}");
}

#[test]
fn each_role_left_to_the_server_is_named_with_its_reason() {
    let policy = "ALTER TABLE limits ENABLE ROW LEVEL SECURITY;
        CREATE POLICY few ON limits TO alice USING (org = 1);";
    let batch = seats(CHECK, &format!("{policy}{GUARD}"));
    let reasons = left(&batch, "seats_guard");
    let [reason] = reasons.as_slice() else { panic!("one report: {reasons:?}") };
    let (alice, bob) = reason.split_once("for the acting role 'bob'").expect("bob is named");
    assert!(alice.contains("'alice'") && alice.contains("few"), "{reason}");
    assert!(bob.contains("the replica holds for other roles"), "{reason}");
    let mut connection = limited(&batch);
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 2, 'a')").expect("alice");
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (2, 2, 'b')").expect("bob");
}

#[test]
fn a_role_never_receiving_the_table_read_skips_the_trigger_alone() {
    let mut connection = limited(&seats(
        CHECK,
        &format!(
            "{GUARD}{POSITIVE}
        CREATE TRIGGER seats_positive AFTER INSERT ON seats
          FOR EACH ROW EXECUTE FUNCTION positive();"
        ),
    ));
    refused_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 2, 'a')", "no limit");
    refused_as(&mut connection, "alice", "INSERT INTO seats VALUES (-1, 1, 'a')", "negative seat");
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 1, 'a')").expect("a limit");
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (2, 2, 'b')").expect("the server's");
    refused_as(&mut connection, "bob", "INSERT INTO seats VALUES (-2, 1, 'b')", "negative seat");
}

#[test]
fn a_deferred_trigger_checks_the_roles_it_runs_for_at_commit() {
    let batch = seats(
        CHECK,
        "CREATE CONSTRAINT TRIGGER seats_guard AFTER INSERT ON seats
         DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION guard();",
    );
    let script = batch.translate(&delivering()).expect("translate");
    let commit: Vec<String> = script.before_commit.iter().map(ToString::to_string).collect();
    let mut connection = limited(&batch);
    authorize(&mut connection, "alice");
    let refused = transaction(&mut connection, &commit, "INSERT INTO seats VALUES (1, 2, 'a')")
        .expect_err("no limit at commit");
    assert!(refused.to_string().contains("no limit"), "{refused}");
    authorize(&mut connection, "bob");
    transaction(&mut connection, &commit, "INSERT INTO seats VALUES (2, 2, 'b')")
        .expect("left to the server");
}

#[test]
fn a_replacing_trigger_binds_the_role_the_replaced_one_left_out() {
    let mut connection = limited(&seats(
        CHECK,
        &format!(
            "{GUARD}{POSITIVE}
             CREATE OR REPLACE TRIGGER seats_guard AFTER INSERT ON seats
               FOR EACH ROW EXECUTE FUNCTION positive();"
        ),
    ));
    for role in ["alice", "bob"] {
        refused_as(&mut connection, role, "INSERT INTO seats VALUES (-1, 2, 'a')", "negative seat");
    }
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 2, 'a')").expect("replaced");
}

/// Fills the label from the limit of the organization.
const FILLING: &str =
    "NEW.label := (SELECT 'n' || l.seats FROM public.limits l WHERE l.org = NEW.org);";

const FILL: &str =
    "CREATE TRIGGER seats_guard BEFORE INSERT ON seats FOR EACH ROW EXECUTE FUNCTION guard();";

#[test]
fn a_column_is_filled_and_judged_for_the_roles_the_trigger_runs_for() {
    let mut connection = limited(&seats(FILLING, FILL));
    run_as(&mut connection, "alice", "INSERT INTO seats (id, org) VALUES (1, 1)").expect("filled");
    let label: String =
        query_value(&mut connection, "SELECT label FROM seats WHERE id = 1", []).expect("label");
    assert_eq!(label, "n5");
    let null = "null value in column";
    refused_as(&mut connection, "alice", "INSERT INTO seats (id, org) VALUES (2, 2)", null);
    run_as(&mut connection, "bob", "INSERT INTO seats (id, org) VALUES (3, 2)").expect("unfilled");
    for role in ["alice", "bob"] {
        refused_as(&mut connection, role, "UPDATE seats SET label = NULL WHERE id = 1", null);
    }
}

#[test]
fn a_returned_column_filled_for_some_roles_is_refused() {
    let returning = |column: &str| {
        let insert = format!(
            "INSERT INTO limits VALUES (1, 5);
             INSERT INTO seats (id, org) VALUES (1, 1) RETURNING {column};"
        );
        SEATS.replace("BODY", FILLING) + FILL + &insert
    };
    let refused = refusal(&returning("label"), &delivering());
    assert!(refused.contains("RETURNING reads label"), "{refused}");
    assert!(refused.contains("seats_guard"), "{refused}");
    batch(&returning("id")).translate(&delivering()).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn a_policy_reads_the_filled_column_for_the_roles_the_trigger_runs_for() {
    let batch = seats(
        FILLING,
        &format!(
            "{FILL}
             ALTER TABLE seats ENABLE ROW LEVEL SECURITY;
             CREATE POLICY seen ON seats FOR SELECT USING (true);
             CREATE POLICY labelled ON seats FOR INSERT WITH CHECK (label = 'n5');"
        ),
    );
    let mut connection = limited(&batch);
    deliver(&mut connection, "INSERT INTO limits_rls VALUES (2, 6)");
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 1, 'n5')").expect("n5");
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (2, 2, 'n6')")
        .expect_err("n6 fails the policy");
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (3, 2, 'n6')")
        .expect("the server judges the label it fills");
}

#[test]
fn a_body_writes_a_table_for_the_roles_receiving_it() {
    let written = "INSERT INTO public.limits VALUES (NEW.org, 1);";
    let invoker = format!(
        "GRANT INSERT ON limits TO alice, bob;
         CREATE FUNCTION writing() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {written} RETURN NULL; END $$;
         CREATE TRIGGER seats_guard AFTER INSERT ON seats
           FOR EACH ROW EXECUTE FUNCTION writing();"
    );
    for batch in [seats(written, GUARD), seats("", &invoker)] {
        let mut connection = limited(&batch);
        run_as(&mut connection, "bob", "INSERT INTO seats VALUES (1, 2, 'b')").expect("bob");
        authorize(&mut connection, "alice");
        assert_eq!(count(&mut connection, "SELECT count(*) FROM limits WHERE org = 2"), 0);
        run_as(&mut connection, "alice", "INSERT INTO seats VALUES (2, 3, 'a')").expect("alice");
        assert_eq!(count(&mut connection, "SELECT count(*) FROM limits WHERE org = 3"), 1);
    }
}

/// Marks the seat where its organization has a limit.
const MARK: &str =
    "INSERT INTO public.marks SELECT NEW.id FROM public.limits l WHERE l.org = NEW.org;";

#[test]
fn a_body_copying_from_a_table_some_role_lacks_runs_for_every_role() {
    let batch = seats(MARK, GUARD);
    let mut connection = limited(&batch);
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (1, 1, 'b')").expect("bob");
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (2, 1, 'a')").expect("alice");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM marks WHERE seat = 2"), 1);
    assert_eq!(left(&batch, "seats_guard"), Vec::<String>::new());

    let unread = seats(MARK, &format!("REVOKE SELECT ON limits FROM alice; {GUARD}"));
    let script = unread.translate(&delivering()).unwrap_or_else(|error| panic!("{error}"));
    let mut connection = hosting(&script);
    for (role, seat) in [("alice", 1), ("bob", 2)] {
        run_as(&mut connection, role, &format!("INSERT INTO seats VALUES ({seat}, 1, 's')"))
            .expect(role);
    }
    assert_eq!(count(&mut connection, "SELECT count(*) FROM marks"), 0);
    assert_eq!(left(&unread, "seats_guard"), Vec::<String>::new());
}

/// The seats marked, an unknown one as `none`, in order.
fn marked(connection: &mut SqliteConnection) -> String {
    query_value(
        connection,
        "SELECT coalesce(group_concat(coalesce(seat, 'none')), '') FROM marks",
        [],
    )
    .expect("marks")
}

/// Asserts a `guard()` running `body` writes `marked` for `alice` alone, `bob`
/// reading no limit, with `prepared` declared before the trigger and the
/// `marks` of `held` delivered.
fn marks_for_alice_alone(body: &str, prepared: &str, held: Option<i32>, expected: &str) {
    let batch = seats(body, &format!("{prepared}{GUARD}"));
    let reasons = left(&batch, "seats_guard");
    let [reason] = reasons.as_slice() else { panic!("one report for {body}: {reasons:?}") };
    assert!(reason.contains("'bob'") && !reason.contains("'alice'"), "{body}: {reason}");
    let mut connection = limited(&batch);
    let before = held.map_or_else(String::new, |seat| {
        deliver(&mut connection, &format!("INSERT INTO marks VALUES ({seat})"));
        seat.to_string()
    });
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (1, 1, 'b')").expect(body);
    assert_eq!(marked(&mut connection), before, "bob: {body}");
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (2, 1, 'a')").expect(body);
    assert_eq!(marked(&mut connection), expected, "alice: {body}");
}

#[test]
fn a_value_inserted_from_a_table_some_role_lacks_is_left_to_the_server_for_it() {
    for source in [
        "VALUES ((SELECT max(l.seats) FROM public.limits l))",
        "SELECT (SELECT l.seats FROM public.limits l WHERE l.org = NEW.org)",
        "SELECT max(l.seats) FROM public.limits l",
        "SELECT l.seats FROM (SELECT NEW.org AS org) n
           LEFT JOIN public.limits l ON l.org = n.org",
        "SELECT l.seats FROM ((SELECT NEW.org AS org) n
           LEFT JOIN public.limits l ON l.org = n.org)",
        "SELECT l.seats FROM (SELECT 1 AS one) o JOIN public.limits l ON o.one = l.org
           RIGHT JOIN (SELECT NEW.org AS org) n ON l.org = n.org",
        "SELECT l.seats FROM (SELECT NEW.org AS org) n
           FULL JOIN public.limits l ON l.org = n.org",
        "SELECT NEW.id WHERE NEW.id < 0 UNION ALL SELECT max(l.seats) FROM public.limits l",
        "(SELECT max(l.seats) FROM public.limits l)",
        "SELECT t.most FROM (SELECT max(l.seats) AS most FROM public.limits l) t",
        "WITH top AS (SELECT max(l.seats) AS most FROM public.limits l) SELECT most FROM top",
        "WITH held AS (SELECT l.seats FROM public.limits l)
           SELECT (SELECT max(h.seats) FROM held h)",
    ] {
        marks_for_alice_alone(&format!("INSERT INTO public.marks {source};"), "", None, "5");
    }
    for view in [
        "CREATE VIEW tops AS SELECT max(seats) AS most FROM limits;",
        "CREATE VIEW tops (most) AS SELECT max(seats) FROM limits;",
    ] {
        marks_for_alice_alone(
            "INSERT INTO public.marks SELECT t.most FROM public.tops t;",
            &format!("{view} GRANT SELECT ON tops TO checker;"),
            None,
            "5",
        );
    }
}

#[test]
fn a_value_updated_from_a_table_some_role_lacks_is_left_to_the_server_for_it() {
    let prepared = "CREATE UNIQUE INDEX marks_seat ON marks (seat);
        GRANT UPDATE ON marks TO checker;";
    for body in [
        "UPDATE public.marks SET seat = (SELECT max(l.seats) FROM public.limits l);",
        "UPDATE public.marks SET seat = t.most
           FROM (SELECT max(l.seats) AS most FROM public.limits l) t;",
        "INSERT INTO public.marks VALUES (1) ON CONFLICT (seat)
           DO UPDATE SET seat = (SELECT max(l.seats) FROM public.limits l);",
    ] {
        marks_for_alice_alone(body, prepared, Some(1), "5");
    }
}

/// Conditions that hold where `limits` has no row of seat count 5, and so for
/// `bob` alone.
const ABSENT: [&str; 16] = [
    "NOT EXISTS (SELECT 1 FROM public.limits l)",
    "NOT (EXISTS (SELECT 1 FROM public.limits l LIMIT 1))",
    "NOT (NEW.id < 0 OR EXISTS (SELECT 1 FROM public.limits l))",
    "5 NOT IN (SELECT l.seats FROM public.limits l)",
    "NOT 5 IN (SELECT l.seats FROM public.limits l)",
    "NOT 5 = ANY (SELECT l.seats FROM public.limits l)",
    "5 <> ALL (SELECT l.seats FROM public.limits l)",
    "(SELECT count(*) FROM public.limits l) = 0",
    "0 = (SELECT count(*) FROM public.limits l)",
    "(SELECT l.seats FROM public.limits l WHERE l.org = NEW.org) IS NULL",
    "NOT (SELECT l.seats FROM public.limits l WHERE l.org = NEW.org) IS NOT NULL",
    "coalesce((SELECT l.seats FROM public.limits l WHERE l.org = NEW.org), 0) = 0",
    "NEW.id IN (SELECT n.id FROM (SELECT NEW.id AS id) n
       LEFT JOIN (SELECT 1 AS one) o ON EXISTS (SELECT 1 FROM public.limits l)
       WHERE o.one IS NULL)",
    "0 < (SELECT v.place FROM (SELECT 0 AS place FROM public.limits l UNION ALL SELECT 1) v
       ORDER BY v.place LIMIT 1)",
    "NOT EXISTS (SELECT 1 FROM (SELECT l.seats FROM public.limits l) t)",
    "EXISTS (SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM public.limits l))",
];

/// Conditions that hold only where `limits` has a row.
const PRESENT: [&str; 10] = [
    "EXISTS (SELECT 1 FROM public.limits l LIMIT 1)",
    "NOT NOT EXISTS (SELECT 1 FROM public.limits l)",
    "NEW.id > 0 AND 5 IN (SELECT l.seats FROM public.limits l)",
    "5 = ANY (SELECT l.seats FROM public.limits l)",
    "NOT 6 <> ALL (SELECT 6 FROM public.limits l)",
    "(SELECT l.seats FROM public.limits l WHERE l.org = NEW.org) = 5",
    "5 = ((SELECT l.seats FROM public.limits l WHERE l.org = NEW.org))",
    "NOT (SELECT l.seats FROM public.limits l WHERE l.org = NEW.org) = 6",
    "(SELECT l.seats FROM public.limits l WHERE l.org = NEW.org) IS NOT NULL",
    "NOT EXISTS (SELECT 1 WHERE NOT EXISTS (SELECT 1 FROM public.limits l))",
];

/// Asserts a `guard()` running `body` changes no mark of 5 on the replica of
/// `bob`, which holds no limit, and that the replica of `alice`, which holds
/// the limit, writes as the server does. The trigger is left to the server for
/// `bob` unless it `stays`.
fn unread_limits_change_nothing(body: &str, prepared: &str, stays: bool) {
    let batch = seats(body, &format!("{prepared}{GUARD}"));
    let reasons = left(&batch, "seats_guard");
    if stays {
        assert_eq!(reasons, Vec::<String>::new(), "{body}");
    } else {
        let [reason] = reasons.as_slice() else { panic!("one report for {body}: {reasons:?}") };
        assert!(reason.contains("'bob'") && !reason.contains("'alice'"), "{body}: {reason}");
    }
    let script = batch.translate(&delivering()).unwrap_or_else(|error| panic!("{error}"));
    let served = if stays { "5,1" } else { "5" };
    for (role, expected) in [("bob", "5"), ("alice", served)] {
        let mut connection = hosting(&script);
        if role == "alice" {
            deliver(&mut connection, "INSERT INTO limits_rls VALUES (1, 5)");
        }
        deliver(&mut connection, "INSERT INTO marks VALUES (5)");
        run_as(&mut connection, role, "INSERT INTO seats VALUES (1, 1, 's')").expect(body);
        assert_eq!(marked(&mut connection), expected, "{role}: {body}");
    }
}

#[test]
fn a_row_written_for_want_of_rows_some_role_lacks_is_left_to_the_server_for_it() {
    for condition in ABSENT {
        let body = format!("INSERT INTO public.marks SELECT NEW.id WHERE {condition};");
        unread_limits_change_nothing(&body, "", false);
    }
    for source in [
        "SELECT NEW.id EXCEPT SELECT NEW.id FROM public.limits l",
        "SELECT n.id FROM (SELECT NEW.id AS id) n
           JOIN (SELECT 1 AS one) o ON NOT EXISTS (SELECT 1 FROM public.limits l)",
        "WITH held AS (SELECT l.org FROM public.limits l)
           SELECT NEW.id WHERE NOT EXISTS (SELECT 1 FROM held h)",
        "WITH free AS (SELECT NEW.id AS id WHERE NOT EXISTS (SELECT 1 FROM public.limits l))
           SELECT f.id FROM free f",
    ] {
        unread_limits_change_nothing(&format!("INSERT INTO public.marks {source};"), "", false);
    }
    let view = "CREATE VIEW held AS SELECT org FROM limits; GRANT SELECT ON held TO checker;";
    let body = "INSERT INTO public.marks SELECT NEW.id
                  WHERE NOT EXISTS (SELECT 1 FROM public.held h);";
    unread_limits_change_nothing(body, view, false);
}

#[test]
fn a_row_changed_for_want_of_rows_some_role_lacks_is_left_to_the_server_for_it() {
    let prepared = "CREATE UNIQUE INDEX marks_seat ON marks (seat);
        GRANT UPDATE, DELETE ON marks TO checker;";
    for body in [
        "DELETE FROM public.marks WHERE seat NOT IN (SELECT l.seats FROM public.limits l);",
        "UPDATE public.marks SET seat = 9
           WHERE NOT EXISTS (SELECT 1 FROM public.limits l WHERE l.seats = marks.seat);",
        "INSERT INTO public.marks VALUES (5) ON CONFLICT (seat) DO UPDATE SET seat = 9
           WHERE NOT EXISTS (SELECT 1 FROM public.limits l);",
    ] {
        unread_limits_change_nothing(body, prepared, false);
    }
}

#[test]
fn a_row_written_only_for_rows_found_keeps_the_trigger() {
    for condition in PRESENT {
        let body = format!("INSERT INTO public.marks SELECT NEW.id WHERE {condition};");
        unread_limits_change_nothing(&body, "", true);
    }
}

#[test]
fn a_value_written_where_the_role_receives_no_row_keeps_the_trigger() {
    let batch = seats(
        "INSERT INTO public.audit VALUES ((SELECT max(l.seats) FROM public.limits l));
         INSERT INTO public.marks VALUES (NEW.id);",
        &format!(
            "CREATE TABLE audit (seats INT);
             GRANT SELECT ON audit TO alice;
             GRANT INSERT ON audit TO checker;{GUARD}"
        ),
    );
    assert_eq!(left(&batch, "seats_guard"), Vec::<String>::new());
    let mut connection = limited(&batch);
    run_as(&mut connection, "bob", "INSERT INTO seats VALUES (1, 1, 'b')").expect("bob");
    assert_eq!(marked(&mut connection), "1");
    authorize(&mut connection, "alice");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM audit"), 0);
    run_as(&mut connection, "alice", "INSERT INTO seats VALUES (2, 1, 'a')").expect("alice");
    assert_eq!(count(&mut connection, "SELECT seats FROM audit"), 5);
}

#[test]
fn a_value_written_from_rows_a_policy_hides_is_left_to_the_server() {
    let policy = "ALTER TABLE limits ENABLE ROW LEVEL SECURITY;
        CREATE POLICY few ON limits TO alice USING (org = 1);";
    let most = "INSERT INTO public.marks VALUES ((SELECT max(l.seats) FROM public.limits l));";
    let reasons = left(&seats(most, &format!("{policy}{GUARD}")), "seats_guard");
    let [reason] = reasons.as_slice() else { panic!("one report: {reasons:?}") };
    let (alice, _) = reason.split_once("for the acting role 'bob'").expect("bob is named");
    assert!(alice.contains("'alice'") && alice.contains("few"), "{reason}");
}

#[test]
fn a_write_is_judged_for_the_roles_that_fire_its_trigger_alone() {
    let founding = "
CREATE ROLE founder BYPASSRLS;
CREATE TABLE teams (id INT PRIMARY KEY);
CREATE TABLE grants (team INT NOT NULL);
CREATE TABLE founded (team INT NOT NULL);
GRANT SELECT, INSERT ON teams TO alice;
GRANT SELECT ON teams TO bob;
GRANT SELECT ON grants TO alice;
GRANT SELECT ON founded TO alice, bob;
GRANT INSERT ON grants, founded TO founder;
CREATE FUNCTION grant_team() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN INSERT INTO public.grants VALUES (NEW.id); RETURN NULL; END $$;
ALTER FUNCTION grant_team() OWNER TO founder;
CREATE FUNCTION found_team() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN INSERT INTO public.founded VALUES (NEW.team); RETURN NULL; END $$;
ALTER FUNCTION found_team() OWNER TO founder;
CREATE TRIGGER teams_granted AFTER INSERT ON teams
  FOR EACH ROW EXECUTE FUNCTION grant_team();
CREATE TRIGGER grants_founded AFTER INSERT ON grants
  FOR EACH ROW EXECUTE FUNCTION found_team();";
    let script = batch(founding).translate(&delivering());
    let mut connection = hosting(&script.unwrap_or_else(|error| panic!("{error}")));
    run_as(&mut connection, "alice", "INSERT INTO teams VALUES (1)").expect("alice founds a team");
    assert_eq!(count(&mut connection, "SELECT count(*) FROM founded WHERE team = 1"), 1);
    refused_as(&mut connection, "bob", "INSERT INTO teams VALUES (2)", "not authorized");

    let firing = batch(&format!("{founding} GRANT INSERT ON teams TO bob;"));
    let error = firing.translate(&delivering()).expect_err("bob fires the trigger too");
    assert!(error.to_string().contains("grants_founded"), "{error}");
}

#[test]
fn found_after_a_write_made_for_some_roles_is_refused() {
    let batch = seats(
        "INSERT INTO public.limits VALUES (NEW.org, 1);
         IF NOT FOUND THEN RAISE EXCEPTION 'unwritten'; END IF;",
        GUARD,
    );
    let refused = batch.translate(&delivering()).expect_err("FOUND differs by role").to_string();
    assert!(refused.contains("some acting role reads no row"), "{refused}");
}

/// The triggers the report of `batch` says read what `seats_guard` writes.
fn stale_readers(batch: &BothCatalogs) -> Vec<String> {
    batch
        .translate_with_report(&delivering())
        .unwrap_or_else(|error| panic!("{error}"))
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::ReadsLeftToServer { constructs, writer_name, .. }
                    if writer_name == "seats_guard" =>
                {
                    Some(constructs.into_iter().map(|reader| reader.name))
                }
                _ => None,
            }
        })
        .flatten()
        .collect()
}

#[test]
fn a_reader_is_reported_when_a_role_it_runs_for_lacks_the_write() {
    let marking = format!("{CHECK} INSERT INTO public.marks VALUES (NEW.id);");
    let reader = |security: &str, limit: &str| {
        format!(
            "{GUARD}
             CREATE FUNCTION reading() RETURNS trigger LANGUAGE plpgsql {security} AS $$
             BEGIN IF NOT EXISTS (SELECT 1 FROM public.marks WHERE seat = NEW.id) {limit} THEN
               RAISE EXCEPTION 'unmarked'; END IF; RETURN NULL; END $$;
             CREATE TRIGGER seats_reading AFTER UPDATE ON seats
               FOR EACH ROW EXECUTE FUNCTION reading();"
        )
    };
    assert_eq!(stale_readers(&seats(&marking, &reader("", ""))), ["seats_reading"]);
    let split = reader(
        "SECURITY DEFINER SET search_path = ''",
        "OR NOT EXISTS (SELECT 1 FROM public.limits WHERE org = NEW.org)",
    ) + "ALTER FUNCTION reading() OWNER TO checker;";
    assert_eq!(stale_readers(&seats(&marking, &split)), Vec::<String>::new());
}

#[test]
fn the_keys_a_definer_function_writes_are_checked_whichever_role_calls_it() {
    let batch = batch(
        "CREATE ROLE checker BYPASSRLS;
         CREATE TABLE parents (id INT PRIMARY KEY);
         CREATE TABLE children (id INT PRIMARY KEY, parent INT REFERENCES parents (id));
         CREATE TABLE events (id INT PRIMARY KEY);
         GRANT SELECT, INSERT, DELETE ON parents, children, events TO alice, bob, checker;
         CREATE FUNCTION adopt(child INT) RETURNS void
         LANGUAGE sql SECURITY DEFINER SET search_path = ''
         AS 'INSERT INTO public.children VALUES (child, 1)';
         ALTER FUNCTION adopt(INT) OWNER TO checker;
         REVOKE EXECUTE ON FUNCTION adopt(INT) FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION adopt(INT) TO bob;
         CREATE FUNCTION clearing() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN DELETE FROM parents; DELETE FROM children; RETURN NULL; END $$;
         CREATE TRIGGER events_clear AFTER INSERT ON events
           FOR EACH ROW EXECUTE FUNCTION clearing();",
    );
    let options = delivering().with_user_defined_functions(["adopt"]);
    batch.translate(&options).unwrap_or_else(|error| panic!("{error}"));
}

#[test]
fn a_trigger_left_to_the_server_for_every_role_firing_it_is_left_off() {
    let policy = "REVOKE INSERT ON seats FROM bob;
        ALTER TABLE limits ENABLE ROW LEVEL SECURITY;
        CREATE POLICY few ON limits TO alice USING (org = 1);";
    let batch = seats(CHECK, &format!("{policy}{GUARD}"));
    let script = batch.translate(&delivering()).unwrap_or_else(|error| panic!("{error}"));
    assert!(script.iter().all(|statement| !statement.to_string().contains("no limit")));
    assert_eq!(left(&batch, "seats_guard").len(), 1);
    run_as(&mut limited(&batch), "alice", "INSERT INTO seats VALUES (1, 2, 'a')").expect("alice");

    let dropped = seats(CHECK, &format!("{policy}{GUARD} DROP TRIGGER seats_guard ON seats;"));
    limited(&dropped);

    let checked = seats(CHECK, &format!("REVOKE INSERT ON seats FROM bob; {GUARD}"));
    let mut connection = limited(&checked);
    refused_as(&mut connection, "alice", "INSERT INTO seats VALUES (1, 2, 'a')", "no limit");
}

#[test]
fn a_stamp_beside_a_split_trigger_is_computed_before_the_row_is_stored() {
    let stamp = "ALTER TABLE seats ENABLE ROW LEVEL SECURITY;
        CREATE POLICY seats_all ON seats TO alice, bob USING (true);
        CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.label := 'stamped'; RETURN NEW; END $$;
        CREATE TRIGGER seats_stamp BEFORE INSERT ON seats FOR EACH ROW EXECUTE FUNCTION stamp();";
    let batch = seats(CHECK, &format!("{stamp}{GUARD}"));
    assert_eq!(left(&batch, "seats_guard").len(), 1, "bob leaves the guard to the server");
    let mut connection = limited(&batch);
    for (role, id) in [("alice", 1), ("bob", 2)] {
        run_as(&mut connection, role, &format!("INSERT INTO seats VALUES ({id}, 1, 'mine')"))
            .expect("the organization has a limit");
        let label: String =
            query_value(&mut connection, &format!("SELECT label FROM seats WHERE id = {id}"), [])
                .expect("read the row");
        assert_eq!(label, "stamped", "{role}");
    }
    let past = execute(&mut connection, "INSERT INTO seats_rls VALUES (3, 1, 'mine')", [])
        .expect_err("the row holds no stamp");
    assert!(past.to_string().contains("seats_stamp"), "{past}");
}
