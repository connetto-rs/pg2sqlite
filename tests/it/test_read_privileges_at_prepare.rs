//! A read the connection's role holds no `SELECT` for, refused while SQLite
//! prepares it, on one replica every acting role shares.
//!
//! PostgreSQL checks the role running a statement on every relation the
//! statement names, and the owner of a view or of a `SECURITY DEFINER`
//! function on what its body names. The answers are PostgreSQL 18's for the
//! same grants.

use core::cell::RefCell;

use diesel::{connection::SimpleConnection, prelude::*, result::Error as DieselError};
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};
use pg2sqlite_runtime::statement_refusals::Authorizer;
use sql_traits::structs::Deployment;
use sqlstate::pg;

use crate::helpers::{self, catalogs::BothCatalogs, raw_query::query_value};

diesel::define_sql_function! {
    /// The role the connection acts as.
    fn request_role() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::define_sql_function! {
    /// Whether the test is loading rows past the replica's guards.
    fn loading_rows() -> diesel::sql_types::Bool;
}

thread_local! {
    static ROLE: RefCell<Option<String>> = const { RefCell::new(None) };
}

const SCHEMA: &str = "
CREATE ROLE gateway;
CREATE ROLE reader;
CREATE ROLE partial;
CREATE ROLE blind;
CREATE ROLE keeper;
CREATE TABLE entries (id INT PRIMARY KEY, body TEXT, hidden TEXT);
GRANT SELECT ON entries TO reader, partial, blind;
GRANT SELECT, INSERT, UPDATE, DELETE ON entries TO keeper;
CREATE VIEW entry_view AS SELECT id, body, hidden FROM entries;
ALTER VIEW entry_view OWNER TO keeper;
GRANT SELECT, UPDATE, DELETE ON entry_view TO reader;
GRANT SELECT (id, body), UPDATE, DELETE ON entry_view TO partial;
GRANT UPDATE, DELETE ON entry_view TO blind;
CREATE VIEW overview AS SELECT id, hidden FROM entry_view;
ALTER VIEW overview OWNER TO keeper;
CREATE VIEW counted AS
  SELECT id FROM entries WHERE (SELECT count(*) FROM entry_view) > 0;
ALTER VIEW counted OWNER TO keeper;
CREATE VIEW gathered AS WITH kept AS (SELECT * FROM entry_view) SELECT id FROM kept;
ALTER VIEW gathered OWNER TO keeper;
CREATE VIEW as_caller WITH (security_invoker = true) AS SELECT id, hidden FROM entry_view;
GRANT SELECT ON overview, counted, gathered, as_caller TO reader, partial, blind;
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(
            Deployment::new("gateway", ["reader", "partial", "blind"], [])
                .expect("a valid deployment"),
        )
        .with_runtime_role_function("request_role")
        .with_rls_exemption_function("loading_rows")
        .with_rls_audit_table_name("rls_audit")
}

/// A replica of [`SCHEMA`] and `more` holding one entry, no authorizer
/// installed yet.
fn replica(more: &str) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(SCHEMA)
        .and_then(|batch| batch.sql(more))
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("{error}"));
    let mut connection = helpers::establish_connection();
    request_role_utils::register_nondeterministic_impl(&mut connection, || {
        ROLE.with_borrow(Clone::clone)
    })
    .expect("register request_role");
    loading_rows_utils::register_nondeterministic_impl(&mut connection, || {
        ROLE.with_borrow(Option::is_none)
    })
    .expect("register loading_rows");
    ROLE.set(None);
    script.register_functions(&mut connection).expect("register the helpers");
    for statement in script.iter() {
        connection
            .batch_execute(&statement.to_string())
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Makes `connection` act as `role` under the authorizer of its refusals.
fn act_as(connection: &mut SqliteConnection, role: &str) -> Authorizer {
    ROLE.set(Some(role.to_owned()));
    connection.remove_authorizer();
    let authorizer = Authorizer::load(connection, role).expect("a declared role");
    authorizer.install(connection);
    authorizer
}

/// PostgreSQL's refusal of `statement`, prepared and not run, `None` when it
/// prepares.
fn refusal(
    connection: &mut SqliteConnection,
    authorizer: &Authorizer,
    statement: &str,
) -> Option<String> {
    let error = connection.batch_execute(&format!("EXPLAIN {statement}")).err()?;
    let message = authorizer.refusal(&error).unwrap_or_else(|| panic!("`{statement}`: {error}"));
    let refused = postgres_error(&message).unwrap_or_else(|| panic!("`{statement}`: {message}"));
    assert_eq!(refused.sqlstate(), pg::INSUFFICIENT_PRIVILEGE, "`{statement}`");
    Some(refused.message().to_owned())
}

fn assert_verdicts(
    connection: &mut SqliteConnection,
    role: &str,
    refused: &[&str],
    allowed: &[&str],
) {
    let authorizer = act_as(connection, role);
    for statement in refused {
        assert_eq!(
            refusal(connection, &authorizer, statement).as_deref(),
            Some("permission denied for view entry_view"),
            "{role} running `{statement}`"
        );
    }
    for statement in allowed {
        assert_eq!(
            refusal(connection, &authorizer, statement),
            None,
            "{role} running `{statement}`"
        );
    }
}

#[test]
fn a_view_the_role_may_not_read_is_refused_wherever_the_statement_names_it() {
    let mut connection = replica("");
    let reads = [
        "SELECT id FROM entry_view",
        "SELECT * FROM entry_view",
        "SELECT count(*) FROM entry_view",
        "SELECT 1 FROM entry_view",
        "SELECT id FROM entries WHERE EXISTS (SELECT 1 FROM entry_view)",
        "WITH kept AS (SELECT * FROM entry_view) SELECT id FROM kept",
        "WITH kept AS (SELECT count(*) AS total FROM entry_view) SELECT total FROM kept",
        "SELECT id FROM as_caller",
        "UPDATE entry_view SET body = 'b' WHERE id = 1",
        "UPDATE entry_view SET body = hidden",
        "UPDATE entry_view SET body = 'b' RETURNING id",
        "DELETE FROM entry_view WHERE id = 1",
        "DELETE FROM entry_view WHERE id IN (SELECT id FROM entry_view)",
    ];
    assert_verdicts(&mut connection, "blind", &reads, &["SELECT id FROM entries"]);
    assert_verdicts(&mut connection, "reader", &[], &reads);
}

#[test]
fn a_write_reading_nothing_needs_no_select() {
    let mut connection = replica("");
    let writes = ["UPDATE entry_view SET body = 'b'", "DELETE FROM entry_view"];
    for role in ["blind", "partial", "reader"] {
        assert_verdicts(&mut connection, role, &[], &writes);
    }
    assert_verdicts(
        &mut connection,
        "blind",
        &["SELECT count(*) FROM entry_view"],
        &["DELETE FROM entry_view"],
    );
}

#[test]
fn a_column_the_role_may_not_read_is_refused() {
    let mut connection = replica("");
    assert_verdicts(
        &mut connection,
        "partial",
        &[
            "SELECT hidden FROM entry_view",
            "SELECT HIDDEN FROM Entry_View",
            "SELECT * FROM entry_view",
            "WITH kept AS (SELECT hidden FROM entry_view) SELECT 1 FROM kept",
            "SELECT id FROM as_caller",
            "UPDATE entry_view SET body = 'b' WHERE hidden = 'h'",
            "DELETE FROM entry_view WHERE hidden = 'h'",
            "DELETE FROM entry_view RETURNING hidden",
        ],
        &[
            "SELECT id, body FROM entry_view",
            "SELECT count(*) FROM entry_view",
            "UPDATE entry_view SET body = 'b' WHERE id = 1",
            "DELETE FROM entry_view WHERE body = 'b' RETURNING id",
        ],
    );
}

#[test]
fn a_view_reads_as_its_owner_what_the_role_may_not() {
    let mut connection = replica("");
    connection
        .batch_execute("INSERT INTO entries (id, body, hidden) VALUES (1, 'b', 'h')")
        .expect("seed");
    for role in ["blind", "partial", "reader"] {
        act_as(&mut connection, role);
        for view in ["overview", "counted", "gathered"] {
            for query in [format!("SELECT count(*) FROM {view}"), format!("SELECT id FROM {view}")]
            {
                let read: i64 = query_value(&mut connection, &query, [])
                    .unwrap_or_else(|error| panic!("{role} running `{query}`: {error}"));
                assert_eq!(read, 1, "{role} running `{query}`");
            }
        }
    }
}

#[test]
fn a_definer_body_reads_as_its_owner_what_the_role_may_not() {
    let mut connection = replica(
        "CREATE TABLE marks (id INT PRIMARY KEY);
         CREATE TABLE tallies (mark INT PRIMARY KEY, entries BIGINT NOT NULL, latest INT);
         GRANT SELECT, INSERT ON marks TO reader, partial, blind;
         GRANT SELECT ON tallies TO reader, partial, blind;
         GRANT INSERT ON tallies TO keeper;
         CREATE FUNCTION tally() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
         BEGIN
           INSERT INTO public.tallies (mark, entries, latest)
           VALUES (NEW.id, (SELECT count(*) FROM public.entry_view),
             (SELECT max(entry_view.id) FROM public.entry_view));
           RETURN NULL;
         END
         $$;
         ALTER FUNCTION tally() OWNER TO keeper;
         CREATE TRIGGER marks_tallied AFTER INSERT ON marks
           FOR EACH ROW EXECUTE FUNCTION tally();
         CREATE FUNCTION is_entry(wanted int) RETURNS boolean LANGUAGE sql STABLE
           SECURITY DEFINER SET search_path = ''
           AS $$ SELECT EXISTS (SELECT 1 FROM public.entry_view WHERE id = wanted) $$;
         ALTER FUNCTION is_entry(int) OWNER TO keeper;
         CREATE VIEW known WITH (security_invoker = true) AS
           SELECT id FROM entries WHERE is_entry(id);
         GRANT SELECT ON known TO reader, partial, blind;",
    );
    connection
        .batch_execute("INSERT INTO entries (id, body, hidden) VALUES (7, 'b', 'h')")
        .expect("seed");
    for (mark, role) in [(1, "blind"), (2, "partial"), (3, "reader")] {
        act_as(&mut connection, role);
        connection
            .batch_execute(&format!("INSERT INTO marks (id) VALUES ({mark})"))
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        let tallied: i64 = query_value(
            &mut connection,
            &format!("SELECT entries * 100 + latest FROM tallies WHERE mark = {mark}"),
            [],
        )
        .unwrap_or_else(|error| panic!("{role}: {error}"));
        assert_eq!(tallied, 107, "{role}");
        let known: i64 = query_value(&mut connection, "SELECT id FROM known", [])
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        assert_eq!(known, 7, "{role}");
    }
}

#[test]
fn a_definer_trigger_writes_a_view_the_role_may_not_read() {
    let mut connection = replica(
        "CREATE TABLE edits (id INT PRIMARY KEY, body TEXT);
         GRANT SELECT, INSERT ON edits TO reader, partial, blind;
         CREATE FUNCTION apply_edit() RETURNS trigger
         LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
         BEGIN
           UPDATE public.entry_view SET body = NEW.body WHERE id = NEW.id;
           RETURN NULL;
         END
         $$;
         ALTER FUNCTION apply_edit() OWNER TO keeper;
         CREATE TRIGGER edits_applied AFTER INSERT ON edits
           FOR EACH ROW EXECUTE FUNCTION apply_edit();",
    );
    connection
        .batch_execute("INSERT INTO entries (id, body, hidden) VALUES (1, 'b', 'h'), (2, 'b', 'h')")
        .expect("seed");
    let edit = |connection: &mut SqliteConnection, id: i32| {
        act_as(connection, "blind");
        connection
            .batch_execute(&format!("INSERT INTO edits (id, body) VALUES ({id}, 'edited')"))
            .unwrap_or_else(|error| panic!("{error}"));
        let edited: i64 = query_value(
            connection,
            &format!("SELECT count(*) FROM entries WHERE id = {id} AND body = 'edited'"),
            [],
        )
        .expect("a count");
        assert_eq!(edited, 1, "entry {id}");
    };
    edit(&mut connection, 1);

    // A session's own trigger may share the name of one of the replica's.
    connection.remove_authorizer();
    let triggers: String = query_value(
        &mut connection,
        "SELECT group_concat(format('CREATE TEMP TRIGGER \"%w\" AFTER DELETE ON main.edits \
         BEGIN SELECT 1; END;', name), ' ') FROM main.sqlite_schema WHERE type = 'trigger'",
        [],
    )
    .expect("the replica's triggers");
    connection.batch_execute(&triggers).expect("a trigger of the same name in `temp`");
    edit(&mut connection, 2);
}

#[test]
fn a_function_reads_with_the_rights_it_runs_with() {
    let mut connection = replica(
        "CREATE FUNCTION total() RETURNS BIGINT LANGUAGE sql STABLE
           SECURITY DEFINER SET search_path = ''
           AS $$ SELECT count(*) FROM public.entry_view $$;
         ALTER FUNCTION total() OWNER TO keeper;
         CREATE FUNCTION total_as_caller() RETURNS BIGINT LANGUAGE sql STABLE
           AS $$ SELECT count(*) FROM entry_view $$;",
    );
    connection
        .batch_execute("INSERT INTO entries (id, body, hidden) VALUES (1, 'b', 'h')")
        .expect("seed");
    for (role, reads) in [("blind", false), ("partial", true), ("reader", true)] {
        let authorizer = act_as(&mut connection, role);
        let total: i64 = query_value(&mut connection, "SELECT total FROM total()", [])
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        assert_eq!(total, 1, "{role}");
        let as_caller: Result<i64, _> =
            query_value(&mut connection, "SELECT total_as_caller FROM total_as_caller()", []);
        match as_caller {
            Ok(total) => assert!(reads && total == 1, "{role} read {total}"),
            Err(error) => {
                assert!(!reads, "{role}: {error}");
                let message = authorizer.refusal(&error).expect("the authorizer refused it");
                assert_eq!(
                    postgres_error(&message).expect("a refusal").message(),
                    "permission denied for view entry_view"
                );
            }
        }
    }
}

#[test]
fn a_checked_view_writes_through_a_view_the_role_may_not_read() {
    let mut connection = replica(
        "CREATE TABLE lots (id INT PRIMARY KEY, amount INT NOT NULL);
         ALTER TABLE lots ENABLE ROW LEVEL SECURITY;
         CREATE POLICY lots_read ON lots FOR SELECT USING (id < 100);
         CREATE POLICY lots_add ON lots FOR INSERT WITH CHECK (true);
         CREATE POLICY lots_change ON lots FOR UPDATE USING (true);
         CREATE POLICY lots_drop ON lots FOR DELETE USING (true);
         GRANT SELECT ON lots TO reader, partial, blind;
         GRANT SELECT, INSERT, UPDATE, DELETE ON lots TO keeper;
         CREATE VIEW positive AS SELECT id, amount FROM lots WHERE amount > 0;
         ALTER VIEW positive OWNER TO keeper;
         CREATE VIEW small WITH (check_option = cascaded) AS
           SELECT id, amount FROM positive WHERE amount < 10;
         ALTER VIEW small OWNER TO keeper;
         GRANT SELECT, INSERT, UPDATE, DELETE ON small TO reader, partial, blind;",
    );
    act_as(&mut connection, "blind");
    connection
        .batch_execute("INSERT INTO small (id, amount) VALUES (1, 5)")
        .expect("a row it shows");
    for amount in [0, 10] {
        let error = connection
            .batch_execute(&format!("INSERT INTO small (id, amount) VALUES (2, {amount})"))
            .expect_err("a row the views would not show")
            .to_string();
        assert_eq!(
            postgres_error(&error).expect("a refusal").sqlstate(),
            pg::WITH_CHECK_OPTION_VIOLATION,
            "{error}"
        );
    }
    connection.batch_execute("UPDATE small SET amount = 6 WHERE id = 1").expect("an update");
    let amount: i64 =
        query_value(&mut connection, "SELECT amount FROM small", []).expect("the row");
    assert_eq!(amount, 6);
    connection.batch_execute("DELETE FROM small WHERE id = 1").expect("a delete");
    let left: i64 =
        query_value(&mut connection, "SELECT count(*) FROM small", []).expect("a count");
    assert_eq!(left, 0);
}

#[test]
fn a_checked_view_over_a_security_invoker_view_keeps_its_conditions() {
    let mut connection = replica(
        "CREATE TABLE lots (id INT PRIMARY KEY, amount INT NOT NULL);
         GRANT SELECT, INSERT ON lots TO reader, partial, blind, keeper;
         CREATE VIEW positive WITH (security_invoker = true) AS
           SELECT id, amount FROM lots WHERE amount > 0;
         GRANT SELECT, INSERT ON positive TO keeper;
         CREATE VIEW small WITH (check_option = cascaded) AS
           SELECT id, amount FROM positive WHERE amount < 10;
         ALTER VIEW small OWNER TO keeper;
         GRANT SELECT, INSERT ON small TO reader, partial, blind;",
    );
    act_as(&mut connection, "blind");
    connection.batch_execute("INSERT INTO small (id, amount) VALUES (1, 5)").expect("a shown row");
    for amount in [0, 10] {
        let error = connection
            .batch_execute(&format!("INSERT INTO small (id, amount) VALUES (2, {amount})"))
            .expect_err("a row the views would not show")
            .to_string();
        assert_eq!(
            postgres_error(&error).expect("a refusal").sqlstate(),
            pg::WITH_CHECK_OPTION_VIOLATION,
            "{error}"
        );
    }
}

#[test]
fn a_role_the_deployment_does_not_declare_loads_no_authorizer() {
    let mut connection = replica("");
    for role in ["gateway", "keeper", "Reader", ""] {
        assert!(
            matches!(Authorizer::load(&mut connection, role), Err(DieselError::NotFound)),
            "{role}"
        );
    }
    let mut untranslated = helpers::establish_connection();
    assert!(matches!(Authorizer::load(&mut untranslated, "reader"), Err(DieselError::NotFound)));
}
