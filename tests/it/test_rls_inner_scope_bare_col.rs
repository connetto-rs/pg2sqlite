//! A bare column in a policy subquery's WHERE clause must bind to the innermost
//! scope that declares it, not be blindly prefixed with the outer table alias.
//!
//! `FOR ALL USING` is used here because the view's WHERE clause is built from
//! SELECT-applicable policies. A `FOR UPDATE USING` policy produces `WHERE
//! false` in the view, so the INSTEAD OF trigger never fires. With `FOR ALL`,
//! the view filters by the predicate and updates can reach the trigger.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::{helpers, helpers::catalogs::BothCatalogs};

mod schema {

    diesel::table! {
        members (id) {
            id -> Integer,
            doc_owner -> Text,
        }
    }
}

use schema::members;

/// Apply DDL, seed the backing table before triggers install, then add
/// triggers.
fn apply_with_seed(sql: &str, seed: impl FnOnce(&mut SqliteConnection)) -> SqliteConnection {
    let opts = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    // Emitted DDL cannot be expressed with the typed DSL.
    let stmts = BothCatalogs::default()
        .sql(sql)
        .expect("parse")
        .translate(&opts)
        .expect("translate")
        .into_vec();
    let (triggers, base): (Vec<_>, Vec<_>) =
        stmts.iter().map(|s| s.to_string()).partition(|s| s.starts_with("CREATE TRIGGER"));
    let mut conn = helpers::establish_connection();
    for stmt in &base {
        diesel::sql_query(stmt.clone())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("DDL failed: {e}\n{stmt}"));
    }
    seed(&mut conn);
    for stmt in &triggers {
        diesel::sql_query(stmt.clone())
            .execute(&mut conn)
            .unwrap_or_else(|e| panic!("trigger DDL failed: {e}\n{stmt}"));
    }
    conn
}

mod check_schema {
    diesel::table! {
        shares (id) {
            id -> Integer,
            link_namespace_id -> Integer,
            link_id -> Integer,
        }
    }

    diesel::table! {
        tags (tag) {
            tag -> Text,
            member -> Integer,
        }
    }
}

/// Inserts a `shares` row through the view, its `WITH CHECK` judging it.
fn insert_share(
    conn: &mut SqliteConnection,
    id: i32,
    link_namespace_id: i32,
    link_id: i32,
) -> QueryResult<usize> {
    use check_schema::shares;
    diesel::insert_into(shares::table)
        .values((
            shares::id.eq(id),
            shares::link_namespace_id.eq(link_namespace_id),
            shares::link_id.eq(link_id),
        ))
        .execute(conn)
}

/// Whether `result` is the refusal a `WITH CHECK` raises.
fn refused(result: QueryResult<usize>) -> bool {
    result.is_err_and(|error| {
        error.to_string().contains("new row violates row-level security policy")
    })
}

/// `id` in the innermost subquery is a column of `members`, the source of the
/// subquery enclosing it, which PostgreSQL binds before the new row's `id`.
#[test]
fn a_check_reads_an_enclosing_subquery_column_before_the_new_row() {
    const SQL: &str = "
        CREATE TABLE shares (id INT PRIMARY KEY, link_namespace_id INT NOT NULL, link_id INT NOT NULL);
        CREATE TABLE members (id INT PRIMARY KEY, doc_owner TEXT);
        CREATE TABLE tags (tag TEXT PRIMARY KEY, member INT);
        ALTER TABLE shares ENABLE ROW LEVEL SECURITY;
        CREATE POLICY shares_read ON shares FOR SELECT USING (true);
        CREATE POLICY shares_insert ON shares FOR INSERT WITH CHECK (
            EXISTS (
                SELECT 1 FROM members
                WHERE members.id = link_id
                  AND EXISTS (SELECT 1 FROM tags WHERE tags.member = id AND tags.tag = 'linked')
            )
        );
    ";
    let mut conn = apply_with_seed(SQL, |conn| {
        use check_schema::tags;
        diesel::insert_into(members::table)
            .values((members::id.eq(7), members::doc_owner.eq("alice")))
            .execute(conn)
            .expect("seed members");
        diesel::insert_into(tags::table)
            .values((tags::tag.eq("linked"), tags::member.eq(7)))
            .execute(conn)
            .expect("seed tags");
    });

    insert_share(&mut conn, 2, 1, 7).expect("member 7 is tagged");
    assert!(refused(insert_share(&mut conn, 7, 1, 8)), "no member 8 exists");
}
