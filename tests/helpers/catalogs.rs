//! Batches translated over the catalog `ParserDB` parses from their text and
//! over the catalog of a PostgreSQL 18 database the batch runs on, leased
//! from `pg_diesel`'s cluster pool. Both translations must answer alike.

use std::fmt::Debug;

use diesel::PgConnection;
use pg2sqlite::{
    postgres::{OnServer, Server},
    prelude::{Error, Pg2Sqlite, Pg2SqliteOptions, Script, TranslationManifest, TranslationReport},
};
use sqlparser::ast::{SchemaName, Statement};

use super::postgres::ServerDatabase;

/// The role `initdb` bootstraps every leased cluster with, with its
/// attributes, which `ParserDB` only knows once a batch declares it.
pub const BOOTSTRAP_ROLE: &str =
    "CREATE ROLE postgres SUPERUSER CREATEDB CREATEROLE REPLICATION BYPASSRLS LOGIN;";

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
/// cluster, its catalog read from `public` and every schema the batch creates.
///
/// # Panics
///
/// Panics as [`with_database`] does.
pub fn on_server<T>(batch: &Pg2Sqlite, translate: impl FnOnce(OnServer<'_, '_, '_>) -> T) -> T {
    let schemas = created_schemas(batch);
    with_database(|connection| translate(batch.on_server(&mut Server::new(connection, schemas))))
}

/// `public` and the schemas `batch` creates.
fn created_schemas(batch: &Pg2Sqlite) -> Vec<String> {
    let mut schemas = vec!["public".to_owned()];
    for statement in batch.source_statements() {
        if let Statement::CreateSchema { schema_name, .. } = statement.statement() {
            let name = match schema_name {
                SchemaName::Simple(name) | SchemaName::NamedAuthorization(name, _) => {
                    name.to_string()
                }
                SchemaName::UnnamedAuthorization(role) => role.value.clone(),
            };
            schemas.push(name);
        }
    }
    schemas
}

/// A batch translated over both catalogs, each translation asserting that
/// both answer alike and returning the answer.
#[derive(Debug)]
pub struct BothCatalogs {
    /// The batch `ParserDB` reads, after the bootstrap role.
    parsed: Pg2Sqlite,
    /// The batch the server runs.
    served: Pg2Sqlite,
}

impl Default for BothCatalogs {
    fn default() -> Self {
        Self {
            parsed: Pg2Sqlite::default().sql(BOOTSTRAP_ROLE).expect("the bootstrap role parses"),
            served: Pg2Sqlite::default(),
        }
    }
}

impl BothCatalogs {
    /// The batch extended by `sql`.
    ///
    /// # Errors
    ///
    /// Returns the error parsing `sql` raises.
    pub fn sql(self, sql: &str) -> Result<Self, Error> {
        Ok(Self { parsed: self.parsed.sql(sql)?, served: self.served.sql(sql)? })
    }

    /// What [`Pg2Sqlite::translate`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate(&self, options: &Pg2SqliteOptions) -> Result<Script, Error> {
        self.agree(|batch| batch.translate(options), |server| server.translate(options))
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
        self.agree(
            |batch| batch.translate_with_report(options),
            |server| server.translate_with_report(options),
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
        self.agree(
            |batch| batch.translate_with_manifest(options),
            |server| server.translate_with_manifest(options),
        )
    }

    /// What [`Pg2Sqlite::translate_with_manifest_as`] answers over both
    /// catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate_with_manifest_as<'r>(
        &self,
        options: &Pg2SqliteOptions,
        roles: impl IntoIterator<Item = &'r str> + Clone,
    ) -> Result<Vec<(TranslationReport, TranslationManifest)>, Error> {
        let parsed_roles = roles.clone();
        self.agree(
            |batch| batch.translate_with_manifest_as(options, parsed_roles),
            |server| server.translate_with_manifest_as(options, roles),
        )
    }

    /// What [`Pg2Sqlite::translate_to_sql`] answers over both catalogs.
    ///
    /// # Errors
    ///
    /// Returns the error both translations raise.
    pub fn translate_to_sql(&self, options: &Pg2SqliteOptions) -> Result<Script<String>, Error> {
        self.agree(
            |batch| batch.translate_to_sql(options),
            |server| server.translate_to_sql(options),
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
        self.agree(
            |batch| batch.translation_manifest(options),
            |server| server.translation_manifest(options),
        )
    }

    /// The answer of `parsed` over the parsed catalog, once `served` answered
    /// the same over the server's.
    fn agree<T: PartialEq + Debug>(
        &self,
        parsed: impl FnOnce(&Pg2Sqlite) -> Result<T, Error>,
        served: impl FnOnce(OnServer<'_, '_, '_>) -> Result<T, Error>,
    ) -> Result<T, Error> {
        let over_parsed = parsed(&self.parsed);
        let over_server = on_server(&self.served, served);
        match (&over_parsed, &over_server) {
            (Ok(parsed_answer), Ok(server_answer)) => {
                assert_eq!(parsed_answer, server_answer, "the catalogs translate differently");
            }
            (Err(parsed_error), Err(server_error)) => {
                assert_eq!(
                    parsed_error.to_string(),
                    server_error.to_string(),
                    "the catalogs refuse differently"
                );
            }
            _ => {
                panic!(
                    "the catalogs disagree, ParserDB {over_parsed:?}, the server {over_server:?}"
                )
            }
        }
        over_parsed
    }
}
