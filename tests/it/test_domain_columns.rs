//! A table column of a domain, held as a column of the domain's base type with
//! the domain's default, `NOT NULL` and checks.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    errors::Error,
    prelude::{ArrayRepresentation, Pg2Sqlite, Pg2SqliteOptions},
    traits::UuidRepresentation,
};

use crate::helpers::{
    catalogs::{BothCatalogs, with_database},
    establish_connection, postgres as postgres_harness,
};

diesel::table! {
    /// A table whose text column is of a domain.
    notes (id) {
        id -> Integer,
        body -> Nullable<Text>,
    }
}

diesel::table! {
    /// A table whose columns take their defaults from domains or their own.
    defaulted (id) {
        id -> Integer,
        outermost -> Nullable<Text>,
        inherited -> Nullable<Text>,
        own -> Nullable<Text>,
        nulled -> Nullable<Text>,
        price -> Nullable<BigInt>,
    }
}

/// A row of `defaulted`.
#[derive(Debug, PartialEq, Queryable)]
struct Defaulted {
    id: i32,
    outermost: Option<String>,
    inherited: Option<String>,
    own: Option<String>,
    nulled: Option<String>,
    price: Option<i64>,
}

fn translate_with(sql: &str, options: &Pg2SqliteOptions) -> Result<Vec<String>, Error> {
    BothCatalogs::default()
        .sql(sql)?
        .translate_to_sql(options)
        .map(pg2sqlite::script::Script::into_vec)
}

fn translate(sql: &str) -> Result<Vec<String>, Error> {
    translate_with(sql, &Pg2SqliteOptions::default())
}

fn refusal(sql: &str) -> String {
    translate(sql).expect_err("the batch is refused").to_string()
}

/// A replica built from the translation of `sql`.
fn replica(sql: &str) -> SqliteConnection {
    let mut connection = establish_connection();
    // The translator's own output, which no typed query builder expresses.
    for statement in translate(sql).expect("the batch translates") {
        diesel::sql_query(&statement)
            .execute(&mut connection)
            .unwrap_or_else(|error| panic!("SQLite refused {statement}: {error}"));
    }
    connection
}

/// The batch over a domain and the one over its base type translate alike.
fn assert_translate_alike(over_domain: &str, over_base: &str, options: &Pg2SqliteOptions) {
    let domain = translate_with(over_domain, options)
        .unwrap_or_else(|error| panic!("{over_domain}: {error}"));
    let base = translate_with(over_base, options).expect("the base batch translates");
    assert_eq!(domain, base);
}

/// The `CREATE TABLE` among `statements`.
fn table_of(statements: &[String]) -> &str {
    statements
        .iter()
        .find(|statement| statement.starts_with("CREATE TABLE"))
        .expect("the batch creates a table")
}

#[test]
fn a_domain_column_is_a_column_of_the_base_type() {
    let translated = translate(
        "CREATE DOMAIN co_text AS TEXT;
             CREATE TABLE notes (id INTEGER PRIMARY KEY, body co_text);",
    )
    .expect("a domain column translates");
    assert_eq!(
        table_of(&translated),
        "CREATE TABLE notes (id INTEGER PRIMARY KEY CHECK (id BETWEEN -2147483648 AND \
          2147483647) NOT NULL, body TEXT) STRICT"
    );
}

/// Every type whose storage, bounds or written values differ from PostgreSQL's
/// is treated through a domain as it is written directly.
#[test]
fn each_base_type_keeps_its_storage_and_conversions() {
    let options = Pg2SqliteOptions::default()
        .with_array_representation(ArrayRepresentation::Json)
        .with_uuid_representation(UuidRepresentation::Blob);
    for (base, value) in [
        ("SMALLINT", "'7'"),
        ("NUMERIC(10,2)", "1.5"),
        ("VARCHAR(5)", "'abc'"),
        ("BOOLEAN", "'yes'"),
        ("UUID", "'550e8400-e29b-41d4-a716-446655440000'"),
        ("TIMESTAMPTZ", "'2024-01-01 10:00:00+02'"),
        ("DATE", "'2024-01-01'"),
        ("JSONB", "'{\"b\": 1, \"a\": 2}'"),
        ("BIT(3)", "B'101'"),
        ("BYTEA", "'\\x00ff'"),
        ("INTERVAL", "'1 day'"),
        ("INTEGER[]", "ARRAY[1, 2]"),
        ("DOUBLE PRECISION", "1.5"),
    ] {
        let batch = |column: &str| {
            format!(
                "CREATE DOMAIN d AS {base};
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v {column}, w {column} UNIQUE);
                 INSERT INTO t (id, v) VALUES (1, {value});
                 UPDATE t SET v = {value} WHERE v = {value};
                 SELECT v FROM t WHERE v = {value};
                 INSERT INTO t (id, v) VALUES (1, {value})
                     ON CONFLICT (id) DO UPDATE SET v = EXCLUDED.v;"
            )
        };
        assert_translate_alike(&batch("d"), &batch(base), &options);
    }
}

#[test]
fn an_enum_under_a_domain_orders_by_declaration() {
    let batch = |column: &str| {
        format!(
            "CREATE TYPE mood AS ENUM ('sad', 'calm');
             CREATE DOMAIN d AS mood;
             CREATE TABLE t (id INTEGER PRIMARY KEY, v {column});
             SELECT id FROM t ORDER BY v;"
        )
    };
    assert_translate_alike(&batch("d"), &batch("mood"), &Pg2SqliteOptions::default());
}

/// The verdicts of the server and of the replica on each row.
#[test]
fn the_checks_of_every_domain_hold_the_column() {
    let schema = "CREATE DOMAIN filled AS TEXT CHECK (length(VALUE) > 1);
         CREATE DOMAIN short AS filled
             CONSTRAINT not_loud CHECK (VALUE <> upper(VALUE)) CHECK (length(value) < 9);
         CREATE TABLE notes (id INTEGER PRIMARY KEY, body short);";
    let rows = [
        (Some("short"), true),
        (None, true),
        (Some("longer than nine"), false),
        (Some("x"), false),
        (Some("LOUD"), false),
    ];
    let mut replica = replica(schema);
    with_database(|server| {
        postgres_harness::apply(server, schema).expect("the server takes the schema");
        for (key, (body, admitted)) in (1..).zip(rows) {
            let row = (notes::id.eq(key), notes::body.eq(body));
            let served = diesel::insert_into(notes::table).values(row).execute(server);
            assert_eq!(served.is_ok(), admitted, "the server, {body:?}");
            let held = diesel::insert_into(notes::table).values(row).execute(&mut replica);
            assert_eq!(held.is_ok(), admitted, "the replica, {body:?}");
        }
    });
}

/// PostgreSQL tests the innermost domain first and a domain's checks by name.
#[test]
fn the_first_broken_check_is_the_one_postgresql_names() {
    let schema = "CREATE DOMAIN inner_text AS TEXT CONSTRAINT z CHECK (VALUE <> 'a');
         CREATE DOMAIN outer_text AS inner_text
             CONSTRAINT y CHECK (VALUE <> 'a') CONSTRAINT x CHECK (VALUE <> 'b')
             CONSTRAINT w CHECK (VALUE <> 'b');
         CREATE TABLE notes (id INTEGER PRIMARY KEY,
             body outer_text CONSTRAINT a CHECK (body <> 'b'));";
    let mut replica = replica(schema);
    with_database(|server| {
        postgres_harness::apply(server, schema).expect("the server takes the schema");
        for (body, name) in [("a", "z"), ("b", "w")] {
            let row = (notes::id.eq(1), notes::body.eq(body));
            let refused = diesel::insert_into(notes::table)
                .values(row)
                .execute(server)
                .expect_err("the server refuses the row")
                .to_string();
            assert!(refused.contains(&format!("\"{name}\"")), "{refused}");
            let refused = diesel::insert_into(notes::table)
                .values(row)
                .execute(&mut replica)
                .expect_err("the replica refuses the row")
                .to_string();
            assert_eq!(refused, format!("CHECK constraint failed: {name}"));
        }
    });
}

#[test]
fn a_default_of_the_column_wins_over_the_domains() {
    let mut replica = replica(
        "CREATE DOMAIN inner_text AS TEXT DEFAULT 'inner';
         CREATE DOMAIN outer_text AS inner_text DEFAULT 'outer';
         CREATE DOMAIN plain AS inner_text;
         CREATE DOMAIN amount AS NUMERIC(10,2) DEFAULT 1.5;
         CREATE TABLE defaulted (id INTEGER PRIMARY KEY, outermost outer_text, inherited plain,
             own outer_text DEFAULT 'own', nulled outer_text DEFAULT NULL, price amount);",
    );
    diesel::insert_into(defaulted::table)
        .values(defaulted::id.eq(1))
        .execute(&mut replica)
        .expect("the defaults fill the row");
    let row: Defaulted = defaulted::table.first(&mut replica).expect("the row reads back");
    let text = |value: &str| Some(value.to_owned());
    assert_eq!(
        row,
        Defaulted {
            id: 1,
            outermost: text("outer"),
            inherited: text("inner"),
            own: text("own"),
            nulled: None,
            price: Some(150),
        }
    );
}

/// `NOT NULL` in `CREATE DOMAIN` does not parse, so the domain is made on the
/// server before the batch.
#[test]
fn a_not_null_domain_of_the_server_makes_the_column_not_null() {
    let table = "CREATE TABLE t (id INTEGER PRIMARY KEY, a required, b required NOT NULL,
             c required DEFAULT 'x', NOT NULL c);";
    let translated = with_database(|connection| {
        postgres_harness::apply(connection, "CREATE DOMAIN required AS TEXT NOT NULL")
            .expect("the server takes the domain");
        Pg2Sqlite::default()
            .sql(table)
            .expect("the batch parses")
            .on_server(&mut pg2sqlite::postgres::Server::new(connection, ["public"]))
            .translate_to_sql(&Pg2SqliteOptions::default())
            .map(pg2sqlite::script::Script::into_vec)
    })
    .expect("the batch translates");
    assert_eq!(
        table_of(&translated),
        "CREATE TABLE t (id INTEGER PRIMARY KEY CHECK (id BETWEEN -2147483648 AND 2147483647) \
          NOT NULL, a TEXT NOT NULL, b TEXT NOT NULL, c TEXT DEFAULT 'x' NOT NULL) STRICT"
    );
}

#[test]
fn an_added_column_takes_the_domains_default_and_checks() {
    let mut replica = replica(
        "CREATE DOMAIN short AS TEXT DEFAULT 'new' CHECK (length(VALUE) < 9);
         CREATE TABLE notes (id INTEGER PRIMARY KEY);
         INSERT INTO notes (id) VALUES (1);
         ALTER TABLE notes ADD COLUMN body short;",
    );
    let body: Option<String> =
        notes::table.select(notes::body).first(&mut replica).expect("the row reads back");
    assert_eq!(body.as_deref(), Some("new"));
    diesel::update(notes::table)
        .set(notes::body.eq("longer than nine"))
        .execute(&mut replica)
        .expect_err("the domain's check holds the added column");
}

/// A table under row level security writes through triggers that repeat the
/// defaults, and the server stores a policy over a domain with each column
/// cast to the base type.
#[test]
fn a_policy_guarded_table_keeps_the_domains_default() {
    let batch = |column: &str, text: &str| {
        format!(
            "CREATE DOMAIN price AS NUMERIC(10,2) DEFAULT 1.5;
             CREATE DOMAIN label AS TEXT;
             CREATE TABLE o (id INTEGER PRIMARY KEY, v {column});
             CREATE TABLE t (id INTEGER PRIMARY KEY, v {column}, w {text});
             ALTER TABLE t ENABLE ROW LEVEL SECURITY;
             CREATE POLICY p ON t
                 USING (v > 1 AND w <> 'hidden' AND EXISTS (SELECT 1 FROM o WHERE o.v = t.v))
                 WITH CHECK (v > 1 AND w IN ('a', 'b')
                     AND EXISTS (SELECT 1 FROM (SELECT v + 1 AS r FROM o) AS s WHERE s.r > '2.5'));"
        )
    };
    assert_translate_alike(
        &batch("price", "label"),
        &batch("NUMERIC(10,2) DEFAULT 1.5", "TEXT"),
        &Pg2SqliteOptions::default(),
    );
}

#[test]
fn a_view_and_a_trigger_read_the_column_as_its_base_type() {
    let batch = |column: &str| {
        format!(
            "CREATE DOMAIN price AS NUMERIC(10,2);
             CREATE TABLE t (id INTEGER PRIMARY KEY, v {column}, w {column});
             CREATE VIEW dear AS SELECT id, v FROM t WHERE v > 1.5;
             CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN NEW.w := 2.5; RETURN NEW; END $$;
             CREATE TRIGGER fill BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION fill();"
        )
    };
    assert_translate_alike(&batch("price"), &batch("NUMERIC(10,2)"), &Pg2SqliteOptions::default());
}

#[test]
fn an_array_of_a_domain_is_refused() {
    let options = Pg2SqliteOptions::default().with_array_representation(ArrayRepresentation::Json);
    for column in ["short[]", "shorts"] {
        let refused = translate_with(
            &format!(
                "CREATE DOMAIN short AS TEXT CHECK (length(VALUE) < 9);
                 CREATE DOMAIN shorts AS short[];
                 CREATE TABLE t (id INTEGER PRIMARY KEY, v {column});"
            ),
            &options,
        )
        .expect_err("no check reaches the elements")
        .to_string();
        assert!(refused.contains("is an array of a domain"), "{refused}");
    }
}

/// PostgreSQL holds a cast to the domain and a variable of it to the checks.
#[test]
fn the_domain_outside_a_table_column_is_refused() {
    let domain = "CREATE DOMAIN short AS TEXT CHECK (length(VALUE) < 9);
         CREATE TABLE t (id INTEGER PRIMARY KEY, v short);";
    let body = |declared: &str| {
        format!(
            "{domain}
             CREATE FUNCTION fill() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE held {declared}; BEGIN held := NEW.v || NEW.v; NEW.v := 'a' || length(held);
             RETURN NEW; END $$;
             CREATE TRIGGER fill BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION fill();"
        )
    };
    for batch in [
        format!("{domain} SELECT 'a'::short;"),
        format!("{domain} INSERT INTO t (id, v) VALUES (1, CAST('a' AS short));"),
        body("short"),
        body("t.v%TYPE"),
    ] {
        let refused = refusal(&batch);
        assert!(refused.contains("short"), "{refused}");
    }
}

#[test]
fn a_check_reading_the_clock_is_refused() {
    let refused = refusal(
        "CREATE DOMAIN past AS TIMESTAMPTZ CHECK (VALUE < now());
         CREATE TABLE t (id INTEGER PRIMARY KEY, v past);",
    );
    assert!(refused.contains("now()"), "{refused}");
}

#[test]
fn a_collated_domain_is_refused_unless_it_orders_bytes() {
    let batch = |collation: &str| {
        format!(
            "CREATE DOMAIN d AS TEXT COLLATE {collation};
             CREATE TABLE t (id INTEGER PRIMARY KEY, v d);"
        )
    };
    let refused = refusal(&batch("\"en_US\""));
    assert!(refused.contains("collation \"en_US\""), "{refused}");
    translate(&batch("\"C\"")).expect("byte order is SQLite's");
    translate("CREATE DOMAIN d AS TEXT COLLATE \"en_US\";").expect("no column is of the domain");
}

#[test]
fn dropping_the_domain_with_its_columns_is_refused() {
    let domain = "CREATE DOMAIN d AS TEXT; CREATE DOMAIN e AS d;
         CREATE TABLE t (id INTEGER PRIMARY KEY, v e);";
    for drop in ["DROP DOMAIN d CASCADE;", "DROP TYPE d CASCADE;"] {
        let refused = refusal(&format!("{domain} {drop}"));
        assert!(refused.contains("drops column t.v"), "{refused}");
    }
    translate("CREATE DOMAIN d AS TEXT; DROP DOMAIN d CASCADE;").expect("no column uses it");
}
