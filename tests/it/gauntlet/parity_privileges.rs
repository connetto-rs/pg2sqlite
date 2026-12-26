//! Parity test: the acting role's grants gate each command and each column on
//! the replica the way PostgreSQL's privilege checks gate them.
//!
//! Every case runs one list of statements against both engines, as the acting
//! role, and compares what each answered and what the storage holds after. A
//! case runs once on a plain table and once with row-level security enabled
//! under a policy admitting every row, since the two translate through
//! different wrappers. The few places where the replica cannot answer as
//! PostgreSQL does are spelled out step by step, with both answers.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{manifest::WrapperKind, prelude::Pg2SqliteOptions};
use pg2sqlite_runtime::statement_refusals::Authorizer;

use crate::helpers::{
    acting::{ActingAs, authorize, denial},
    catalogs::BothCatalogs,
    deployment::deployment,
    establish_connection, postgres as postgres_harness,
};

mod schema {
    diesel::table! {
        t (id) {
            id -> Integer,
            owner -> Nullable<Text>,
            secret -> Nullable<Text>,
        }
    }
    diesel::table! {
        /// The table behind the `t` view on the SQLite side.
        t_rls (id) {
            id -> Integer,
            owner -> Nullable<Text>,
            secret -> Nullable<Text>,
        }
    }
}

use schema::{t, t_rls};

const TABLE: &str = "CREATE TABLE t (id INTEGER PRIMARY KEY, owner TEXT, secret TEXT);";

const ROW_SECURITY: &str = "
ALTER TABLE t ENABLE ROW LEVEL SECURITY;
CREATE POLICY t_every_row ON t USING (true) WITH CHECK (true);
";

/// The roles the cases act as, declared for the translation, which reads them
/// from the schema. PostgreSQL has them cluster-wide already.
const ROLES: &str = "
CREATE ROLE alice;
CREATE ROLE privilege_group;
CREATE ROLE privilege_member;
GRANT privilege_group TO privilege_member;
";

/// What a statement answered.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Answer {
    /// The rows a read returned, as `(id, owner)`.
    Rows(Vec<(i32, Option<String>)>),
    /// The write went through.
    Wrote,
    /// The engine refused, with its message.
    Refused(String),
}

fn rows(rows: &[(i32, &str)]) -> Answer {
    Answer::Rows(rows.iter().map(|(id, owner)| (*id, Some((*owner).to_owned()))).collect())
}

fn refused(message: &str) -> Answer {
    Answer::Refused(message.to_owned())
}

const DENIED: &str = "permission denied for table t";

/// One statement a case runs as the acting role.
#[derive(Debug, Clone, Copy)]
enum Statement {
    /// `SELECT id, owner FROM t`.
    SelectReadable,
    /// `SELECT * FROM t`.
    SelectStar,
    /// `UPDATE t SET owner = $2 WHERE id = $1`.
    UpdateOwner(i32, &'static str),
    /// `UPDATE t SET secret = $2 WHERE id = $1`.
    UpdateSecret(i32, &'static str),
    /// `INSERT INTO t (id, owner) VALUES ($1, $2)`.
    InsertReadable(i32, &'static str),
    /// `INSERT INTO t (id, owner, secret) VALUES ($1, $2, $3)`.
    InsertSecret(i32, &'static str, Option<&'static str>),
    /// `DELETE FROM t WHERE id = $1`.
    Delete(i32),
    /// `INSERT INTO t (id, owner) SELECT id, owner FROM t WHERE id = $1`.
    InsertSelected(i32),
}

/// A row as the storage holds it, `(id, owner, secret)`.
type Stored = (i32, Option<String>, Option<String>);

#[derive(diesel::QueryableByName)]
struct Shown {
    #[diesel(sql_type = diesel::sql_types::Integer)]
    id: i32,
    #[diesel(sql_type = diesel::sql_types::Nullable<diesel::sql_types::Text>)]
    owner: Option<String>,
}

fn answer<T>(
    authorizer: Option<&Authorizer>,
    result: QueryResult<T>,
    read: impl FnOnce(T) -> Answer,
) -> Answer {
    let error = match result {
        Ok(value) => return read(value),
        Err(error) => error,
    };
    if let Some(message) = authorizer.and_then(|authorizer| denial(authorizer, &error)) {
        return Answer::Refused(message);
    }
    match error {
        diesel::result::Error::DatabaseError(_, information) => {
            Answer::Refused(information.message().to_owned())
        }
        error => panic!("not a database answer: {error}"),
    }
}

/// Writes the runner twice, once per connection type. The statements are the
/// same diesel either way, but each connection type needs its own copy, and
/// spelling out the backend bounds costs more than this does.
macro_rules! runner {
    ($name:ident, $conn:ty $(, $access:ident)?) => {
        struct $name {
            connection: $conn,
            /// The authorizer installed on the connection.
            authorizer: Option<Authorizer>,
        }

        impl $name {
            fn run(&mut self, statement: Statement) -> Answer {
                let connection = (&mut self.connection)$(.$access())?;
                let authorizer = self.authorizer.as_ref();
                let wrote = |_: usize| Answer::Wrote;
                match statement {
                    Statement::SelectReadable => {
                        answer(
                            authorizer,
                            t::table
                                .select((t::id, t::owner))
                                .order(t::id)
                                .load::<(i32, Option<String>)>(connection),
                            Answer::Rows,
                        )
                    }
                    // The DSL always lists the columns, and the wildcard is
                    // what this step measures.
                    Statement::SelectStar => {
                        answer(
                            authorizer,
                            diesel::sql_query("SELECT * FROM t ORDER BY id")
                                .load::<Shown>(connection),
                            |shown| {
                                Answer::Rows(
                                    shown.into_iter().map(|row| (row.id, row.owner)).collect(),
                                )
                            },
                        )
                    }
                    Statement::UpdateOwner(id, owner) => {
                        answer(
                            authorizer,
                            diesel::update(t::table.filter(t::id.eq(id)))
                                .set(t::owner.eq(owner))
                                .execute(connection),
                            wrote,
                        )
                    }
                    Statement::UpdateSecret(id, secret) => {
                        answer(
                            authorizer,
                            diesel::update(t::table.filter(t::id.eq(id)))
                                .set(t::secret.eq(secret))
                                .execute(connection),
                            wrote,
                        )
                    }
                    Statement::InsertReadable(id, owner) => {
                        answer(
                            authorizer,
                            diesel::insert_into(t::table)
                                .values((t::id.eq(id), t::owner.eq(owner)))
                                .execute(connection),
                            wrote,
                        )
                    }
                    Statement::InsertSecret(id, owner, secret) => {
                        answer(
                            authorizer,
                            diesel::insert_into(t::table)
                                .values((t::id.eq(id), t::owner.eq(owner), t::secret.eq(secret)))
                                .execute(connection),
                            wrote,
                        )
                    }
                    Statement::Delete(id) => {
                        answer(
                            authorizer,
                            diesel::delete(t::table.filter(t::id.eq(id))).execute(connection),
                            wrote,
                        )
                    }
                    Statement::InsertSelected(id) => {
                        answer(
                            authorizer,
                            diesel::insert_into(t::table)
                                .values(t::table.filter(t::id.eq(id)).select((t::id, t::owner)))
                                .into_columns((t::id, t::owner))
                                .execute(connection),
                            wrote,
                        )
                    }
                }
            }
        }
    };
}

runner!(PgRunner, postgres_harness::ServerDatabase, connection);
runner!(SqliteRunner, SqliteConnection);

/// The source, acting as one role.
struct Source {
    runner: PgRunner,
    acting: String,
}

impl Source {
    fn new(grants: &str, row_security: bool, acting: &str) -> Self {
        let mut connection = postgres_harness::fresh_database();
        let security = if row_security { ROW_SECURITY } else { "" };
        postgres_harness::apply(connection.connection(), &format!("{TABLE}{security}{grants}"))
            .unwrap_or_else(|error| panic!("PostgreSQL refused the schema: {error}"));
        diesel::insert_into(t::table)
            .values((t::id.eq(1), t::owner.eq("a"), t::secret.eq("s")))
            .execute(connection.connection())
            .expect("seed the row");
        let mut source =
            Self { runner: PgRunner { connection, authorizer: None }, acting: acting.to_owned() };
        source.act();
        source
    }

    fn act(&mut self) {
        // A role switch has no typed DSL form.
        diesel::sql_query(format!("SET ROLE {}", self.acting))
            .execute(self.runner.connection.connection())
            .expect("set the acting role");
    }

    fn run(&mut self, statement: Statement) -> Answer {
        self.runner.run(statement)
    }

    /// The rows as the owner reads them.
    fn stored(&mut self) -> Vec<Stored> {
        // A role switch has no typed DSL form.
        diesel::sql_query("RESET ROLE")
            .execute(self.runner.connection.connection())
            .expect("reset the role");
        let stored = t::table
            .order(t::id)
            .load(self.runner.connection.connection())
            .expect("read the storage");
        self.act();
        stored
    }
}

/// The replica, with the wrapper the translation put around `t`.
struct Replica {
    runner: SqliteRunner,
    wrapper: WrapperKind,
}

impl Replica {
    fn new(grants: &str, row_security: bool, acting: &str) -> Self {
        let security = if row_security { ROW_SECURITY } else { "" };
        let source = format!("{ROLES}{TABLE}{security}{grants}");
        let options = Pg2SqliteOptions::default()
            .with_rls_audit_table_name("rls_audit")
            .with_deployment(deployment([acting], []))
            .acting_as(acting);
        let translator = BothCatalogs::default().sql(&source).expect("parse");
        let wrapper = translator
            .translation_manifest(&options)
            .expect("manifest")
            .tables
            .into_iter()
            .find(|entry| entry.logical == "t")
            .map(|entry| entry.wrapper)
            .expect("t reaches the replica");
        let translated = translator
            .translate(&options)
            .unwrap_or_else(|error| panic!("pg2sqlite refused the schema: {error}"))
            .into_vec();
        let mut connection = establish_connection();
        let (triggers, base): (Vec<_>, Vec<_>) = translated
            .iter()
            .map(ToString::to_string)
            .partition(|s| s.starts_with("CREATE TRIGGER"));
        // Translated DDL is runtime text no typed DSL carries. The triggers
        // wait for the seed, which is the replica's counterpart of the owner's
        // load.
        for statement in &base {
            diesel::sql_query(statement)
                .execute(&mut connection)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        let mut replica = Self { runner: SqliteRunner { connection, authorizer: None }, wrapper };
        replica.seed();
        for statement in &triggers {
            diesel::sql_query(statement)
                .execute(&mut replica.runner.connection)
                .unwrap_or_else(|error| panic!("{error}\n{statement}"));
        }
        replica
    }

    /// This replica, its connection refusing every statement `acting` holds no
    /// privilege for.
    fn authorized(mut self, acting: &str) -> Self {
        self.runner.authorizer = Some(authorize(&mut self.runner.connection, acting));
        self
    }

    const fn is_split(&self) -> bool {
        matches!(self.wrapper, WrapperKind::RlsView | WrapperKind::PrivilegeView)
    }

    fn seed(&mut self) {
        let split = self.is_split();
        let connection = &mut self.runner.connection;
        if split {
            diesel::insert_into(t_rls::table)
                .values((t_rls::id.eq(1), t_rls::owner.eq("a"), t_rls::secret.eq("s")))
                .execute(connection)
        } else {
            diesel::insert_into(t::table)
                .values((t::id.eq(1), t::owner.eq("a"), t::secret.eq("s")))
                .execute(connection)
        }
        .expect("seed the row");
    }

    /// The rows as the owner reads them.
    fn stored(&mut self) -> Vec<Stored> {
        let split = self.is_split();
        let connection = &mut self.runner.connection;
        connection.remove_authorizer();
        let stored = if split {
            t_rls::table.order(t_rls::id).load(connection)
        } else {
            t::table.order(t::id).load(connection)
        }
        .expect("read the storage");
        if let Some(authorizer) = &self.runner.authorizer {
            authorizer.install(connection);
        }
        stored
    }

    /// Writes a row past the view, as the owner's load does.
    fn store(&mut self, (id, owner, secret): (i32, &str, &str)) {
        diesel::insert_into(t_rls::table)
            .values((t_rls::id.eq(id), t_rls::owner.eq(owner), t_rls::secret.eq(secret)))
            .execute(&mut self.runner.connection)
            .expect("store the row");
    }
}

/// One statement with what each engine answers. `replica` is `None` where the
/// replica answers as PostgreSQL does, which is everywhere but the documented
/// divergences.
struct Step {
    statement: Statement,
    postgres: Answer,
    replica: Option<Answer>,
}

const fn agree(statement: Statement, postgres: Answer) -> Step {
    Step { statement, postgres, replica: None }
}

const fn diverge(statement: Statement, postgres: Answer, replica: Answer) -> Step {
    Step { statement, postgres, replica: Some(replica) }
}

/// Runs `steps` as `acting` under `grants` on both engines, with and without
/// row-level security, comparing every answer and, after every step both
/// engines answer alike, the storage.
fn assert_parity(grants: &str, acting: &str, steps: &[Step]) {
    for row_security in [false, true] {
        let mut replica = Replica::new(grants, row_security, acting);
        assert_steps(&mut replica, (grants, row_security, acting), steps);
    }
}

/// [`assert_parity`] on a replica whose authorizer holds `acting` to its
/// privileges.
fn assert_authorized_parity(grants: &str, acting: &str, steps: &[Step]) {
    for row_security in [false, true] {
        let mut replica = Replica::new(grants, row_security, acting).authorized(acting);
        assert_steps(&mut replica, (grants, row_security, acting), steps);
    }
}

/// Runs `steps` on `replica` and on the source it was made from.
fn assert_steps(
    replica: &mut Replica,
    (grants, row_security, acting): (&str, bool, &str),
    steps: &[Step],
) {
    let mut postgres = Source::new(grants, row_security, acting);
    for step in steps {
        let context =
            format!("{:?} as {acting} under {grants:?}, RLS {row_security}", step.statement);
        assert_eq!(postgres.run(step.statement), step.postgres, "PostgreSQL, {context}");
        let expected = step.replica.as_ref().unwrap_or(&step.postgres);
        assert_eq!(&replica.runner.run(step.statement), expected, "the replica, {context}");
        if step.replica.is_none() {
            assert_eq!(replica.stored(), postgres.stored(), "the storage, {context}");
        }
    }
}

/// PostgreSQL 18.6 applies a policy reading a column the role cannot read,
/// without checking the role's privilege on it. The replica's view filters on
/// the backing table, and its write triggers read such a column from the
/// backing row.
#[test]
fn a_policy_reads_a_column_the_role_cannot() {
    let grants = "CREATE POLICY t_secret ON t AS RESTRICTIVE USING (secret IS DISTINCT FROM \
                  'hidden') WITH CHECK (secret IS DISTINCT FROM 'bad');
                  GRANT SELECT (id, owner), INSERT (id, owner), UPDATE (owner), DELETE ON t TO \
                  alice;";
    let hidden = (2, "b", "hidden");
    let mut postgres = Source::new(grants, true, "alice");
    let mut replica = Replica::new(grants, true, "alice");
    // A role switch has no typed DSL form.
    diesel::sql_query("RESET ROLE")
        .execute(postgres.runner.connection.connection())
        .expect("reset");
    diesel::insert_into(t::table)
        .values((t::id.eq(hidden.0), t::owner.eq(hidden.1), t::secret.eq(hidden.2)))
        .execute(postgres.runner.connection.connection())
        .expect("store the hidden row");
    postgres.act();
    replica.store(hidden);
    for (statement, answer) in [
        (Statement::SelectReadable, rows(&[(1, "a")])),
        (Statement::UpdateOwner(2, "z"), Answer::Wrote),
        (Statement::UpdateOwner(1, "z"), Answer::Wrote),
        (Statement::Delete(2), Answer::Wrote),
        (Statement::InsertReadable(3, "c"), Answer::Wrote),
        (Statement::SelectReadable, rows(&[(1, "z"), (3, "c")])),
        (Statement::Delete(1), Answer::Wrote),
    ] {
        assert_eq!(postgres.run(statement), answer, "PostgreSQL, {statement:?}");
        assert_eq!(replica.runner.run(statement), answer, "the replica, {statement:?}");
        assert_eq!(replica.stored(), postgres.stored(), "the storage, {statement:?}");
    }
}

/// The measured table: PostgreSQL 18.6 with `SELECT (id, owner)`,
/// `UPDATE (owner)` and `INSERT (id, owner)` on `t (id, owner, secret)`
/// answers each statement as listed.
#[test]
fn column_grants_gate_each_column() {
    assert_authorized_parity(
        "GRANT SELECT (id, owner), INSERT (id, owner), UPDATE (owner) ON t TO alice;",
        "alice",
        &[
            agree(Statement::SelectReadable, rows(&[(1, "a")])),
            agree(Statement::SelectStar, refused(DENIED)),
            agree(Statement::UpdateOwner(1, "b"), Answer::Wrote),
            agree(Statement::UpdateSecret(1, "x"), refused(DENIED)),
            agree(Statement::InsertReadable(2, "c"), Answer::Wrote),
            agree(Statement::InsertSecret(3, "c", Some("z")), refused(DENIED)),
            agree(Statement::Delete(1), refused(DENIED)),
            agree(Statement::SelectReadable, rows(&[(1, "b"), (2, "c")])),
        ],
    );
}

/// A readable column the role may not insert arrives `NULL` from an omitted
/// list entry and from an explicit `NULL` alike, so the replica refuses only a
/// value and stores the default for the explicit `NULL` PostgreSQL refuses.
#[test]
fn a_column_insert_beside_a_table_select_refuses_a_value_for_the_other_columns() {
    assert_parity(
        "GRANT SELECT ON t TO alice; GRANT INSERT (id, owner) ON t TO alice;",
        "alice",
        &[
            agree(Statement::InsertReadable(2, "c"), Answer::Wrote),
            agree(Statement::InsertSecret(3, "c", Some("z")), refused(DENIED)),
            diverge(Statement::InsertSecret(4, "d", None), refused(DENIED), Answer::Wrote),
        ],
    );
}

#[test]
fn a_grant_reaches_the_acting_role_through_an_inherited_role() {
    assert_parity(
        "GRANT SELECT (id, owner), UPDATE (owner) ON t TO privilege_group;",
        "privilege_member",
        &[
            agree(Statement::SelectReadable, rows(&[(1, "a")])),
            agree(Statement::UpdateOwner(1, "b"), Answer::Wrote),
            agree(Statement::InsertReadable(2, "c"), refused(DENIED)),
            agree(Statement::Delete(1), refused(DENIED)),
        ],
    );
}

#[test]
fn a_grant_to_public_reaches_every_role() {
    assert_parity(
        "GRANT SELECT (id, owner), DELETE ON t TO PUBLIC;",
        "alice",
        &[
            agree(Statement::SelectReadable, rows(&[(1, "a")])),
            agree(Statement::UpdateOwner(1, "b"), refused(DENIED)),
            agree(Statement::Delete(1), Answer::Wrote),
        ],
    );
}

#[test]
fn a_superuser_holds_every_privilege() {
    assert_parity(
        "",
        "postgres",
        &[
            agree(Statement::SelectStar, rows(&[(1, "a")])),
            agree(Statement::UpdateSecret(1, "x"), Answer::Wrote),
            agree(Statement::InsertSecret(2, "c", Some("z")), Answer::Wrote),
            agree(Statement::Delete(1), Answer::Wrote),
        ],
    );
}

/// PostgreSQL checks privileges before it reads a row, so a refused command
/// that matches nothing is still refused. The replica's gates fire per row, so
/// there the same command changes nothing and succeeds.
#[test]
fn a_refused_write_matching_no_row_succeeds_with_zero_rows() {
    let grants = "GRANT SELECT ON t TO alice; GRANT UPDATE (owner) ON t TO alice;";
    for row_security in [false, true] {
        let mut postgres = Source::new(grants, row_security, "alice");
        let mut replica = Replica::new(grants, row_security, "alice");
        for statement in [
            Statement::Delete(999),
            Statement::UpdateSecret(999, "x"),
            Statement::InsertSelected(999),
        ] {
            assert_eq!(postgres.run(statement), refused(DENIED), "PostgreSQL, {statement:?}");
            assert_eq!(replica.runner.run(statement), Answer::Wrote, "the replica, {statement:?}");
            assert_eq!(replica.stored(), postgres.stored(), "nothing changed, {statement:?}");
        }
    }
}

/// A role updates and deletes the rows of a table whose key it cannot read,
/// finding them by the columns it reads.
#[test]
fn a_role_that_cannot_read_the_key_updates_and_deletes_by_what_it_reads() {
    let grants = "GRANT SELECT (owner), UPDATE (owner), DELETE ON t TO alice;";
    for row_security in [false, true] {
        let mut postgres = Source::new(grants, row_security, "alice");
        let mut replica = Replica::new(grants, row_security, "alice").authorized("alice");
        assert_eq!(replica.runner.run(Statement::Delete(1)), refused(DENIED));
        assert_eq!(postgres.run(Statement::Delete(1)), refused(DENIED));
        let owners = t::table.select(t::owner).order(t::owner);
        assert_eq!(
            owners.load::<Option<String>>(&mut replica.runner.connection).expect("read owners"),
            owners
                .load::<Option<String>>(postgres.runner.connection.connection())
                .expect("read owners"),
        );
        let rename = || diesel::update(t::table.filter(t::owner.eq("a"))).set(t::owner.eq("b"));
        rename().execute(&mut replica.runner.connection).expect("rename on the replica");
        rename().execute(postgres.runner.connection.connection()).expect("rename");
        let renamed = vec![(1, Some("b".to_owned()), Some("s".to_owned()))];
        assert_eq!(postgres.stored(), renamed);
        assert_eq!(replica.stored(), renamed, "RLS {row_security}");
        let remove = || diesel::delete(t::table.filter(t::owner.eq("b")));
        remove().execute(&mut replica.runner.connection).expect("delete on the replica");
        remove().execute(postgres.runner.connection.connection()).expect("delete");
        assert_eq!(postgres.stored(), []);
        assert_eq!(replica.stored(), [], "RLS {row_security}");
    }
}
