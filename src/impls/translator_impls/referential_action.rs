//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `ReferentialAction` type.

use sqlparser::ast::ReferentialAction;

impl crate::traits::translator::TranslatorWithContext for ReferentialAction {
    type SQLiteEntry = ReferentialAction;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        _schema: &DB,
        _options: &crate::options::TranslationContext<'_, DB>,
        _emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        match self {
            ReferentialAction::NoAction => Ok(ReferentialAction::NoAction),
            ReferentialAction::Restrict => Ok(ReferentialAction::Restrict),
            ReferentialAction::SetNull => Ok(ReferentialAction::SetNull),
            ReferentialAction::SetDefault => Ok(ReferentialAction::SetDefault),
            ReferentialAction::Cascade => Ok(ReferentialAction::Cascade),
        }
    }
}
