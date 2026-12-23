//! Membership over a delimited session setting, the only spelling a row level
//! security policy has for "the caller holds this key".
//!
//! `x = ANY(string_to_array(a, d))` and its `<> ALL` negation become an
//! `instr()` search over the delimited text. Every expectation here was
//! measured against PostgreSQL 17.11 before it was written, so a disagreement
//! is a translation defect rather than a guess about PostgreSQL.
//!
//! Each case reads the emitted predicate through a view and a typed diesel
//! query, so the predicate is executed by the same DSL a consumer uses.
//! `batch_execute` applies the emitted script itself, which is DDL the typed
//! DSL cannot express.

use diesel::{connection::SimpleConnection, prelude::*};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping};

use crate::helpers::{
    catalogs::BothCatalogs,
    deployment::{delimited, deployment},
};

diesel::define_sql_function! {
    /// Answers the delimited session setting the policy reads.
    fn current_app_subjects() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

diesel::table! {
    /// The view each corpus case selects through, which carries the emitted
    /// membership predicate.
    held (id) {
        /// The key row the membership test admitted.
        id -> Integer,
    }
}

diesel::table! {
    /// The policy-wrapped view callers read and write through.
    t (owner) {
        /// The share key the row belongs to.
        owner -> Nullable<Text>,
    }
}

diesel::table! {
    /// The backing table the wrapper's triggers write to.
    t_rls (owner) {
        /// The share key the row belongs to.
        owner -> Nullable<Text>,
    }
}

/// Row 4 holds the delimiter, row 5 is NULL and row 6 is empty, the three left
/// sides the rewrite has to answer for.
const KEYS: &str = "CREATE TABLE keys (id INT PRIMARY KEY, k TEXT);
INSERT INTO keys (id, k) VALUES (1, 'a'), (2, 'b'), (3, 'c'), (4, 'a,b'), (5, NULL), (6, '');
";

/// Applies what `pg` translates to, on a connection where the session function
/// answers `subjects`.
///
/// The pragmas are the ones `tests/helpers/mod.rs` gives every other row
/// level security test, so the guarded view is exercised under the settings a
/// replica is opened with rather than under bare defaults.
fn open(pg: &str, options: &Pg2SqliteOptions, subjects: Option<&'static str>) -> SqliteConnection {
    let script = BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec()
        .iter()
        .map(|statement| format!("{statement};"))
        .collect::<Vec<_>>()
        .join("\n");
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    current_app_subjects_utils::register_impl(&mut connection, move || {
        subjects.map(str::to_string)
    })
    .expect("register current_app_subjects");
    connection
        .batch_execute("PRAGMA foreign_keys = ON; PRAGMA recursive_triggers = ON;")
        .expect("set the replica pragmas");
    connection.batch_execute(&script).expect("apply the translated script");
    connection
}

/// The key rows `predicate` admits, read through a typed query over the view
/// the predicate was translated into under default options.
fn admitted(predicate: &str) -> Vec<i32> {
    let pg = format!("{KEYS}CREATE VIEW held AS SELECT id FROM keys WHERE {predicate};");
    let mut connection = open(&pg, &Pg2SqliteOptions::default(), None);
    held::table.select(held::id).order(held::id).load(&mut connection).expect("read the view")
}

fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

fn refusal_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

#[test]
fn delimited_membership_preserves_elements_negation_and_nulls() {
    for (predicate, expected) in &[
        ("k = ANY(string_to_array('a,b', ','))", &[1, 2][..]),
        ("k <> ALL(string_to_array('a,b', ','))", &[3, 4, 6][..]),
        ("k = ANY(string_to_array('a,,b', ','))", &[1, 2, 6][..]),
        ("k = ANY(string_to_array('', ','))", &[][..]),
        ("k <> ALL(string_to_array('', ','))", &[1, 2, 3, 4, 5, 6][..]),
        ("k = ANY(string_to_array(NULL, ','))", &[][..]),
        ("k <> ALL(string_to_array(NULL, ','))", &[][..]),
    ] {
        let rows = std::panic::catch_unwind(|| admitted(predicate))
            .unwrap_or_else(|failure| panic!("{predicate} {failure:?}"));
        assert_eq!(rows, *expected, "{predicate}");
    }
}

const SHARE_KEY_POLICY: &str = "CREATE TABLE t (owner TEXT);
ALTER TABLE t ENABLE ROW LEVEL SECURITY;
CREATE POLICY p ON t USING (owner = ANY(string_to_array(current_setting('app.subjects', true), ',')));
";

fn share_key_options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_violations")
        .with_deployment(deployment([], [delimited("app.subjects", ",")]))
        .with_session_variable(SessionVariableMapping::new("app.subjects", "current_app_subjects"))
}

/// Seeds the backing table the way an authoritative apply does, with the
/// generated triggers disabled.
fn seed(connection: &mut SqliteConnection, owners: &[Option<&str>]) {
    connection.set_triggers_enabled(false).expect("disable triggers for the seed");
    for owner in owners {
        diesel::insert_into(t_rls::table)
            .values(t_rls::owner.eq(*owner))
            .execute(connection)
            .expect("seed the backing table");
    }
    connection.set_triggers_enabled(true).expect("re-enable triggers");
}

fn visible(connection: &mut SqliteConnection) -> Vec<Option<String>> {
    t::table.select(t::owner).order(t::owner).load(connection).expect("read the guarded view")
}

/// The same predicate rides the four emitted trigger bodies, where it sits
/// inside `IS NOT TRUE` and beside a second copy of itself, so the write path
/// is executed rather than only applied.
#[test]
fn the_view_write_path_enforces_the_same_membership() {
    let mut connection = open(SHARE_KEY_POLICY, &share_key_options(), Some("k1,k2"));

    diesel::insert_into(t::table)
        .values(t::owner.eq("k1"))
        .execute(&mut connection)
        .expect("a held key may be written through the view");
    assert_eq!(visible(&mut connection), vec![Some("k1".to_string())], "the write is visible");

    let denied = diesel::insert_into(t::table)
        .values(t::owner.eq("k9"))
        .execute(&mut connection)
        .expect_err("a key the caller does not hold must be refused");
    assert!(
        denied.to_string().contains("new row violates row-level security policy"),
        "unexpected error: {denied}"
    );

    let carries_delimiter = diesel::insert_into(t::table)
        .values(t::owner.eq("k1,k2"))
        .execute(&mut connection)
        .expect_err("the whole setting is not one of its own elements");
    assert!(
        carries_delimiter.to_string().contains("new row violates row-level security policy"),
        "unexpected error: {carries_delimiter}"
    );

    let moved_away = diesel::update(t::table.filter(t::owner.eq("k1")))
        .set(t::owner.eq("k9"))
        .execute(&mut connection)
        .expect_err("a row may not be updated out of the caller's reach");
    assert!(
        moved_away.to_string().contains("new row violates row-level security policy"),
        "unexpected error: {moved_away}"
    );

    diesel::update(t::table.filter(t::owner.eq("k1")))
        .set(t::owner.eq("k2"))
        .execute(&mut connection)
        .expect("a held key may become another held key");
    assert_eq!(visible(&mut connection), vec![Some("k2".to_string())], "the update landed");

    seed(&mut connection, &[Some("k9")]);
    diesel::delete(t::table.filter(t::owner.eq("k9")))
        .execute(&mut connection)
        .expect("deleting an invisible row is not an error");
    let stored: i64 = t_rls::table.count().get_result(&mut connection).expect("count the rows");
    assert_eq!(stored, 2, "an invisible row survives the delete, as it does in PostgreSQL");

    diesel::delete(t::table.filter(t::owner.eq("k2")))
        .execute(&mut connection)
        .expect("delete the held row");
    assert!(visible(&mut connection).is_empty(), "the held row is gone");
    let left: i64 = t_rls::table.count().get_result(&mut connection).expect("count the rows");
    assert_eq!(left, 1, "only the row the caller cannot see is left");
}

/// The array itself has no SQLite value, so anything but a membership test
/// over it stays refused.
#[test]
fn a_bare_string_to_array_is_still_refused() {
    let bare = refusal("SELECT string_to_array('a,b', ',');");
    assert!(bare.contains("string_to_array"), "names the function: {bare}");
    let consumed = refusal("SELECT string_to_array('a,b', ',') IS NOT NULL;");
    assert!(consumed.contains("string_to_array"), "names the function: {consumed}");
    let ordered = refusal(
        "CREATE TABLE keys (id INT PRIMARY KEY, k TEXT);\n\
         SELECT id FROM keys WHERE k < ANY(string_to_array('a,b', ','));",
    );
    assert!(
        ordered.contains("string_to_array"),
        "only the equality forms have a membership rewrite: {ordered}"
    );
}

/// A case-insensitive corpus. `NOCASE` names a collation PostgreSQL 18.6
/// refuses, so the column carries a nondeterministic ICU collation the
/// corpus declares instead, where `'a'` and `'A'` are one value to the
/// column's own equality and two values to a byte search.
const CASE_INSENSITIVE_KEYS: &str =
    "CREATE COLLATION ci_coll (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
CREATE TABLE ci (id INT PRIMARY KEY, k TEXT COLLATE ci_coll);
INSERT INTO ci (id, k) VALUES (1, 'a'), (2, 'A'), (3, 'b');
";

/// The corpus declares a collation the DDL translation refuses, so the
/// corpus is built where it belongs, the schema, and the predicate is
/// translated against it.
fn case_insensitive_refusal(predicate: &str) -> String {
    let schema = Pg2Sqlite::default()
        .sql(CASE_INSENSITIVE_KEYS)
        .expect("parse the corpus")
        .build_schema()
        .expect("the corpus is valid PostgreSQL");
    Pg2Sqlite::default()
        .sql(&format!("SELECT id FROM ci WHERE {predicate};"))
        .expect("parse the query")
        .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
        .expect_err("a case-insensitive column has no byte search")
        .to_string()
}

/// SQLite's `instr()` compares bytes whatever collation its operands carry,
/// so a membership test under a case-insensitive collation has no `instr()`
/// form. Measured on PostgreSQL 18.6 over the corpus, `k = 'a'` answers
/// 1, 2, the `'A'` row included, where a byte search over the same corpus
/// answers only row 1, so the equality the search would replace compares
/// differently and is refused at query time, naming the collation.
#[test]
fn a_case_insensitive_column_is_refused() {
    let message = case_insensitive_refusal("k = ANY(string_to_array('a,b', ','))");
    assert!(message.contains("ci_coll"), "names the collation: {message}");
}

/// Measured on PostgreSQL 17.11: `string_to_array('~', '~~')` answers the one
/// element `~`, so `'' = ANY(...)` over it is false, where a search through
/// `~~~~~` for `~~~~` answers true. A longer delimiter is refused rather than
/// answered wrongly.
#[test]
fn a_multi_character_delimiter_is_refused() {
    let message = refusal("SELECT '' = ANY(string_to_array('~', '~~')) FROM (SELECT 1) AS s;");
    assert!(message.contains("single-character"), "names what the delimiter must be: {message}");
}

/// Both operands are read more than once, the left side for the delimiter
/// guard and the search, the text for the NULL guard, the emptiness test and
/// the search, so an operand that answers differently on each read is
/// refused rather than read twice.
#[test]
fn a_volatile_operand_is_refused_on_either_side() {
    let left =
        refusal_parserdb("SELECT c() = ANY(string_to_array('a,b', ',')) FROM (SELECT 1) AS s;");
    assert!(
        left.contains("reads c() once") && left.contains("more than one place"),
        "the refusal is the duplicated-operand one: {left}"
    );
    let text = refusal_parserdb(
        "CREATE TABLE v(k TEXT);\n\
         SELECT k FROM v WHERE k = ANY(string_to_array(clock_timestamp()::text, ','));",
    );
    assert!(
        text.contains("clock_timestamp") && text.contains("more than one place"),
        "the text side is guarded the same way: {text}"
    );
}

/// An explicit collation decides the whole comparison in PostgreSQL, whatever
/// the other operand inherits, so naming a byte collation on the left keeps
/// the search even where the setting's own column carries one, and the rows
/// it admits are the ones a byte comparison admits.
#[test]
fn an_explicit_byte_collation_covers_both_operands() {
    let pg = "CREATE TABLE ci (id INT PRIMARY KEY, k TEXT, setting TEXT COLLATE \"C\");
INSERT INTO ci (id, k, setting) VALUES (1, 'a', 'a,b'), (2, 'A', 'a,b'), (3, 'b', 'a,b');
CREATE VIEW held AS SELECT id FROM ci WHERE k COLLATE \"C\" = ANY(string_to_array(setting, ','));";
    let mut connection = open(pg, &Pg2SqliteOptions::default(), None);
    let admitted: Vec<i32> =
        held::table.select(held::id).order(held::id).load(&mut connection).expect("read the view");
    assert_eq!(
        admitted,
        vec![1, 3],
        "the byte comparison admits 'a' and 'b' and leaves the 'A' row out"
    );
}
