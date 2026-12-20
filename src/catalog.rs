//! The catalogs a batch translates over.

use sql_traits::{
    structs::{AccessResolution, ParseOptions, ParserDB, ParserDBIngestor},
    traits::DatabaseLike,
};
use sqlparser::{
    ast::{CreateIndex, Ident, Statement},
    dialect::PostgreSqlDialect,
};

use crate::errors::Error;
#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// A catalog a batch translates over, which applies the batch's statements
/// one at a time to read the schema each of them sees.
pub trait Catalog: DatabaseLike + Clone + sealed::Ingests {}

impl Catalog for ParserDB {}

pub(crate) mod sealed {
    use super::{CreateIndex, Error, Ident, Statement};

    /// A catalog that resumes applying statements from the state it holds.
    pub trait Ingests: Sized {
        /// What applies statements to the catalog.
        type Ingestor: Ingestion<Catalog = Self>;

        /// Resumes applying statements to this catalog.
        fn into_ingestor(self) -> Self::Ingestor;

        /// Applies statements to an empty catalog with external grants
        /// allowed, run as `session_role` when one is named, which then owns
        /// what they create, in a session starting in `time_zone` when one is
        /// named and in the server's otherwise.
        fn fresh_ingestor(
            session_role: Option<&str>,
            time_zone: Option<&str>,
        ) -> Result<Self::Ingestor, Error>;
    }

    /// The state of a catalog statements are applied to one at a time.
    pub trait Ingestion: Sized {
        /// The catalog each state reads as.
        type Catalog;

        /// The state after `statement` runs.
        fn apply_statement(self, statement: Statement) -> Result<Self, Error>;

        /// The catalog this state reads as.
        fn snapshot(&self) -> Self::Catalog;

        /// The catalog this state finishes as, rolling back a transaction
        /// left open.
        fn finish(self) -> Self::Catalog;

        /// Whether finishing rolls back a transaction left open.
        fn rolls_back_on_finish(&self) -> bool;

        /// The name an index `create_index` creates is stored under.
        fn create_index_name(&self, create_index: &CreateIndex) -> Result<Option<Ident>, Error>;
    }
}

impl sealed::Ingests for ParserDB {
    type Ingestor = ParserDBIngestor;

    fn into_ingestor(self) -> ParserDBIngestor {
        ParserDB::into_ingestor(self)
    }

    fn fresh_ingestor(
        session_role: Option<&str>,
        time_zone: Option<&str>,
    ) -> Result<ParserDBIngestor, Error> {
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
}

impl sealed::Ingestion for ParserDBIngestor {
    type Catalog = ParserDB;

    fn apply_statement(self, statement: Statement) -> Result<Self, Error> {
        Ok(ParserDBIngestor::apply_statement(self, statement)?)
    }

    fn snapshot(&self) -> ParserDB {
        ParserDBIngestor::snapshot(self)
    }

    fn finish(self) -> ParserDB {
        ParserDBIngestor::finish(self)
    }

    fn rolls_back_on_finish(&self) -> bool {
        ParserDBIngestor::rolls_back_on_finish(self)
    }

    fn create_index_name(&self, create_index: &CreateIndex) -> Result<Option<Ident>, Error> {
        Ok(ParserDBIngestor::create_index_name(self, create_index)?)
    }
}
