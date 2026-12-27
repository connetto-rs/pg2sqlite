//! Parity for row-security policies reading a column that a `BEFORE` row
//! trigger assigns, which PostgreSQL judges on the row the trigger returns and
//! the replica on the stored row once its `AFTER` rewrite of the trigger has
//! run.

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, postgres_error},
};
use postgres_harness::{ServerDatabase, apply, apply_each, fresh_database};
use sql_traits::structs::Deployment;
use sqlparser::{dialect::SQLiteDialect, parser::Parser};

use super::harness::execute_ddl;
use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs, postgres as postgres_harness},
};

diesel::table! {
    items (id) {
        id -> Integer,
        tag -> Nullable<Text>,
        note -> Nullable<Text>,
    }
}

type Row = (i32, Option<String>, Option<String>);

const VIOLATION: Option<&str> = Some("new row violates row-level security policy");

/// A row a write returns.
#[derive(Debug, PartialEq, Eq, PartialOrd, Ord, QueryableByName)]
pub(super) struct Returned {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    pub(super) id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub(super) tag: Option<String>,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    pub(super) note: Option<String>,
}

/// PostgreSQL acting as `app` and a replica of one schema.
pub(super) struct Engines {
    /// The schema with the role each PostgreSQL cluster already holds.
    batch: String,
    options: Pg2SqliteOptions,
    postgres: ServerDatabase,
    sqlite: SqliteConnection,
}

impl Engines {
    pub(super) fn new(batch: &str, options: Pg2SqliteOptions) -> Self {
        let mut postgres = fresh_database();
        apply_each(postgres.connection(), batch)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the batch: {error}"));
        apply(postgres.connection(), "SET ROLE app").expect("act as app");
        let mut sqlite = helpers::establish_connection();
        let batch = format!("CREATE ROLE app;{batch}");
        let translated = BothCatalogs::default().sql(&batch).expect("parse").translate(&options);
        execute_ddl(&mut sqlite, &translated.expect("translate").into_vec());
        Self { batch, options, postgres, sqlite }
    }

    /// Holds both engines to refusing `dml` with a message starting with
    /// `refusal`, or to accepting it when `None`, and to the same rows after.
    pub(super) fn agree(&mut self, dml: &str, refusal: Option<&str>) {
        self.answer(dml, refusal, refusal);
    }

    /// Holds both engines to refusing `dml` through a constraint each declares
    /// itself, `server` and `replica` being in their own messages, and to the
    /// same rows after.
    pub(super) fn constrained(&mut self, dml: &str, server: &str, replica: &str) {
        self.answer(dml, Some(server), Some(replica));
    }

    fn answer(&mut self, dml: &str, on_server: Option<&str>, on_replica: Option<&str>) {
        let server = apply(self.postgres.connection(), dml).err().map(|error| error.to_string());
        let translated = self.translated(dml).expect("translate").join(";\n");
        let replica = self.sqlite.batch_execute(&translated).err().map(|error| {
            let error = error.to_string();
            let message = postgres_error(&error).map(|refused| refused.message().to_owned());
            message.unwrap_or(error)
        });
        for (engine, answer, refusal) in
            [("PostgreSQL", server, on_server), ("the replica", replica, on_replica)]
        {
            match (refusal, &answer) {
                (None, None) => {}
                (Some(refusal), Some(answer)) if answer.contains(refusal) => {}
                _ => panic!("{engine} answers {answer:?} to {dml}, not {refusal:?}"),
            }
        }
        // A key of another integer width decodes as one type.
        let id = diesel::dsl::sql::<diesel::sql_types::Integer>("CAST(id AS INTEGER)");
        let rows = items::table.order(items::id).select((id, items::tag, items::note));
        // The replica's view hides what the SELECT policies hide, as they do
        // from app.
        assert_eq!(
            rows.clone().load::<Row>(&mut self.sqlite).expect("read the replica"),
            rows.load::<Row>(self.postgres.connection()).expect("read items"),
            "after {dml}"
        );
    }

    /// The statements `dml` translates to on the replica.
    fn translated(&self, dml: &str) -> Result<Vec<String>, Error> {
        let schema =
            Pg2Sqlite::default().sql(&self.batch).expect("parse").build_schema().expect("schema");
        Pg2Sqlite::default()
            .sql(dml)
            .expect("parse")
            .translate_to_sql_with_schema(&schema, &self.options)
            .map(|translated| translated.into_vec())
    }

    /// Holds both engines to the same rows returned by `dml`, a write whose
    /// `RETURNING` answers an `id`, a `tag` and a `note`, and to the same rows
    /// after.
    pub(super) fn return_alike(&mut self, dml: &str) {
        let translated = self.translated(dml).unwrap_or_else(|error| panic!("{dml}: {error}"));
        let (translated, before) = translated.split_last().expect("a statement");
        self.sqlite.batch_execute(&before.join(";\n")).expect("prepare the replica");
        let mut server: Vec<Returned> = diesel::sql_query(dml)
            .load(self.postgres.connection())
            .unwrap_or_else(|error| panic!("PostgreSQL refused {dml}: {error}"));
        let mut replica: Vec<Returned> = diesel::sql_query(translated)
            .load(&mut self.sqlite)
            .unwrap_or_else(|error| panic!("the replica refused {translated}: {error}"));
        server.sort();
        replica.sort();
        assert!(!server.is_empty(), "{dml} returns no row");
        assert_eq!(replica, server, "{dml} as {translated}");
        let rows = items::table.order(items::id);
        assert_eq!(
            rows.load::<Row>(&mut self.sqlite).expect("read the replica"),
            rows.load::<Row>(self.postgres.connection()).expect("read items"),
            "after {dml}"
        );
    }

    /// Has both engines take the next writes as rows the server delivers, or
    /// as their own. The replica's options are
    /// [`parity_insert_stamps::options`](super::parity_insert_stamps::options).
    pub(super) fn deliver(&mut self, delivered: bool) {
        let role = if delivered { "replica" } else { "origin" };
        let session = format!("RESET ROLE; SET session_replication_role = {role}; SET ROLE app");
        apply(self.postgres.connection(), &session).expect("set the replication role");
        super::parity_insert_stamps::delivering(&mut self.sqlite, delivered);
    }

    /// The refusal translating `dml` ends in, `None` where it translates.
    pub(super) fn refusal(&self, dml: &str) -> Option<String> {
        self.translated(dml).err().map(|error| error.to_string())
    }

    /// How many rows of `items` the replica holds.
    pub(super) fn held(&mut self) -> i64 {
        items::table.count().get_result(&mut self.sqlite).expect("count items")
    }
}

fn audited() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

/// `items` under `policies`, `tag` declared `tag`, with one `BEFORE` `events`
/// trigger for each of `assignments`, in that name order.
fn filled(tag: &str, policies: &str, events: &str, assignments: &[&str]) -> String {
    use core::fmt::Write as _;

    let mut batch = format!(
        "CREATE TABLE items (id INT PRIMARY KEY, tag {tag}, note TEXT);
         GRANT SELECT, INSERT, UPDATE ON items TO app;
         ALTER TABLE items ENABLE ROW LEVEL SECURITY;
         {policies}"
    );
    for (index, assignment) in assignments.iter().enumerate() {
        write!(
            batch,
            "CREATE FUNCTION fill_{index}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {assignment}; RETURN NEW; END $$;
             CREATE TRIGGER items_fill_{index} BEFORE {events} ON items
                 FOR EACH ROW EXECUTE FUNCTION fill_{index}();"
        )
        .expect("write to a string");
    }
    batch
}

const SEEN: &str = "CREATE POLICY seen ON items FOR SELECT USING (true);";

#[test]
fn an_insert_check_judges_the_value_a_definer_trigger_looked_up() {
    let batch = "
        CREATE ROLE checker BYPASSRLS;
        CREATE TABLE limits (org INT PRIMARY KEY, seats INT NOT NULL);
        CREATE TABLE items (id INT PRIMARY KEY, tag TEXT NOT NULL, note TEXT);
        GRANT SELECT, INSERT ON items TO app;
        GRANT SELECT ON limits TO app, checker;
        CREATE FUNCTION fill() RETURNS trigger
        LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
        BEGIN
          NEW.tag := (SELECT 'n' || l.seats FROM public.limits l WHERE l.org = NEW.id);
          RETURN NEW;
        END $$;
        ALTER FUNCTION fill() OWNER TO checker;
        CREATE TRIGGER items_fill BEFORE INSERT ON items
            FOR EACH ROW EXECUTE FUNCTION fill();
        ALTER TABLE items ENABLE ROW LEVEL SECURITY;
        CREATE POLICY seen ON items FOR SELECT USING (true);
        CREATE POLICY labelled ON items FOR INSERT WITH CHECK (tag = 'n5');
        INSERT INTO limits VALUES (1, 5), (2, 6);";
    let mut engines = Engines::new(batch, audited());
    engines.agree("INSERT INTO items (id) VALUES (1)", None);
    engines.agree("INSERT INTO items (id, tag) VALUES (2, 'n5')", VIOLATION);
}

#[test]
fn an_insert_check_judges_the_row_after_every_filling_trigger() {
    let batch = filled(
        "TEXT",
        &format!(
            "{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (tag = 'a*' AND note = 'n');"
        ),
        "INSERT",
        &["NEW.tag := NEW.tag || '*'", "NEW.note := 'n'"],
    );
    let mut engines = Engines::new(&batch, audited());
    engines.agree("INSERT INTO items VALUES (1, 'a')", None);
    engines.agree("INSERT INTO items VALUES (2, 'a*', 'n')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (3, 'a'), (4, 'b')", VIOLATION);
}

/// The row an `UPDATE` leaves answers to `WITH CHECK` and to the `SELECT`
/// policies once filled, while `USING` reads the row as it was.
#[test]
fn an_update_judges_the_filled_row() {
    for policies in [
        "CREATE POLICY seen ON items FOR SELECT USING (true);
         CREATE POLICY put ON items FOR INSERT WITH CHECK (true);
         CREATE POLICY change ON items FOR UPDATE USING (tag <> 'z*') WITH CHECK (tag <> 'b*' AND tag LIKE '%*');",
        "CREATE POLICY seen ON items FOR SELECT USING (tag <> 'b*' AND tag LIKE '%*');
         CREATE POLICY put ON items FOR INSERT WITH CHECK (true);
         CREATE POLICY change ON items FOR UPDATE USING (tag <> 'z*') WITH CHECK (true);",
    ] {
        let batch = filled("TEXT", policies, "INSERT OR UPDATE", &["NEW.tag := NEW.tag || '*'"]);
        let mut engines = Engines::new(&batch, audited());
        engines.agree("INSERT INTO items VALUES (1, 'a'), (2, 'z')", None);
        engines.agree("UPDATE items SET tag = 'c' WHERE id = 1", None);
        engines.agree("UPDATE items SET tag = 'b' WHERE id = 1", VIOLATION);
        engines.agree("UPDATE items SET tag = 'c' WHERE id = 2", None);
    }
}

/// A trigger filling on `INSERT` alone leaves an `UPDATE` judged as written.
#[test]
fn an_update_no_trigger_fills_is_judged_as_written() {
    let batch = filled(
        "TEXT",
        &format!(
            "{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (tag LIKE '%*');
             CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (tag LIKE '%*');"
        ),
        "INSERT",
        &["NEW.tag := NEW.tag || '*'"],
    );
    let mut engines = Engines::new(&batch, audited());
    engines.agree("INSERT INTO items VALUES (1, 'a')", None);
    engines.agree("UPDATE items SET tag = 'b*'", None);
    engines.agree("UPDATE items SET tag = 'c'", VIOLATION);
}

#[test]
fn a_policy_reads_the_null_a_trigger_puts_over_a_default() {
    let batch = filled(
        "TEXT DEFAULT 'set'",
        &format!("{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (tag IS NULL);"),
        "INSERT",
        &["NEW.tag := NULL"],
    );
    Engines::new(&batch, audited()).agree("INSERT INTO items VALUES (1, 'a')", None);
}

/// A policy's subqueries on its own table, written in it or in a helper it
/// calls, read the rows held before the write, so neither the inserted row nor
/// the updated row's new version counts.
#[test]
fn a_policy_reads_its_own_table_as_it_was_before_the_write() {
    let batch = filled("TEXT", SEEN, "INSERT OR UPDATE", &["NEW.tag := NEW.tag || '*'"])
        + "CREATE ROLE web;
           GRANT app TO web;
           CREATE ROLE checker BYPASSRLS;
           GRANT SELECT ON items TO checker;
           CREATE FUNCTION noted() RETURNS SETOF TEXT
           LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
             SELECT note FROM public.items $$;
           ALTER FUNCTION noted() OWNER TO checker;
           CREATE POLICY put ON items FOR INSERT WITH CHECK (
               tag LIKE '%*' AND (id = 1 OR note IN (SELECT noted())));
           CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (
               tag LIKE '%*' AND EXISTS (
                   SELECT 1 FROM items AS other WHERE other.note = items.note));";
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    let options = audited().with_deployment(deployment).acting_as("app");
    let mut engines = Engines::new(&batch, options);
    engines.agree("INSERT INTO items VALUES (1, 'a', 'x')", None);
    engines.agree("INSERT INTO items VALUES (2, 'a', 'y')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (2, 'a', 'x')", None);
    engines.agree("UPDATE items SET note = 'z' WHERE id = 1", VIOLATION);
    engines.agree("UPDATE items SET tag = 'c' WHERE id = 1", None);
}

/// Two helpers per level, each calling both of the level below, judge the
/// stored row through SQL `sqlparser` reads under its default recursion limit,
/// holding each helper's body once.
#[test]
fn helpers_calling_each_other_over_the_judged_table_are_written_once() {
    use core::fmt::Write as _;

    let mut batch = filled("TEXT", SEEN, "INSERT OR UPDATE", &["NEW.tag := NEW.tag || '*'"])
        + "CREATE ROLE web;
           GRANT app TO web;
           CREATE ROLE checker BYPASSRLS;
           GRANT SELECT ON items TO checker;";
    for level in 0..=6 {
        for (helper, ground, to_even, to_odd) in
            [("even", "root", "tag", "note"), ("odd", "second", "note", "tag")]
        {
            let body = if level == 0 {
                format!("SELECT tag FROM public.items WHERE note = '{ground}'")
            } else {
                let below = level - 1;
                format!(
                    "SELECT tag FROM public.items
                     WHERE {to_even} IN (SELECT public.even_{below}())
                     UNION
                     SELECT tag FROM public.items
                     WHERE {to_odd} IN (SELECT public.odd_{below}())"
                )
            };
            write!(
                batch,
                "CREATE FUNCTION {helper}_{level}() RETURNS SETOF TEXT
                 LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$ {body} $$;
                 ALTER FUNCTION {helper}_{level}() OWNER TO checker;"
            )
            .expect("write to a string");
        }
    }
    batch += "CREATE POLICY put ON items FOR INSERT WITH CHECK (
                  tag LIKE '%*' AND (id = 1 OR note IN (SELECT even_6())
                      OR note IN (SELECT odd_6())));
              CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (
                  tag LIKE '%*' AND (id = 1 OR note IN (SELECT even_6())
                      OR note IN (SELECT odd_6())));";
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    let options = audited().with_deployment(deployment).acting_as("app");

    let translated = Pg2Sqlite::default()
        .sql(&format!("CREATE ROLE app;{batch}"))
        .expect("parse")
        .translate_to_sql(&options)
        .expect("translate")
        .into_vec();
    for guard in ["items_rls_insert_check", "items_rls_update_stored_check"] {
        let created = format!("CREATE TRIGGER {guard} ");
        let trigger = translated
            .iter()
            .find(|statement| statement.starts_with(&created))
            .unwrap_or_else(|| panic!("no trigger {guard}"));
        for ground in ["'root'", "'second'"] {
            assert_eq!(trigger.matches(ground).count(), 1, "{guard} repeats a helper's body");
        }
        Parser::parse_sql(&SQLiteDialect {}, trigger)
            .unwrap_or_else(|error| panic!("{guard}: {error}"));
    }

    let mut engines = Engines::new(&batch, options);
    engines.agree("INSERT INTO items VALUES (1, 'a', 'root')", None);
    engines.agree("INSERT INTO items VALUES (2, 'b', 'a*')", None);
    engines.agree("INSERT INTO items VALUES (3, 'c', 'b*')", None);
    engines.agree("INSERT INTO items VALUES (4, 'd', 'absent')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (4, 'd', 'd*')", VIOLATION);
    engines.agree("UPDATE items SET tag = 'e', note = 'e*' WHERE id = 3", VIOLATION);
    engines.agree("UPDATE items SET tag = 'e', note = 'c*' WHERE id = 3", None);
}

/// Functions a policy calls twice, one as its owner and one under the caller's
/// `SELECT` policies, count the rows held before the write.
#[test]
fn a_policy_counts_its_own_table_as_it_was_before_the_write() {
    let batch = filled("TEXT", "", "INSERT", &["NEW.tag := NEW.tag || '*'"])
        + "CREATE ROLE web;
           GRANT app TO web;
           CREATE ROLE checker BYPASSRLS;
           GRANT SELECT ON items TO checker;
           CREATE FUNCTION held() RETURNS BIGINT
           LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
             SELECT count(*) FROM public.items $$;
           ALTER FUNCTION held() OWNER TO checker;
           CREATE FUNCTION seen_count() RETURNS BIGINT
           LANGUAGE sql STABLE SET search_path = '' AS $$
             SELECT count(*) FROM public.items $$;
           CREATE POLICY seen ON items FOR SELECT USING (note IS NULL);
           CREATE POLICY put ON items FOR INSERT WITH CHECK (
               tag LIKE '%*' AND (held() = 0 OR held() = 2 OR seen_count() = 1)
               AND (seen_count() < 2));";
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    let options = audited().with_deployment(deployment).acting_as("app");
    let mut engines = Engines::new(&batch, options);
    engines.agree("INSERT INTO items VALUES (1, 'a', 'hidden')", None);
    engines.agree("INSERT INTO items VALUES (2, 'b')", VIOLATION);
}

/// A helper reading the judged table only through another helper reads the
/// rows held before the write too.
#[test]
fn a_helper_reaching_the_judged_table_through_another_reads_it_before_the_write() {
    let batch = filled("TEXT", SEEN, "INSERT", &["NEW.tag := NEW.tag || '*'"])
        + "CREATE ROLE web;
           GRANT app TO web;
           CREATE ROLE checker BYPASSRLS;
           CREATE TABLE links (tag TEXT PRIMARY KEY, target TEXT NOT NULL);
           GRANT SELECT, INSERT ON links TO app;
           GRANT SELECT ON items, links TO checker;
           INSERT INTO links VALUES ('a*', 'x'), ('b*', 'root');
           CREATE FUNCTION roots() RETURNS SETOF TEXT
           LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
             SELECT tag FROM public.items WHERE note = 'root' $$;
           ALTER FUNCTION roots() OWNER TO checker;
           CREATE FUNCTION linked() RETURNS SETOF TEXT
           LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
             SELECT target FROM public.links WHERE tag IN (SELECT public.roots()) $$;
           ALTER FUNCTION linked() OWNER TO checker;
           CREATE POLICY put ON items FOR INSERT WITH CHECK (
               tag LIKE '%*' AND (id = 1 OR note IN (SELECT linked())));";
    let deployment = Deployment::new("web", ["app"], []).expect("a valid deployment");
    let options = audited().with_deployment(deployment).acting_as("app");
    let mut engines = Engines::new(&batch, options);
    engines.agree("INSERT INTO items VALUES (1, 'a', 'root')", None);
    engines.agree("INSERT INTO items VALUES (2, 'b', 'root')", VIOLATION);
    engines.agree("INSERT INTO items VALUES (2, 'b', 'x')", None);
}

/// The policy reads a table created after the trigger, whose column shares a
/// name with the judged row's.
#[test]
fn a_policy_subquery_reads_the_filled_row() {
    let batch = filled("TEXT", SEEN, "INSERT", &["NEW.tag := NEW.tag || '*'"])
        + "CREATE TABLE allowed (tag TEXT PRIMARY KEY);
           GRANT SELECT ON allowed TO app;
           INSERT INTO allowed VALUES ('a*'), ('b');
           CREATE POLICY put ON items FOR INSERT WITH CHECK (
               EXISTS (SELECT 1 FROM allowed WHERE allowed.tag = items.tag));";
    let mut engines = Engines::new(&batch, audited());
    engines.agree("INSERT INTO items VALUES (1, 'a')", None);
    engines.agree("INSERT INTO items VALUES (2, 'b')", VIOLATION);
}

/// PostgreSQL holds an `INSERT ... RETURNING` to the `SELECT` policies and a
/// plain insert not.
#[test]
fn a_returning_insert_answers_to_the_select_policies_once_filled() {
    let batch = filled(
        "TEXT",
        "CREATE POLICY seen ON items FOR SELECT USING (tag = 'a*');
         CREATE POLICY put ON items FOR INSERT WITH CHECK (true);",
        "INSERT",
        &["NEW.tag := NEW.tag || '*'"],
    );
    let mut engines = Engines::new(&batch, audited().with_strict_rls_validation());
    engines.agree("INSERT INTO items VALUES (1, 'a') RETURNING id", None);
    engines.agree("INSERT INTO items VALUES (2, 'a*') RETURNING id", VIOLATION);
    engines.agree("INSERT INTO items VALUES (3, 'b')", None);
    engines.agree("INSERT INTO items VALUES (4, 'b') RETURNING id", VIOLATION);
}

/// PostgreSQL judges a row's policies before its constraints, whether or not a
/// trigger fills a column the constraint reads.
#[test]
fn a_policy_reading_a_filled_column_is_judged_before_the_constraints() {
    let batch = filled(
        "TEXT CONSTRAINT tagged CHECK (tag <> 'long*')",
        &format!(
            "{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (tag LIKE '%*' AND id > 10);
             CREATE POLICY change ON items FOR UPDATE USING (true)
                 WITH CHECK (tag LIKE '%*' AND id > 10);"
        ),
        "INSERT OR UPDATE",
        &["NEW.tag := rtrim(NEW.tag, '*') || '*'"],
    )
    .replace("note TEXT", "note TEXT NOT NULL CONSTRAINT noted CHECK (note <> 'bad')");
    for altered in ["", "ALTER TABLE items ADD COLUMN extra TEXT;"] {
        let mut engines = Engines::new(&format!("{batch}{altered}"), audited());
        let mut insert = |values: &str, refusal: Option<&str>| {
            engines.agree(&format!("INSERT INTO items (id, tag, note) VALUES {values}"), refusal);
        };
        for values in ["(1, 'a', 'bad')", "(1, 'a', NULL)", "(1, 'long', 'n')"] {
            insert(values, VIOLATION);
        }
        insert("(11, 'a', 'bad')", Some("violates check constraint \"noted\""));
        insert("(11, 'a', NULL)", Some("null value in column \"note\""));
        insert("(11, 'long', 'n')", Some("violates check constraint \"tagged\""));
        insert("(11, 'a', 'n')", None);
        for assigned in ["note = 'bad'", "note = NULL", "tag = 'long'"] {
            engines.agree(&format!("UPDATE items SET id = 1, {assigned}"), VIOLATION);
        }
        engines.agree("UPDATE items SET note = 'bad'", Some("violates check constraint \"noted\""));
        engines.agree("UPDATE items SET note = NULL", Some("null value in column \"note\""));
        engines.agree("UPDATE items SET note = 'm'", None);
    }
}

/// A table changing after its triggers takes its guards anew.
#[test]
fn a_table_altered_after_its_triggers_is_judged_once_filled() {
    let batch = filled(
        "TEXT",
        &format!(
            "{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (tag = 'a*');
             CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (tag = 'b*');"
        ),
        "INSERT OR UPDATE",
        &["NEW.tag := NEW.tag || '*'"],
    );
    for undone in ["", "BEGIN; DROP TRIGGER items_fill_0 ON items; ROLLBACK;"] {
        let batch = format!("{batch}{undone}ALTER TABLE items ADD COLUMN extra TEXT;");
        let mut engines = Engines::new(&batch, audited());
        engines.agree("INSERT INTO items (id, tag) VALUES (1, 'a')", None);
        engines.agree("INSERT INTO items (id, tag) VALUES (2, 'a*')", VIOLATION);
        engines.agree("UPDATE items SET tag = 'b'", None);
        engines.agree("UPDATE items SET tag = 'b*'", VIOLATION);
    }
}

#[test]
fn a_policy_reads_a_column_generated_from_a_filled_one() {
    let batch = "
        CREATE TABLE items (
            id INT PRIMARY KEY, tag TEXT, note TEXT GENERATED ALWAYS AS (tag || '!') STORED);
        GRANT SELECT, INSERT, UPDATE ON items TO app;
        CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN NEW.tag := NEW.tag || '*'; RETURN NEW; END $$;
        CREATE TRIGGER items_fill BEFORE INSERT OR UPDATE ON items
            FOR EACH ROW EXECUTE FUNCTION fill();
        ALTER TABLE items ENABLE ROW LEVEL SECURITY;
        CREATE POLICY seen ON items FOR SELECT USING (true);
        CREATE POLICY put ON items FOR INSERT WITH CHECK (note = 'a*!');
        CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (note = 'b*!');";
    let mut engines = Engines::new(batch, audited());
    engines.agree("INSERT INTO items (id, tag) VALUES (1, 'a')", None);
    engines.agree("INSERT INTO items (id, tag) VALUES (2, 'a*')", VIOLATION);
    engines.agree("UPDATE items SET tag = 'b'", None);
    engines.agree("UPDATE items SET tag = 'b*'", VIOLATION);
}

/// SQLite numbers the rows of a `SERIAL` key by their `rowid`, which is how the
/// stored row is found.
#[test]
fn a_trigger_assigning_the_rowid_of_a_judged_row_is_refused() {
    let policies = format!("{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (id = 11);");
    let batch = filled("TEXT", &policies, "INSERT", &["NEW.id := NEW.id + 10"])
        .replace("id INT PRIMARY KEY", "id SERIAL PRIMARY KEY");
    let refusal = BothCatalogs::default()
        .sql(&format!("CREATE ROLE app;{batch}"))
        .expect("parse")
        .translate(&audited())
        .expect_err("the guard would miss the row")
        .to_string();
    assert!(refusal.contains("assigns id of items") && refusal.contains("policy"), "{refusal}");
}

#[test]
fn a_policy_reads_the_key_a_trigger_assigns() {
    let batch = filled(
        "TEXT",
        &format!(
            "{SEEN} CREATE POLICY put ON items FOR INSERT WITH CHECK (id = 11);
             CREATE POLICY change ON items FOR UPDATE USING (true) WITH CHECK (id = 21);"
        ),
        "INSERT OR UPDATE",
        &["NEW.id := NEW.id + 10"],
    );
    let mut engines = Engines::new(&batch, audited());
    engines.agree("INSERT INTO items VALUES (1, 'a')", None);
    engines.agree("INSERT INTO items VALUES (2, 'b')", VIOLATION);
    engines.agree("UPDATE items SET tag = 'c'", None);
    engines.agree("UPDATE items SET tag = 'd'", VIOLATION);
}
