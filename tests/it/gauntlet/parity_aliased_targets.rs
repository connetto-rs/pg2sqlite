//! Parity for an `UPDATE` or `DELETE` that aliases its target, which SQLite
//! resolves on a table and not on the view standing for one.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};
use sqlparser::ast::{FromTable, Statement, TableFactor};

use super::{parity_assigned_keys::batch, parity_filled_policies::Engines};

const SECURED: &str = "ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY every_row ON items USING (true) WITH CHECK (true);";

/// Relations the writes read, one of them named as the alias is, and a view
/// whose `INSTEAD OF` triggers take its writes.
const BESIDE: &str = "CREATE TABLE others (item INT, label TEXT);
    CREATE TABLE i (id INT, tag TEXT);
    INSERT INTO others VALUES (1, 'one'), (2, 'two'), (9, 'nine');
    INSERT INTO i VALUES (2, 'b'), (3, 'z');
    CREATE VIEW shown WITH (security_invoker = true) AS SELECT id, tag FROM items;
    CREATE FUNCTION take_update() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN UPDATE items SET tag = NEW.tag WHERE id = OLD.id; RETURN NEW; END $$;
    CREATE FUNCTION take_delete() RETURNS trigger LANGUAGE plpgsql AS $$
    BEGIN DELETE FROM items WHERE id = OLD.id; RETURN OLD; END $$;
    CREATE TRIGGER take_update INSTEAD OF UPDATE ON shown
        FOR EACH ROW EXECUTE FUNCTION take_update();
    CREATE TRIGGER take_delete INSTEAD OF DELETE ON shown
        FOR EACH ROW EXECUTE FUNCTION take_delete();
    GRANT ALL ON others, i, shown TO app;";

const ROWS: &str = "INSERT INTO items VALUES
    (1, 'a', 'n'), (2, 'b', 'n'), (3, 'b', 'm'), (4, 'd', NULL), (5, 'e', 'o')";

/// `items` as a table and then as the view of its policies, holding [`ROWS`].
/// Each comes once the one before is dropped, since a test may hold no more
/// than two clusters at once.
fn each_storage() -> impl Iterator<Item = Engines> {
    ["", SECURED].into_iter().map(|policies| {
        let schema = batch("INT", "tag TEXT, note TEXT", "", &[], &format!("{policies}{BESIDE}"));
        let mut engines = Engines::new(&schema, audited());
        engines.agree(ROWS, None);
        engines
    })
}

/// Runs each of `writes` on both engines, each on the rows the last one left.
fn agree_on(writes: &[&str]) {
    for mut engines in each_storage() {
        for write in writes {
            engines.agree(write, None);
        }
    }
}

#[test]
fn an_alias_names_the_target() {
    agree_on(&[
        "UPDATE items AS i SET tag = 'd' WHERE i.id = 1",
        "UPDATE items i SET tag = i.tag || i.note, note = i.tag WHERE I.id < 3 AND note = 'n'",
        "UPDATE public.items AS \"The Row\" SET tag = 'q' WHERE \"The Row\".id = 3",
        "UPDATE items AS items SET tag = items.tag || '!' WHERE items.id = 4",
        "DELETE FROM items AS i WHERE i.id = 1",
        "DELETE FROM public.items i WHERE i.note IS NULL",
    ]);
}

#[test]
fn a_subquery_reads_the_target_through_its_alias() {
    agree_on(&[
        "UPDATE items AS i SET tag = (SELECT o.label FROM others AS o WHERE o.item = i.id)
             WHERE EXISTS (SELECT 1 FROM others WHERE item = i.id)",
        "UPDATE items AS x SET (tag, note) = (SELECT i.tag, x.tag FROM i WHERE i.id = x.id)
             WHERE x.id IN (SELECT i.id FROM i)",
        "DELETE FROM items AS i WHERE i.id IN (SELECT o.item FROM others AS o WHERE o.item = i.id)",
    ]);
}

#[test]
fn a_subquery_reads_the_table_beside_the_aliased_target() {
    agree_on(&[
        "UPDATE items AS i SET note = (SELECT max(items.tag) FROM items WHERE items.id <> i.id)
             WHERE i.id = 5",
        "UPDATE items AS i SET note = (SELECT count(*)::text FROM (SELECT items.* FROM items) AS items
             WHERE items.tag = i.tag)",
        "UPDATE items AS x SET note = (SELECT items.tag FROM i AS items WHERE items.id = x.id)
             WHERE x.id < 4",
        "DELETE FROM items AS i WHERE EXISTS
             (SELECT 1 FROM items WHERE items.tag = i.tag AND items.id < i.id)",
        "DELETE FROM items AS i WHERE i.id = 5 AND EXISTS (SELECT 1 FROM i WHERE i.id = 3)",
    ]);
}

#[test]
fn a_joined_relation_reads_beside_the_aliased_target() {
    agree_on(&[
        "UPDATE items AS i SET tag = o.label FROM others AS o WHERE o.item = i.id",
        "UPDATE items AS i SET note = items.tag FROM items WHERE items.id = i.id + 1",
        "DELETE FROM items AS i USING others AS o WHERE o.item = i.id AND o.label = 'one'",
        "DELETE FROM items AS i USING items WHERE items.tag = i.tag AND items.id < i.id",
    ]);
}

#[test]
fn an_aliased_target_returns_its_row() {
    for mut engines in each_storage() {
        for write in [
            "UPDATE items AS i SET tag = 'd' WHERE i.id = 1 RETURNING i.id, i.tag, i.note",
            "UPDATE items AS i SET tag = 'e' WHERE i.id = 2
                 RETURNING id, (SELECT label FROM others WHERE item = i.id) AS tag, i.note",
            "DELETE FROM items AS i WHERE i.id = 3 RETURNING i.*",
        ] {
            engines.return_alike(write);
        }
    }
}

#[test]
fn an_alias_names_a_view_a_trigger_writes() {
    agree_on(&[
        "UPDATE shown AS s SET tag = s.tag || '!' WHERE s.id = 1",
        "DELETE FROM shown AS s WHERE s.id = 2",
    ]);
}

/// Statements a trigger body runs for the row `NEW` of `calls`, `(id, tag)`.
const BODY: &str = "
    UPDATE items AS i SET tag = i.tag || NEW.tag, note = i.tag WHERE i.id = NEW.id;
    UPDATE items AS i SET note = (SELECT max(items.tag) FROM items WHERE items.id <> i.id)
        WHERE i.id = NEW.id + 1;
    UPDATE items AS i SET tag = o.label FROM others AS o WHERE o.item = i.id AND i.id = NEW.id + 1;
    IF NEW.tag = '-' THEN
        DELETE FROM items AS i WHERE i.id = NEW.id;
    ELSE
        DELETE FROM items AS i USING items WHERE items.tag = i.tag AND items.id < i.id;
    END IF;";

fn audited() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

/// `items` under `policies` with an `AFTER INSERT` trigger on `calls` running
/// `body` from a function holding `attributes`, followed by `rest`.
fn calling(policies: &str, attributes: &str, rest: &str, body: &str) -> String {
    batch(
        "INT",
        "tag TEXT, note TEXT",
        "",
        &[],
        &format!(
            "{policies}{BESIDE}
                 CREATE TABLE calls (id INT, tag TEXT);
                 CREATE FUNCTION called() RETURNS trigger LANGUAGE plpgsql {attributes} AS $$
                 BEGIN {body} RETURN NEW; END $$;
                 CREATE TRIGGER called AFTER INSERT ON calls
                     FOR EACH ROW EXECUTE FUNCTION called();
                 GRANT ALL ON calls TO app;
                 {rest}"
        ),
    )
}

/// Runs `body` on both engines from an `AFTER INSERT` trigger on `calls`
/// whose function holds `attributes`, for each of a few rows.
fn agree_in_trigger(attributes: &str, rest: &str, body: &str) {
    agree_in_trigger_with(&audited(), attributes, rest, body);
}

/// [`agree_in_trigger`] translating with `options`.
fn agree_in_trigger_with(options: &Pg2SqliteOptions, attributes: &str, rest: &str, body: &str) {
    for policies in ["", SECURED] {
        let schema = calling(policies, attributes, rest, body);
        let mut engines = Engines::new(&schema, options.clone());
        engines.agree(ROWS, None);
        for call in ["(1, '!')", "(3, '-')", "(4, '?')"] {
            engines.agree(&format!("INSERT INTO calls VALUES {call}"), None);
        }
    }
}

/// Makes `called()` a function of `keeper`, whom no policy binds.
const KEPT: &str = "CREATE ROLE keeper BYPASSRLS;
    GRANT ALL ON items, others, i, shown TO keeper;
    ALTER FUNCTION called() OWNER TO keeper;";

#[test]
fn a_trigger_body_writes_an_aliased_target() {
    agree_in_trigger("", "", BODY);
}

#[test]
fn a_definer_body_writes_an_aliased_target() {
    agree_in_trigger("SECURITY DEFINER", KEPT, BODY);
}

#[test]
fn a_definer_body_writes_a_target_by_its_name() {
    let body = "UPDATE items SET note = items.tag || NEW.tag WHERE items.id = NEW.id;
        UPDATE items SET note = (SELECT max(items.tag) FROM items) WHERE items.id = NEW.id + 1;
        INSERT INTO items SELECT items.id + 10, items.tag FROM items WHERE items.id = NEW.id;
        DELETE FROM items WHERE items.id = NEW.id + 9;";
    agree_in_trigger("SECURITY DEFINER", KEPT, body);
}

#[test]
fn a_trigger_body_writes_an_aliased_view() {
    let body = "UPDATE shown AS s SET tag = s.tag || NEW.tag WHERE s.id = NEW.id;
        DELETE FROM shown AS s WHERE s.id = NEW.id + 1;";
    agree_in_trigger("", "", body);
}

#[test]
fn an_instead_of_trigger_writes_an_aliased_target() {
    for (attributes, rest) in [("", ""), ("SECURITY DEFINER", KEPT)] {
        for policies in ["", SECURED] {
            let schema = batch(
                "INT",
                "tag TEXT, note TEXT",
                "",
                &[],
                &format!(
                    "{policies}{BESIDE}
                     CREATE VIEW calls WITH (security_invoker = true) AS SELECT id, tag FROM items;
                     CREATE FUNCTION called() RETURNS trigger LANGUAGE plpgsql {attributes} AS $$
                     BEGIN
                         UPDATE items AS i SET tag = i.tag || NEW.tag WHERE i.id = OLD.id;
                         RETURN NEW;
                     END $$;
                     CREATE TRIGGER called INSTEAD OF UPDATE ON calls
                         FOR EACH ROW EXECUTE FUNCTION called();
                     GRANT ALL ON calls TO app;
                     {rest}"
                ),
            );
            let mut engines = Engines::new(&schema, audited());
            engines.agree(ROWS, None);
            engines.agree("UPDATE calls SET tag = '!' WHERE id < 3", None);
        }
    }
}

/// `sqlite_version()` stands in for an exemption function, being true and
/// taking no argument.
#[test]
fn an_exempted_body_writes_a_target_by_its_name_or_alias() {
    let by_name = "UPDATE items SET note = items.tag || NEW.tag WHERE items.id = NEW.id;
        DELETE FROM items WHERE items.id = NEW.id + 1;";
    for body in [BODY, by_name] {
        let options = audited().with_rls_exemption_function("sqlite_version");
        agree_in_trigger_with(&options, "", "", body);
    }
}

/// SQLite takes the alias from 3.53 on, past the oldest version the
/// translation supports.
#[test]
fn a_trigger_body_gives_no_target_an_alias() {
    let by_name = "UPDATE items SET note = items.tag WHERE items.id = NEW.id;
        DELETE FROM items WHERE items.id = NEW.id + 1;";
    for policies in ["", SECURED] {
        for (attributes, rest) in [("", ""), ("SECURITY DEFINER", KEPT)] {
            for body in [BODY, by_name] {
                let schema = calling(policies, attributes, rest, body);
                let translated = Pg2Sqlite::default()
                    .sql(&format!("CREATE ROLE app;{schema}"))
                    .expect("parse")
                    .translate(&audited())
                    .expect("translate")
                    .into_vec();
                let mut written = 0;
                for statement in &translated {
                    let Statement::CreateTrigger(trigger) = statement else { continue };
                    for inner in trigger.statements.iter().flat_map(|body| body.statements()) {
                        let target = match inner {
                            Statement::Update(update) => &update.table.relation,
                            Statement::Delete(delete) => {
                                let (FromTable::WithFromKeyword(targets)
                                | FromTable::WithoutKeyword(targets)) = &delete.from;
                                &targets[0].relation
                            }
                            _ => continue,
                        };
                        written += 1;
                        assert!(
                            matches!(target, TableFactor::Table { alias: None, .. }),
                            "{inner} in {statement}"
                        );
                    }
                }
                assert!(written > 0, "no trigger writes a row");
            }
        }
    }
}
