//! Statements writing a table the acting role holds no privilege on.
//!
//! Such a table is left off the replica, and every statement whose target it
//! is leaves with it, since the replica holds only what the role reads, as
//! does every foreign key into it. A statement whose effect could still reach
//! a table the role reads, through the triggers and the foreign keys acting
//! on referencing rows it fires and those their writes fire in turn, is
//! refused instead.

use diesel::prelude::*;
use pg2sqlite::{
    prelude::{Pg2SqliteOptions, UuidRepresentation},
    warnings::TranslationWarning,
};

use crate::{
    helpers,
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
};

diesel::table! {
    /// The table the acting role reads and writes.
    kinds (id) {
        /// Primary key.
        id -> Integer,
        /// Label.
        label -> Text,
    }
}

diesel::table! {
    /// A table the acting role writes, keyed into tables it cannot read.
    users (id) {
        /// Primary key, half of the composite key into `principals`.
        id -> Text,
        /// The other half of the composite key into `principals`.
        kind -> Nullable<Text>,
        /// A key into `kinds`, which the acting role reads.
        label -> Nullable<Integer>,
    }
}

diesel::table! {
    /// A table the acting role writes, with column-level keys into `grantees`.
    notes (id) {
        /// Primary key.
        id -> Integer,
        /// A key into `grantees`, declared with the table.
        author -> Nullable<Text>,
        /// A key into `grantees`, added by `ALTER TABLE`.
        editor -> Nullable<Text>,
    }
}

diesel::table! {
    /// What a trigger notes of each kind, which the acting role reads.
    marks (kind) {
        /// The kind noted.
        kind -> Nullable<Integer>,
        /// The note.
        note -> Nullable<Text>,
    }
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(helpers::deployment::deployment(["app"], []))
        .acting_as("app")
}

/// `pg` led by the acting role, a table it holds no privilege on, and one it
/// writes.
fn script(pg: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE TABLE grantees (id UUID PRIMARY KEY, kind TEXT NOT NULL);
         CREATE TABLE kinds (id INTEGER PRIMARY KEY, label TEXT NOT NULL);
         GRANT ALL ON kinds TO app;
         {pg}"
    )
}

fn refusal(pg: &str) -> String {
    helpers::translate_pg(&script(pg), &options())
        .expect_err("the statement should be refused")
        .to_string()
}

fn refusal_parserdb(pg: &str) -> String {
    helpers::translate_pg_parserdb(&script(pg), &options())
        .expect_err("the statement should be refused")
        .to_string()
}

#[test]
fn every_write_to_a_table_left_off_the_replica_leaves_with_it() {
    let mut connection = helpers::apply_with_options_parserdb(
        &script(
            "INSERT INTO grantees SELECT gen_random_uuid(), label FROM kinds;
             INSERT INTO grantees VALUES (gen_random_uuid(), 'a')
                 ON CONFLICT (id) DO UPDATE SET kind = excluded.kind;
             UPDATE grantees SET kind = 'b';
             DELETE FROM grantees;
             TRUNCATE grantees;
             COPY grantees (id, kind) FROM stdin;
00000000-0000-0000-0000-000000000001\teveryone
\\.
             ALTER TABLE grantees ADD COLUMN note TEXT;
             CREATE INDEX grantees_kind ON grantees (kind);
             DROP INDEX grantees_kind;
             INSERT INTO kinds VALUES (1, 'kept');",
        ),
        &options(),
    )
    .expect("the script runs on SQLite");

    let labels: Vec<String> =
        kinds::table.select(kinds::label).load(&mut connection).expect("kinds is on the replica");
    assert_eq!(labels, ["kept"]);
}

#[test]
fn excluded_table_writes_follow_live_trigger_events_and_columns() {
    let triggered = "CREATE FUNCTION note_grantee() RETURNS trigger AS $$
         BEGIN
             INSERT INTO kinds VALUES (3, NEW.kind);
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER grantees_noted AFTER INSERT ON grantees
             FOR EACH ROW EXECUTE FUNCTION note_grantee();";
    let touched = "CREATE FUNCTION touch() RETURNS trigger AS $$
         BEGIN
             INSERT INTO kinds VALUES (3, NEW.kind);
             RETURN NEW;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER grantees_kind BEFORE UPDATE OF kind ON grantees
             FOR EACH ROW EXECUTE FUNCTION touch();";
    let emptied = "CREATE FUNCTION forget_kinds() RETURNS trigger AS $$
         BEGIN
             DELETE FROM kinds;
             RETURN NULL;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER grantees_emptied AFTER TRUNCATE ON grantees
             FOR EACH STATEMENT EXECUTE FUNCTION forget_kinds();
         CREATE TABLE tags (kind INTEGER REFERENCES kinds ON DELETE CASCADE);
         GRANT ALL ON tags TO app;";
    for (name, source, expected) in [
        (
            "live insert trigger",
            format!("{triggered} INSERT INTO grantees VALUES (gen_random_uuid(), 'everyone');"),
            &["grantees_noted"][..],
        ),
        (
            "created after or dropped before",
            format!(
                "INSERT INTO grantees VALUES (gen_random_uuid(), 'before');
             {triggered}
             DROP TRIGGER grantees_noted ON grantees;
             INSERT INTO grantees VALUES (gen_random_uuid(), 'after');
             UPDATE grantees SET kind = 'unwatched';
             CREATE TRIGGER grantees_noted AFTER INSERT ON grantees
                 FOR EACH ROW EXECUTE FUNCTION note_grantee();"
            ),
            &[][..],
        ),
        ("other column", format!("{touched} UPDATE grantees SET id = gen_random_uuid();"), &[][..]),
        (
            "watched column",
            format!("{touched} UPDATE grantees SET kind = 'b';"),
            &["grantees_kind"][..],
        ),
        (
            "watched tuple column",
            format!("{touched} UPDATE grantees SET (id, kind) = (gen_random_uuid(), 'b');"),
            &["grantees_kind"][..],
        ),
        (
            "other events",
            format!(
                "{emptied}
             INSERT INTO grantees VALUES (gen_random_uuid(), 'everyone');
             UPDATE grantees SET kind = 'b';
             DELETE FROM grantees;"
            ),
            &[][..],
        ),
        (
            "truncate event",
            format!("{emptied} TRUNCATE grantees;"),
            &["TRUNCATE on grantees", "grantees_emptied"][..],
        ),
    ] {
        if expected.is_empty() {
            helpers::apply_with_options(&script(&source), &options())
                .unwrap_or_else(|error| panic!("{name} failed {error}"));
        } else {
            let message = refusal(&source);
            for fragment in expected {
                assert!(message.contains(fragment), "{name} returned {message}");
            }
        }
    }
}

#[test]
fn a_trigger_reaching_a_read_table_through_a_foreign_key_is_refused() {
    let signed_out = "CREATE TABLE sessions (id INTEGER PRIMARY KEY);
         CREATE TABLE logins (session INTEGER REFERENCES sessions ON DELETE CASCADE);
         GRANT ALL ON logins TO app;
         CREATE FUNCTION end_sessions() RETURNS trigger AS $$
         BEGIN
             DELETE FROM sessions;
             RETURN NULL;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER grantees_signed_out AFTER DELETE ON grantees
             FOR EACH ROW EXECUTE FUNCTION end_sessions();";

    let message = refusal(&format!("{signed_out} DELETE FROM grantees;"));
    for named in ["grantees_signed_out", "logins", "ON DELETE CASCADE"] {
        assert!(message.contains(named), "{message}");
    }

    // The server applies the key's action and syncs what it writes.
    helpers::apply_with_options(
        &script(&format!("{signed_out} DELETE FROM grantees;")),
        &options().with_server_derived_write_function("derived"),
    )
    .expect("the script runs on SQLite");
}

#[test]
fn a_trigger_whose_writes_cannot_be_read_is_refused() {
    let message = refusal_parserdb(
        "CREATE FUNCTION run_hook() RETURNS trigger AS $$
         BEGIN
             EXECUTE format('DELETE FROM %I', TG_TABLE_NAME || '_log');
             RETURN NULL;
         END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER grantees_hooked AFTER INSERT ON grantees
             FOR EACH ROW EXECUTE FUNCTION run_hook();
         INSERT INTO grantees VALUES (gen_random_uuid(), 'everyone');",
    );
    assert!(message.contains("grantees_hooked"), "{message}");
    assert!(message.contains("cannot be read"), "{message}");
}

#[test]
fn a_foreign_key_into_a_table_left_off_the_replica_leaves_with_it() {
    const ID: &str = "00000000-0000-0000-0000-000000000001";
    let options = options().with_uuid_representation(pg2sqlite::prelude::UuidRepresentation::Text);
    let mut connection = helpers::apply_with_options(
        &script(
            "CREATE TABLE principals (id UUID, kind TEXT, PRIMARY KEY (id, kind));
             CREATE TABLE users (
                 id UUID PRIMARY KEY,
                 kind TEXT DEFAULT 'user',
                 label INTEGER REFERENCES kinds (id),
                 FOREIGN KEY (id, kind) REFERENCES principals MATCH FULL
                     DEFERRABLE INITIALLY DEFERRED
             );
             GRANT ALL ON users TO app;
             CREATE TABLE notes (
                 id INTEGER PRIMARY KEY,
                 author UUID REFERENCES grantees (id) ON DELETE CASCADE
             );
             GRANT ALL ON notes TO app;
             ALTER TABLE notes ADD COLUMN editor UUID REFERENCES grantees;
             INSERT INTO kinds VALUES (1, 'user');",
        ),
        &options,
    )
    .expect("the script runs on SQLite");

    diesel::insert_into(users::table)
        .values((users::id.eq(ID), users::label.eq(1)))
        .execute(&mut connection)
        .expect("a user is written without principals on the replica");
    diesel::insert_into(notes::table)
        .values((notes::id.eq(1), notes::author.eq(ID), notes::editor.eq(ID)))
        .execute(&mut connection)
        .expect("a note is written without grantees on the replica");
    diesel::update(notes::table)
        .set(notes::author.eq(None::<String>))
        .execute(&mut connection)
        .expect("a note is updated");
    diesel::delete(notes::table).execute(&mut connection).expect("a note is deleted");

    // The constraints that stay on the replica still hold: the MATCH FULL
    // guard refuses a half-null key, and the key into `kinds` a missing kind.
    diesel::insert_into(users::table)
        .values((
            users::id.eq("00000000-0000-0000-0000-000000000002"),
            users::kind.eq(None::<String>),
        ))
        .execute(&mut connection)
        .expect_err("MATCH FULL refuses a half-null key");
    diesel::insert_into(users::table)
        .values((users::id.eq("00000000-0000-0000-0000-000000000003"), users::label.eq(2)))
        .execute(&mut connection)
        .expect_err("the key into kinds refuses a missing kind");
}

/// `notes` keyed into `grantees` by `ALTER TABLE ADD CONSTRAINT`, one key
/// plain and one cascading.
const ADDED_KEYS: &str = "CREATE TABLE notes (id INTEGER PRIMARY KEY, author UUID, editor UUID);
     GRANT ALL ON notes TO app;
     ALTER TABLE notes ADD CONSTRAINT notes_author FOREIGN KEY (author) REFERENCES grantees (id);
     ALTER TABLE notes ADD CONSTRAINT notes_editor FOREIGN KEY (editor) REFERENCES grantees (id)
         ON DELETE CASCADE;";

#[test]
fn a_foreign_key_into_a_table_left_off_the_replica_is_not_reported_as_left_to_the_server() {
    let options = options()
        .with_uuid_representation(UuidRepresentation::Text)
        .with_server_derived_write_function("derived");
    let report = BothCatalogs::default()
        .sql(&script(&format!(
            "{ADDED_KEYS}
             CREATE TABLE memberships (
                 id INTEGER PRIMARY KEY,
                 grantee UUID REFERENCES grantees (id) ON DELETE CASCADE,
                 sponsor UUID,
                 FOREIGN KEY (sponsor) REFERENCES grantees (id) ON UPDATE SET NULL
             );
             GRANT ALL ON memberships TO app;"
        )))
        .expect("the fixture parses")
        .translate_with_report(&options)
        .expect("the fixture translates");
    let reported: Vec<_> = report
        .warnings
        .iter()
        .filter(|warning| matches!(warning, TranslationWarning::LeftToServer { .. }))
        .collect();
    assert!(reported.is_empty(), "{reported:?}");
}

/// `kinds_claim`, which claims a grantee for each kind written, run by
/// `claim_grantee()` declared with `security`.
fn claim(security: &str) -> String {
    script(&format!(
        "CREATE ROLE claimer;
         GRANT ALL ON grantees TO claimer;
         CREATE FUNCTION claim_grantee() RETURNS trigger LANGUAGE plpgsql {security} AS $$
         BEGIN
             UPDATE grantees SET kind = NEW.label WHERE kind = 'unclaimed';
             IF NOT FOUND THEN
                 RAISE EXCEPTION 'no grantee is left to claim';
             END IF;
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION claim_grantee() OWNER TO claimer;
         CREATE TRIGGER kinds_claim AFTER INSERT ON kinds
             FOR EACH ROW EXECUTE FUNCTION claim_grantee();"
    ))
}

#[test]
fn a_definer_claim_on_a_table_left_off_the_replica_is_left_to_the_server() {
    let pg = claim("SECURITY DEFINER");
    let report = BothCatalogs::default()
        .sql(&pg)
        .expect("the fixture parses")
        .translate_with_report(&options())
        .expect("the fixture translates");
    let reported: Vec<_> = report
        .warnings
        .into_iter()
        .filter(|warning| matches!(warning, TranslationWarning::LeftToServer { .. }))
        .collect();
    assert_eq!(
        reported,
        [TranslationWarning::LeftToServer {
            construct: "TRIGGER".to_owned(),
            name: "kinds_claim".to_owned(),
            table: "kinds".to_owned(),
            reason: "claim_grantee() decides on what it reads of grantees as the owner of \
                     SECURITY DEFINER claim_grantee(), while the acting role reads no row of \
                     grantees, which the replica leaves off"
                .to_owned(),
        }]
    );

    let mut connection =
        helpers::apply_with_options(&pg, &options()).expect("the script runs on SQLite");
    diesel::insert_into(kinds::table)
        .values((kinds::id.eq(1), kinds::label.eq("everyone")))
        .execute(&mut connection)
        .expect("the server alone claims the grantee");
}

#[test]
fn found_after_an_invoker_write_to_a_table_left_off_the_replica_is_refused() {
    let message = helpers::translate_pg(&claim(""), &options())
        .expect_err("the claim should be refused")
        .to_string();
    assert!(
        message.contains(
            "FOUND after `UPDATE grantees SET kind = NEW.label WHERE kind = 'unclaimed'` reports \
             whether it touched a row of grantees"
        ),
        "{message}"
    );
}

/// `kinds_note` on `kinds`, whose `SECURITY DEFINER` body running `body` may
/// read `grantees`, which `app` does not, and write `marks`, which it reads.
fn noting(body: &str) -> String {
    script(&format!(
        "CREATE ROLE checker;
         CREATE TABLE marks (kind INTEGER, note TEXT);
         CREATE TABLE archive (id UUID, kind TEXT);
         GRANT SELECT ON marks TO app;
         GRANT ALL ON grantees, marks, archive TO checker;
         CREATE FUNCTION copy_grantees(target INTEGER) RETURNS void LANGUAGE plpgsql AS $$
         BEGIN
             INSERT INTO marks SELECT target, g.kind FROM grantees g;
         END
         $$;
         REVOKE EXECUTE ON FUNCTION copy_grantees(INTEGER) FROM PUBLIC;
         GRANT EXECUTE ON FUNCTION copy_grantees(INTEGER) TO checker;
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql SECURITY DEFINER AS $$
         BEGIN
             {body}
             RETURN NULL;
         END
         $$;
         ALTER FUNCTION note() OWNER TO checker;
         CREATE TRIGGER kinds_note AFTER INSERT ON kinds
             FOR EACH ROW EXECUTE FUNCTION note();"
    ))
}

/// The reasons `pg` leaves `kinds_note` to the server for.
fn note_left_to_server(pg: &str) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("the fixture parses")
        .translate_with_report(&options())
        .unwrap_or_else(|error| panic!("{error}\n{pg}"))
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LeftToServer { name, reason, .. } if name == "kinds_note" => {
                    Some(reason)
                }
                _ => None,
            }
        })
        .collect()
}

/// The notes a replica of `pg` holds after `app` writes a kind.
fn notes_after_a_kind(pg: &str) -> Result<Vec<Option<String>>, String> {
    let mut connection =
        helpers::apply_with_options(pg, &options()).expect("the script runs on SQLite");
    diesel::insert_into(kinds::table)
        .values((kinds::id.eq(1), kinds::label.eq("everyone")))
        .execute(&mut connection)
        .map_err(|error| error.to_string())?;
    Ok(marks::table.select(marks::note).load(&mut connection).expect("marks is on the replica"))
}

/// The replica holds `grantees`, which no acting role reads, without a row.
#[test]
fn a_definer_statement_reading_a_table_no_role_reads_finds_it_empty() {
    let mut failures = Vec::new();
    for body in [
        "INSERT INTO marks SELECT NEW.id, g.kind FROM grantees g WHERE g.kind = NEW.label;",
        "UPDATE marks SET note = g.kind FROM grantees g WHERE g.kind = marks.note;",
        "DELETE FROM marks WHERE note IN (SELECT g.kind FROM grantees g);",
        "PERFORM 1 FROM grantees g WHERE g.kind = NEW.label;",
        "PERFORM copy_grantees(NEW.id);",
        "IF NEW.id < 0 THEN
             RAISE EXCEPTION 'negative kind beside %', (SELECT max(g.kind) FROM grantees g);
         END IF;",
    ] {
        let pg = noting(body);
        let notes = notes_after_a_kind(&pg);
        let reasons = note_left_to_server(&pg);
        if notes != Ok(Vec::new()) || !reasons.is_empty() {
            failures.push(format!("{body}\n{notes:?}\n{reasons:?}"));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n\n"));
}

/// PostgreSQL stores the greatest kind, which the replica cannot compute.
#[test]
fn a_definer_value_from_a_table_no_role_reads_is_left_to_the_server() {
    let pg = noting("INSERT INTO marks VALUES (NEW.id, (SELECT max(g.kind) FROM grantees g));");
    assert_eq!(notes_after_a_kind(&pg), Ok(Vec::new()));
    let reasons = note_left_to_server(&pg);
    assert!(
        matches!(reasons.as_slice(), [reason] if reason.contains("reads of grantees")),
        "{reasons:?}"
    );
}

#[test]
fn a_definer_read_the_replica_never_runs_keeps_its_trigger() {
    for body in [
        "INSERT INTO archive SELECT g.id, g.kind FROM grantees g;",
        "UPDATE grantees SET kind = NEW.label;",
        "DELETE FROM archive USING grantees g WHERE g.id = archive.id;",
        "IF NEW.id < 0 THEN
             RAISE EXCEPTION 'negative kind'
                 USING DETAIL = (SELECT max(g.kind) FROM grantees g);
         END IF;",
    ] {
        let pg = noting(&format!("{body} INSERT INTO marks VALUES (NEW.id, 'kept');"));
        assert_eq!(notes_after_a_kind(&pg), Ok(vec![Some("kept".to_owned())]), "{body}");
        assert_eq!(note_left_to_server(&pg), Vec::<String>::new(), "{body}");
    }
}
