//! A bare column in a policy subquery's WHERE clause must bind to the innermost
//! scope that declares it, not be blindly prefixed with the outer table alias.
//!
//! `FOR ALL USING` is used here because the view's WHERE clause is built from
//! SELECT-applicable policies. A `FOR UPDATE USING` policy produces `WHERE
//! false` in the view, so the INSTEAD OF trigger never fires. With `FOR ALL`,
//! the view filters by the predicate and updates can reach the trigger.

use diesel::prelude::*;
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers;

mod schema {
    diesel::table! {
        docs2 (id) {
            id -> Integer,
            owner -> Text,
        }
    }

    diesel::table! {
        docs2_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }

    diesel::table! {
        members (id) {
            id -> Integer,
            doc_owner -> Text,
        }
    }
}

use schema::{docs2, docs2_rls, members};

/// Apply DDL, seed the backing table before triggers install, then add
/// triggers.
fn apply_with_seed(sql: &str, seed: impl FnOnce(&mut SqliteConnection)) -> SqliteConnection {
    let opts = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit");
    // Emitted DDL cannot be expressed with the typed DSL.
    let stmts = Pg2Sqlite::default()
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

/// The bug rewrites bare `id` to `OLD.id` (= docs2.id = 2). No member has
/// `id = 2`, so EXISTS is always false: the backing UPDATE's WHERE never
/// matches and the row is silently left unchanged. The fix leaves bare `id` in
/// the inner scope (members.id), making `m.id = id` a tautology so the
/// predicate reduces to `m.doc_owner = OLD.owner`.
#[test]
fn bare_inner_scope_column_not_rewritten_to_outer_prefix() {
    const SQL: &str = "
        CREATE TABLE docs2 (id INT PRIMARY KEY, owner TEXT);
        CREATE TABLE members (id INT PRIMARY KEY, doc_owner TEXT);
        ALTER TABLE docs2 ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs2_pol ON docs2 FOR ALL USING (
            EXISTS (SELECT 1 FROM members m WHERE m.doc_owner = owner AND m.id = id)
        );
    ";
    let mut conn = apply_with_seed(SQL, |conn| {
        // Both OLD ('bob') and NEW ('carol') must satisfy the policy.
        diesel::insert_into(members::table)
            .values(&[
                (members::id.eq(7), members::doc_owner.eq("bob")),
                (members::id.eq(8), members::doc_owner.eq("carol")),
            ])
            .execute(conn)
            .expect("seed members");
        diesel::insert_into(docs2_rls::table)
            .values((docs2_rls::id.eq(2), docs2_rls::owner.eq("bob")))
            .execute(conn)
            .expect("seed docs2_rls");
    });

    // USING (OLD='bob'): m.doc_owner='bob' AND m.id=m.id → true.
    // WITH CHECK (NEW='carol'): m.doc_owner='carol' AND m.id=m.id → true.
    diesel::update(docs2::table.filter(docs2::id.eq(2)))
        .set(docs2::owner.eq("carol"))
        .execute(&mut conn)
        .expect("update must succeed: both USING and WITH CHECK satisfied");

    let owner: String = docs2_rls::table
        .filter(docs2_rls::id.eq(2))
        .select(docs2_rls::owner)
        .first(&mut conn)
        .expect("row must exist");

    assert_eq!(owner, "carol", "update must have changed the row");
}

/// `owner` is only in `docs2`, not in `members`, so it remains an outer
/// reference rewritten to `OLD.owner`/`NEW.owner`. A row visible in the view
/// (alice has a member) must be updatable; a row not visible (carol has no
/// member) must return 0 rows changed, not silently corrupt the backing table.
#[test]
fn outer_only_column_is_still_prefixed() {
    const SQL: &str = "
        CREATE TABLE docs2 (id INT PRIMARY KEY, owner TEXT);
        CREATE TABLE members (id INT PRIMARY KEY, doc_owner TEXT);
        ALTER TABLE docs2 ENABLE ROW LEVEL SECURITY;
        CREATE POLICY docs2_pol ON docs2 FOR ALL USING (
            EXISTS (SELECT 1 FROM members m WHERE m.doc_owner = owner)
        );
    ";
    let mut conn = apply_with_seed(SQL, |conn| {
        diesel::insert_into(members::table)
            .values((members::id.eq(1), members::doc_owner.eq("alice")))
            .execute(conn)
            .expect("seed members");
        diesel::insert_into(docs2_rls::table)
            .values(&[
                (docs2_rls::id.eq(10), docs2_rls::owner.eq("alice")),
                (docs2_rls::id.eq(11), docs2_rls::owner.eq("carol")),
            ])
            .execute(conn)
            .expect("seed docs2_rls");
    });

    // alice is visible in the view (member exists). Update to same value → no
    // error.
    diesel::update(docs2::table.filter(docs2::id.eq(10)))
        .set(docs2::owner.eq("alice"))
        .execute(&mut conn)
        .expect("alice's row must be updatable");

    // carol is not visible (no member) → trigger never fires → 0 rows changed.
    let rows_changed = diesel::update(docs2::table.filter(docs2::id.eq(11)))
        .set(docs2::owner.eq("carol_updated"))
        .execute(&mut conn)
        .expect("execute must not error");

    assert_eq!(rows_changed, 0, "carol is not visible, update must change 0 rows");

    let carol_owner: String = docs2_rls::table
        .filter(docs2_rls::id.eq(11))
        .select(docs2_rls::owner)
        .first(&mut conn)
        .expect("carol row must exist");
    assert_eq!(carol_owner, "carol", "carol's backing row must be unchanged");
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

/// A bare name two relations of a policy subquery both hold is one
/// PostgreSQL refuses as ambiguous, and so does the translator.
#[test]
fn a_check_naming_a_column_two_subquery_relations_hold_is_refused() {
    const SQL: &str = "
        CREATE TABLE shares (id INT PRIMARY KEY, link_namespace_id INT NOT NULL, link_id INT NOT NULL);
        CREATE TABLE members (id INT PRIMARY KEY, doc_owner TEXT);
        CREATE TABLE tags (tag TEXT PRIMARY KEY, member INT, doc_owner TEXT);
        ALTER TABLE shares ENABLE ROW LEVEL SECURITY;
        CREATE POLICY shares_read ON shares FOR SELECT USING (true);
        CREATE POLICY shares_insert ON shares FOR INSERT WITH CHECK (
            EXISTS (
                SELECT 1 FROM members JOIN tags ON tags.member = members.id
                WHERE members.id = link_id AND doc_owner = 'alice'
            )
        );
    ";
    let error = Pg2Sqlite::default()
        .sql(SQL)
        .expect("parse")
        .translate(&Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"))
        .expect_err("an ambiguous name is refused");
    let refused = error.postgres_error().unwrap_or_else(|| panic!("{error}"));
    assert_eq!(refused.sqlstate(), sqlstate::pg::AMBIGUOUS_COLUMN);
}

/// A derived table in a policy subquery's `FROM` keeps its own scope, so the
/// subquery's bare `link_id` still reads the new row.
#[test]
fn a_check_reads_the_new_row_beside_a_derived_table() {
    const SQL: &str = "
        CREATE TABLE shares (id INT PRIMARY KEY, link_namespace_id INT NOT NULL, link_id INT NOT NULL);
        CREATE TABLE members (id INT PRIMARY KEY, doc_owner TEXT);
        ALTER TABLE shares ENABLE ROW LEVEL SECURITY;
        CREATE POLICY shares_read ON shares FOR SELECT USING (true);
        CREATE POLICY shares_insert ON shares FOR INSERT WITH CHECK (
            EXISTS (
                SELECT 1 FROM (SELECT id FROM members WHERE doc_owner = 'alice') AS owned
                WHERE owned.id = link_id
            )
        );
    ";
    let mut conn = apply_with_seed(SQL, |conn| {
        diesel::insert_into(members::table)
            .values(vec![
                (members::id.eq(7), members::doc_owner.eq("alice")),
                (members::id.eq(8), members::doc_owner.eq("bob")),
            ])
            .execute(conn)
            .expect("seed members");
    });

    insert_share(&mut conn, 2, 1, 7).expect("member 7 belongs to alice");
    assert!(refused(insert_share(&mut conn, 3, 1, 8)), "member 8 belongs to bob");
}
