//! A write naming a view PostgreSQL cannot rewrite onto the relation it reads,
//! which no `INSTEAD OF` trigger takes, fails on the replica when it runs with
//! PostgreSQL 18's `55000` and message.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, postgres_error};
use sqlstate::pg;

use crate::helpers::catalogs::BothCatalogs;

const SCHEMA: &str = "CREATE TABLE base (id INTEGER PRIMARY KEY, score INTEGER NOT NULL);
    CREATE VIEW v AS SELECT DISTINCT id, score FROM base;
    INSERT INTO base VALUES (1, 5);";

/// A replica holding `schema`, translated and applied.
fn replica(schema: &str) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("SQLite opens");
    let script = BothCatalogs::default()
        .sql(schema)
        .expect("the schema parses")
        .translate(&Pg2SqliteOptions::default())
        .expect("the schema translates");
    script.register_functions(&mut connection).expect("the helpers register");
    for statement in script.iter() {
        connection.batch_execute(&format!("{statement};")).expect("the schema applies");
    }
    connection
}

/// The SQLSTATE and message PostgreSQL reports for `write`, run on the
/// replica of `schema`, or `None` when it runs.
fn refusal(schema: &str, write: &str) -> Option<(sqlstate::SqlState, String)> {
    let mut connection = replica(schema);
    let built = Pg2Sqlite::default().sql(schema).expect("the schema parses").build_schema();
    let translated = Pg2Sqlite::default()
        .sql(write)
        .expect("the write parses")
        .translate_to_sql_with_schema(
            &built.expect("the schema builds"),
            &Pg2SqliteOptions::default(),
        )
        .expect("the write translates")
        .into_vec()
        .join(";\n");
    let error = connection.batch_execute(&translated).err()?;
    let diesel::result::Error::DatabaseError(_, information) = &error else {
        panic!("{error:?}");
    };
    let refused = postgres_error(information.message())
        .unwrap_or_else(|| panic!("not a PostgreSQL refusal: {}", information.message()));
    Some((refused.sqlstate(), refused.message().to_owned()))
}

#[test]
fn view_writes_require_an_instead_of_trigger_for_the_command() {
    let triggered = format!(
        "{SCHEMA}
         CREATE FUNCTION rescore() RETURNS TRIGGER LANGUAGE plpgsql AS $$
         BEGIN UPDATE base SET score = NEW.score WHERE id = OLD.id; RETURN NEW; END $$;
         CREATE TRIGGER v_rescore INSTEAD OF UPDATE ON v FOR EACH ROW EXECUTE FUNCTION rescore();"
    );
    for (name, schema, write, message) in [
        (
            "unhandled insert",
            SCHEMA,
            "INSERT INTO v VALUES (2, 6)",
            Some(r#"cannot insert into view "v""#),
        ),
        ("unhandled update", SCHEMA, "UPDATE v SET score = 7", Some(r#"cannot update view "v""#)),
        ("unhandled delete", SCHEMA, "DELETE FROM v", Some(r#"cannot delete from view "v""#)),
        ("handled update", triggered.as_str(), "UPDATE v SET score = 7", None),
        (
            "update trigger leaves insert unhandled",
            triggered.as_str(),
            "INSERT INTO v VALUES (2, 6)",
            Some(r#"cannot insert into view "v""#),
        ),
    ] {
        assert_eq!(
            refusal(schema, write),
            message.map(|message| (pg::OBJECT_NOT_IN_PREREQUISITE_STATE, message.to_owned())),
            "{name}"
        );
    }
}
