//! Parity for views reading a column another view computes, which PostgreSQL
//! reads and refuses to write, naming the view that computes it.

use diesel::{SqliteConnection, connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::postgres_error;

use crate::{
    helpers::postgres::{ServerDatabase, apply, fresh_database},
    test_runtime_role::{act_as, options, replica_with},
};

diesel::table! {
    items (id) {
        id -> Integer,
        label -> Nullable<Text>,
    }
}

diesel::table! {
    outermost (id) {
        id -> Integer,
        name -> Nullable<Text>,
    }
}

/// The first view reading the computed column.
const PASSING: &str = "CREATE VIEW passing AS";

const VIEWS: &str = "
    CREATE TABLE items (id INT PRIMARY KEY, label TEXT);
    CREATE VIEW computing AS SELECT id, label || '!' AS who FROM items;
    CREATE VIEW passing AS SELECT id, who FROM computing;
    CREATE VIEW outermost AS SELECT id, who AS name FROM passing;
    CREATE VIEW doubly AS SELECT id, who, who || '?' AS loud FROM computing;
    CREATE VIEW only_computed AS SELECT who FROM computing;
    CREATE VIEW closed AS SELECT label || '!' AS who FROM items;
    CREATE VIEW over_closed AS SELECT who, who || '?' AS loud FROM closed;
    CREATE VIEW two AS SELECT id, label || '!' AS first, label || '?' AS second FROM items;
    CREATE VIEW swapped AS SELECT second AS one, first AS other, id FROM two;";

const GRANTS: &str = "
    GRANT SELECT, INSERT ON items TO gateway, alice, bob;
    GRANT ALL ON computing, passing, outermost, doubly, only_computed, closed, over_closed, two,
        swapped TO gateway, alice, bob;";

/// PostgreSQL and a replica of one schema, both acting as `alice`.
struct Engines {
    postgres: ServerDatabase,
    sqlite: SqliteConnection,
}

impl Engines {
    fn new(schema: &str) -> Self {
        let mut postgres = fresh_database();
        apply(postgres.connection(), "CREATE ROLE gateway").expect("declare the login role");
        apply(postgres.connection(), schema).expect("PostgreSQL takes the schema");
        apply(postgres.connection(), "SET ROLE alice").expect("act as alice");
        act_as(Some("alice"));
        let sqlite = replica_with(schema, &options());
        let mut engines = Self { postgres, sqlite };
        engines.agree("INSERT INTO items (id, label) VALUES (1, 'q')", None);
        engines
    }

    /// Runs `dml` on both engines, holds them to the SQLSTATE and message of
    /// `refusal`, or to accepting it when `None`, and to the same rows after.
    fn agree(&mut self, dml: &str, refusal: Option<(&str, &str)>) {
        let expected = refusal.map(|(code, message)| (code.to_owned(), message.to_owned()));
        let server = match self.postgres.connection().batch_execute(dml) {
            Ok(()) => None,
            Err(diesel::result::Error::DatabaseError(_, information)) => {
                let code = information.sqlstate().expect("a SQLSTATE").to_string();
                Some((code, information.message().to_owned()))
            }
            Err(error) => panic!("PostgreSQL fails {dml} with {error}"),
        };
        assert_eq!(server, expected, "PostgreSQL on {dml}");
        let replica = self.sqlite.batch_execute(dml).err().map(|error| {
            let error = error.to_string();
            let refused =
                postgres_error(&error).unwrap_or_else(|| panic!("the replica on {dml}: {error}"));
            (refused.sqlstate().to_string(), refused.message().to_owned())
        });
        assert_eq!(replica, expected, "the replica on {dml}");
        let stored = items::table.order(items::id);
        assert_eq!(
            stored.load::<(i32, Option<String>)>(&mut self.sqlite).expect("the replica's items"),
            stored
                .load::<(i32, Option<String>)>(self.postgres.connection())
                .expect("PostgreSQL's items"),
            "items after {dml}"
        );
        let shown = outermost::table.order(outermost::id);
        assert_eq!(
            shown.load::<(i32, Option<String>)>(&mut self.sqlite).expect("the replica's view"),
            shown
                .load::<(i32, Option<String>)>(self.postgres.connection())
                .expect("PostgreSQL's view"),
            "outermost after {dml}"
        );
    }
}

#[test]
fn only_a_write_naming_the_computed_column_is_refused() {
    let mut engines = Engines::new(&format!("{VIEWS}{GRANTS}"));
    let insert = Some(("0A000", r#"cannot insert into column "who" of view "computing""#));
    let update = Some(("0A000", r#"cannot update column "who" of view "computing""#));
    for (dml, refusal) in [
        ("INSERT INTO passing (id) VALUES (2)", None),
        ("INSERT INTO outermost (id) VALUES (3)", None),
        ("UPDATE outermost SET id = 4 WHERE id = 3", None),
        ("INSERT INTO passing (id, who) VALUES (5, 'z')", insert),
        ("INSERT INTO outermost (id, name) VALUES (5, 'z')", insert),
        ("UPDATE passing SET who = 'z'", update),
        ("UPDATE outermost SET name = 'z'", update),
        ("INSERT INTO only_computed (who) VALUES ('z')", insert),
        ("UPDATE only_computed SET who = 'z'", update),
        ("UPDATE doubly SET who = 'z'", update),
        (
            "UPDATE doubly SET who = 'z', loud = 'z'",
            Some(("0A000", r#"cannot update column "loud" of view "doubly""#)),
        ),
        (
            "INSERT INTO over_closed (who) VALUES ('z')",
            Some(("55000", r#"cannot insert into view "closed""#)),
        ),
        ("UPDATE over_closed SET who = 'z'", Some(("55000", r#"cannot update view "closed""#))),
        (
            "UPDATE over_closed SET who = 'z', loud = 'z'",
            Some(("0A000", r#"cannot update column "loud" of view "over_closed""#)),
        ),
        (
            "UPDATE two SET second = 'z', first = 'z'",
            Some(("0A000", r#"cannot update column "first" of view "two""#)),
        ),
        (
            "INSERT INTO swapped (one, other) VALUES ('z', 'z')",
            Some(("0A000", r#"cannot insert into column "first" of view "two""#)),
        ),
        ("DELETE FROM outermost WHERE name = 'q!'", None),
    ] {
        engines.agree(dml, refusal);
    }
}

#[test]
fn an_instead_of_trigger_below_takes_the_computed_column() {
    let trigger = "
        CREATE FUNCTION unmark() RETURNS trigger LANGUAGE plpgsql AS $$
        BEGIN INSERT INTO items (id, label) VALUES (NEW.id, NEW.who); RETURN NEW; END $$;
        CREATE TRIGGER unmark INSTEAD OF INSERT ON computing
            FOR EACH ROW EXECUTE FUNCTION unmark();";
    let mut engines = Engines::new(&format!(
        "{}{GRANTS}",
        VIEWS.replace(PASSING, &format!("{trigger}{PASSING}"))
    ));
    engines.agree("INSERT INTO passing (id, who) VALUES (2, 'via')", None);
    engines.agree("INSERT INTO outermost (id, name) VALUES (3, 'via')", None);
    engines.agree(
        "UPDATE outermost SET name = 'z'",
        Some(("0A000", r#"cannot update column "who" of view "computing""#)),
    );
}
