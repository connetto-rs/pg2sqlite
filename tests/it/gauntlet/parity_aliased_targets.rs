//! Parity for an `UPDATE` or `DELETE` that aliases its target, which SQLite
//! resolves on a table and not on the view standing for one.

use pg2sqlite::prelude::Pg2SqliteOptions;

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
        let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
        let mut engines = Engines::new(&schema, options);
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
