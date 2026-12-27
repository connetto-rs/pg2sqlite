//! The statements a replica refuses before it reads a row.
//!
//! PostgreSQL checks every privilege a statement needs before it reads a row,
//! so a statement the acting role lacks a privilege for is refused even when
//! it matches no row. A replica's write guards are row triggers, which never
//! fire for a statement matching no row, and SQLite has no guard on a read. A
//! translation naming acting roles therefore records in [`TABLE`], for each
//! role, each command it may not run and each column it may not assign or
//! read on each relation of the replica, in the SQLite database the relation
//! lives in, with the message PostgreSQL refuses it with, and
//! [`StatementRefusals`] reads one role's back.
//!
//! With the `diesel` feature, `Authorizer` refuses such a statement while
//! SQLite prepares it, through SQLite's authorizer, which sees each relation a
//! statement writes, each column an `UPDATE` assigns and each column a
//! statement reads before any row. SQLite does not tell the authorizer which
//! columns an `INSERT` fills, so an insert is refused here only when the role
//! may insert into no column, and the row triggers refuse a column it may not
//! fill.

use alloc::{string::String, vec::Vec};
use core::cmp::Ordering;

/// The table a translation records the refusals in.
pub const TABLE: &str = "pg2sqlite_statement_refusals";

/// The `WITH` query a translated full-text search reads its index in.
///
/// `Authorizer` passes every read made under this name, so a translation
/// refuses a source that gives it to a query or a view of its own.
pub const FULL_TEXT_SEARCH: &str = "pg2sqlite_full_text_search";

/// What a statement does with a relation.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Command {
    /// `SELECT`.
    Select,
    /// `INSERT`.
    Insert,
    /// `UPDATE`.
    Update,
    /// `DELETE`.
    Delete,
}

impl Command {
    /// Every command.
    pub const ALL: [Self; 4] = [Self::Select, Self::Insert, Self::Update, Self::Delete];

    /// The command's SQL keyword, in upper case.
    #[must_use]
    pub const fn keyword(self) -> &'static str {
        match self {
            Self::Select => "SELECT",
            Self::Insert => "INSERT",
            Self::Update => "UPDATE",
            Self::Delete => "DELETE",
        }
    }

    /// The command whose [`keyword`](Self::keyword) is `keyword`.
    #[must_use]
    pub fn from_keyword(keyword: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|command| command.keyword() == keyword)
    }
}

/// One use a statement makes of a relation: the command, the relation and the
/// SQLite database holding it, and the column a `SELECT` reads or an `UPDATE`
/// assigns.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Access<'a> {
    /// The SQLite database the relation lives in, `main`, `temp` or the name
    /// an attached database is attached under.
    pub database: &'a str,
    /// The table or view.
    pub relation: &'a str,
    /// What the statement does with it.
    pub command: Command,
    /// The column read or assigned, `None` for an `INSERT`, a `DELETE` and a
    /// `SELECT` reading no column.
    pub column: Option<&'a str>,
}

/// The refusals of one role on one replica, by the access each refuses.
///
/// Database, relation and column names compare as SQLite compares
/// identifiers, ASCII letters without case.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StatementRefusals {
    /// Each refused access with its message, in the order [`compare`] sorts
    /// them.
    refusals: Vec<Refused>,
    /// The replica's triggers, in the order [`caseless`] sorts them.
    triggers: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct Refused {
    database: String,
    relation: String,
    command: Command,
    column: Option<String>,
    message: String,
}

impl StatementRefusals {
    /// Records that `access` is refused with `message`, replacing the message
    /// recorded for it before. A refused `SELECT` or `UPDATE` naming no column
    /// refuses the command on every column.
    pub fn insert(&mut self, access: Access<'_>, message: String) {
        match self.position(access) {
            Ok(position) => self.refusals[position].message = message,
            Err(position) => {
                self.refusals.insert(
                    position,
                    Refused {
                        database: access.database.into(),
                        relation: access.relation.into(),
                        command: access.command,
                        column: access.column.map(Into::into),
                        message,
                    },
                );
            }
        }
    }

    /// Records that the replica holds a trigger named `name`, which SQLite
    /// reports the reads of its body under as it reports those of a view.
    pub fn insert_trigger(&mut self, name: String) {
        if let Err(position) = self.trigger(&name) {
            self.triggers.insert(position, name);
        }
    }

    /// The message refusing `access`, or `None` when the role may make it.
    ///
    /// ```
    /// use pg2sqlite_runtime::statement_refusals::{Access, Command, StatementRefusals};
    ///
    /// let total = Access {
    ///     database: "main",
    ///     relation: "orders",
    ///     command: Command::Update,
    ///     column: Some("total"),
    /// };
    /// let mut refusals = StatementRefusals::default();
    /// refusals.insert(total, "42501: permission denied for table orders".into());
    /// assert_eq!(
    ///     refusals.refusal(Access { relation: "Orders", column: Some("TOTAL"), ..total }),
    ///     Some("42501: permission denied for table orders"),
    /// );
    /// assert_eq!(refusals.refusal(Access { column: Some("note"), ..total }), None);
    /// assert_eq!(refusals.refusal(Access { command: Command::Select, ..total }), None);
    /// assert_eq!(refusals.refusal(Access { database: "temp", ..total }), None);
    /// ```
    #[must_use]
    pub fn refusal(&self, access: Access<'_>) -> Option<&str> {
        self.position(access)
            .or_else(|absent| {
                match access.command {
                    Command::Select | Command::Update => {
                        self.position(Access { column: None, ..access })
                    }
                    Command::Insert | Command::Delete => Err(absent),
                }
            })
            .ok()
            .map(|position| self.refusals[position].message.as_str())
    }

    /// Whether nothing is refused.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.refusals.is_empty()
    }

    fn position(&self, access: Access<'_>) -> Result<usize, usize> {
        self.refusals.binary_search_by(|refused| compare(refused, access))
    }

    fn trigger(&self, name: &str) -> Result<usize, usize> {
        self.triggers.binary_search_by(|trigger| caseless(trigger, name))
    }

    /// The message refusing a read of every column of a relation named
    /// `relation`, in whichever database.
    #[cfg(feature = "diesel")]
    fn unreadable_whole(&self, relation: &str) -> Option<&str> {
        self.unreadable(relation)
            .filter(|refused| refused.column.is_none())
            .map(|refused| refused.message.as_str())
    }

    /// The first refusal of a read of a relation named `relation`, in
    /// whichever database, the one naming no column when there is one.
    #[cfg(feature = "diesel")]
    fn unreadable(&self, relation: &str) -> Option<&Refused> {
        let named = |refused: &Refused| {
            caseless(&refused.relation, relation).then(refused.command.cmp(&Command::Select))
        };
        self.refusals
            .get(self.refusals.partition_point(|refused| named(refused).is_lt()))
            .filter(|refused| named(refused).is_eq())
    }
}

/// How `refused` sorts against `access`, by relation, command, column and
/// database, each name without ASCII case.
fn compare(refused: &Refused, access: Access<'_>) -> Ordering {
    caseless(&refused.relation, access.relation)
        .then(refused.command.cmp(&access.command))
        .then_with(|| {
            match (refused.column.as_deref(), access.column) {
                (Some(recorded), Some(named)) => caseless(recorded, named),
                (recorded, named) => recorded.is_some().cmp(&named.is_some()),
            }
        })
        .then_with(|| caseless(&refused.database, access.database))
}

/// How `left` sorts against `right` with ASCII letters folded to lower case.
fn caseless(left: &str, right: &str) -> Ordering {
    left.bytes()
        .map(|byte| byte.to_ascii_lowercase())
        .cmp(right.bytes().map(|byte| byte.to_ascii_lowercase()))
}

#[cfg(feature = "diesel")]
pub use with_diesel::Authorizer;

#[cfg(feature = "diesel")]
mod with_diesel {
    use alloc::{borrow::ToOwned, string::String, sync::Arc, vec::Vec};
    use std::sync::{Mutex, PoisonError};

    use diesel::{
        prelude::*,
        result::Error,
        sql_types::Text,
        sqlite::{AuthorizerContext, AuthorizerDecision, SqliteConnection, authorizer},
    };

    use super::{Access, Command, FULL_TEXT_SEARCH, StatementRefusals, TABLE, caseless};

    diesel::table! {
        /// The refusals a translation records, [`TABLE`]. A row naming a role
        /// alone says the record covers that role, and one naming a command and
        /// no column refuses the command on every column.
        pg2sqlite_statement_refusals (id) {
            id -> Integer,
            role -> Text,
            database_name -> Nullable<Text>,
            relation -> Nullable<Text>,
            command -> Nullable<Text>,
            only_column -> Nullable<Text>,
            message -> Nullable<Text>,
        }
    }

    diesel::table! {
        /// The schema table SQLite lists every database object in.
        sqlite_schema (name) {
            #[sql_name = "type"]
            kind -> Text,
            name -> Text,
        }
    }

    diesel::table! {
        /// The databases of a connection.
        pragma_database_list (name) {
            name -> Text,
        }
    }

    /// The message SQLite answers a statement its authorizer denied with.
    const NOT_AUTHORIZED: &str = "not authorized";
    /// What SQLite writes around the column when its authorizer denied a read.
    const PROHIBITED: (&str, &str) = ("access to ", " is prohibited");

    /// A row of the record past its role.
    type Row = (Option<String>, Option<String>, Option<String>, Option<String>, Option<String>);

    impl StatementRefusals {
        /// The refusals recorded on `connection` for `role`.
        ///
        /// # Errors
        ///
        /// [`Error::NotFound`] when the replica holds no whole record covering
        /// `role`, spelled as the deployment declares it, and the error SQLite
        /// answers reading it.
        pub fn load(connection: &mut SqliteConnection, role: &str) -> QueryResult<Self> {
            let recorded = sqlite_schema::table
                .filter(sqlite_schema::kind.eq("table").and(sqlite_schema::name.eq(TABLE)))
                .count()
                .get_result::<i64>(connection)?;
            if recorded == 0 {
                return Err(Error::NotFound);
            }
            let rows: Vec<Row> = pg2sqlite_statement_refusals::table
                .filter(pg2sqlite_statement_refusals::role.eq(role))
                .select((
                    pg2sqlite_statement_refusals::database_name,
                    pg2sqlite_statement_refusals::relation,
                    pg2sqlite_statement_refusals::command,
                    pg2sqlite_statement_refusals::only_column,
                    pg2sqlite_statement_refusals::message,
                ))
                .load(connection)?;
            // The row naming the role alone is written after its refusals, so
            // a record cut short lacks it.
            if !rows.iter().any(|(_, relation, ..)| relation.is_none()) {
                return Err(Error::NotFound);
            }
            let mut refusals = Self::default();
            for row in rows {
                let (Some(database), Some(relation), Some(command), column, Some(message)) = row
                else {
                    continue;
                };
                let Some(command) = Command::from_keyword(&command) else { continue };
                let access = Access {
                    database: &database,
                    relation: &relation,
                    command,
                    column: column.as_deref(),
                };
                refusals.insert(access, message);
            }
            for database in pragma_database_list::table
                .select(pragma_database_list::name)
                .load::<String>(connection)?
            {
                let schema = diesel_dynamic_schema::schema(database).table("sqlite_schema");
                let triggers = schema
                    .clone()
                    .select(schema.column::<Text, _>("name"))
                    .filter(schema.column::<Text, _>("type").eq("trigger"))
                    .load::<String>(connection)?;
                for trigger in triggers {
                    refusals.insert_trigger(trigger);
                }
            }
            Ok(refusals)
        }
    }

    /// The SQLite authorizer of one connection, refusing while SQLite
    /// prepares it a statement the replica's [`StatementRefusals`] refuse its
    /// role.
    ///
    /// It judges what a statement writes and reads itself, never what a
    /// trigger it fires does, which the replica holds to the role the trigger
    /// runs as. A helper reads in a statement of its own, judged when the
    /// call runs. A view the role may not read is refused through
    /// a `security_invoker` view too, while a body running with its owner's
    /// rights holds the rows of such a view in place of its name. SQLite
    /// reports a denied statement as `not authorized` or as a prohibited
    /// access, and [`Self::refusal`] answers the message PostgreSQL refuses it
    /// with.
    ///
    /// SQLite reads every column of a view an `UPDATE` or a `DELETE` writes,
    /// whichever the statement names, so the authorizer refuses the second
    /// read of a column. An `UPDATE` of a view with a `FROM` reads once the
    /// columns it names, so one the role may not read passes there.
    ///
    /// The FTS5 or `vec0` table indexing a column the role may not read is
    /// refused whole. A translated full-text search still reads it, held to the
    /// columns it searches.
    ///
    /// SQLite names no database for a read of no column, as `count(*)`, so a
    /// relation of any database, or a `WITH` query, named like one the role may
    /// read no column of is refused there too.
    ///
    /// It holds the refusals recorded when it was loaded, so a connection
    /// loads it again when its role changes, and after running a translation
    /// that changes a relation or a grant. The writes a deployment applies
    /// past the replica's guards, the rows the server already accepted, run
    /// with the authorizer removed through
    /// `SqliteConnection::remove_authorizer` and installed again after them.
    /// Installing it prepares every statement again, so a statement prepared
    /// while it was removed is judged when it runs next.
    #[derive(Debug)]
    pub struct Authorizer {
        refusals: Arc<StatementRefusals>,
        judged: Arc<Mutex<Judged>>,
    }

    /// What the authorizer remembers from one context to the next.
    #[derive(Debug, Default)]
    struct Judged {
        /// The message refusing the statement last denied on the connection.
        refused: Option<String>,
        /// The view being updated or deleted from, when the role may not read
        /// some column of it.
        written: Option<Written>,
        /// Whether a trigger holds the query being judged, the queries of the
        /// views it reads included.
        in_trigger: bool,
    }

    /// A view an `UPDATE` or a `DELETE` writes.
    #[derive(Debug)]
    struct Written {
        view: String,
        /// Whether a trigger writes it.
        by_trigger: bool,
        /// The refused columns read so far.
        read: Vec<String>,
    }

    impl Authorizer {
        /// The authorizer enforcing `refusals`.
        #[must_use]
        pub fn new(refusals: StatementRefusals) -> Self {
            Self { refusals: Arc::new(refusals), judged: Arc::default() }
        }

        /// The authorizer enforcing the refusals recorded on `connection` for
        /// `role`, one of the acting roles the replica was translated for.
        ///
        /// # Errors
        ///
        /// As [`StatementRefusals::load`], so a role the record does not
        /// cover installs no authorizer.
        pub fn load(connection: &mut SqliteConnection, role: &str) -> QueryResult<Self> {
            StatementRefusals::load(connection, role).map(Self::new)
        }

        /// Installs the authorizer on `connection`, replacing the one it had,
        /// and removes that one when nothing is refused.
        ///
        /// A connection whose own authorizer judges other contexts too calls
        /// [`Self::decide`] from it instead.
        pub fn install(&self, connection: &mut SqliteConnection) {
            if self.refusals.is_empty() {
                connection.remove_authorizer();
                return;
            }
            let authorizer =
                Self { refusals: Arc::clone(&self.refusals), judged: Arc::clone(&self.judged) };
            connection.on_authorize(move |context| authorizer.decide(&context));
        }

        /// Denies `context` when it is a write or a read the refusals refuse,
        /// keeping the message [`Self::refusal`] answers, and allows any
        /// other. SQLite's contexts are judged in the order it gives them, so
        /// an authorizer calling this passes every one.
        #[must_use]
        pub fn decide(&self, context: &AuthorizerContext<'_>) -> AuthorizerDecision {
            let mut judged = self.judged.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(message) = self.judge(context, &mut judged) else {
                return AuthorizerDecision::Allow;
            };
            judged.refused = Some(message.to_owned());
            AuthorizerDecision::Deny
        }

        /// The message refusing `context`, `judged` being what the ones before
        /// it left.
        fn judge(&self, context: &AuthorizerContext<'_>, judged: &mut Judged) -> Option<&str> {
            let (relation, database, accessor, command, column) = match *context {
                AuthorizerContext::Read(read) => return self.judge_read(read, judged),
                AuthorizerContext::Select(authorizer::Select { accessor, .. }) => {
                    let by_trigger =
                        accessor.map(|accessor| self.refusals.trigger(accessor).is_ok());
                    if by_trigger != Some(false) {
                        judged.written = None;
                        judged.in_trigger = by_trigger.is_some();
                    }
                    return None;
                }
                AuthorizerContext::Insert(authorizer::Insert {
                    table, database, accessor, ..
                }) => (table, database, accessor, Command::Insert, None),
                AuthorizerContext::Update(authorizer::Update {
                    table,
                    column,
                    database,
                    accessor,
                    ..
                }) => (table, database, accessor, Command::Update, column),
                AuthorizerContext::Delete(authorizer::Delete {
                    table, database, accessor, ..
                }) => (table, database, accessor, Command::Delete, None),
                _ => return None,
            };
            let relation = relation?;
            judged.written = (command != Command::Insert
                && self.refusals.unreadable(relation).is_some())
            .then(|| {
                Written {
                    view: relation.to_owned(),
                    by_trigger: accessor.is_some(),
                    read: Vec::new(),
                }
            });
            if accessor.is_some() {
                return None;
            }
            self.refusals.refusal(Access { database: database?, relation, command, column })
        }

        /// The message refusing `read`. SQLite reports a column of a view
        /// under the view's name, a column a view's own body reads under that
        /// view as the accessor, and the columns `written` hands its triggers
        /// under its own name as the accessor.
        fn judge_read(&self, read: authorizer::Read<'_>, judged: &mut Judged) -> Option<&str> {
            let relation = read.table?;
            if read.accessor.is_some_and(|accessor| caseless(accessor, FULL_TEXT_SEARCH).is_eq()) {
                return None;
            }
            let writing = judged.written.as_mut().filter(|written| {
                read.accessor.is_some_and(|accessor| caseless(accessor, &written.view).is_eq())
            });
            let refused = match read.database {
                Some(database) => {
                    self.refusals.refusal(Access {
                        database,
                        relation,
                        command: Command::Select,
                        column: read.column.filter(|column| !column.is_empty()),
                    })
                }
                None => self.refusals.unreadable_whole(relation),
            };
            if let Some(message) = refused {
                if read.accessor.is_some_and(|accessor| self.refusals.trigger(accessor).is_ok()) {
                    return None;
                }
                let Some(written) =
                    writing.filter(|written| caseless(relation, &written.view).is_eq())
                else {
                    return Some(message);
                };
                let column = read.column.unwrap_or_default();
                if written.by_trigger {
                    return None;
                }
                if written.read.iter().any(|read| caseless(read, column).is_eq()) {
                    return Some(message);
                }
                written.read.push(column.to_owned());
                return None;
            }
            if writing.is_some() || judged.in_trigger {
                return None;
            }
            self.refusals.unreadable_whole(read.accessor?)
        }

        /// The message PostgreSQL refuses the statement `error` reports with,
        /// when the authorizer denied it, or `None` for any other error. The
        /// message is taken, so a second call on the same error answers
        /// `None`.
        #[must_use]
        pub fn refusal(&self, error: &Error) -> Option<String> {
            let Error::DatabaseError(_, information) = error else { return None };
            let message = information.message();
            let (before, after) = PROHIBITED;
            if message != NOT_AUTHORIZED
                && !(message.starts_with(before) && message.ends_with(after))
            {
                return None;
            }
            self.judged.lock().unwrap_or_else(PoisonError::into_inner).refused.take()
        }
    }
}
