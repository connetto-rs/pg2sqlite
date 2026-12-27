use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::{
    catalogs::BothCatalogs,
    run_translated::{run_translated_default, run_translated_on},
};

#[test]
fn temporary_trigger_cannot_write_a_shadowed_permanent_table() {
    for action in [
        "INSERT INTO public.scratch VALUES (NEW.id, 'permanent')",
        "UPDATE public.scratch SET tag = 'updated' WHERE id = NEW.id",
        "DELETE FROM public.scratch WHERE id = NEW.id",
    ] {
        crate::helpers::translate::assert_refused(
            &format!(
                "CREATE TABLE scratch (id INTEGER PRIMARY KEY, tag TEXT);
                 CREATE TEMP TABLE scratch (id INTEGER PRIMARY KEY, tag TEXT);
                 CREATE TEMP TABLE source_rows (id INTEGER PRIMARY KEY);
                 CREATE FUNCTION write_scratch() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN {action}; RETURN NEW; END; $$;
                 CREATE TRIGGER write_scratch AFTER INSERT ON source_rows
                 FOR EACH ROW EXECUTE FUNCTION write_scratch();"
            ),
            "cannot write to qualified relation \"main.scratch\" from a temporary trigger",
        );
    }
}

#[test]
fn dropping_shadowing_index_preserves_permanent_unique_index() {
    let rows = run_translated_default(
        "CREATE TABLE scratch (id INTEGER, tag INTEGER);
         CREATE TEMP TABLE scratch (id INTEGER, tag INTEGER);
         CREATE UNIQUE INDEX scratch_id ON public.scratch(id);
         CREATE UNIQUE INDEX scratch_id ON scratch(tag);
         INSERT INTO public.scratch VALUES (1,10),(1,20),(2,10) ON CONFLICT DO NOTHING;
         INSERT INTO scratch VALUES (1,10),(1,20),(2,10) ON CONFLICT DO NOTHING;
         DROP INDEX scratch_id;
         INSERT INTO scratch VALUES (2,10);
         INSERT INTO public.scratch VALUES (1,30) ON CONFLICT DO NOTHING;
         SELECT count(*) FROM public.scratch UNION ALL SELECT count(*) FROM scratch;",
    );
    assert_eq!(rows, vec![Some("2".to_string()), Some("3".to_string())]);
}

#[test]
fn dropping_a_qualified_index_preserves_the_temporary_one_shadowing_it() {
    let rows = run_translated_default(
        "CREATE TABLE scratch (id INTEGER, tag INTEGER);
         CREATE TEMP TABLE scratch (id INTEGER, tag INTEGER);
         CREATE UNIQUE INDEX scratch_id ON public.scratch(id);
         CREATE UNIQUE INDEX scratch_id ON scratch(tag);
         DROP INDEX public.scratch_id;
         INSERT INTO public.scratch VALUES (1,10),(1,20),(2,10) ON CONFLICT DO NOTHING;
         INSERT INTO scratch VALUES (1,10),(1,20),(2,10) ON CONFLICT DO NOTHING;
         SELECT count(*) FROM public.scratch UNION ALL SELECT count(*) FROM scratch;",
    );
    assert_eq!(rows, vec![Some("3".to_string()), Some("2".to_string())]);
}

/// PostgreSQL 18.7 keeps the unique key of the index left standing, whichever
/// of the two the statement drops.
#[test]
fn dropping_a_nulls_not_distinct_index_leaves_its_namesake_enforcing() {
    let unique = "NULLS NOT DISTINCT";
    for (lasting, passing, drop, kept) in [
        (unique, unique, "DROP INDEX public.shared_name", ["2", "1"]),
        (unique, unique, "DROP INDEX shared_name", ["1", "2"]),
        (unique, unique, "DROP INDEX pg_temp.shared_name", ["1", "2"]),
        (unique, "", "DROP INDEX shared_name", ["1", "2"]),
        ("", unique, "DROP INDEX public.shared_name", ["2", "1"]),
    ] {
        let rows = run_translated_default(&format!(
            "CREATE TABLE lasting (id INTEGER, tag INTEGER);
             CREATE TEMP TABLE passing (id INTEGER, tag INTEGER);
             CREATE UNIQUE INDEX shared_name ON lasting(id) {lasting};
             CREATE UNIQUE INDEX shared_name ON passing(tag) {passing};
             {drop};
             INSERT INTO lasting VALUES (NULL,1),(NULL,2) ON CONFLICT DO NOTHING;
             INSERT INTO passing VALUES (1,NULL),(2,NULL) ON CONFLICT DO NOTHING;
             SELECT count(*) FROM lasting UNION ALL SELECT count(*) FROM passing;"
        ));
        assert_eq!(rows, kept.map(|count| Some(count.to_owned())), "{lasting} {passing} {drop}");
    }
}

#[test]
fn an_attached_index_keeps_its_database_beside_a_temporary_namesake() {
    let indexes = [
        "CREATE UNIQUE INDEX shared_name ON lasting(id);",
        "CREATE UNIQUE INDEX shared_name ON passing(tag);",
    ];
    for [first, second] in [indexes, [indexes[1], indexes[0]]] {
        let mut connection = crate::helpers::establish_connection();
        connection.batch_execute("ATTACH ':memory:' AS shared").expect("attach");
        let rows = run_translated_on(
            &mut connection,
            &format!(
                "CREATE TABLE lasting (id INTEGER, tag INTEGER);
                 CREATE TEMP TABLE passing (id INTEGER, tag INTEGER);
                 {first} {second}
                 INSERT INTO lasting VALUES (1,10),(1,20) ON CONFLICT DO NOTHING;
                 DROP INDEX public.shared_name;
                 INSERT INTO lasting VALUES (1,30);
                 INSERT INTO passing VALUES (1,10),(2,10) ON CONFLICT DO NOTHING;
                 SELECT count(*) FROM lasting UNION ALL SELECT count(*) FROM passing;"
            ),
            &Pg2SqliteOptions::default().with_attached_tables("shared", ["lasting"]),
            &[],
        );
        assert_eq!(rows, vec![Some("2".to_string()), Some("1".to_string())]);
    }
}

#[test]
fn temp_shadows_statement_targets_preserve_their_database() {
    for temporary_first in [false, true] {
        let permanent = "CREATE TABLE public.scratch (id INTEGER PRIMARY KEY, tag INTEGER);";
        let temporary = "CREATE TEMP TABLE scratch (id INTEGER PRIMARY KEY, tag INTEGER);";
        let tables = if temporary_first {
            format!("{temporary} {permanent}")
        } else {
            format!("{permanent} {temporary}")
        };
        for relation in ["public.scratch", "pg_temp.scratch", "scratch"] {
            let permanent = relation == "public.scratch";
            let other = if permanent { "pg_temp.scratch" } else { "public.scratch" };
            for (statement, expected) in [
                (format!("INSERT INTO {relation} VALUES (3,30) RETURNING tag;"), "30"),
                (
                    format!("UPDATE {relation} SET tag = tag + 1 RETURNING tag;"),
                    if permanent { "11" } else { "21" },
                ),
                (
                    format!("DELETE FROM {relation} RETURNING tag;"),
                    if permanent { "10" } else { "20" },
                ),
                (
                    format!("TRUNCATE {relation}; SELECT tag FROM {other};"),
                    if permanent { "20" } else { "10" },
                ),
                (
                    format!(
                        "ALTER TABLE {relation} ADD COLUMN added INTEGER DEFAULT 7;
                         SELECT added FROM {relation};"
                    ),
                    "7",
                ),
                (
                    format!(
                        "COMMENT ON TABLE {relation} IS 'table';
                         COMMENT ON COLUMN {relation}.tag IS 'column';
                         SELECT tag FROM {relation};"
                    ),
                    if permanent { "10" } else { "20" },
                ),
            ] {
                let rows = run_translated_default(&format!(
                    "{tables}
                     INSERT INTO public.scratch VALUES (1,10);
                     INSERT INTO pg_temp.scratch VALUES (2,20);
                     {statement}"
                ));
                assert_eq!(rows, vec![Some(expected.to_string())], "{statement}");
            }
            let rows = run_translated_default(&format!(
                "{tables}
                 INSERT INTO public.scratch VALUES (1,10);
                 INSERT INTO pg_temp.scratch VALUES (2,20);
                 INSERT INTO {relation} VALUES (1,100),(2,200)
                 ON CONFLICT (id) DO UPDATE SET tag = excluded.tag;
                 SELECT tag FROM public.scratch UNION ALL SELECT tag FROM pg_temp.scratch;"
            ));
            let expected = if permanent { ["100", "200", "20"] } else { ["10", "100", "200"] };
            assert_eq!(rows, expected.map(|value| Some(value.to_string())));
        }
    }
}

#[test]
fn foreign_keys_keep_the_parent_their_name_reached_when_declared() {
    let emitted = BothCatalogs::default()
        .sql(
            "CREATE TABLE p (id INT PRIMARY KEY);
             ALTER TABLE p ENABLE ROW LEVEL SECURITY;
             CREATE POLICY everyone ON p USING (true);
             GRANT ALL ON p TO PUBLIC;
             CREATE TABLE t (id INT PRIMARY KEY, parent INT REFERENCES p(id));
             CREATE TEMP TABLE p (id INT PRIMARY KEY);
             CREATE TEMP TABLE c (id INT PRIMARY KEY, parent INT REFERENCES p(id));",
        )
        .unwrap()
        .translate_to_sql(&Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"))
        .unwrap()
        .into_vec();
    let references = |table: &str| {
        emitted
            .iter()
            .find_map(|statement| {
                statement
                    .strip_prefix(table)
                    .and_then(|rest| rest.split_once("REFERENCES "))
                    .and_then(|(_, parent)| parent.split_once(' '))
                    .map(|(parent, _)| parent.to_owned())
            })
            .unwrap()
    };
    assert_eq!(references("CREATE TABLE t "), "p_rls");
    assert_eq!(references("CREATE TEMPORARY TABLE c "), "p");
}

#[test]
fn temp_shadows_views_created_before_shadowing_keep_their_bound_table() {
    for relation in ["public.scratch", "scratch"] {
        let rows = run_translated_default(&format!(
            "CREATE TABLE public.scratch (id INTEGER);
             INSERT INTO public.scratch VALUES (10);
             CREATE VIEW seen AS SELECT id FROM {relation};
             CREATE TEMP TABLE scratch (id INTEGER);
             INSERT INTO pg_temp.scratch VALUES (20);
             SELECT id FROM seen;"
        ));
        assert_eq!(rows, vec![Some("10".to_string())]);
    }
}

#[test]
fn temp_shadows_views_bind_both_databases_and_preserve_ctes() {
    let rows = run_translated_default(
        "CREATE TABLE public.scratch (id INTEGER);
         INSERT INTO public.scratch VALUES (10);
         CREATE TEMP TABLE scratch (id INTEGER);
         INSERT INTO pg_temp.scratch VALUES (20);
         CREATE VIEW seen AS
             WITH scratch AS (SELECT 30 AS id)
             SELECT id FROM public.scratch
             UNION ALL SELECT id FROM pg_temp.scratch
             UNION ALL SELECT id FROM scratch;
         SELECT id FROM seen ORDER BY id;",
    );
    assert_eq!(rows, vec![Some("10".into()), Some("20".into()), Some("30".into())]);
}

/// Dropping a column-specific trigger preserves the other owner's frame.
#[test]
fn temp_shadows_dropping_column_trigger_preserves_other_owner() {
    let rows = run_translated_default(
        "CREATE TABLE scratch (id INTEGER PRIMARY KEY, tag INTEGER, note INTEGER);
        CREATE TEMP TABLE scratch (id INTEGER PRIMARY KEY, tag INTEGER, note INTEGER);
        CREATE TABLE audit (value INTEGER);
        CREATE FUNCTION record_tag() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO audit VALUES (NEW.tag); RETURN NEW; END; $$;
        CREATE FUNCTION record_note() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO audit VALUES (NEW.note); RETURN NEW; END; $$;
        CREATE TRIGGER record_tag AFTER UPDATE OF tag ON public.scratch
        FOR EACH ROW EXECUTE FUNCTION record_tag();
        CREATE TRIGGER record_note AFTER UPDATE OF note ON public.scratch
        FOR EACH ROW EXECUTE FUNCTION record_note();
        CREATE TRIGGER record_tag AFTER UPDATE OF tag ON pg_temp.scratch
        FOR EACH ROW EXECUTE FUNCTION record_tag();
        CREATE TRIGGER record_note AFTER UPDATE OF note ON pg_temp.scratch
        FOR EACH ROW EXECUTE FUNCTION record_note();
        DROP TRIGGER record_tag ON scratch;
        INSERT INTO public.scratch VALUES (1, 0, 0);
        INSERT INTO pg_temp.scratch VALUES (1, 0, 0);
        UPDATE public.scratch SET tag = 3, note = 4;
        UPDATE pg_temp.scratch SET tag = 5, note = 6;
        SELECT value FROM audit ORDER BY value;",
    );
    assert_eq!(rows, ["3", "4", "6"].map(|value| Some(value.to_string())));
}

/// A view reading a temporary table is temporary even when written without
/// `TEMP`, so it shadows the permanent view of its name. PostgreSQL 18
/// answers 2 through the bare name and 1 through `public`.
#[test]
fn a_view_reading_a_temporary_table_shadows_the_permanent_view() {
    let rows = run_translated_default(
        "CREATE TABLE t (id INTEGER PRIMARY KEY);
         CREATE VIEW v AS SELECT id FROM t;
         CREATE TEMP TABLE tt (id INTEGER PRIMARY KEY);
         CREATE VIEW v AS SELECT id FROM tt;
         INSERT INTO t VALUES (1);
         INSERT INTO tt VALUES (2);
         SELECT id FROM v UNION ALL SELECT id FROM public.v;",
    );
    assert_eq!(rows, [Some("2".to_owned()), Some("1".to_owned())]);
}

/// PostgreSQL 18 fires the trigger left standing, whichever of the two the
/// statement drops.
#[test]
fn dropping_a_trigger_leaves_its_namesake_on_the_other_table_firing() {
    for (dropped, kept) in [("public", "temporary"), ("pg_temp", "permanent")] {
        let rows = run_translated_default(&format!(
            "CREATE TABLE log (entry TEXT);
             CREATE FUNCTION log_permanent() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN INSERT INTO log VALUES ('permanent'); RETURN NEW; END $$;
             CREATE FUNCTION log_temporary() RETURNS trigger LANGUAGE plpgsql AS $$
                 BEGIN INSERT INTO log VALUES ('temporary'); RETURN NEW; END $$;
             CREATE TABLE scratch (id INTEGER);
             CREATE TRIGGER logs AFTER INSERT ON scratch
                 FOR EACH ROW EXECUTE FUNCTION log_permanent();
             CREATE TEMP TABLE scratch (id INTEGER);
             CREATE TRIGGER logs AFTER INSERT ON pg_temp.scratch
                 FOR EACH ROW EXECUTE FUNCTION log_temporary();
             DROP TRIGGER logs ON {dropped}.scratch;
             INSERT INTO public.scratch VALUES (1);
             INSERT INTO pg_temp.scratch VALUES (1);
             SELECT entry FROM log;"
        ));
        assert_eq!(rows, vec![Some(kept.to_owned())], "dropped on {dropped}");
    }
}
