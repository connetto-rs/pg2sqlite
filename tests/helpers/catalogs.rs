//! Batches translated over the catalog `ParserDB` parses from their text and
//! over the catalog of a PostgreSQL 18 database the batch runs on, leased
//! from `pg_diesel`'s cluster pool. Both translations must answer alike.

use core::{fmt::Debug, ops::ControlFlow};
use std::borrow::Cow;

use diesel::{PgConnection, connection::SimpleConnection};
use pg_diesel::PgDieselDatabase;
use pg2sqlite::{
    postgres::{OnServer, Server},
    prelude::{
        Error, Pg2Sqlite, Pg2SqliteOptions, ReversedStatement, Script, TranslationManifest,
        TranslationReport, TranslationWarning,
    },
};
use sql_traits::utils::walk::walk;
use sqlparser::ast::{Ident, SchemaName, Statement, Visitor};

use super::postgres::ServerDatabase;

/// What `run` answers over a connection to an empty database of a leased
/// cluster, whose databases and roles go when the lease ends.
///
/// # Panics
///
/// Panics as [`ServerDatabase::empty`] does.
pub fn with_database<T>(run: impl FnOnce(&mut PgConnection) -> T) -> T {
    run(ServerDatabase::empty().connection())
}

/// What `translate` answers for `batch` run on an empty database of a leased
/// cluster, its catalog read from `public`, the session's `pg_temp` and every
/// schema the batch creates.
///
/// # Panics
///
/// Panics as [`with_database`] does.
pub fn on_server<T>(batch: &Pg2Sqlite, translate: impl FnOnce(OnServer<'_, '_, '_>) -> T) -> T {
    let schemas = created_schemas(batch);
    with_database(|connection| translate(batch.on_server(&mut Server::new(connection, schemas))))
}

/// What [`Pg2Sqlite::translate`] answers for `sql` over the server's catalog
/// alone, for a batch reading types or functions an extension creates.
///
/// # Errors
///
/// Returns the error parsing or translating `sql` raises.
///
/// # Panics
///
/// Panics as [`with_database`] does.
pub fn translate_on_server(sql: &str, options: &Pg2SqliteOptions) -> Result<Script, Error> {
    let batch = Pg2Sqlite::default().sql(sql)?;
    on_server(&batch, |server| server.translate(&catalog_options(options)))
}

/// `public`, the session's `pg_temp` and the schemas `batch` creates.
fn created_schemas(batch: &Pg2Sqlite) -> Vec<String> {
    let mut schemas = vec!["public".to_owned(), "pg_temp".to_owned()];
    for statement in batch.source_statements() {
        if let Statement::CreateSchema { schema_name, .. } = statement.statement() {
            let identifier = match schema_name {
                SchemaName::Simple(name) | SchemaName::NamedAuthorization(name, _) => {
                    name.0.last().and_then(|part| part.as_ident()).expect("a schema identifier")
                }
                SchemaName::UnnamedAuthorization(role) => role,
            };
            schemas.push(if identifier.quote_style.is_some() {
                identifier.value.clone()
            } else {
                identifier.value.to_lowercase()
            });
        }
    }
    schemas
}

/// The roles every cluster carries before a batch runs, declared to
/// `ParserDB` so that both catalogs hold them.
pub const CLUSTER_ROLES: &str = "CREATE ROLE postgres SUPERUSER;";

/// A batch translated over the catalog `ParserDB` parses from it and over the
/// catalog of a database it runs on, each translation asserting that both
/// answer alike and returning the answer.
#[derive(Debug, Clone, Default)]
pub struct BothCatalogs {
    /// The batch `ParserDB` translates.
    batch: Pg2Sqlite,
    /// The batch alone, which runs on the server.
    served: Pg2Sqlite,
    /// Whether `batch` opens with [`CLUSTER_ROLES`].
    cluster_roles: bool,
}

impl BothCatalogs {
    /// The batch extended by `sql`.
    ///
    /// # Errors
    ///
    /// Returns the error parsing `sql` raises.
    pub fn sql(self, sql: &str) -> Result<Self, Error> {
        Self {
            batch: self.batch.sql(sql)?,
            served: self.served.sql(sql)?,
            cluster_roles: self.cluster_roles,
        }
        .with_cluster_roles()
    }

    /// The batch extended by the file at `path`.
    ///
    /// # Errors
    ///
    /// Returns the error reading or parsing the file raises.
    pub fn file<P: AsRef<std::path::Path>>(self, path: P) -> Result<Self, Error> {
        let path = path.as_ref();
        Self {
            batch: self.batch.file(path)?,
            served: self.served.file(path)?,
            cluster_roles: self.cluster_roles,
        }
        .with_cluster_roles()
    }

    /// The batches, `ParserDB`'s opening with [`CLUSTER_ROLES`] once a
    /// statement names `postgres`.
    fn with_cluster_roles(mut self) -> Result<Self, Error> {
        struct Postgres;
        impl Visitor for Postgres {
            type Break = ();

            fn pre_visit_ident(&mut self, identifier: &Ident) -> ControlFlow<Self::Break> {
                if identifier.value == "postgres"
                    || (identifier.quote_style.is_none()
                        && identifier.value.eq_ignore_ascii_case("postgres"))
                {
                    ControlFlow::Break(())
                } else {
                    ControlFlow::Continue(())
                }
            }
        }
        if !self.cluster_roles
            && self
                .served
                .source_statements()
                .any(|statement| walk(statement.statement(), &mut Postgres).is_break())
        {
            let mut batch = Pg2Sqlite::default().sql(CLUSTER_ROLES)?;
            for statement in self.served.source_statements() {
                batch = batch.sql(statement.text())?;
            }
            self.batch = batch;
            self.cluster_roles = true;
        }
        Ok(self)
    }

    /// The batch `ParserDB` translates.
    #[must_use]
    pub fn batch(&self) -> &Pg2Sqlite {
        &self.batch
    }

    /// What [`Pg2Sqlite::translate`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate(&self, options: &Pg2SqliteOptions) -> Result<Script, Error> {
        let options = catalog_options(options);
        let batch = self.configured(&options)?;
        batch.agree(|batch| batch.translate(&options), |server| server.translate(&options))
    }

    /// What [`Pg2Sqlite::translate_with_report`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate_with_report(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<TranslationReport, Error> {
        let options = catalog_options(options);
        let batch = self.configured(&options)?;
        batch.agree(
            |source| {
                source
                    .translate_with_report(&options)
                    .map(|report| batch.without_cluster_roles(report))
            },
            |server| server.translate_with_report(&options),
        )
    }

    /// What [`Pg2Sqlite::translate_with_manifest`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate_with_manifest(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<(TranslationReport, TranslationManifest), Error> {
        let options = catalog_options(options);
        let batch = self.configured(&options)?;
        batch.agree(
            |source| {
                source
                    .translate_with_manifest(&options)
                    .map(|(report, manifest)| (batch.without_cluster_roles(report), manifest))
            },
            |server| server.translate_with_manifest(&options),
        )
    }

    /// What [`Pg2Sqlite::translate_to_sql`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate_to_sql(&self, options: &Pg2SqliteOptions) -> Result<Script<String>, Error> {
        let options = catalog_options(options);
        let batch = self.configured(&options)?;
        batch.agree(
            |batch| batch.translate_to_sql(&options),
            |server| server.translate_to_sql(&options),
        )
    }

    /// What [`Pg2Sqlite::translation_manifest`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translation_manifest(
        &self,
        options: &Pg2SqliteOptions,
    ) -> Result<TranslationManifest, Error> {
        let options = catalog_options(options);
        let batch = self.configured(&options)?;
        batch.agree(
            |batch| batch.translation_manifest(&options),
            |server| server.translation_manifest(&options),
        )
    }

    /// What [`Pg2Sqlite::reverse_sql`] answers for `sqlite_sql` over the
    /// catalog `ParserDB` builds and over the catalog of a database the batch
    /// ran on.
    ///
    /// # Errors
    ///
    /// Returns the error both reverse translations raise.
    ///
    /// # Panics
    ///
    /// Panics when the server refuses the batch, or the catalogs answer
    /// differently.
    pub fn reverse_sql(
        &self,
        sqlite_sql: &str,
        options: &Pg2SqliteOptions,
    ) -> Result<Vec<ReversedStatement>, Error> {
        let over_parsed = self
            .batch
            .build_schema()
            .and_then(|schema| self.batch.reverse_sql(sqlite_sql, &schema, options));
        agreed(over_parsed, &self.served.reverse_sql(sqlite_sql, &self.served_catalog(), options))
    }

    /// What [`Pg2Sqlite::reverse_translate`] answers for `sqlite_statement`
    /// over the catalog `ParserDB` builds and over the catalog of a database
    /// the batch ran on.
    ///
    /// # Errors
    ///
    /// Returns the error both reverse translations raise.
    ///
    /// # Panics
    ///
    /// Panics when the server refuses the batch, or the catalogs answer
    /// differently.
    pub fn reverse_translate(
        &self,
        sqlite_statement: &Statement,
        options: &Pg2SqliteOptions,
    ) -> Result<ReversedStatement, Error> {
        let over_parsed = self
            .batch
            .build_schema()
            .and_then(|schema| self.batch.reverse_translate(sqlite_statement, &schema, options));
        let over_server =
            self.served.reverse_translate(sqlite_statement, &self.served_catalog(), options);
        agreed(over_parsed, &over_server)
    }

    /// The catalog of an empty database once the batch ran on it, read from
    /// `public` and every schema the batch creates.
    ///
    /// # Panics
    ///
    /// Panics when the server refuses the batch.
    fn served_catalog(&self) -> PgDieselDatabase {
        let mut database = ServerDatabase::empty();
        let batch = self
            .served
            .source_statements()
            .map(|statement| statement.text())
            .collect::<Vec<_>>()
            .join(";\n");
        database
            .connection()
            .batch_execute(&batch)
            .unwrap_or_else(|error| panic!("the server refuses the batch, {error}"));
        database.catalog(created_schemas(&self.served))
    }

    /// The batches, `ParserDB`'s opening with [`CLUSTER_ROLES`] when `options`
    /// name a role.
    fn configured(&self, options: &Pg2SqliteOptions) -> Result<Cow<'_, Self>, Error> {
        if self.cluster_roles
            || (options.get_deployment().is_none() && options.get_schema_owner_role().is_none())
        {
            return Ok(Cow::Borrowed(self));
        }
        let mut batch = Pg2Sqlite::default().sql(CLUSTER_ROLES)?;
        for statement in self.served.source_statements() {
            batch = batch.sql(statement.text())?;
        }
        Ok(Cow::Owned(Self { batch, served: self.served.clone(), cluster_roles: true }))
    }

    /// `report` without the warning [`CLUSTER_ROLES`] raises, when `batch`
    /// carries them.
    fn without_cluster_roles(&self, report: TranslationReport) -> TranslationReport {
        if self.cluster_roles { without_cluster_roles(report) } else { report }
    }

    /// The answer of `parsed` over the parsed catalog, once `served` answered
    /// the same over the server's.
    fn agree<T: PartialEq + Debug>(
        &self,
        parsed: impl FnOnce(&Pg2Sqlite) -> Result<T, Error>,
        served: impl FnOnce(OnServer<'_, '_, '_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        agreed(parsed(&self.batch), &on_server(&self.served, served))
    }
}

/// `options` running the batch as `postgres`, the superuser the server batch
/// connects as.
fn catalog_options(options: &Pg2SqliteOptions) -> Cow<'_, Pg2SqliteOptions> {
    if options.get_schema_owner_role().is_none() && options.get_deployment().is_some() {
        Cow::Owned(options.clone().with_schema_owner_role("postgres"))
    } else {
        Cow::Borrowed(options)
    }
}

/// `report` without the warning [`CLUSTER_ROLES`] raises, which only the
/// `ParserDB` batch carries.
///
/// # Panics
///
/// Panics when the report does not open with that warning.
fn without_cluster_roles(mut report: TranslationReport) -> TranslationReport {
    let first = report.warnings.remove(0);
    assert!(
        matches!(&first, TranslationWarning::LossyDrop { construct, .. } if construct == "CREATE ROLE"),
        "the cluster roles raise a lossy drop first, not {first:?}"
    );
    report
}

/// `over_parsed`, once `over_server` answered the same.
///
/// # Panics
///
/// Panics when one answer is an error and the other is not, or the answers
/// or the error messages differ.
fn agreed<T: PartialEq + Debug>(
    over_parsed: Result<T, Error>,
    over_server: &Result<T, Error>,
) -> Result<T, Error> {
    match (&over_parsed, over_server) {
        (Ok(parsed_answer), Ok(server_answer)) => {
            assert!(
                parsed_answer == server_answer,
                "the catalogs translate differently, {}",
                first_difference(&format!("{parsed_answer:#?}"), &format!("{server_answer:#?}"))
            );
        }
        (Err(parsed_error), Err(server_error)) => {
            assert_eq!(
                parsed_error.to_string(),
                server_error.to_string(),
                "the catalogs refuse differently"
            );
        }
        _ => panic!("the catalogs disagree, ParserDB {over_parsed:?}, the server {over_server:?}"),
    }
    over_parsed
}

/// The lines around the first line `parsed` and `served` differ on, source
/// spans and attached tokens left out since answer equality ignores them.
fn first_difference(parsed: &str, served: &str) -> String {
    /// The lines of `text` that print no source span and no attached token.
    fn without_spans(text: &str) -> Vec<&str> {
        /// The number of leading spaces of `line`.
        fn indentation(line: &str) -> usize {
            line.len() - line.trim_start().len()
        }
        let mut token_indentation = None;
        text.lines()
            .filter(|line| {
                if let Some(opening) = token_indentation {
                    if indentation(line) == opening && line.trim_start().starts_with('}') {
                        token_indentation = None;
                    }
                    return false;
                }
                if line.ends_with("TokenWithSpan {") {
                    token_indentation = Some(indentation(line));
                    return false;
                }
                !line.contains("Span(Location")
            })
            .collect()
    }
    let parsed_lines = without_spans(parsed);
    let served_lines = without_spans(served);
    let first = parsed_lines
        .iter()
        .zip(&served_lines)
        .position(|(parsed_line, served_line)| parsed_line != served_line)
        .unwrap_or_else(|| parsed_lines.len().min(served_lines.len()));
    let window =
        |lines: &[&str]| lines[first.saturating_sub(12)..(first + 4).min(lines.len())].join("\n");
    format!(
        "from span-free line {first}\nParserDB:\n{}\nthe server:\n{}",
        window(&parsed_lines),
        window(&served_lines)
    )
}
