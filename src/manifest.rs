//! Logical to physical table map for a translation, and the tables the
//! translation adds for itself.
//!
//! RLS translation and the acting role's column grants rename a table's
//! storage behind a view, and read-only translation denies writes, so the
//! logical (PostgreSQL) name no longer always names a plain table. The RLS
//! suffix is configurable, so the map cannot be guessed by convention. Get it
//! from
//! [`Pg2Sqlite::translation_manifest`](crate::pg2sqlite::Pg2Sqlite::translation_manifest).

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// How the translation wrapped one table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WrapperKind {
    /// Translated one to one. The logical name is a real table.
    Plain,
    /// RLS translation. The physical table carries the configured suffix, a
    /// view holds the logical name, and INSTEAD OF triggers enforce policies.
    RlsView,
    /// Read-only translation. The name is unchanged and BEFORE triggers deny
    /// writes.
    ReadOnly,
    /// The acting role's grants on a table without row-level security, which
    /// it cannot read in full, can insert into only in part, or whose default
    /// draws from a sequence it may not advance. The physical
    /// table carries the configured suffix, a view holds the logical name with
    /// the columns the role may read, and INSTEAD OF triggers refuse the
    /// writes it may not make. A column the role cannot read, other than a
    /// key column, carries no `NOT NULL` or `CHECK` in the physical table,
    /// here and under [`WrapperKind::RlsView`], so a row stored past the
    /// guards may hold NULL there, and BEFORE triggers hold the role's own
    /// writes to those constraints. A later change making the column readable
    /// brings them back, and its migration refuses while a stored row breaks
    /// them, so whoever filled the table clears or refills those rows first.
    PrivilegeView,
    /// The acting role's grants on a table it reads in full and may write
    /// only in part. The name is unchanged and BEFORE triggers refuse the
    /// commands and columns it may not write.
    Gated,
    /// A view the acting role reaches a table off its replica through with
    /// the view owner's rights. The logical name is the PostgreSQL view, and
    /// the physical name a table of the view's columns keyed by the primary
    /// keys the view passes through, or by its `GROUP BY` outputs. The
    /// embedder fills the table by subscribing to the view as the role, lands
    /// the rows by that key, and applies a write the client makes to the
    /// table as the same write on the view. `BEFORE` triggers refuse the
    /// writes PostgreSQL refuses through the view. A table whose key draws
    /// from a sequence the role may not advance is `WITHOUT ROWID`, so the
    /// client's insert leaving the key out is refused rather than assigned
    /// one. Where another acting role computes the view on the replica, the
    /// physical table carries the configured suffix, and a SQLite view with
    /// `INSTEAD OF` triggers under the logical name reads and writes it for
    /// the roles the entry's permissions name alone.
    ViewTable,
}

/// The database schema containing an emitted object.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Placement {
    /// The persistent main database.
    Main,
    /// The persistent attached database.
    Attached,
    /// The connection-local `temp` schema.
    Temp,
}

/// One table's translation outcome.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TableManifestEntry {
    /// The table name in the source (PostgreSQL) schema.
    pub logical: String,
    /// Where the object named [`logical`](Self::logical) lives, which is the
    /// view for [`WrapperKind::RlsView`] and [`WrapperKind::PrivilegeView`]
    /// and for a table with an [`overlay`](Self::overlay), and the table
    /// itself otherwise.
    pub logical_placement: Placement,
    /// The SQLite table that physically stores the rows.
    pub physical: String,
    /// Where [`physical`](Self::physical) lives, never [`Placement::Temp`].
    pub physical_placement: Placement,
    /// The table in `main` holding this connection's server-derived writes
    /// to an attached table, merged over [`physical`](Self::physical) by the
    /// view under [`logical`](Self::logical).
    ///
    /// It has the table's columns and the `pg2sqlite_tombstone` flag, `1` on
    /// a row the connection deleted. The embedder writes the server's rows to
    /// [`physical`](Self::physical) and deletes the overlay rows by key once
    /// the server settles them.
    pub overlay: Option<String>,
    /// The connection's `TEMP` table of the keys at which the embedder lands
    /// another author's writes on [`physical`](Self::physical), present
    /// with [`overlay`](Self::overlay).
    ///
    /// It has the table's primary key columns. While it holds a key and no
    /// derived run is open, the view under [`logical`](Self::logical) shows
    /// the row of [`physical`](Self::physical) at that key, none when it
    /// holds no row there, in place of the overlay's, and a write through
    /// the view at that key goes to [`physical`](Self::physical) under the
    /// table's policies, privileges and triggers. Derived writes it causes
    /// still go to the overlay. The embedder inserts the key before the write
    /// and deletes it afterwards.
    pub shared_write: Option<String>,
    /// The wrapper generated around the physical table.
    pub wrapper: WrapperKind,
    /// How each column is physically represented, one entry per column in
    /// declaration order.
    pub columns: Vec<ColumnManifestEntry>,
    /// The columns of [`physical`](Self::physical) the source does not
    /// declare, empty unless a
    /// [runtime role
    /// function](crate::options::Pg2SqliteOptions::with_runtime_role_function)
    /// serves roles a unique key of the table does not bind alike. SQLite
    /// fills them, so an embedder writes none of them and leaves them out of
    /// what it compares or uploads.
    pub markers: Vec<String>,
    /// What each acting role the translation serves holds on the table, empty
    /// when it names none.
    pub permissions: Vec<RolePermissions>,
}

/// The privileges one acting role holds on a table or a view, as PostgreSQL's
/// grants give them. Row-level security and the rules a view is written
/// through may refuse more.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RolePermissions {
    /// The acting role.
    pub role: String,
    /// The columns it may `SELECT`, in declaration order.
    pub select: Vec<String>,
    /// The columns it may `INSERT` into, in declaration order.
    pub insert: Vec<String>,
    /// The columns it may `UPDATE`, in declaration order.
    pub update: Vec<String>,
    /// Whether it holds `DELETE`.
    pub delete: bool,
    /// Whether it holds `TRUNCATE`.
    pub truncate: bool,
}

/// One view the replica holds as a view.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ViewManifestEntry {
    /// The view name in the source (PostgreSQL) schema.
    pub name: String,
    /// Where the view lives.
    pub placement: Placement,
    /// What each acting role the translation serves holds on the view, empty
    /// when it names none. A role whose rows a [`WrapperKind::ViewTable`]
    /// table under the same logical name holds is listed there instead.
    pub permissions: Vec<RolePermissions>,
}

/// How one column is physically represented.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ColumnManifestEntry {
    /// The column name, as declared in the source schema.
    pub name: String,
    /// What the stored value is, for a reader that has to turn it back into
    /// the value PostgreSQL would have given it.
    pub storage: ColumnStorage,
}

/// What a column's stored value is, where that is not the value PostgreSQL
/// holds.
///
/// Only the read direction and a reversed statement's
/// [`ParameterType`](crate::reversed::ParameterType) need this. A caller
/// writes what PostgreSQL takes, and the emitted SQL performs whatever
/// conversion the column's storage needs. A parameter bound into a
/// text-represented `uuid` or a temporal column is stored as bound, so it is
/// bound already in [`ColumnStorage::UuidText`] form or the temporal text the
/// translation writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ColumnStorage {
    /// The stored value is the value, and the emitted SQLite type says what
    /// it is.
    Direct,
    /// An `INTEGER` of minor units, which a `NUMERIC(p,s)` column stores:
    /// `19.99` at scale 2 is stored as `1999`, so dividing by `10^scale`
    /// recovers the decimal.
    MinorUnits {
        /// The power of ten the stored integer is scaled by.
        scale: u32,
    },
    /// Sixteen bytes of `BLOB`, the UUID in its own byte order, which is the
    /// `Blob` UUID representation.
    UuidBlob,
    /// Canonical lowercase hyphenated UUID text, which is the `Text` UUID
    /// representation.
    UuidText,
    /// JSON array text, which is how an array column is stored under the
    /// JSON array representation: PostgreSQL's `{1,2}` is held as `[1,2]`.
    JsonArray,
    /// Packed floats in a `BLOB`, which is what `sqlite-vec` reads.
    Vector {
        /// The declared width, or `None` when the column declared none.
        dimensions: Option<u32>,
        /// The width of one element.
        element: VectorElement,
    },
}

/// The element type of a stored vector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VectorElement {
    /// Four bytes per element, little endian, which `vector` uses.
    Float32,
    /// Two bytes per element, little endian, which `halfvec` uses.
    Float16,
}

/// The tables a translation stores the source's rows in, and the tables it
/// adds for its own bookkeeping.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationManifest {
    /// One entry per source table the acting role may read, then one per
    /// view held as a table. A
    /// [runtime role
    /// function](crate::options::Pg2SqliteOptions::with_runtime_role_function)
    /// lists every source table, the ones no acting role may read staying
    /// empty.
    pub tables: Vec<TableManifestEntry>,
    /// One entry per source view the replica holds as a view.
    pub views: Vec<ViewManifestEntry>,
    /// The tables the script leaves in the replica for its own bookkeeping,
    /// in the order the script creates them.
    pub helpers: Vec<HelperTable>,
}

/// A table the translation creates for itself, which holds no row of the
/// source's.
///
/// A write to a source table may write helpers too, so SQLite's update hook
/// and a session changeset report them beside the source's tables. An
/// embedder reporting changed tables, recording a changeset or exporting rows
/// leaves them out by [`name`](Self::name).
///
/// The shadow tables SQLite creates for a virtual table are not listed.
/// `PRAGMA table_list` reports each of them as type `shadow`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HelperTable {
    /// The table's name as SQLite holds it, which is the name its update
    /// hook reports.
    pub name: String,
    /// The database holding the table.
    pub placement: Placement,
    /// What the table holds.
    pub kind: HelperKind,
}

/// What a [`HelperTable`] holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HelperKind {
    /// The rows a maintenance trigger's own `UPDATE` is writing, which keep
    /// the table's `UPDATE` triggers from firing on that write, as PostgreSQL
    /// fires none for what a `BEFORE` trigger assigns.
    ReentryMarker,
    /// The mark a view over a table with row-level security sets while it
    /// forwards an insert to the backing table, under strict validation.
    ForwardingMarker,
    /// The per-row records a framed `AFTER UPDATE` trigger reads.
    TriggerRecords,
    /// The firings one `DEFERRABLE INITIALLY DEFERRED` constraint trigger
    /// queued, with the `OLD` and `NEW` values its body reads.
    DeferredFirings,
    /// The queue of deferred constraint trigger firings not yet checked,
    /// which [`Script::before_commit`](crate::script::Script::before_commit)
    /// drains.
    DeferredChecks,
    /// The always empty table a queued firing's deferred foreign key names,
    /// so a commit fails while a firing is still queued.
    DeferredBarriers,
    /// The owners of the `SECURITY DEFINER` bodies running.
    DefinerFrames,
    /// The values translated procedural bodies hold between their
    /// statements.
    BodyValues,
    /// The rows one translated procedural body reads into its variables.
    BodyInputs,
    /// The pairing of a full-text index's FTS5 rowids with the primary keys
    /// of a table keyed by anything but one integer column.
    FullTextKeys,
    /// The FTS5 virtual table holding a full-text index.
    FullTextIndex,
    /// The `vec0` virtual table sqlite-vec searches a vector column through.
    VectorIndex,
    /// The keys one translated body statement writes, held until the foreign
    /// key checks that statement owns run.
    ReferencedKeyRecords,
    /// The writes and reads each acting role may not run, which the runtime's
    /// authorizer refuses.
    StatementRefusals,
    /// The row-security audit table named with
    /// [`with_rls_audit_table_name`](crate::options::Pg2SqliteOptions::with_rls_audit_table_name).
    RowSecurityAudit,
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sqlparser::ast::Statement;

    use super::WrapperKind;
    use crate::{pg2sqlite::Pg2Sqlite, prelude::Pg2SqliteOptions};

    fn manifest(sql: &str, options: &Pg2SqliteOptions) -> Vec<super::TableManifestEntry> {
        Pg2Sqlite::default()
            .sql(sql)
            .expect("input should parse")
            .translation_manifest(options)
            .expect("manifest should build")
            .tables
    }

    /// Backing-table name of the sole `CREATE TABLE` carrying the RLS suffix in
    /// the generator's real output. Used as the drift-guard oracle.
    fn generated_rls_backing_name(case: &str, sql: &str, options: &Pg2SqliteOptions) -> String {
        let statements = Pg2Sqlite::default().sql(sql).expect(case).translate(options).expect(case);
        let suffix = options.get_rls_table_suffix();
        let names: Vec<String> = statements
            .iter()
            .filter_map(|statement| {
                match statement {
                    Statement::CreateTable(create) => Some(create.name.to_string()),
                    _ => None,
                }
            })
            .filter(|name| name.contains(suffix))
            .collect();
        assert_eq!(names.len(), 1, "{case} expected exactly one backing table {names:?}");
        names.into_iter().next().unwrap()
    }

    const PLAIN_AND_RLS: &str = r#"
        CREATE TABLE plain_docs (id INTEGER PRIMARY KEY, body TEXT);
        CREATE TABLE secure_docs (id INTEGER PRIMARY KEY, owner_id INTEGER);
        ALTER TABLE secure_docs ENABLE ROW LEVEL SECURITY;
        CREATE POLICY p ON secure_docs USING (owner_id = 1);
    "#;

    #[test]
    fn manifest_names_and_wrappers_follow_table_privileges() {
        let cases = [
            (
                "plain and row security",
                PLAIN_AND_RLS,
                Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit"),
                [
                    ("plain_docs", "plain_docs", WrapperKind::Plain),
                    ("secure_docs", "secure_docs_rls", WrapperKind::RlsView),
                ],
                true,
                Some("secure_docs_rls"),
            ),
            (
                "read only and writable",
                r#"
                    CREATE ROLE app_user;
                    CREATE TABLE reference_data (id INTEGER PRIMARY KEY, label TEXT);
                    GRANT SELECT ON reference_data TO app_user;
                    CREATE TABLE editable (id INTEGER PRIMARY KEY);
                    GRANT ALL ON editable TO app_user;
                "#,
                crate::options::acting_as("app_user"),
                [
                    ("reference_data", "reference_data", WrapperKind::ReadOnly),
                    ("editable", "editable", WrapperKind::Plain),
                ],
                false,
                None,
            ),
            (
                "column limited and partially writable",
                r#"
                    CREATE ROLE app_user;
                    CREATE TABLE profiles (id INTEGER PRIMARY KEY, name TEXT, secret TEXT);
                    GRANT SELECT (id, name), UPDATE (name) ON profiles TO app_user;
                    CREATE TABLE notes (id INTEGER PRIMARY KEY, body TEXT);
                    GRANT SELECT, INSERT ON notes TO app_user;
                "#,
                crate::options::acting_as("app_user"),
                [
                    ("profiles", "profiles_rls", WrapperKind::PrivilegeView),
                    ("notes", "notes", WrapperKind::Gated),
                ],
                false,
                Some("profiles_rls"),
            ),
        ];
        for (case, sql, options, expected, ordered, backing_name) in &cases {
            let entries = Pg2Sqlite::default()
                .sql(sql)
                .expect(case)
                .translation_manifest(options)
                .expect(case)
                .tables;
            if *ordered {
                assert_eq!(entries.len(), 2, "{case}");
            }
            for (position, (logical, physical, wrapper)) in expected.iter().enumerate() {
                let entry = if *ordered {
                    let entry = &entries[position];
                    assert_eq!(entry.logical, *logical, "{case}");
                    entry
                } else {
                    entries.iter().find(|entry| entry.logical == *logical).expect(logical)
                };
                assert_eq!(entry.physical, *physical, "{case} {logical}");
                assert_eq!(entry.wrapper, *wrapper, "{case} {logical}");
            }
            if let Some(backing_name) = backing_name {
                let backing = generated_rls_backing_name(case, sql, options);
                assert!(backing.contains(*backing_name), "{case} {backing}");
            }
        }
    }

    #[test]
    fn a_table_no_role_reads_is_listed_without_a_readable_column() {
        let sql = r#"
            CREATE ROLE app_user;
            CREATE TABLE hidden (id INTEGER PRIMARY KEY);
            CREATE TABLE visible (id INTEGER PRIMARY KEY);
            GRANT SELECT ON visible TO app_user;
        "#;
        let options = crate::options::acting_as("app_user");
        let manifest = manifest(sql, &options);

        let readable: Vec<_> = manifest
            .iter()
            .map(|entry| (entry.logical.as_str(), entry.permissions[0].select.as_slice()))
            .collect();
        assert_eq!(readable, [("hidden", &[][..]), ("visible", &["id".to_owned()][..])]);
    }

    #[test]
    fn manifest_does_not_translate_queries_or_row_changes() {
        let options = Pg2SqliteOptions::default();
        for statement in ["SELECT {fn ABS(-1)};", "INSERT INTO t (id) VALUES ({fn ABS(-1)});"] {
            let translator = Pg2Sqlite::default()
                .sql(&format!("CREATE TABLE t (id INTEGER PRIMARY KEY); {statement}"))
                .expect("input should parse");
            let error = translator
                .translate(&options)
                .expect_err("full translation should inspect the statement");
            assert!(
                error.to_string().contains("ODBC function escape syntax"),
                "unexpected translation result for {statement}: {error}"
            );

            let entries = translator
                .translation_manifest(&options)
                .expect("non-schema SQL should not affect the manifest")
                .tables;
            assert_eq!(
                entries.iter().map(|entry| entry.logical.as_str()).collect::<Vec<_>>(),
                vec!["t"]
            );
        }
    }

    #[test]
    fn manifest_returns_the_translation_error() {
        let translator = Pg2Sqlite::default()
            .sql("CREATE TABLE t (generated SERIAL, id INTEGER PRIMARY KEY);")
            .expect("input should parse");
        let options = Pg2SqliteOptions::default();

        let translation_error =
            translator.translate(&options).expect_err("translation should reject the serial");
        let manifest_error = translator
            .translation_manifest(&options)
            .expect_err("manifest should reject the serial");

        assert_eq!(manifest_error.to_string(), translation_error.to_string());
        assert!(manifest_error.to_string().contains("value source"));
    }
}
