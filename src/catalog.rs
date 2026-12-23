//! The catalogs a batch translates over.

use sql_traits::{
    structs::{AccessResolution, ParseOptions, ParserDB, ParserDBIngestor},
    traits::DatabaseLike,
};
use sqlparser::{
    ast::{Ident, ObjectName, ObjectNamePart, Statement},
    dialect::PostgreSqlDialect,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, pg2sqlite::SourceStatement};

/// A catalog a batch translates over.
pub trait Catalog: DatabaseLike + Clone + sealed::Sealed {}

impl Catalog for ParserDB {}

#[cfg(feature = "postgres")]
impl Catalog for pg_diesel::PgDieselDatabase {}

pub(crate) mod sealed {
    use crate::{
        errors::Error, options::Pg2SqliteOptions, pg2sqlite::Pg2Sqlite, warnings::TranslationReport,
    };

    /// Keeps [`Catalog`](super::Catalog) to the catalogs of this crate.
    pub trait Sealed: Sized {
        /// The translation of `batch`, whose statements query and write the
        /// rows of this catalog.
        fn translate_batch(
            &self,
            batch: &Pg2Sqlite,
            options: &Pg2SqliteOptions,
        ) -> Result<TranslationReport, Error>;
    }

    impl Sealed for sql_traits::structs::ParserDB {
        fn translate_batch(
            &self,
            batch: &Pg2Sqlite,
            options: &Pg2SqliteOptions,
        ) -> Result<TranslationReport, Error> {
            batch.translate_with_report_over(options, Some(self), Pg2Sqlite::local(Some(self)))
        }
    }

    #[cfg(feature = "postgres")]
    impl Sealed for pg_diesel::PgDieselDatabase {
        fn translate_batch(
            &self,
            batch: &Pg2Sqlite,
            options: &Pg2SqliteOptions,
        ) -> Result<TranslationReport, Error> {
            batch.translate_with_report_over(options, Some(self), |_| {
                Ok(crate::postgres::HeldCatalog(self))
            })
        }
    }
}

/// The state of a catalog the batch's statements are applied to one at a
/// time.
pub(crate) trait Ingestion: Sized {
    /// The catalog each state reads as.
    type Catalog: Catalog;

    /// Whether applying `statement` changes the state.
    fn applies(statement: &Statement) -> bool;

    /// The state after `statement` runs, with the name an unnamed
    /// `CREATE INDEX` gave its index.
    fn apply(self, statement: SourceStatement<'_>) -> Result<(Self, Option<Ident>), Error>;

    /// The catalog this state reads as.
    fn snapshot(&mut self) -> Result<Self::Catalog, Error>;

    /// The catalog after rolling back a transaction left open, `None` when
    /// none is and the last snapshot still holds.
    fn finish(self) -> Result<Option<Self::Catalog>, Error>;
}

/// Applies statements to `schema` when one is given, resuming the session
/// that built it, and otherwise to an empty catalog with external grants
/// allowed, run as `session_role` when one is named, which then owns what
/// they create, in a session starting in `time_zone` when one is named.
pub(crate) fn local_ingestor(
    schema: Option<&ParserDB>,
    session_role: Option<&str>,
    time_zone: Option<&str>,
) -> Result<ParserDBIngestor, Error> {
    if let Some(schema) = schema {
        return Ok(schema.clone().into_ingestor());
    }
    let options = ParseOptions::default().with_access_resolution(AccessResolution::OpenWorld);
    let options = match session_role {
        Some(role) => options.with_session_role(role),
        None => options,
    };
    let options = match time_zone {
        Some(zone) => options.with_session_time_zone(zone)?,
        None => options,
    };
    Ok(options.ingestor(&PostgreSqlDialect {}, "translation_db".to_owned()))
}

impl Ingestion for ParserDBIngestor {
    type Catalog = ParserDB;

    fn applies(statement: &Statement) -> bool {
        !crate::pg2sqlite::Pg2Sqlite::schema_statement_is_ignored(statement)
    }

    fn apply(self, statement: SourceStatement<'_>) -> Result<(Self, Option<Ident>), Error> {
        let statement = statement.statement();
        // PostgreSQL names an unnamed index against the catalog as it stands.
        if let Statement::CreateIndex(create_index) = statement
            && create_index.name.is_none()
            && let Some(name) = self.create_index_name(create_index)?
        {
            let mut named = create_index.clone();
            named.name = Some(ObjectName(vec![ObjectNamePart::Identifier(name.clone())]));
            return Ok((self.apply_statement(Statement::CreateIndex(named))?, Some(name)));
        }
        Ok((self.apply_statement(statement.clone())?, None))
    }

    fn snapshot(&mut self) -> Result<ParserDB, Error> {
        Ok(ParserDBIngestor::snapshot(self))
    }

    fn finish(self) -> Result<Option<ParserDB>, Error> {
        Ok(self.rolls_back_on_finish().then(|| ParserDBIngestor::finish(self)))
    }
}
