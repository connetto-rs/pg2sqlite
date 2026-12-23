use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers::catalogs::BothCatalogs;

const TABLES: &str = "
CREATE TABLE inputs (id INTEGER PRIMARY KEY);
CREATE TABLE candidates (id INTEGER PRIMARY KEY);
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("counted_dispatch_uuid")
}

#[test]
fn generated_dispatcher_refuses_user_table_writes() {
    let source = format!(
        "{TABLES}
        CREATE FUNCTION loop_body() RETURNS trigger LANGUAGE plpgsql AS $$
        DECLARE candidate_id INTEGER;
        BEGIN
            FOR candidate_id IN SELECT id FROM candidates LOOP
                DECLARE generated_id UUID := uuidv7(); BEGIN
                    IF generated_id IS NULL THEN RAISE EXCEPTION 'missing'; END IF;
                    INSERT INTO inputs VALUES (candidate_id);
                END;
            END LOOP;
            RETURN NEW;
        END $$;
        CREATE TRIGGER loop_body BEFORE INSERT ON inputs
        FOR EACH ROW EXECUTE FUNCTION loop_body();"
    );
    let message = BothCatalogs::default()
        .sql(&source)
        .unwrap()
        .translate(&options())
        .expect_err("iteration-local storage must not permit writes to user tables")
        .to_string();
    assert!(
        message.contains("the work a FOR loop or a PERFORM runs per row writes `inputs`"),
        "{message}"
    );
}

#[test]
fn generated_dispatcher_refuses_unnamed_query_inputs() {
    for (query, refusal) in
        [("SELECT * FROM candidates", "selects a wildcard"), ("VALUES (1), (2)", "is no SELECT")]
    {
        let source = format!(
            "{TABLES}
            CREATE FUNCTION loop_body() RETURNS trigger LANGUAGE plpgsql AS $$
            DECLARE candidate_id INTEGER;
            BEGIN
                FOR candidate_id IN {query} LOOP
                    DECLARE generated_id UUID := uuidv7(); BEGIN
                        IF generated_id IS NULL THEN RAISE EXCEPTION 'missing'; END IF;
                    END;
                END LOOP;
                RETURN NEW;
            END $$;
            CREATE TRIGGER loop_body BEFORE INSERT ON inputs
            FOR EACH ROW EXECUTE FUNCTION loop_body();"
        );
        let message = BothCatalogs::default()
            .sql(&source)
            .unwrap()
            .translate(&options())
            .expect_err("a dispatched query needs individually named columns")
            .to_string();
        assert!(message.contains(refusal), "{query} {message}");
    }
}
