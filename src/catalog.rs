//! The catalogs a batch translates over.

use alloc::collections::BTreeMap;

use sql_traits::{
    structs::{AccessResolution, ParseOptions, ParserDB, ParserDBIngestor},
    traits::DatabaseLike,
};
use sqlparser::{
    ast::{Expr, Ident, ObjectName, ObjectNamePart, Set, Statement, Value},
    dialect::PostgreSqlDialect,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{errors::Error, history::undone::Step, pg2sqlite::SourceStatement};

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

    /// The catalog this state reads as once `steps` run on it, the state
    /// itself staying as it is.
    fn replayed(&mut self, steps: &[Step<'_>]) -> Result<Self::Catalog, Error>;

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

/// The search path of `schema`, each schema with whether it is quoted.
fn search_path(schema: &ParserDB) -> Vec<(String, bool)> {
    schema.search_path().map(|(name, quoted)| (name.to_owned(), quoted)).collect()
}

/// `SET search_path` to `path`, each schema with whether it is quoted.
fn set_search_path(path: &[(String, bool)]) -> Statement {
    let mut values: Vec<Expr> = path
        .iter()
        .map(|(schema, quoted)| {
            Expr::Identifier(if *quoted {
                Ident::with_quote('"', schema)
            } else {
                Ident::new(schema)
            })
        })
        .collect();
    if values.is_empty() {
        values.push(Expr::Value(Value::SingleQuotedString(String::new()).into()));
    }
    Statement::Set(Set::SingleAssignment {
        scope: None,
        hivevar: false,
        variable: ObjectName(vec![ObjectNamePart::Identifier(Ident::new("search_path"))]),
        values,
    })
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

    fn replayed(&mut self, steps: &[Step<'_>]) -> Result<ParserDB, Error> {
        let mut schema = ParserDBIngestor::snapshot(self);
        let mut paths = BTreeMap::new();
        for step in steps {
            let statement = match step {
                Step::Run(replayed) if Self::applies(replayed.statement()) => {
                    replayed.statement().clone()
                }
                Step::Run(_) => continue,
                Step::KeepPath(slot) => {
                    paths.insert(*slot, search_path(&schema));
                    continue;
                }
                Step::RestorePath(slot) => {
                    match paths.get(slot) {
                        Some(path) if *path != search_path(&schema) => set_search_path(path),
                        _ => continue,
                    }
                }
            };
            // Applying takes the ingestor even when it refuses.
            if let Ok(applied) = schema.clone().into_ingestor().apply_statement(statement) {
                schema = ParserDBIngestor::snapshot(&applied);
            }
        }
        Ok(schema)
    }

    fn finish(self) -> Result<Option<ParserDB>, Error> {
        Ok(self.rolls_back_on_finish().then(|| ParserDBIngestor::finish(self)))
    }
}
