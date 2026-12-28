//! Parity for a key into rows a policy may hide, declared before or after the
//! grants and the row-level security of its referencing table.

use diesel::{pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{Pg2SqliteOptions, postgres_error};

use super::harness::execute_ddl;
use crate::helpers::{
    acting::{act_as, authorize},
    catalogs::BothCatalogs,
    deployment::deployment,
    establish_connection,
    postgres::{ServerDatabase, apply, fresh_database},
};

diesel::table! {
    users (id) {
        id -> Integer,
    }
}

diesel::table! {
    apple (id) {
        id -> Integer,
    }
}

diesel::table! {
    zebra (id) {
        id -> Integer,
    }
}

const USERS: &str = "
    CREATE TABLE users (id INT PRIMARY KEY);
    ALTER TABLE users ENABLE ROW LEVEL SECURITY;";

const APPLE: &str = "CREATE TABLE apple (id INT REFERENCES users ON DELETE CASCADE);";

const ZEBRA: &str = "CREATE TABLE zebra (id INT);";

const ZEBRA_KEY: &str =
    "ALTER TABLE zebra ADD FOREIGN KEY (id) REFERENCES users ON DELETE CASCADE;";

/// PostgreSQL and a replica serving `roles`, each having run `steps`.
fn both<const N: usize>(roles: [&str; N], steps: &[&str]) -> (ServerDatabase, SqliteConnection) {
    let schema = steps.concat();
    let mut postgres = fresh_database();
    apply(postgres.connection(), &schema).expect("PostgreSQL takes the schema");

    let declared = format!("CREATE ROLE {};", roles.join("; CREATE ROLE "));
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment(roles, []))
        .with_rls_audit_table_name("rls_audit")
        .with_runtime_role_function("acting_role");
    let translated = BothCatalogs::default()
        .sql(&format!("{declared}{schema}"))
        .expect("parse")
        .translate(&options)
        .expect("translate");
    act_as(roles[0]);
    let mut replica = establish_connection();
    execute_ddl(&mut replica, &translated.into_vec());
    (postgres, replica)
}

macro_rules! cascaded {
    ($name:ident, $connection:ty) => {
        /// The rows of `apple` and `zebra` left once the first of two users is
        /// deleted.
        fn $name(connection: &mut $connection) -> QueryResult<(Vec<i32>, Vec<i32>)> {
            for id in [1, 2] {
                diesel::insert_into(users::table).values(users::id.eq(id)).execute(connection)?;
                diesel::insert_into(apple::table).values(apple::id.eq(id)).execute(connection)?;
                diesel::insert_into(zebra::table).values(zebra::id.eq(id)).execute(connection)?;
            }
            diesel::delete(users::table.filter(users::id.eq(1))).execute(connection)?;
            Ok((
                apple::table.select(apple::id).load(connection)?,
                zebra::table.select(zebra::id).load(connection)?,
            ))
        }
    };
}

cascaded!(cascaded_on_postgres, PgConnection);
cascaded!(cascaded_on_replica, SqliteConnection);

#[test]
fn a_cascade_reaches_a_table_granted_or_secured_after_its_key() {
    const HELD: &str = "CREATE POLICY held ON users TO app USING (id <> 0);";
    const GRANTS: &str = "GRANT SELECT, INSERT, DELETE ON users, zebra, apple TO app;";
    const SECURED: &str = "
        ALTER TABLE apple ENABLE ROW LEVEL SECURITY;
        CREATE POLICY every ON apple TO app USING (true);";
    for steps in [
        [APPLE, ZEBRA, ZEBRA_KEY, GRANTS, ""],
        [APPLE, ZEBRA, GRANTS, ZEBRA_KEY, ""],
        [APPLE, ZEBRA, ZEBRA_KEY, GRANTS, SECURED],
        [APPLE, ZEBRA, GRANTS, ZEBRA_KEY, SECURED],
    ] {
        let schema = [&[USERS, HELD], steps.as_slice()].concat();
        let (mut postgres, mut replica) = both(["app"], &schema);
        apply(postgres.connection(), "SET ROLE app").expect("act as app");
        authorize(&mut replica, "app");
        let expected = cascaded_on_postgres(postgres.connection()).expect("PostgreSQL cascades");
        assert_eq!(expected, (vec![2], vec![2]));
        let held =
            cascaded_on_replica(&mut replica).unwrap_or_else(|error| panic!("{error}\n{steps:?}"));
        assert_eq!(held, expected, "{steps:?}");
    }
}

#[test]
fn a_table_granted_or_secured_after_its_key_refuses_a_missing_reference() {
    const HELD: &str = "
        CREATE POLICY every ON users TO alice USING (true);
        CREATE POLICY own ON users TO bob USING (id = 2);";
    const GRANTS: &str = "GRANT SELECT, INSERT, DELETE ON users, apple, zebra TO alice, bob;";
    const SECURED: &str = "
        ALTER TABLE apple ENABLE ROW LEVEL SECURITY;
        CREATE POLICY every ON apple USING (true);";
    for steps in [
        [APPLE, ZEBRA, ZEBRA_KEY, GRANTS, ""],
        [APPLE, ZEBRA, GRANTS, ZEBRA_KEY, ""],
        [APPLE, ZEBRA, ZEBRA_KEY, GRANTS, SECURED],
    ] {
        let schema = [&[USERS, HELD], steps.as_slice()].concat();
        let (mut postgres, mut replica) = both(["alice", "bob"], &schema);
        apply(postgres.connection(), "SET ROLE alice").expect("act as alice");
        authorize(&mut replica, "alice");
        let orphan = || diesel::insert_into(apple::table).values(apple::id.eq(1));
        let server = orphan().execute(postgres.connection()).expect_err("no user").to_string();
        let refused = orphan().execute(&mut replica).expect_err("no user").to_string();
        let refusal = postgres_error(&refused)
            .unwrap_or_else(|| panic!("the replica fails with {refused}\n{steps:?}"));
        assert_eq!(refusal.message(), server, "{steps:?}");
    }
}
