//! Parity for a `BEFORE` row trigger assigning an `INT` primary key, which is
//! SQLite's `rowid`, so the replica's `AFTER` rewrite of the trigger moves the
//! row it writes.

use core::fmt::Write;

use pg2sqlite::prelude::Pg2SqliteOptions;

use super::parity_filled_policies::Engines;
use crate::helpers::catalogs::BothCatalogs;

/// A table `items` with `columns` after its key, whose `BEFORE` triggers on
/// `events` each run one of `fills`, in order, followed by `rest`.
fn assigned(columns: &str, events: &str, fills: &[&str], rest: &str) -> Engines {
    Engines::new(&batch("INT", columns, events, fills, rest), Pg2SqliteOptions::default())
}

/// The schema [`assigned`] runs, its key declared `key`.
fn batch(key: &str, columns: &str, events: &str, fills: &[&str], rest: &str) -> String {
    let mut batch =
        format!("CREATE TABLE items (id {key} PRIMARY KEY, {columns}); GRANT ALL ON items TO app;");
    for (position, fill) in fills.iter().enumerate() {
        write!(
            batch,
            "CREATE FUNCTION fill_{position}() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN {fill}; RETURN NEW; END $$;
             CREATE TRIGGER fill_{position} BEFORE {events} ON items
                 FOR EACH ROW EXECUTE FUNCTION fill_{position}();"
        )
        .expect("write to a string");
    }
    batch.push_str(rest);
    batch
}

const COLUMNS: &str = "tag TEXT, note TEXT";

#[test]
fn a_trigger_assigning_the_key_runs_once_per_write() {
    let fills = ["NEW.id := NEW.id + 10; NEW.tag := NEW.tag || '*'"];
    let mut engines = assigned(COLUMNS, "INSERT OR UPDATE", &fills, "");
    engines.agree("INSERT INTO items VALUES (1, 'b')", None);
    engines.agree("INSERT INTO items VALUES (2, 'c'), (3, 'd')", None);
    engines.agree("UPDATE items SET tag = 'e' WHERE id = 11", None);
    engines.agree("UPDATE items SET id = 50 WHERE id = 12", None);
}

#[test]
fn a_later_trigger_fills_the_row_an_earlier_one_moved() {
    let fills = ["NEW.id := NEW.id + 10", "NEW.tag := NEW.tag || '*'", "NEW.note := 'n'"];
    let mut engines = assigned(COLUMNS, "INSERT OR UPDATE", &fills, "");
    engines.agree("INSERT INTO items VALUES (1, 'b')", None);
    engines.agree("UPDATE items SET tag = 'c'", None);
}

#[test]
fn an_after_trigger_reads_the_assigned_key() {
    let after = "
        CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN UPDATE items SET note = NEW.id || NEW.tag WHERE id = NEW.id; RETURN NULL; END $$;
        CREATE TRIGGER noted AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION noted();
        CREATE FUNCTION refused() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN IF NEW.id = 31 AND OLD.id = 11 THEN RAISE EXCEPTION 'moved to 31'; END IF;
        RETURN NULL; END $$;
        CREATE TRIGGER refused AFTER UPDATE OF tag ON items
            FOR EACH ROW EXECUTE FUNCTION refused();";
    let mut engines = assigned(COLUMNS, "INSERT", &["NEW.id := NEW.id + 10"], after);
    engines.agree("INSERT INTO items VALUES (1, 'b')", None);
    let mut engines = assigned(
        COLUMNS,
        "INSERT OR UPDATE OF tag",
        &["NEW.id := NEW.id + 10", "NEW.tag := NEW.tag || '*'"],
        after,
    );
    engines.agree("INSERT INTO items VALUES (1, 'b')", None);
    engines.agree("UPDATE items SET id = 21, tag = 'c' WHERE id = 11", Some("moved to 31"));
    engines.agree("UPDATE items SET tag = 'c' WHERE id = 11", None);
}

#[test]
fn a_constraint_judges_the_row_at_its_assigned_key() {
    let columns = "tag TEXT NOT NULL, note TEXT, CHECK (id < 30), CHECK (tag <> 'x*')";
    let fills = ["NEW.id := NEW.id + 10", "NEW.tag := NEW.tag || '*'"];
    let mut engines = assigned(columns, "INSERT OR UPDATE", &fills, "");
    engines.agree("INSERT INTO items VALUES (1, 'b')", None);
    engines.agree("INSERT INTO items VALUES (2, 'x')", Some("items_tag_check"));
    engines.agree("INSERT INTO items VALUES (3, NULL)", Some("violates not-null constraint"));
    engines.agree("INSERT INTO items VALUES (20, 'c')", Some("items_id_check"));
    engines.agree("UPDATE items SET tag = 'x'", Some("items_tag_check"));
    engines.agree("UPDATE items SET tag = 'd'", None);
    engines.agree("UPDATE items SET tag = 'e'", Some("items_id_check"));
}

#[test]
fn an_integer_key_left_out_takes_its_default() {
    let secured = "ALTER TABLE items ENABLE ROW LEVEL SECURITY;
        CREATE POLICY every_row ON items USING (true) WITH CHECK (true);";
    for rest in ["", secured] {
        for key in ["INT DEFAULT 7", "BIGINT DEFAULT (3 + 4)", "SMALLINT DEFAULT -7"] {
            let batch = batch(key, COLUMNS, "INSERT", &[], rest);
            let mut engines = Engines::new(
                &batch,
                Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
            );
            engines.agree("INSERT INTO items (tag) VALUES ('a')", None);
            engines.constrained(
                "INSERT INTO items (tag) VALUES ('b')",
                "items_pkey",
                "UNIQUE constraint failed: items",
            );
            engines.agree("INSERT INTO items VALUES (1, 'c')", None);
            engines.agree("DELETE FROM items WHERE tag = 'a'", None);
            engines.agree("INSERT INTO items (id, tag) VALUES (DEFAULT, 'd'), (2, 'e')", None);
            engines.agree("UPDATE items SET id = 9 WHERE tag = 'd'", None);
            engines.agree("INSERT INTO items DEFAULT VALUES", None);
        }
    }
}

#[test]
fn an_integer_key_with_a_default_refuses_null() {
    let server = "violates not-null constraint";
    let replica = "NOT NULL constraint failed: items.id";
    for key in ["INT DEFAULT 7", "INT DEFAULT NULL"] {
        let batch = batch(key, COLUMNS, "INSERT", &[], "");
        let mut engines = Engines::new(&batch, Pg2SqliteOptions::default());
        engines.constrained("INSERT INTO items VALUES (NULL, 'a')", server, replica);
        if key.ends_with("NULL") {
            engines.constrained("INSERT INTO items (tag) VALUES ('a')", server, replica);
        }
    }
}

#[test]
fn a_key_declared_by_the_table_takes_its_default() {
    let batch = "CREATE TABLE items (id INT DEFAULT 7, tag TEXT, note TEXT, PRIMARY KEY (id));
        CREATE TABLE source (tag TEXT);
        CREATE FUNCTION copied() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO items (tag) VALUES (NEW.tag); RETURN NULL; END $$;
        CREATE TRIGGER copied AFTER INSERT ON source FOR EACH ROW EXECUTE FUNCTION copied();
        GRANT ALL ON items, source TO app;";
    let mut engines = Engines::new(batch, Pg2SqliteOptions::default());
    engines.agree("INSERT INTO source VALUES ('a')", None);
}

/// A sequence has no other counterpart than the `rowid`.
#[test]
fn a_numbered_key_still_draws_the_next_number() {
    for key in ["SERIAL", "INT GENERATED BY DEFAULT AS IDENTITY"] {
        let grant = "GRANT ALL ON SEQUENCE items_id_seq TO app;";
        let batch = batch(key, COLUMNS, "INSERT", &[], grant);
        let mut engines = Engines::new(&batch, Pg2SqliteOptions::default());
        engines.agree("INSERT INTO items (tag) VALUES ('a')", None);
        engines.agree("INSERT INTO items (tag) VALUES ('b')", None);
    }
}

/// SQLite numbers the rows of these keys by their `rowid`, so the trigger
/// moves the row.
#[test]
fn a_numbered_key_is_assigned_where_nothing_finds_the_row_after() {
    for key in ["SERIAL", "INT GENERATED BY DEFAULT AS IDENTITY"] {
        let fill = "NEW.id := NEW.id + 10; NEW.tag := NEW.tag || '*'";
        let batch = batch(key, COLUMNS, "INSERT OR UPDATE", &[fill], "");
        let mut engines = Engines::new(
            &format!("{batch} GRANT ALL ON ALL SEQUENCES IN SCHEMA public TO app;"),
            Pg2SqliteOptions::default(),
        );
        engines.agree("INSERT INTO items (tag) VALUES ('b')", None);
        engines.agree("UPDATE items SET tag = 'c'", None);
    }
}

#[test]
fn a_numbered_key_is_refused_where_something_finds_the_row_after() {
    let key_fill = "NEW.id := NEW.id + 10";
    let after = "
        CREATE FUNCTION noted() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN UPDATE items SET note = NEW.tag WHERE id = NEW.id; RETURN NULL; END $$;
        CREATE TRIGGER noted AFTER INSERT ON items FOR EACH ROW EXECUTE FUNCTION noted();";
    for (columns, fills, rest, reader) in [
        (COLUMNS, &[key_fill, "NEW.tag := 't'"][..], "", "trigger fill_1"),
        ("tag TEXT, note TEXT, CHECK (id < 30)", &[key_fill][..], "", "constraint items_id_check"),
        (COLUMNS, &[key_fill][..], after, "AFTER trigger"),
    ] {
        let refusal = BothCatalogs::default()
            .sql(&format!("CREATE ROLE app;{}", batch("SERIAL", columns, "INSERT", fills, rest)))
            .expect("parse")
            .translate(&Pg2SqliteOptions::default())
            .expect_err(reader)
            .to_string();
        assert!(refusal.contains("assigns id of items") && refusal.contains(reader), "{refusal}");
    }
}
