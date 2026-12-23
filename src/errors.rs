//! Submodule providing the error enumeration that may occur during the
//! translation between `PostgreSQL` and `SQLite`.

use core::fmt;

use sqlparser::parser::ParserError;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Direction of a refused translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationDirection {
    /// PostgreSQL input targeting SQLite.
    PostgreSqlToSqlite,
    /// SQLite input targeting PostgreSQL.
    SqliteToPostgreSql,
}

/// Stable reason category for a refused translation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalCategory {
    /// The source construct is outside the accepted source language.
    UnsupportedSourceSyntax,
    /// The target cannot preserve the source construct's meaning.
    UnrepresentableSemantics,
}

/// A translation refusal with matchable direction and reason.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationRefusal {
    direction: TranslationDirection,
    category: RefusalCategory,
    detail: String,
    /// The message PostgreSQL refuses the acting role with, where that is why
    /// the translation is refused.
    denial: Option<String>,
}

impl TranslationRefusal {
    pub(crate) fn new(
        direction: TranslationDirection,
        category: RefusalCategory,
        detail: impl Into<String>,
    ) -> Self {
        Self { direction, category, detail: detail.into(), denial: None }
    }

    /// Returns the refused translation direction.
    #[must_use]
    pub const fn direction(&self) -> TranslationDirection {
        self.direction
    }

    /// Returns the stable refusal category.
    #[must_use]
    pub const fn category(&self) -> RefusalCategory {
        self.category
    }

    /// Returns the detailed refusal message.
    #[must_use]
    pub fn detail(&self) -> &str {
        &self.detail
    }
}

impl fmt::Display for TranslationRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        let target = match self.direction {
            TranslationDirection::PostgreSqlToSqlite => "SQLite",
            TranslationDirection::SqliteToPostgreSql => "PostgreSQL",
        };
        write!(formatter, "Unsupported {target} feature: {}", self.detail)
    }
}

impl core::error::Error for TranslationRefusal {}

/// A SQL parse error whose parser implementation remains private.
#[derive(Debug, thiserror::Error)]
#[error("Parser error in '{input}': {source}")]
pub struct SqlParseError {
    input: String,
    #[source]
    source: ParserError,
}

impl SqlParseError {
    pub(crate) fn new(input: impl Into<String>, source: ParserError) -> Self {
        Self { input: input.into(), source }
    }

    /// Returns the SQL text that failed to parse.
    #[must_use]
    pub fn input(&self) -> &str {
        &self.input
    }
}

#[derive(Debug, thiserror::Error)]
/// Error enumeration that may occur during the translation between `PostgreSQL`
/// and `SQLite`.
pub enum Error {
    /// SQL input could not be parsed.
    #[error(transparent)]
    SqlParse(#[from] SqlParseError),
    /// Error that may occur during the construction of the schema.
    ///
    /// Boxed because the nested enum is 120 bytes, which would put this enum
    /// at clippy's `result_large_err` threshold and copy that weight through
    /// every `Result` in the crate.
    #[error("Schema error: {0}")]
    SchemaError(#[source] Box<sql_traits::errors::Error>),
    /// Error raised when a schema object cannot be resolved in the database it
    /// is queried against.
    ///
    /// Carried separately from [`Error::SchemaError`] rather than nested inside
    /// it so that `?` converts a `LookupError` in one hop. The accessors on
    /// `sql-traits`' `TableLike` and `ColumnLike` return this whenever the
    /// object is absent, which happens for instance when a statement list
    /// renames a table away and a caller still holds the original `CREATE
    /// TABLE` node.
    #[error("Schema lookup error: {0}")]
    LookupError(#[from] sql_traits::errors::LookupError),
    /// Error that may occur during the reading of a file.
    ///
    /// Only available with the `std` feature; produced by the
    /// filesystem-backed loaders on `Pg2Sqlite` (`file`, `ups`, `ups_until`),
    /// which are themselves `std`-gated.
    #[cfg(feature = "std")]
    #[error("IO error: {0}")]
    IoError(#[from] std::io::Error),
    /// Translation cannot preserve the source construct.
    #[error(transparent)]
    TranslationRefusal(#[from] TranslationRefusal),
    /// The connection part cannot be produced.
    #[error(transparent)]
    Connection(#[from] crate::script::ConnectionError),
    /// Fresh-file selection cannot preserve source-ordered initialization.
    #[error(transparent)]
    Initialization(#[from] crate::initialization::InitializationError),
    /// Error when reverse RLS scanning encounters an expression variant that is
    /// not explicitly handled.
    #[error(
        "Reverse RLS scanner encountered unsupported expression variant '{expr_variant}'. \
         Refusing to continue to avoid fail-open behavior. Expression: {expression}"
    )]
    UnsupportedRlsExpressionVariant {
        /// Expression variant name.
        expr_variant: String,
        /// SQL rendering of the expression.
        expression: String,
    },
    /// Error when a statement reads the session and no deployment declares
    /// what it reads.
    #[error(
        "{reading} reads what the deployment declares, and no deployment is configured. Pass \
         the deployment with `with_deployment(...)`, declaring the login role, the acting roles \
         and every session setting the statements read."
    )]
    DeploymentRequired {
        /// What the statement reads, as it is written.
        reading: String,
    },
    /// Error when a statement reads the acting role and the translation names
    /// none.
    #[error(
        "{reading} is the acting role, and this translation names none. Name the deployment \
         acting role the replica serves with `with_acting_role(...)`, or the function answering \
         it on each connection with `with_runtime_role_function(...)`."
    )]
    ActingRoleRequired {
        /// What the statement reads, as it is written.
        reading: String,
    },
    /// Error when the acting role is not one of the deployment's acting roles.
    #[error(
        "The acting role '{role}' is not one of the deployment's acting roles ({declared}). \
         Name one of them with `with_acting_role(...)`, or declare the role in the deployment."
    )]
    ActingRoleNotDeclared {
        /// The role passed to `with_acting_role`.
        role: String,
        /// The deployment's acting roles, comma separated.
        declared: String,
    },
    /// Error when a role the deployment names is not declared in the schema.
    #[error(
        "The deployment names the role '{role}', which the schema does not declare. Declare it \
         with CREATE ROLE, as PostgreSQL requires before a role can log in or act."
    )]
    DeploymentRoleNotDeclared {
        /// The role the schema lacks.
        role: String,
    },
    /// Error when a statement reads a session setting the deployment does not
    /// declare.
    #[error(
        "{pattern} reads a setting the deployment does not declare. Declare it in the \
         deployment with its type, or read a declared setting."
    )]
    SessionSettingNotDeclared {
        /// The PostgreSQL pattern that was encountered.
        pattern: String,
    },
    /// Error when a session variable mapping pairs a setting the deployment
    /// does not declare.
    #[error(
        "The session variable mapping pairs '{setting}' with {sqlite_function}(), and the \
         deployment declares no such setting. Declare it in the deployment, or drop the mapping."
    )]
    MappedSettingNotDeclared {
        /// The setting the mapping names.
        setting: String,
        /// The SQLite function the mapping names.
        sqlite_function: String,
    },
    /// Error when a statement reads a declared session setting no mapping
    /// pairs with a SQLite function.
    #[error(
        "No session variable mapping configured for pattern '{pattern}'. Pair the setting with \
         the SQLite function the replica answers it with, using `with_session_variable()`."
    )]
    SessionVariableMappingNotFound {
        /// The PostgreSQL pattern that was encountered.
        pattern: String,
    },
    /// Error when a statement casts a session setting, or a field of one, to a
    /// type other than the one the deployment declares.
    #[error(
        "The deployment declares {pattern} as '{declared}', and this statement casts it to \
         '{written}'. The two have to agree: correct whichever is stale."
    )]
    SessionVariableTypeDisagrees {
        /// The setting, or the field of one, the statement reads.
        pattern: String,
        /// The type the deployment declares.
        declared: String,
        /// The type the statement casts to.
        written: String,
    },
    /// Error when a statement reads a value of a type other than text without
    /// the cast to that type, which PostgreSQL refuses to compare with the
    /// column.
    #[error(
        "The deployment declares {pattern} as '{declared}', and this statement reads it as text. \
         Cast it to '{declared}', as PostgreSQL requires to compare it with a column of that \
         type."
    )]
    SessionVariableCastMissing {
        /// The setting, or the field of one, the statement reads.
        pattern: String,
        /// The type the deployment declares.
        declared: String,
    },
    /// Error when a declared type has no rule turning its text into the
    /// replica's stored form.
    #[error(
        "The deployment declares {pattern} as '{declared}', and the replica reads it from text \
         with no rule turning that text into how SQLite stores a '{declared}'. Only text, uuid, \
         the integer types and boolean are read that way."
    )]
    SessionVariableTypeUnreadable {
        /// The setting, or the field of one, the statement reads.
        pattern: String,
        /// The type the deployment declares.
        declared: String,
    },
    /// Error when a statement reads a session setting that holds a set as one
    /// value other than the text of a set joined by a delimiter.
    #[error(
        "The deployment declares {pattern} as a set {packing}, and this statement reads it as one \
         value. Compare against the set, read a set joined by a delimiter as its text, or declare \
         the setting as one value."
    )]
    SessionVariableReadAsScalar {
        /// The PostgreSQL pattern that was encountered.
        pattern: String,
        /// How the deployment packs the set.
        packing: String,
    },
    /// Error when a membership test reads a session setting that holds one
    /// value as a set.
    #[error(
        "The deployment declares {pattern} as one value, and this statement reads it as a set \
         {written}. Declare the setting as a set packed that way, or compare against the value."
    )]
    SessionVariableReadAsSet {
        /// The PostgreSQL pattern that was encountered.
        pattern: String,
        /// How the statement unpacks the setting.
        written: String,
    },
    /// Error when a membership test unpacks a session setting other than the
    /// way the deployment packs it.
    #[error(
        "The deployment declares {pattern} as a set {declared}, and this statement reads it as a \
         set {written}. The two have to agree: correct whichever is stale."
    )]
    SessionVariablePackingDisagrees {
        /// The PostgreSQL pattern that was encountered.
        pattern: String,
        /// How the deployment packs the set.
        declared: String,
        /// How the statement unpacks it.
        written: String,
    },
    /// Error when a statement reads a field of a JSON setting the deployment
    /// does not declare.
    #[error(
        "{pattern} reads the field {path}, which the deployment does not declare among the \
         setting's fields ({declared}). Declare the field, or read a declared one."
    )]
    SessionJsonFieldNotDeclared {
        /// The setting the statement reads.
        pattern: String,
        /// The path the statement reads, its keys joined by `->`.
        path: String,
        /// The declared paths, comma separated.
        declared: String,
    },
    /// Error when attempting to access an RLS backing table directly.
    #[error(
        "Direct access to RLS backing table '{table_name}' is not allowed. \
         Tables with suffix '{suffix}' are internal RLS tables. \
         Use the corresponding view instead."
    )]
    RlsTableDetected {
        /// The name of the RLS backing table that was accessed.
        table_name: String,
        /// The RLS table suffix that was detected.
        suffix: String,
    },
    /// Error when the tables configured with
    /// [`with_attached_tables`](crate::options::Pg2SqliteOptions::with_attached_tables)
    /// cannot be placed.
    #[error("The attached tables cannot be placed: {reason}")]
    UnusableAttachedTables {
        /// Why the placement cannot be carried out.
        reason: String,
    },
    /// Error when the configured RLS backing table suffix cannot separate a
    /// backing table from the view that replaces it.
    #[error(
        "The RLS backing table suffix is empty, so a secured table and its view would take \
         the same name and every name would read as a backing table. Set a non-empty suffix \
         with with_rls_table_suffix, or leave the default '_rls'."
    )]
    EmptyRlsTableSuffix,
    /// Error when a column reference cannot be resolved to a declared column
    /// through the relations in scope where it appears.
    #[error(
        "{reference} cannot be resolved to a declared column: {reason}. This translation depends \
         on the column's declared type, and reading the type off any table in the schema that \
         happens to carry the name would answer with another table's column. Include the \
         column's table in the translation batch, or qualify the reference so it names one \
         relation."
    )]
    UnresolvedColumnReference {
        /// The reference as the statement wrote it.
        reference: String,
        /// Why the relations in scope cannot answer it.
        reason: String,
    },
    /// Error when attempting to reverse translate a non-DML or non-transaction
    /// statement.
    #[error(
        "Reverse translation supports DML (INSERT, UPDATE, DELETE, SELECT) and transaction \
         control (BEGIN, COMMIT, ROLLBACK, SAVEPOINT, RELEASE, ROLLBACK TO SAVEPOINT). \
         Received: {statement_type}"
    )]
    UnsupportedReverseStatement {
        /// The type of statement that was received.
        statement_type: String,
    },
    /// Error when reverse translation encounters a SQLite named bind
    /// placeholder.
    ///
    /// SQLite accepts the named forms `:name`, `@name`, and `$name`, but the
    /// PostgreSQL wire protocol has only numbered `$N` parameters, so a named
    /// placeholder cannot be translated. diesel never emits these forms.
    #[error(
        "Named bind placeholder '{placeholder}' is not supported in reverse translation. \
         PostgreSQL accepts only numbered parameters ($N); use positional (?) or numbered (?N)."
    )]
    UnsupportedNamedPlaceholder {
        /// The named placeholder token that was encountered.
        placeholder: String,
    },
    /// Error when a table referenced in reverse translation is not found in the
    /// schema.
    #[error(
        "Table '{table_name}' not found in schema. \
         Reverse translation requires schema information for accurate type recovery."
    )]
    TableNotFoundInSchema {
        /// The name of the table that was not found.
        table_name: String,
    },
    /// Error when two objects the translation emits would carry the same
    /// SQLite name.
    #[error(
        "Two {kind} in the emitted schema are both named '{name}', one from {first} and one \
         from {second}. {reason}, so the second definition cannot apply. Rename one of them at \
         the source."
    )]
    EmittedNameCollision {
        /// What the two definitions are, in the plural.
        kind: String,
        /// The SQLite name both would take.
        name: String,
        /// Where the definition that holds the name came from.
        first: String,
        /// Where the definition that could not have it came from.
        second: String,
        /// Why the two namespaces disagree.
        reason: String,
    },
    /// Error when an upsert (INSERT OR REPLACE) does not include primary key
    /// columns.
    #[error(
        "INSERT OR REPLACE on table '{table_name}' must include primary key columns {pk_columns:?}. \
         Found columns: {insert_columns:?}"
    )]
    MissingPrimaryKeyInUpsert {
        /// The name of the table being inserted into.
        table_name: String,
        /// The primary key columns that are required.
        pk_columns: Vec<String>,
        /// The columns that were provided in the INSERT statement.
        insert_columns: Vec<String>,
    },
    /// Error when RLS tables are present but no audit table name is configured.
    #[error(
        "RLS audit table name must be configured via `with_rls_audit_table_name()` \
         when translating schemas with RLS policies. \
         Example: .with_rls_audit_table_name(\"rls_violations\")"
    )]
    RlsAuditTableNameRequired,
    /// Error when a migration file is not found among discovered migrations.
    #[error("stop_at path '{path}' was not found among discovered up.sql migrations")]
    MigrationNotFound {
        /// The path that was not found.
        path: String,
    },
    /// Error when an object name uses unsupported schema qualification.
    #[error(
        "Unsupported schema-qualified object name '{object_name}': {reason}. \
         Forward translation accepts explicit schemas only when they resolve in the input schema."
    )]
    UnsupportedSchemaQualification {
        /// The original object name.
        object_name: String,
        /// Reason why this qualification is unsupported.
        reason: String,
    },
    /// Error when a generated read-only deny trigger would collide with an
    /// object that the input schema already defines.
    #[error(
        "Cannot generate read-only deny trigger '{trigger_name}' for table '{table_name}': \
         the input schema already defines an object with that name. \
         Rename the conflicting object."
    )]
    ReadonlyDenyTriggerNameCollision {
        /// The read-only table the deny triggers protect.
        table_name: String,
        /// The reserved trigger name that collides with an existing object.
        trigger_name: String,
    },
    /// Error when the functions the acting role may call cannot each be
    /// registered on the replica under its bare name.
    #[error(
        "The replica registers every function the acting role '{role}' may call under its bare \
         name, and {source}. Revoke EXECUTE from '{role}' on the functions clients do not call, \
         or give them names of their own."
    )]
    ClientFunctions {
        /// The acting role.
        role: String,
        /// Why the functions cannot be listed by their bare names.
        source: Box<sql_traits::errors::CallableFunctionsError>,
    },
    /// Error when a function the acting role may call does not translate as
    /// a call, so the replica cannot register it under its name.
    #[error(
        "The acting role '{role}' may call {function}, which the replica registers under its \
         bare name, and a call to it does not translate: {source} Revoke EXECUTE on it from \
         '{role}' if clients do not call it."
    )]
    ClientFunctionUntranslatable {
        /// The acting role.
        role: String,
        /// The function, schema-qualified with its argument types.
        function: String,
        /// Why the call does not translate.
        source: Box<Error>,
    },
    /// PostgreSQL refuses the statement with `sqlstate` and `message`, read
    /// through [`Error::postgres_error`].
    #[error("{message}")]
    Postgres {
        /// The SQLSTATE PostgreSQL reports.
        sqlstate: crate::sqlstate::SqlState,
        /// The message PostgreSQL reports beside the SQLSTATE.
        message: String,
    },
    /// The PostgreSQL server the batch runs on refuses one of its
    /// statements.
    #[cfg(feature = "postgres")]
    #[error("{0}")]
    ServerRefusal(Box<crate::postgres::ServerRefusal>),
    /// Talking to the PostgreSQL server the batch runs on fails other than
    /// by refusing a statement.
    #[cfg(feature = "postgres")]
    #[error("The PostgreSQL server fails: {0}")]
    Server(#[source] Box<diesel::result::Error>),
    /// Reading the catalog of the PostgreSQL server the batch runs on fails.
    #[cfg(feature = "postgres")]
    #[error("Reading the PostgreSQL catalog fails: {0}")]
    ServerRead(#[source] Box<pg_diesel::database::PgDatabaseBuildError>),
}
impl Error {
    /// The SQLSTATE and message PostgreSQL refuses the statement with, for
    /// an [`Error::Postgres`], a statement the server refuses and a schema
    /// error sql-traits words as PostgreSQL, and `None` for any other error.
    ///
    /// ```
    /// use pg2sqlite::prelude::*;
    /// use sql_traits::structs::ParserDB;
    /// use sqlparser::dialect::PostgreSqlDialect;
    ///
    /// let schema = ParserDB::parse(&PostgreSqlDialect {}, "CREATE TABLE docs (id INT);")?;
    /// let error = Pg2Sqlite::default()
    ///     .sql(r#"SELECT "nosuch" FROM docs"#)?
    ///     .translate_with_schema(&schema, &Pg2SqliteOptions::default())
    ///     .unwrap_err();
    /// let refusal = error.postgres_error().expect("PostgreSQL refuses the statement");
    /// assert_eq!(refusal.sqlstate(), sqlstate::pg::UNDEFINED_COLUMN);
    /// assert_eq!(refusal.message(), r#"column "nosuch" does not exist"#);
    /// # Ok::<(), Error>(())
    /// ```
    #[must_use]
    pub fn postgres_error(&self) -> Option<crate::sqlstate::PostgresError<'_>> {
        match self {
            Self::Postgres { sqlstate, message } => {
                Some(crate::sqlstate::PostgresError::new(*sqlstate, message))
            }
            #[cfg(feature = "postgres")]
            Self::ServerRefusal(refusal) => {
                Some(crate::sqlstate::PostgresError::new(refusal.sqlstate(), refusal.message()))
            }
            Self::SchemaError(error) => error.postgres_error().map(Into::into),
            Self::LookupError(error) => error.postgres_error().map(Into::into),
            _ => None,
        }
    }

    pub(crate) fn unsupported_source_syntax(detail: impl Into<String>) -> Self {
        TranslationRefusal::new(
            TranslationDirection::PostgreSqlToSqlite,
            RefusalCategory::UnsupportedSourceSyntax,
            detail,
        )
        .into()
    }
    pub(crate) fn reverse_unsupported_source_syntax(detail: impl Into<String>) -> Self {
        TranslationRefusal::new(
            TranslationDirection::SqliteToPostgreSql,
            RefusalCategory::UnsupportedSourceSyntax,
            detail,
        )
        .into()
    }

    pub(crate) fn forward_refusal(detail: impl Into<String>) -> Self {
        TranslationRefusal::new(
            TranslationDirection::PostgreSqlToSqlite,
            RefusalCategory::UnrepresentableSemantics,
            detail,
        )
        .into()
    }

    /// A refusal of what PostgreSQL denies the role reading it with
    /// `message`.
    pub(crate) fn forward_denial(detail: impl Into<String>, message: String) -> Self {
        let mut refusal = TranslationRefusal::new(
            TranslationDirection::PostgreSqlToSqlite,
            RefusalCategory::UnrepresentableSemantics,
            detail,
        );
        refusal.denial = Some(message);
        refusal.into()
    }

    /// The message PostgreSQL denies the role with, for an
    /// [`Error::forward_denial`].
    pub(crate) fn denial(&self) -> Option<&str> {
        match self {
            Self::TranslationRefusal(refusal) => refusal.denial.as_deref(),
            _ => None,
        }
    }

    pub(crate) fn reverse_refusal(detail: impl Into<String>) -> Self {
        TranslationRefusal::new(
            TranslationDirection::SqliteToPostgreSql,
            RefusalCategory::UnrepresentableSemantics,
            detail,
        )
        .into()
    }

    /// The refusal of an assignment to `qualifier.name`, a field of `NEW`,
    /// in a body the emulation by `UPDATE` cannot run, naming the trigger
    /// function and what keeps its body from that shape when `reason` knows it.
    pub(crate) fn new_assignment_refusal(
        qualifier: &str,
        name: &str,
        reason: Option<&(String, sql_traits::structs::MaintenanceRefusal)>,
    ) -> Self {
        let mut detail = format!(
            "assigning to `{qualifier}.{name}` has no SQLite equivalent here, since a SQLite \
             trigger cannot change the row it fired for. It is emulated with an UPDATE over the \
             written row, which needs the whole trigger function body to be assignments to \
             columns the table declares, alone or under IF, ELSIF and ELSE, closed by RETURN NEW."
        );
        if let Some((function, reason)) = reason {
            use core::fmt::Write as _;
            let _ = write!(detail, " In the body of `{function}`, {reason}.");
        }
        Self::forward_refusal(detail)
    }
}

/// Boxes on the way in, so `?` still converts a schema error in one hop.
impl From<sql_traits::errors::Error> for Error {
    fn from(error: sql_traits::errors::Error) -> Self {
        Self::SchemaError(Box::new(error))
    }
}
