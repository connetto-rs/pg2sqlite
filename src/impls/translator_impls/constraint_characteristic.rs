//! Implementation of the [`Translator`](crate::traits::Translator) trait for
//! the `ConstraintCharacteristics` type.

use sqlparser::ast::ConstraintCharacteristics;

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;

/// Translates the characteristics of a FOREIGN KEY constraint.
///
/// SQLite honours deferred foreign keys, so `DEFERRABLE` and `INITIALLY` pass
/// through. It has no `ENFORCED` clause, and it carries deferrability nowhere
/// but a foreign key clause, so the `PRIMARY KEY` and `UNIQUE` call sites
/// refuse before reaching here, through `unsupported_key_characteristics`.
impl crate::traits::translator::TranslatorWithContext for ConstraintCharacteristics {
    type SQLiteEntry = ConstraintCharacteristics;

    fn translate_with_warnings<DB: sql_traits::traits::DatabaseLike>(
        &self,
        _schema: &DB,
        _options: &crate::options::TranslationContext<'_, DB>,
        _emit: &mut dyn FnMut(crate::warnings::TranslationWarning),
    ) -> Result<Self::SQLiteEntry, crate::errors::Error> {
        if self.enforced.is_some() {
            return Err(crate::errors::Error::forward_refusal(format!(
                "{self} cannot be translated. ENFORCED is a MySQL clause that PostgreSQL 17 does \
                 not accept, answering `syntax error at or near \"ENFORCED\"`, so input carrying \
                 it is not the PostgreSQL this crate translates. SQLite has no such clause \
                 either, and enforces every constraint it accepts."
            )));
        }

        Ok(ConstraintCharacteristics {
            // PostgreSQL reads a bare INITIALLY as DEFERRABLE, verified as
            // `condeferrable=true` in `pg_constraint`, while SQLite answers
            // `near "INITIALLY": syntax error` without the keyword.
            deferrable: self.deferrable.or(self.initially.map(|_| true)),
            initially: self.initially,
            enforced: None,
        })
    }
}

/// Refuses enforcement clauses or unrepresentable deferral on a key.
pub(crate) fn unsupported_key_characteristics(
    constraint: &str,
    characteristics: ConstraintCharacteristics,
    inline_column: bool,
) -> crate::errors::Error {
    if let Some(enforced) = characteristics.enforced {
        let clause = if enforced { "ENFORCED" } else { "NOT ENFORCED" };
        return crate::errors::Error::Postgres {
            sqlstate: if inline_column {
                sqlstate::pg::SYNTAX_ERROR
            } else {
                sqlstate::pg::FEATURE_NOT_SUPPORTED
            },
            message: if inline_column {
                format!("misplaced {clause} clause")
            } else {
                format!("{constraint} constraints cannot be marked {clause}")
            },
        };
    }
    crate::errors::Error::forward_refusal(format!(
        "{characteristics} on a {constraint} constraint cannot be translated. PostgreSQL checks \
         such a constraint at the commit, and SQLite carries DEFERRABLE and INITIALLY only on a \
         foreign key clause, so the replica would check it at the statement instead: a \
         transaction that holds a duplicate in the middle of its work is accepted by the server \
         and would be refused here. Drop the deferral only if every statement inside a \
         transaction can satisfy the constraint on its own, or move the work the deferral covers \
         into one statement."
    ))
}
