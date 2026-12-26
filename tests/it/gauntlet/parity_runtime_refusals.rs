//! Parity for the refusals a query raises where the acting role is read at run
//! time, read on the replica through `postgres_error`.

use diesel::{RunQueryDsl, result::Error as DieselError};
use pg2sqlite::prelude::{Pg2Sqlite, postgres_error};

use crate::{
    helpers::postgres::{apply, fresh_database},
    test_runtime_role::{act_as, batch, deliver, options, replica},
};

/// `alice` may lock no row of either table and `bob` those of both.
const SCHEMA: &str = r#"
    CREATE TABLE tags (id INT PRIMARY KEY);
    CREATE TABLE "o'tags" (id INT PRIMARY KEY);
    ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
    ALTER TABLE "o'tags" ENABLE ROW LEVEL SECURITY;
    CREATE POLICY every ON tags USING (true);
    CREATE POLICY every ON "o'tags" USING (true);
    GRANT SELECT ON tags, "o'tags" TO alice;
    GRANT SELECT, UPDATE ON tags, "o'tags" TO bob;"#;

#[test]
fn a_locking_read_is_refused_with_the_error_postgresql_reports() {
    let mut postgres = fresh_database();
    apply(postgres.connection(), SCHEMA).expect("PostgreSQL takes the schema");
    let mut sqlite = replica(SCHEMA);
    let schema = batch(SCHEMA).batch().build_schema().expect("schema");
    for table in ["tags", "o'tags"] {
        apply(postgres.connection(), &format!(r#"INSERT INTO "{table}" VALUES (1)"#))
            .expect("the owner writes");
        act_as(Some("bob"));
        deliver(&mut sqlite, &format!(r#"INSERT INTO "{table}_rls" (id) VALUES (1)"#));

        let query = format!(r#"SELECT id FROM "{table}" FOR UPDATE"#);
        let script = Pg2Sqlite::default()
            .sql(&query)
            .expect("parse")
            .translate_with_schema(&schema, &options())
            .expect("translate");
        let translated = script.iter().last().expect("a query").to_string();
        for (role, refused) in [("alice", true), ("bob", false)] {
            apply(postgres.connection(), &format!("SET ROLE {role}")).expect("act as the role");
            act_as(Some(role));
            // The translated text is under test, so no typed query stands in
            // for it.
            let on_postgres = diesel::sql_query(&query).execute(postgres.connection());
            let on_replica = diesel::sql_query(&translated).execute(&mut sqlite);
            apply(postgres.connection(), "RESET ROLE").expect("act as the owner");
            if !refused {
                on_postgres.expect("PostgreSQL locks the row");
                on_replica.expect("the replica reads the row");
                continue;
            }
            let Err(DieselError::DatabaseError(_, expected)) = on_postgres else {
                panic!("PostgreSQL answers {on_postgres:?} to {query}");
            };
            let error = on_replica.expect_err(&query).to_string();
            let refusal = postgres_error(&error).unwrap_or_else(|| panic!("not read: {error}"));
            assert_eq!(refusal.message(), expected.message());
            assert_eq!(Some(refusal.sqlstate()), expected.sqlstate());
        }
    }
}
