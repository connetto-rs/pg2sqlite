//! Parity for `PERFORM` of a PL/pgSQL helper in a trigger body, which the
//! replica runs as the helper's body written where the call stood.
//!
//! Each scenario runs the same writes on both engines and compares whether
//! each write is accepted and what the tables hold after.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2SqliteOptions;
use postgres_harness::{Outcome, apply, fresh_database};

use crate::helpers::{catalogs::BothCatalogs, postgres as postgres_harness};

mod schema {
    diesel::table! {
        organizations (id) {
            id -> Integer,
        }
    }
    diesel::table! {
        admins (organization, member) {
            organization -> Integer,
            member -> Text,
        }
    }
    diesel::table! {
        removals (member) {
            member -> Text,
        }
    }
}

/// A last-admin check factored as connetto-schema factors it: a `VOID`
/// helper that locks the organization through a `BOOLEAN` helper, returns
/// early when there is none, and raises when the last admin would go.
const LAST_ADMIN: &str = "
CREATE TABLE organizations (id INTEGER PRIMARY KEY);
CREATE TABLE admins (organization INTEGER NOT NULL, member TEXT NOT NULL,
  PRIMARY KEY (organization, member));
CREATE TABLE removals (member TEXT PRIMARY KEY);
CREATE SCHEMA checks;
CREATE FUNCTION checks.lock_organization(target INTEGER) RETURNS BOOLEAN LANGUAGE plpgsql AS $$
BEGIN
  PERFORM 1 FROM public.organizations organization WHERE organization.id = target FOR UPDATE;
  RETURN FOUND;
END
$$;
CREATE FUNCTION checks.require_admin(target INTEGER) RETURNS VOID LANGUAGE plpgsql AS $$
BEGIN
  IF NOT checks.lock_organization(target) THEN
    RETURN;
  END IF;
  IF NOT EXISTS (SELECT 1 FROM public.admins admin WHERE admin.organization = target) THEN
    RAISE EXCEPTION 'organization % would lose its last admin', target;
  END IF;
END
$$;
CREATE FUNCTION checks.keep_last_admin() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
  PERFORM checks.require_admin(OLD.organization);
  INSERT INTO public.removals (member) VALUES (OLD.member);
  RETURN NULL;
END
$$;
CREATE TRIGGER admins_keep_last AFTER DELETE ON admins
  FOR EACH ROW EXECUTE FUNCTION checks.keep_last_admin();
";

macro_rules! last_admin_runner {
    ($name:ident, $connection:ty $(, $access:ident)?) => {
        struct $name {
            connection: $connection,
        }

        impl $name {
            fn seed(&mut self) {
                use self::schema::{admins, organizations};
                diesel::insert_into(organizations::table)
                    .values(organizations::id.eq(1))
                    .execute((&mut self.connection)$(.$access())?)
                    .expect("seed organization 1");
                // Organization 2 has admins and no row to lock.
                diesel::insert_into(admins::table)
                    .values(&vec![
                        (admins::organization.eq(1), admins::member.eq("ada")),
                        (admins::organization.eq(1), admins::member.eq("bob")),
                        (admins::organization.eq(2), admins::member.eq("cy")),
                    ])
                    .execute((&mut self.connection)$(.$access())?)
                    .expect("seed admins");
            }

            fn remove(&mut self, member: &str) -> QueryResult<usize> {
                use self::schema::admins;
                diesel::delete(admins::table.filter(admins::member.eq(member)))
                    .execute((&mut self.connection)$(.$access())?)
            }

            fn state(&mut self) -> (Vec<String>, Vec<String>) {
                use self::schema::{admins, removals};
                let admins = admins::table
                    .select(admins::member)
                    .order(admins::member)
                    .load((&mut self.connection)$(.$access())?)
                    .expect("read admins");
                let removals = removals::table
                    .select(removals::member)
                    .order(removals::member)
                    .load((&mut self.connection)$(.$access())?)
                    .expect("read removals");
                (admins, removals)
            }
        }
    };
}

last_admin_runner!(LastAdminPostgres, postgres_harness::ServerDatabase, connection);
last_admin_runner!(LastAdminSqlite, SqliteConnection);

fn translated(source: &str, options: &Pg2SqliteOptions) -> pg2sqlite::script::Script<String> {
    BothCatalogs::default()
        .sql(source)
        .and_then(|parsed| parsed.translate_to_sql(options))
        .unwrap_or_else(|error| panic!("the schema should translate: {error}"))
}

fn replica(statements: &pg2sqlite::script::Script<String>) -> SqliteConnection {
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    statements.register_functions(&mut connection).expect("register helper functions");
    for statement in statements.iter() {
        diesel::connection::SimpleConnection::batch_execute(&mut connection, statement)
            .unwrap_or_else(|error| panic!("{error}\n{statement}"));
    }
    connection
}

/// Removing an admin runs the helper's check, the last admin of a locked
/// organization stays, an organization with no row ends the helper early
/// and the trigger body goes on after the call, on both engines.
#[test]
fn a_performed_helper_checks_and_returns_as_postgres_does() {
    let mut postgres = LastAdminPostgres { connection: fresh_database() };
    apply(postgres.connection.connection(), LAST_ADMIN).expect("apply the schema on PostgreSQL");
    let mut sqlite = LastAdminSqlite {
        connection: replica(&translated(LAST_ADMIN, &Pg2SqliteOptions::default())),
    };
    postgres.seed();
    sqlite.seed();

    for member in ["ada", "bob", "cy"] {
        let expected = Outcome::of(&postgres.remove(member));
        let actual = sqlite.remove(member);
        assert_eq!(Outcome::of(&actual), expected, "removing {member}");
        if member == "bob" {
            let error = actual.expect_err("bob is the last admin of organization 1");
            assert!(
                error.to_string().contains("organization 1 would lose its last admin"),
                "{error}"
            );
        }
    }
    assert_eq!(sqlite.state(), postgres.state());
    assert_eq!(postgres.state(), (vec!["bob".to_owned()], vec!["ada".to_owned(), "cy".to_owned()]));
}
