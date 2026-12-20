//! Submodule providing a trait to translate between a `PostgreSQL` entry and a
//! `SQLite` entry.

use crate::{
    options::{Pg2SqliteOptions, TranslationContext},
    warnings::WarningSink,
};

/// Translates a PostgreSQL entry to its SQLite equivalent.
pub trait Translator {
    /// Translation options type.
    type Options;
    /// Produced SQLite entry type.
    type SQLiteEntry;

    /// Translates a PostgreSQL entry to its SQLite equivalent.
    ///
    /// # Errors
    ///
    /// Returns an error if the translation fails.
    fn translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &Self::Options,
    ) -> Result<Self::SQLiteEntry, crate::errors::Error>;
}

/// Translates a PostgreSQL entry with an explicit translation context, which
/// carries the per-statement settings and the sink lossy steps are reported
/// to.
///
/// Implementing this is how a type becomes a [`Translator`]: the blanket impl
/// below supplies [`Translator::translate`] by opening a context over the
/// options and discarding the warnings. There is no second way to get one,
/// which is the point, since the macro this replaced had to be invoked once
/// per type and a forgotten invocation still compiled.
pub trait TranslatorWithContext {
    /// Produced SQLite entry type.
    type SQLiteEntry;

    /// Translates a PostgreSQL entry, reporting lossy steps through `emit`.
    ///
    /// # Errors
    ///
    /// Returns an error if the translation fails.
    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        context: &TranslationContext<'_, DB>,
        emit: WarningSink<'_>,
    ) -> Result<Self::SQLiteEntry, crate::errors::Error>;
}

impl<T: TranslatorWithContext> Translator for T {
    type Options = Pg2SqliteOptions;
    type SQLiteEntry = <T as TranslatorWithContext>::SQLiteEntry;

    fn translate<DB: sql_traits::traits::DatabaseLike>(
        &self,
        schema: &DB,
        options: &Self::Options,
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        crate::impls::stack_headroom::on_deep_stack(|| {
            let context = TranslationContext::new(options);
            <Self as TranslatorWithContext>::translate_with_warnings(
                self,
                schema,
                &context,
                &mut |_| {},
            )
        })
    }
}
