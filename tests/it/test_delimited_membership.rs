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
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping},
};
use sql_traits::structs::{SessionSetting, SetPacking, SettingValue};
use sqlparser::ast::DataType;

use crate::helpers::deployment::{delimited, deployment, scalar};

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
    let script = Pg2Sqlite::default()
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
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

#[test]
fn membership_admits_exactly_the_delimited_elements() {
    assert_eq!(
        admitted("k = ANY(string_to_array('a,b', ','))"),
        vec![1, 2],
        "PostgreSQL 17.11 answers 1,2 over this corpus"
    );
}

#[test]
fn some_spells_the_same_membership_test() {
    assert_eq!(
        admitted("k = SOME(string_to_array('a,b', ','))"),
        vec![1, 2],
        "SOME is ANY under another name"
    );
}

#[test]
fn the_all_negation_admits_the_complement() {
    assert_eq!(
        admitted("k <> ALL(string_to_array('a,b', ','))"),
        vec![3, 4, 6],
        "PostgreSQL 17.11 answers 3,4,6 over this corpus"
    );
}

/// `string_to_array` never produces an element carrying the delimiter, so
/// PostgreSQL answers false for a left side that carries one. Searching the
/// delimited text alone would find row 4 inside `,x,a,b,y,` and admit a row
/// the server denies.
#[test]
fn a_left_side_carrying_the_delimiter_is_not_an_element() {
    assert_eq!(
        admitted("k = ANY(string_to_array('x,a,b,y', ','))"),
        vec![1, 2],
        "row 4 holds 'a,b', a substring of the setting but not an element of it"
    );
    assert_eq!(
        admitted("k <> ALL(string_to_array('x,a,b,y', ','))"),
        vec![3, 4, 6],
        "the negation admits row 4 for the same reason"
    );
}

/// A NULL left side answers NULL in both forms, which denies the row.
#[test]
fn a_null_left_side_satisfies_neither_form() {
    assert_eq!(
        admitted(
            "k IS NULL AND (k = ANY(string_to_array('a,b', ',')) \
             OR k <> ALL(string_to_array('a,b', ',')))"
        ),
        Vec::<i32>::new(),
        "fail closed: an unset key admits nothing"
    );
}

#[test]
fn an_empty_element_is_matched_by_an_empty_left_side() {
    assert_eq!(
        admitted("k = ANY(string_to_array('a,,b', ','))"),
        vec![1, 2, 6],
        "PostgreSQL 17.11 splits 'a,,b' into a, the empty string, and b"
    );
}

/// The empty text splits into no elements, so every row fails the membership
/// test and every row passes its negation, the NULL key included.
#[test]
fn an_empty_setting_admits_nothing_and_excludes_nothing() {
    assert_eq!(
        admitted("k = ANY(string_to_array('', ','))"),
        Vec::<i32>::new(),
        "PostgreSQL 17.11 splits the empty text into no elements"
    );
    assert_eq!(
        admitted("k <> ALL(string_to_array('', ','))"),
        vec![1, 2, 3, 4, 5, 6],
        "PostgreSQL 17.11 answers true for every left side over an empty array"
    );
}

/// An unset setting answers NULL in both directions, for a left side carrying
/// the delimiter as much as for any other. Reading the delimiter guard outside
/// that NULL would answer false here, and its negation would then expose row 4.
#[test]
fn an_unset_setting_satisfies_neither_form() {
    assert_eq!(
        admitted("k = ANY(string_to_array(NULL, ','))"),
        Vec::<i32>::new(),
        "PostgreSQL 17.11 answers NULL for membership in a NULL array"
    );
    assert_eq!(
        admitted("k <> ALL(string_to_array(NULL, ','))"),
        Vec::<i32>::new(),
        "the negation of NULL is NULL, which admits nothing"
    );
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

fn refusal_under(pg: &str, options: &Pg2SqliteOptions) -> Error {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect_err("translation should be refused")
}

/// A set joined by a delimiter is one text on the server, so a policy reading
/// the setting as one value compares against that whole text, which is what
/// the replica's function answers.
#[test]
fn a_set_valued_setting_read_as_one_value_is_its_joined_text() {
    for predicate in [
        "owner = current_setting('app.subjects', true)",
        "owner = current_setting('app.subjects', true)::text",
    ] {
        let mut connection = open(
            &format!(
                "CREATE TABLE t (owner TEXT);\n\
                 ALTER TABLE t ENABLE ROW LEVEL SECURITY;\n\
                 CREATE POLICY p ON t USING ({predicate});"
            ),
            &share_key_options(),
            Some("k1,k2"),
        );
        seed(&mut connection, &[Some("k1"), Some("k1,k2")]);
        assert_eq!(visible(&mut connection), vec![Some("k1,k2".to_string())], "{predicate}");
    }
}

/// `current_setting` answers text, so parentheses or a cast to text inside
/// the split change nothing and the membership reading still applies.
#[test]
fn parentheses_or_a_text_cast_inside_the_split_keep_the_membership_reading() {
    for setting in [
        "current_setting('app.subjects', true)::text",
        "(current_setting('app.subjects', true))",
        "(current_setting('app.subjects', true)::text)",
    ] {
        let mut connection = open(
            &format!(
                "CREATE TABLE t (owner TEXT);\n\
                 ALTER TABLE t ENABLE ROW LEVEL SECURITY;\n\
                 CREATE POLICY p ON t USING (owner = ANY(string_to_array({setting}, ',')));"
            ),
            &share_key_options(),
            Some("k1,k2"),
        );
        seed(&mut connection, &[Some("k1"), Some("k9")]);
        assert_eq!(visible(&mut connection), vec![Some("k1".to_string())], "{setting}");
    }
}

/// A setting a request may not leave unset raises in PostgreSQL when it is
/// unset, and the search over the replica reads the same function either way.
#[test]
fn a_strict_set_valued_setting_translates_the_same_search() {
    let setting = SessionSetting::value(
        "app.subjects",
        SettingValue::Set {
            element: DataType::Text,
            packing: SetPacking::Delimited(",".to_string()),
        },
    )
    .expect("a custom setting name and a delimiter");
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment([], [setting]))
        .with_session_variable(SessionVariableMapping::new("app.subjects", "current_app_subjects"));
    let emitted = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE t (owner TEXT);\n\
             SELECT owner FROM t WHERE owner = ANY(string_to_array(current_setting('app.subjects'), ','));",
        )
        .expect("parse").translate_to_sql(&options).expect("a strict set reads through the same search").into_vec();
    let query = emitted.last().expect("the query is emitted");
    assert!(
        query.contains("instr(',' || current_app_subjects() || ',', ',' || owner || ',') > 0"),
        "got: {query}"
    );
}

/// The share key predicate in a query, which needs no audit table.
const SHARE_KEY_QUERY: &str = "CREATE TABLE t (owner TEXT);
SELECT owner FROM t WHERE owner = ANY(string_to_array(current_setting('app.subjects', true), ','));
";

#[test]
fn a_membership_test_over_a_scalar_setting_is_refused() {
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment([], [scalar("app.subjects", "text")]))
        .with_session_variable(SessionVariableMapping::new("app.subjects", "current_app_subjects"));
    let error = refusal_under(SHARE_KEY_QUERY, &options);
    assert!(
        matches!(&error, Error::SessionVariableReadAsSet { pattern, written }
            if pattern == "current_setting('app.subjects')" && *written == "joined by ','"),
        "the deployment declares the setting as one value, got: {error}"
    );
}

#[test]
fn a_membership_test_on_another_delimiter_is_refused() {
    let options = Pg2SqliteOptions::default()
        .with_deployment(deployment([], [delimited("app.subjects", ";")]))
        .with_session_variable(SessionVariableMapping::new("app.subjects", "current_app_subjects"));
    let error = refusal_under(SHARE_KEY_QUERY, &options);
    assert!(
        matches!(&error, Error::SessionVariablePackingDisagrees { pattern, declared, written }
            if pattern == "current_setting('app.subjects')"
                && *declared == "joined by ';'"
                && *written == "joined by ','"),
        "the refusal names both delimiters, got: {error}"
    );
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

/// The reproduction from the capability report: a policy admitting a share key
/// has to produce a replica that serves the same rows the server does.
#[test]
fn a_share_key_policy_produces_a_filtering_replica() {
    let mut connection = open(SHARE_KEY_POLICY, &share_key_options(), Some("k1,k2"));
    seed(&mut connection, &[Some("k1"), Some("k9"), Some("k1,k2"), None, Some("")]);

    assert_eq!(
        visible(&mut connection),
        vec![Some("k1".to_string())],
        "only the held key is visible"
    );
    let stored: i64 = t_rls::table.count().get_result(&mut connection).expect("count the rows");
    assert_eq!(stored, 5, "the backing table keeps every synced row");
}

/// An unset setting hides every row rather than exposing the table.
#[test]
fn an_unset_session_setting_hides_every_row() {
    let mut connection = open(SHARE_KEY_POLICY, &share_key_options(), None);
    seed(&mut connection, &[Some("k1"), Some("k9")]);

    let count: i64 = t::table.count().get_result(&mut connection).expect("count the view");
    assert_eq!(count, 0, "an unset setting holds no key");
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

#[test]
fn the_three_argument_form_is_refused() {
    let message =
        refusal("SELECT 'a' = ANY(string_to_array('a,b', ',', 'b')) FROM (SELECT 1) AS s;");
    assert!(message.contains("two-argument"), "names the supported arity: {message}");
}

#[test]
fn a_computed_delimiter_is_refused() {
    let message = refusal(
        "CREATE TABLE d (k TEXT, sep TEXT);\n\
         SELECT k FROM d WHERE k = ANY(string_to_array('a,b', sep));",
    );
    assert!(message.contains("literal"), "names what the delimiter must be: {message}");
}

#[test]
fn an_empty_delimiter_is_refused() {
    let message = refusal("SELECT 'ab' = ANY(string_to_array('ab', '')) FROM (SELECT 1) AS s;");
    assert!(message.contains("literal"), "names what the delimiter must be: {message}");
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

/// A byte-collated corpus. PostgreSQL's `C` collation compares bytes, so the
/// column's own equality and a byte search agree on it.
const BYTE_COLLATED_KEYS: &str = "CREATE TABLE ci (id INT PRIMARY KEY, k TEXT COLLATE \"C\");
INSERT INTO ci (id, k) VALUES (1, 'a'), (2, 'A'), (3, 'b');
";

fn byte_collated_admitted(predicate: &str) -> Vec<i32> {
    let pg =
        format!("{BYTE_COLLATED_KEYS}CREATE VIEW held AS SELECT id FROM ci WHERE {predicate};");
    let mut connection = open(&pg, &Pg2SqliteOptions::default(), None);
    held::table.select(held::id).order(held::id).load(&mut connection).expect("read the view")
}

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

/// PostgreSQL propagates a column's collation through parentheses and a
/// `CAST`. Measured on PostgreSQL 18.6 over the corpus, `(k) = 'a'` and
/// `CAST(k AS TEXT) = 'a'` answer 1, 2, the `'A'` row included, where a
/// byte search over the same corpus answers only row 1, so the two shapes
/// that carry the collation are refused with it.
#[test]
fn a_cast_over_a_case_insensitive_column_is_refused() {
    let cast = case_insensitive_refusal("CAST(k AS TEXT) = ANY(string_to_array('a,b', ','))");
    assert!(cast.contains("ci_coll"), "a cast keeps the collation: {cast}");
    let nested = case_insensitive_refusal("(k) <> ALL(string_to_array('a,b', ','))");
    assert!(nested.contains("ci_coll"), "parentheses keep the collation: {nested}");
}

/// Functions called in `FROM` over the case-insensitive corpus, one for each
/// declaration a column of a function's result takes its collation from.
const COLLATED_FUNCTIONS: &str = "CREATE TYPE ci_row AS (v TEXT COLLATE ci_coll);
CREATE TYPE ci_qualified_row AS (v TEXT COLLATE public.\"ci_coll\");
CREATE FUNCTION qualified_rows_of() RETURNS SETOF ci_qualified_row LANGUAGE sql AS $$ SELECT k FROM ci $$;
CREATE FUNCTION echo(t TEXT) RETURNS SETOF TEXT LANGUAGE sql AS $$ SELECT t $$;
CREATE FUNCTION rows_of() RETURNS SETOF ci_row LANGUAGE sql AS $$ SELECT k FROM ci $$;
CREATE FUNCTION keys_of() RETURNS SETOF ci LANGUAGE sql AS $$ SELECT * FROM ci $$;
CREATE FUNCTION pairs_of() RETURNS TABLE (id INT, v TEXT) LANGUAGE sql AS $$ SELECT id, k FROM ci $$;
";

/// What `query` translates to against the case-insensitive corpus and
/// [`COLLATED_FUNCTIONS`].
fn translated_over_collated_functions(query: &str) -> Result<Vec<String>, Error> {
    let schema = Pg2Sqlite::default()
        .sql(&format!("{CASE_INSENSITIVE_KEYS}{COLLATED_FUNCTIONS}"))
        .expect("parse the corpus")
        .build_schema()
        .expect("the corpus is valid PostgreSQL");
    let options = Pg2SqliteOptions::default().with_user_defined_functions([
        "echo",
        "rows_of",
        "qualified_rows_of",
        "keys_of",
        "pairs_of",
    ]);
    Pg2Sqlite::default()
        .sql(query)
        .expect("parse the query")
        .translate_with_report_and_schema(&schema, &options)
        .map(|report| report.script.map(|statement| statement.to_string()).into_vec())
}

/// A column of a function called in `FROM` carries the collation PostgreSQL
/// 18.6 gives it, the call's for a single output, the declared one for a
/// composite attribute or a table row, and its type's default for a `RETURNS
/// TABLE` column.
#[test]
fn a_function_result_column_carries_the_collation_postgresql_gives_it() {
    for query in [
        "SELECT e.v FROM echo('A' COLLATE ci_coll) AS e(v) \
         WHERE e.v = ANY(string_to_array('a,b', ','));",
        "SELECT r.v FROM rows_of() AS r WHERE r.v = ANY(string_to_array('a,b', ','));",
        "SELECT r.id FROM keys_of() AS r WHERE r.k = ANY(string_to_array('a,b', ','));",
    ] {
        let message = match translated_over_collated_functions(query) {
            Ok(script) => panic!("{query}\nwas translated: {}", script.join("\n")),
            Err(error) => error.to_string(),
        };
        assert!(message.contains("ci_coll"), "{query}\nnames the collation: {message}");
    }
    for query in [
        "SELECT e.v FROM echo('A') AS e(v) WHERE e.v = ANY(string_to_array('a,b', ','));",
        "SELECT p.id FROM pairs_of() AS p WHERE p.v = ANY(string_to_array('a,b', ','));",
    ] {
        if let Err(error) = translated_over_collated_functions(query) {
            panic!("{query}\nwas refused: {error}");
        }
    }
}

#[test]
fn a_qualified_quoted_function_attribute_collation_is_refused() {
    let message = translated_over_collated_functions(
        "SELECT r.v FROM qualified_rows_of() AS r \
         WHERE r.v = ANY(string_to_array('a,b', ','));",
    )
    .expect_err("the composite attribute compares case-insensitively")
    .to_string();
    assert!(message.contains("ci_coll"), "{message}");
}

/// PostgreSQL 18.6 settles `SELECT k FROM ci UNION ALL SELECT 'zz'` on the
/// column's collation, so the argument of `echo` carries it into the
/// function's result column.
#[test]
fn a_function_argument_over_a_compound_select_carries_its_collation() {
    let message = translated_over_collated_functions(
        "SELECT e.v FROM (SELECT k FROM ci UNION ALL SELECT 'zz') AS disputed, \
         echo(disputed.k) AS e(v) WHERE e.v = ANY(string_to_array('a,b', ','));",
    )
    .expect_err("the argument carries the case-insensitive collation")
    .to_string();
    assert!(message.contains("ci_coll"), "{message}");
}

/// PostgreSQL settles a compound select on the collation its branches agree
/// on, measured on PostgreSQL 18.6, where a view over `SELECT k FROM ci
/// UNION ALL SELECT 'zz'` settles `k` to the column's collation and
/// `k <> ALL(string_to_array('a', ','))` answers the `b` and `zz` rows, the
/// `'A'` row out. The literal's default collation gives way to the column's,
/// so the view's column compares case-insensitively and is refused.
#[test]
fn a_view_over_a_compound_select_carries_the_column_collation() {
    let schema = Pg2Sqlite::default()
        .sql(
            "CREATE COLLATION ci_coll (provider = icu, locale = 'und-u-ks-level2', deterministic = false);\n\
             CREATE TABLE ci (id INT PRIMARY KEY, k TEXT COLLATE ci_coll);\n\
             CREATE VIEW v AS SELECT k FROM ci UNION ALL SELECT 'zz';",
        )
        .expect("parse the schema")
        .build_schema()
        .expect("the schema is valid PostgreSQL");
    let message = Pg2Sqlite::default()
        .sql("SELECT k FROM v WHERE k <> ALL(string_to_array('a', ','));")
        .expect("parse the query")
        .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
        .expect_err("the view's column compares case-insensitively")
        .to_string();
    assert!(message.contains("ci_coll"), "names the collation: {message}");
}

/// A deterministic collation decides `=` by bytes in PostgreSQL, whatever
/// order it sorts in, so a column declared with one keeps the byte search
/// even where SQLite has no counterpart for its name, as in a schema built
/// elsewhere.
#[test]
fn a_deterministic_declared_collation_keeps_the_byte_search() {
    for collation in ["en_US", "en-x-icu"] {
        let schema = Pg2Sqlite::default()
            .sql(&format!(r#"CREATE TABLE ci (id INT PRIMARY KEY, k TEXT COLLATE "{collation}");"#))
            .expect("parse the schema")
            .build_schema()
            .expect("build the schema");
        let script = Pg2Sqlite::default()
            .sql("SELECT k FROM ci WHERE k = ANY(string_to_array('a,b', ','));")
            .expect("parse the query")
            .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
            .unwrap_or_else(|error| panic!("{collation} compares `=` by bytes: {error}"))
            .script
            .map(|statement| statement.to_string())
            .into_vec()
            .join("\n");
        assert!(script.contains("instr("), "{collation}: {script}");
    }
}

/// Two different implicit collations leave PostgreSQL 18.7 without one for
/// the comparison, which raises "could not determine which collation to use",
/// and so does the translation.
#[test]
fn two_implicit_collations_are_refused() {
    let schema = Pg2Sqlite::default()
        .sql(r#"CREATE TABLE ci (id INT PRIMARY KEY, a TEXT COLLATE "C", u TEXT COLLATE "en-x-icu");"#)
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let message = Pg2Sqlite::default()
        .sql("SELECT id FROM ci WHERE a = ANY(string_to_array(u, ','));")
        .expect("parse the query")
        .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
        .expect_err("PostgreSQL raises on the comparison")
        .to_string();
    assert!(message.contains("could not determine which collation to use"), "{message}");
}

/// The column of a `UNION ALL` whose arms carry two different implicit
/// collations has none in PostgreSQL 18.7, so the literal list's default
/// decides the comparison, which answers by bytes.
#[test]
fn text_without_a_collation_keeps_the_byte_search() {
    let schema = Pg2Sqlite::default()
        .sql(r#"CREATE TABLE ci (id INT PRIMARY KEY, a TEXT COLLATE "C", u TEXT COLLATE "en-x-icu");"#)
        .expect("parse the schema")
        .build_schema()
        .expect("build the schema");
    let script = Pg2Sqlite::default()
        .sql(
            "SELECT x FROM (SELECT a AS x FROM ci UNION ALL SELECT u FROM ci) s \
             WHERE x = ANY(string_to_array('a,b', ','));",
        )
        .expect("parse the query")
        .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
        .unwrap_or_else(|error| panic!("PostgreSQL answers under the default: {error}"))
        .script
        .map(|statement| statement.to_string())
        .into_vec()
        .join("\n");
    assert!(script.contains("instr("), "{script}");
}

/// A PL/pgSQL body may declare a variable whose name a column also carries,
/// and a qualified reference is still the column, so its declared collation
/// decides. Measured on PostgreSQL 18.6 over the corpus, the body's
/// equality compares case-insensitively, so the rewrite refuses it with the
/// column's collation rather than reading it as bytes.
#[test]
fn a_variable_name_does_not_hide_a_qualified_column_collation() {
    let schema = Pg2Sqlite::default()
        .sql(
            "CREATE COLLATION ci_coll (provider = icu, locale = 'und-u-ks-level2', deterministic = false);\n\
             CREATE TABLE ci (id INT PRIMARY KEY, k TEXT COLLATE ci_coll);\n\
             CREATE TABLE log (id INT PRIMARY KEY, hit BOOLEAN);",
        )
        .expect("parse the schema")
        .build_schema()
        .expect("the schema is valid PostgreSQL");
    let message = Pg2Sqlite::default()
        .sql(
            "CREATE FUNCTION mark() RETURNS TRIGGER LANGUAGE plpgsql AS $$\n\
             DECLARE k TEXT := 'a';\n\
             BEGIN\n\
               IF EXISTS (SELECT 1 FROM ci WHERE ci.k = ANY(string_to_array(k, ','))) THEN\n\
                 RAISE EXCEPTION 'held';\n\
               END IF;\n\
               RETURN NEW;\n\
             END;\n\
             $$;\n\
             CREATE TRIGGER mark_log BEFORE INSERT ON log FOR EACH ROW EXECUTE FUNCTION mark();",
        )
        .expect("parse the trigger")
        .translate_with_report_and_schema(&schema, &Pg2SqliteOptions::default())
        .expect_err("the column's collation has no byte search")
        .to_string();
    assert!(message.contains("CI_COLL"), "the column's own collation decides: {message}");
}

/// A caller may register a function of their own named `current_setting`,
/// which passes through as the user-defined function it is. Nothing says such
/// a function answers the same value on every call, and the setting is read
/// three times, so only a declared session-variable mapping counts as a
/// stable reading and the rest is refused.
#[test]
fn an_unmapped_session_shaped_function_is_refused() {
    let options = Pg2SqliteOptions::default().with_user_defined_functions(["current_setting"]);
    let error = Pg2Sqlite::default()
        .sql(
            "CREATE TABLE ci (k TEXT);\n\
             SELECT k FROM ci WHERE k = ANY(string_to_array(current_setting('app.subjects'), ','));",
        )
        .expect("parse").translate_to_sql(&options).expect_err("an unmapped session function must not be read three times")
        .to_string();
    assert!(error.contains("more than one place"), "the duplicated-operand refusal: {error}");
}

/// PostgreSQL carries a column's collation through the expressions built
/// over it while SQLite does not. Measured on PostgreSQL 18.6 over the
/// corpus, `lower(k) = 'a'`, `trim(k) = 'a'` and `k || '' = 'a'` all answer
/// 1, 2, the `'A'` row included, where a byte search over the same corpus
/// answers only row 1. A wrapper is therefore no escape from the
/// collation, and the rewrite refuses wherever a collated column is read.
#[test]
fn a_collated_column_inside_a_wrapper_is_refused() {
    for predicate in [
        "lower(k) = ANY(string_to_array('a,b', ','))",
        "trim(k) <> ALL(string_to_array('a,b', ','))",
        "(k || '') = ANY(string_to_array('a,b', ','))",
    ] {
        let message = case_insensitive_refusal(predicate);
        assert!(message.contains("ci_coll"), "{predicate} names the collation: {message}");
    }
}

/// PostgreSQL has no `RTRIM` collation, so the comparison has none the
/// translation can read.
#[test]
fn an_explicitly_collated_left_side_is_refused() {
    let message = refusal(
        "CREATE TABLE ci (s TEXT);\n\
         SELECT s FROM ci WHERE s COLLATE RTRIM <> ALL(string_to_array('a,b', ','));",
    );
    assert!(message.contains("could not determine which collation to use"), "{message}");
}

/// A byte collation is what the search already measures, so naming one
/// changes nothing, and an explicit one decides the comparison in both
/// engines even over a column declared otherwise. Measured on PostgreSQL
/// 18.6, where `C` is the byte collation.
#[test]
fn a_binary_collation_still_translates() {
    assert_eq!(
        admitted(r#"k COLLATE "C" = ANY(string_to_array('a,b', ','))"#),
        vec![1, 2],
        "C is the collation instr() compares under"
    );
    assert_eq!(
        byte_collated_admitted(r#"k COLLATE "C" = ANY(string_to_array('a,b', ','))"#),
        vec![1, 3],
        "the override compares bytes, so 'A' is no element where 'a' and 'b' are"
    );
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
    let left = refusal("SELECT c() = ANY(string_to_array('a,b', ',')) FROM (SELECT 1) AS s;");
    assert!(
        left.contains("reads c() once") && left.contains("more than one place"),
        "the refusal is the duplicated-operand one: {left}"
    );
    let text = refusal(
        "CREATE TABLE v (k TEXT);\n\
         SELECT k FROM v WHERE k = ANY(string_to_array(clock_timestamp()::text, ','));",
    );
    assert!(
        text.contains("clock_timestamp") && text.contains("more than one place"),
        "the text side is guarded the same way: {text}"
    );
}

/// A named-argument call is not the shape the rewrite reads, so it keeps the
/// refusal a bare `string_to_array` answers rather than being rewritten from
/// arguments whose order is not positional.
#[test]
fn a_named_argument_call_is_left_refused() {
    let message = refusal(
        "SELECT 'a' = ANY(string_to_array(string => 'a,b', delimiter => ',')) \
         FROM (SELECT 1) AS s;",
    );
    assert!(
        message.contains("not available in standard SQLite"),
        "the bare refusal stands: {message}"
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

/// An explicit collation below a wrapper decides the comparison too, since
/// PostgreSQL derives the wrapper's collation from its argument, so a byte
/// one there keeps the search over a column declared otherwise.
#[test]
fn an_explicit_byte_collation_under_a_wrapper_keeps_the_search() {
    assert_eq!(
        byte_collated_admitted(r#"lower(k COLLATE "C") = ANY(string_to_array('a,b', ','))"#),
        vec![1, 2, 3],
        "the fold answers 'a', 'a' and 'b', each an element under a byte comparison"
    );
}

/// PostgreSQL derives a `CASE` collation from its result arms rather than
/// from its condition, measured on PostgreSQL 18.6 over the corpus, where
/// `CASE WHEN k COLLATE "C" = 'x' THEN k ELSE k END = 'a'` answers 1, 2,
/// the `'A'` row included, so a byte collation named in the condition does
/// not make the comparison bytewise while the arms read a
/// case-insensitively collated column.
#[test]
fn a_byte_collation_in_a_condition_does_not_decide() {
    let message = case_insensitive_refusal(
        "CASE WHEN k COLLATE \"C\" = 'x' THEN k ELSE k END \
         = ANY(string_to_array('a,b', ','))",
    );
    assert!(message.contains("ci_coll"), "the arms decide: {message}");
}

/// A call carrying a function argument clause is not the two-argument
/// membership spelling, so the rewrite declines it and the plain function
/// refusal answers.
#[test]
fn a_call_with_an_argument_clause_is_not_a_membership_test() {
    let message = refusal("SELECT x = ANY(string_to_array(a, ',' ORDER BY a)) FROM t");
    assert!(
        message.contains("string_to_array() is not available in standard SQLite"),
        "the plain refusal answers, not the membership rewrite: {message}"
    );
}
