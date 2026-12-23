//! A keyless guarded table whose rows carry NULL must be updatable and
//! deletable through its RLS view.
//!
//! When no primary key exists the write triggers fall back to identifying
//! the backing-table row by comparing every column against OLD. The
//! comparison used to be `=`, and `NULL = NULL` evaluates to NULL (never
//! true), so any row holding NULL in any column was invisible to the
//! trigger's forwarding query. Fix: use `IS NOT DISTINCT FROM`, which
//! treats two NULLs as equal and is otherwise identical to `=`.

use diesel::prelude::*;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

mod schema {
    diesel::table! {
        // The RLS view. `label` serves as the diesel primary key only to
        // satisfy table!'s requirement; the SQL table has no PK.
        t (label) {
            label -> Text,
            owner -> Text,
            note -> Nullable<Text>,
        }
    }

    diesel::table! {
        // Backing table. Read directly so assertions see what was stored.
        t_rls (label) {
            label -> Text,
            owner -> Text,
            note -> Nullable<Text>,
        }
    }
}

use schema::{t, t_rls};

// Keyless table: no PRIMARY KEY, one nullable column.
const KEYLESS: &str = "
    CREATE TABLE t (label TEXT NOT NULL, owner TEXT NOT NULL, note TEXT);
    ALTER TABLE t ENABLE ROW LEVEL SECURITY;
    CREATE POLICY p ON t USING (owner = 'alice');
";

/// The fixtures only need the audit table name configured.
fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
}

/// An `a` row owned by `alice` whose `note` is null.
fn seed_null_note_row(conn: &mut SqliteConnection) {
    diesel::insert_into(t_rls::table)
        .values((t_rls::label.eq("a"), t_rls::owner.eq("alice")))
        .execute(conn)
        .expect("insert null-note row");
}

/// An `a` row owned by `alice` whose `note` is set.
fn seed_set_note_row(conn: &mut SqliteConnection) {
    diesel::insert_into(t_rls::table)
        .values((t_rls::label.eq("a"), t_rls::owner.eq("alice"), t_rls::note.eq("set")))
        .execute(conn)
        .expect("insert non-null-note row");
}

/// An update targeting a null-note row must not disturb a row that shares the
/// same label but carries a non-null note. This proves the identity clause
/// narrows to the correct row rather than widening into everything.
#[test]
fn bystander_with_non_null_note_survives_update() {
    let mut conn = helpers::apply_translated_ddl(KEYLESS, &options());

    // Both rows share label='a'; only the note column distinguishes them.
    seed_null_note_row(&mut conn);
    seed_set_note_row(&mut conn);

    diesel::update(t::table)
        .filter(t::label.eq("a").and(t::note.is_null()))
        .set(t::label.eq("upd"))
        .execute(&mut conn)
        .expect("update through view must not error");

    // Sort by note ASC so NULL sorts first, giving a predictable order.
    let rows: Vec<(String, Option<String>)> = t_rls::table
        .select((t_rls::label, t_rls::note))
        .order_by(t_rls::note.asc())
        .load(&mut conn)
        .expect("select all rows from backing table");

    assert_eq!(rows.len(), 2, "both rows must still exist");
    assert_eq!(rows[0], ("upd".to_owned(), None), "the null-note row must carry the new label");
    assert_eq!(
        rows[1],
        ("a".to_owned(), Some("set".to_owned())),
        "the non-null-note row must be untouched"
    );
}
