//! Parity for a `RETURNING` reading a column a `BEFORE` row trigger assigns,
//! which SQLite answers before the replica's `AFTER` rewrite of the trigger
//! writes it.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use super::{
    harness::execute_ddl,
    parity_assigned_keys::batch,
    parity_filled_policies::{Engines, Returned, items},
    parity_insert_stamps,
};
use crate::{helpers, helpers::catalogs::BothCatalogs};

const COLUMNS: &str = "tag TEXT, note TEXT";

const SECURED: &str = "ALTER TABLE items ENABLE ROW LEVEL SECURITY;
    CREATE POLICY every_row ON items USING (true) WITH CHECK (true);";

/// Keeps the first tag a row is given, as a first archive time is.
const STAMP: &str = "IF NEW.tag IS NOT NULL THEN
        IF TG_OP = 'UPDATE' AND OLD.tag IS NOT NULL THEN NEW.tag := OLD.tag;
        ELSE NEW.tag := 'stamped'; END IF;
    END IF";

/// `items` with `columns`, each of `fills` run by a trigger on `events`.
fn engines(columns: &str, events: &str, fills: &[&str], rest: &str) -> Engines {
    Engines::new(&batch("INT", columns, events, fills, rest), Pg2SqliteOptions::default())
}

/// The same table plain, behind the view of its policies, and with inserts
/// that return sent to the table behind that view.
fn each_storage(events: &str, fills: &[&str]) -> impl Iterator<Item = Engines> {
    let audited = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let secured = batch("INT", COLUMNS, events, fills, SECURED);
    // Built one at a time, since each holds a test cluster.
    [
        (batch("INT", COLUMNS, events, fills, ""), Pg2SqliteOptions::default()),
        (secured.clone(), audited.clone()),
        (secured, audited.with_strict_rls_validation()),
    ]
    .into_iter()
    .map(|(batch, options)| Engines::new(&batch, options))
}

#[test]
fn a_value_the_written_row_decides_is_returned() {
    for mut engines in each_storage("INSERT OR UPDATE", &["NEW.tag := NEW.tag || '*'"]) {
        for dml in [
            "INSERT INTO items VALUES (1, 'a', 'n') RETURNING id, tag, note",
            "INSERT INTO items VALUES (2, 'b', NULL), (3, NULL, 'n') RETURNING *",
            "INSERT INTO items AS i VALUES (4, 'd', 'n') RETURNING i.*",
            "UPDATE items SET tag = 'b' WHERE id < 3 RETURNING *",
            "UPDATE items SET note = 'm' RETURNING id, tag, note",
            "UPDATE items SET tag = 'c' WHERE id = 1 RETURNING id, coalesce(tag, '') || note AS tag, note",
            "UPDATE items AS i SET tag = 'd' WHERE id = 1 RETURNING i.id, i.tag, i.note",
            "UPDATE items SET tag = 'e' WHERE id = 1 RETURNING id, new.tag, note",
        ] {
            engines.return_alike(dml);
        }
    }
}

#[test]
fn a_value_reading_a_column_the_update_leaves_alone_is_returned() {
    let fill = "IF TG_OP = 'UPDATE' THEN NEW.note := OLD.note || '+'; END IF";
    for mut engines in each_storage("INSERT OR UPDATE", &[fill]) {
        engines.return_alike("INSERT INTO items VALUES (1, 'a', 'n') RETURNING *");
        engines.return_alike("UPDATE items SET tag = 'b' RETURNING *");
        engines.return_alike("UPDATE items SET tag = 'c' RETURNING *");
    }
}

#[test]
fn a_value_kept_from_the_old_row_is_returned() {
    for mut engines in each_storage("INSERT OR UPDATE OF tag", &[STAMP]) {
        for dml in [
            "INSERT INTO items VALUES (1, 'mine', 'n'), (2, NULL, 'n') RETURNING *",
            "UPDATE items SET tag = 'later' RETURNING *",
            "UPDATE items SET tag = 'again', note = 'm' WHERE id = 1 RETURNING id, tag, note",
            "UPDATE items SET note = 'o' RETURNING *",
            "UPDATE items SET tag = NULL WHERE id = 1 RETURNING *",
            "UPDATE items SET tag = note RETURNING *",
        ] {
            engines.return_alike(dml);
        }
    }
}

#[test]
fn a_kept_value_is_returned_beside_what_does_not_read_it() {
    let beside = format!("{STAMP}; NEW.note := 'n'");
    for fills in [&[STAMP, "NEW.note := NEW.id || '!'"][..], &[beside.as_str()]] {
        let mut engines = engines(COLUMNS, "INSERT OR UPDATE", fills, "");
        engines.return_alike("INSERT INTO items VALUES (1, 'a'), (2, NULL) RETURNING *");
        engines.return_alike("UPDATE items SET tag = 'b' RETURNING *");
        engines.return_alike("UPDATE items SET tag = 'c' RETURNING *");
    }
}

/// Fills the tag of a row whose note asks for it.
const CONDITIONAL: &str = "CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
     BEGIN NEW.tag := 'filled'; RETURN NEW; END $$;
     CREATE TRIGGER fill BEFORE INSERT OR UPDATE ON items
         FOR EACH ROW WHEN (NEW.note = 'fill') EXECUTE FUNCTION fill();";

#[test]
fn a_delivered_row_returns_as_the_server_sent_it() {
    for (fills, rest) in
        [(&[STAMP][..], ""), (&["NEW.tag := NEW.tag || '*'"], ""), (&[], CONDITIONAL)]
    {
        for secured in ["", SECURED] {
            let events = "INSERT OR UPDATE OF tag";
            let schema = batch("INT", COLUMNS, events, fills, &format!("{rest}{secured}"));
            let mut engines = Engines::new(&schema, parity_insert_stamps::options());
            for (delivered, id) in [(false, 1), (true, 2)] {
                engines.deliver(delivered);
                engines.return_alike(&format!(
                    "INSERT INTO items VALUES ({id}, 'a', 'fill'), ({id}0, 'b', 'n') RETURNING *"
                ));
                engines.return_alike("UPDATE items SET tag = 'c' RETURNING *");
            }
        }
    }
}

/// The view computes the value where the batch creating the trigger also holds
/// the insert.
#[test]
fn an_insert_in_the_batch_of_its_trigger_returns_the_value() {
    for fill in [STAMP, "NEW.tag := coalesce(NEW.note, 'none')"] {
        let schema = batch("INT", COLUMNS, "INSERT OR UPDATE OF tag", &[fill], SECURED);
        let insert = "INSERT INTO items VALUES (1, 'a', 'n'), (2, NULL, NULL) RETURNING *";
        let translated = BothCatalogs::default()
            .sql(&format!("CREATE ROLE app;{schema}{insert};"))
            .expect("parse")
            .translate(&parity_insert_stamps::options())
            .expect("translate")
            .into_vec();
        let (insert, schema) = translated.split_last().expect("a statement");
        let mut replica = helpers::establish_connection();
        parity_insert_stamps::delivering(&mut replica, false);
        execute_ddl(&mut replica, schema);
        let returned: Vec<_> = diesel::sql_query(insert.to_string())
            .load::<Returned>(&mut replica)
            .expect("insert")
            .into_iter()
            .map(|row| (row.id, row.tag, row.note))
            .collect();
        let stored: Vec<(i32, Option<String>, Option<String>)> =
            items::table.order(items::id).load(&mut replica).expect("read the replica");
        let tags = if fill == STAMP { [Some("stamped"), None] } else { [Some("n"), Some("none")] };
        let [first, second] = tags.map(|tag| tag.map(str::to_owned));
        assert_eq!(stored, [(1, first, Some("n".to_owned())), (2, second, None)], "{insert}");
        assert_eq!(returned, stored, "{insert}");
    }
}

#[test]
fn a_condition_decides_which_rows_return_the_value() {
    let mut engines = engines(COLUMNS, "INSERT", &[], CONDITIONAL);
    engines.return_alike("INSERT INTO items VALUES (1, 'a', 'fill'), (2, 'b', 'n') RETURNING *");
    engines.return_alike("UPDATE items SET tag = 'c' RETURNING *");
    engines.return_alike("UPDATE items SET note = 'fill' WHERE id = 2 RETURNING *");
}

#[test]
fn each_trigger_answers_for_the_columns_it_assigns() {
    for note in ["'n' || NEW.id", "NEW.tag"] {
        let fills = [&format!("NEW.note := {note}"), "NEW.tag := NEW.tag || '*'"];
        let mut engines = engines(COLUMNS, "INSERT OR UPDATE", &fills, "");
        engines.return_alike("INSERT INTO items VALUES (1, 'a') RETURNING *");
        engines.return_alike("UPDATE items SET tag = 'b' RETURNING *");
    }
}

#[test]
fn a_value_neither_row_decides_is_refused() {
    let insert = "INSERT INTO items (id, tag) VALUES (1, 'a')";
    let update = "UPDATE items SET tag = 'a'";
    let upsert = "INSERT INTO items (id, tag) VALUES (1, 'a')
        ON CONFLICT (id) DO UPDATE SET tag = excluded.tag";
    let starred = "NEW.tag := NEW.tag || '*'";
    let copied = format!("{STAMP}; NEW.note := NEW.tag");
    for (fills, dml, column) in [
        (&["NEW.tag := (SELECT max(i.tag) FROM items i)"][..], insert, "tag"),
        (&["NEW.tag := random()::text"][..], insert, "tag"),
        (&["IF TG_OP = 'UPDATE' THEN NEW.note := OLD.tag; END IF"][..], update, "note"),
        (&["IF TG_OP = 'UPDATE' THEN NEW.tag := OLD.tag || NEW.tag; END IF"][..], update, "tag"),
        (&["NEW.note := NEW.tag", STAMP][..], update, "tag"),
        (&[copied.as_str()][..], update, "tag"),
        (&[STAMP][..], "UPDATE items SET tag = random()::text", "tag"),
        (&[STAMP][..], "UPDATE items SET (tag, note) = ('a', 'b')", "tag"),
        (&[starred][..], upsert, "tag"),
        (&["IF TG_OP = 'UPDATE' THEN NEW.note := 'n'; END IF"][..], upsert, "note"),
    ] {
        let engines = engines(COLUMNS, "INSERT OR UPDATE", fills, "");
        for returning in ["*", column, &format!("(SELECT items.{column})")] {
            let refusal = engines.refusal(&format!("{dml} RETURNING {returning}"));
            assert!(
                refusal.as_ref().is_some_and(|refusal| {
                    refusal.contains("RETURNING reads") && refusal.contains("fill_")
                }),
                "{fills:?}: {dml} RETURNING {returning}: {refusal:?}"
            );
        }
        assert_eq!(engines.refusal(&format!("{dml} RETURNING id")), None, "{fills:?}: {dml}");
        assert_eq!(engines.refusal(dml), None, "{fills:?}: {dml}");
    }
}

#[test]
fn a_kept_value_is_refused_beside_another_relation() {
    let engines = engines(COLUMNS, "UPDATE", &[STAMP], "CREATE TABLE other (id INT PRIMARY KEY);");
    let update = "UPDATE items SET tag = 'a' FROM other WHERE other.id = items.id RETURNING";
    let refusal = engines.refusal(&format!("{update} items.tag")).expect("refused");
    assert!(refusal.contains("RETURNING reads tag"), "{refusal}");
    assert_eq!(engines.refusal(&format!("{update} items.note")), None);
}

/// SQLite computes a generated column it returns from the row as written.
#[test]
fn a_column_generated_from_an_assigned_one_is_refused() {
    let columns = "tag TEXT, note TEXT GENERATED ALWAYS AS (tag || '!') STORED,
        kept TEXT, beside TEXT GENERATED ALWAYS AS (kept || '!') STORED";
    let engines = engines(columns, "INSERT", &["NEW.tag := NEW.tag || '*'"], "");
    let insert = "INSERT INTO items (id, tag) VALUES (1, 'a') RETURNING";
    let refusal = engines.refusal(&format!("{insert} note")).expect("refused");
    assert!(refusal.contains("RETURNING reads note"), "{refusal}");
    assert_eq!(engines.refusal(&format!("{insert} id, tag, beside")), None);
}

/// The view of a policy returns `NULL` for a default the insert left out.
#[test]
fn a_value_reading_a_default_the_view_leaves_out_is_refused() {
    let columns = "tag TEXT, note TEXT DEFAULT 'n'";
    let schema = batch("INT", columns, "INSERT", &["NEW.tag := NEW.note || '*'"], SECURED);
    let audited = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    let mut view = Engines::new(&schema, audited.clone());
    let refusal = view.refusal("INSERT INTO items (id) VALUES (1) RETURNING id, tag");
    assert!(refusal.is_some_and(|refusal| refusal.contains("RETURNING reads tag")));
    view.return_alike(
        "INSERT INTO items (id, note) VALUES (1, 'm') RETURNING id, tag, 'm' AS note",
    );
    drop(view);
    let mut table = Engines::new(&schema, audited.with_strict_rls_validation());
    table.return_alike("INSERT INTO items (id) VALUES (1) RETURNING *");
}

diesel::table! {
    /// A replica's table, which holds a time as text.
    resources (id) {
        id -> Integer,
        archived_at -> Nullable<Text>,
    }
}

/// connetto-schema's `resources_stamp_archived_at`, whose time only the
/// replica's own store can be held to.
#[test]
fn an_archive_time_returns_as_stored() {
    let schema = "
        CREATE TABLE resources (id INT PRIMARY KEY, archived_at TIMESTAMPTZ);
        CREATE FUNCTION stamp_archived_at() RETURNS trigger
        LANGUAGE plpgsql SET search_path = pg_catalog, pg_temp AS $$
        BEGIN
          IF NEW.archived_at IS NOT NULL THEN
            IF TG_OP = 'UPDATE' AND OLD.archived_at IS NOT NULL THEN
              NEW.archived_at := OLD.archived_at;
            ELSE
              NEW.archived_at := now();
            END IF;
          END IF;
          RETURN NEW;
        END $$;
        CREATE TRIGGER resources_stamp_archived_at
            BEFORE INSERT OR UPDATE OF archived_at ON resources
            FOR EACH ROW EXECUTE FUNCTION stamp_archived_at();";
    type Row = (i32, Option<String>);
    #[derive(QueryableByName)]
    struct Archived {
        #[diesel(sql_type = diesel::sql_types::Integer)]
        id: i32,
        #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
        archived_at: Option<String>,
    }
    let options = Pg2SqliteOptions::default();
    let mut replica = helpers::establish_connection();
    let translated = BothCatalogs::default().sql(schema).expect("parse").translate(&options);
    execute_ddl(&mut replica, &translated.expect("translate").into_vec());
    let catalog = Pg2Sqlite::default().sql(schema).expect("parse").build_schema().expect("schema");
    let translate = |dml: &str| {
        let mut translated = Pg2Sqlite::default()
            .sql(dml)
            .expect("parse")
            .translate_to_sql_with_schema(&catalog, &options)
            .unwrap_or_else(|error| panic!("{dml}: {error}"))
            .into_vec();
        translated.pop().expect("a statement")
    };
    replica
        .batch_execute(&translate("INSERT INTO resources VALUES (1, NULL), (2, '2020-01-01Z')"))
        .expect("insert");
    let archive = translate("UPDATE resources SET archived_at = $1 RETURNING id, archived_at");
    let mut kept: Option<Vec<Row>> = None;
    for written in ["2030-05-05 00:00:00+00:00", "2031-05-05 00:00:00+00:00"] {
        let returned: Vec<Row> = diesel::sql_query(&archive)
            .bind::<diesel::sql_types::Text, _>(written)
            .load::<Archived>(&mut replica)
            .expect("archive")
            .into_iter()
            .map(|row| (row.id, row.archived_at))
            .collect();
        let stored: Vec<Row> =
            resources::table.order(resources::id).load(&mut replica).expect("read");
        assert_eq!(returned, stored, "{archive}");
        assert!(
            stored.iter().all(|(_, at)| at.as_ref().is_some_and(|at| !at.starts_with("203"))),
            "{stored:?}"
        );
        // The first archive time stays.
        assert_eq!(kept.get_or_insert_with(|| stored.clone()), &stored);
    }
}
