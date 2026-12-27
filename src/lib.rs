#![doc = include_str!("../README.md")]
#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

/// The `alloc` items the std prelude brings into scope, which every module
/// glob-imports when it builds without std.
#[cfg(not(feature = "std"))]
mod no_std {
    pub(crate) mod prelude {
        pub(crate) use alloc::{
            borrow::ToOwned,
            boxed::Box,
            format,
            string::{String, ToString},
            vec,
            vec::Vec,
        };
    }
}

pub mod catalog;
pub mod errors;
pub(crate) mod history;
pub(crate) mod impls;
pub mod initialization;
pub mod manifest;
pub mod options;
#[cfg(feature = "parity")]
pub mod parity;
pub mod pg2sqlite;
#[cfg(feature = "postgres")]
pub mod postgres;
#[cfg(feature = "diesel")]
pub mod programs;
pub mod reversed;
pub mod script;
pub mod sqlstate;
pub mod traits;
pub mod warnings;
pub(crate) mod write_guard;

/// Prelude module for the library.
pub mod prelude {
    pub use pg2sqlite_runtime::write_guard::{GuardRefusal, guard_refusal};

    pub use crate::{
        errors::{Error, RefusalCategory, SqlParseError, TranslationDirection, TranslationRefusal},
        initialization::{InitializationError, InitializationPlan},
        manifest::{
            ColumnManifestEntry, ColumnStorage, HelperKind, HelperTable, Placement,
            RolePermissions, TableManifestEntry, TranslationManifest, VectorElement,
            ViewManifestEntry, WrapperKind,
        },
        options::{AttachedTables, Pg2SqliteOptions, TranslationContext},
        pg2sqlite::Pg2Sqlite,
        reversed::{ParameterType, ReversedStatement},
        script::{FreshFiles, HelperFunction, Script},
        sqlstate::{PostgresError, SqlState, postgres_error},
        traits::{
            ArrayRepresentation, CaseFoldFunctions, JsonbFunctions, RegexFunctions,
            ReverseTranslator, SessionVariableMapping, Translator, TranslatorWithContext,
            UuidRepresentation, UuidVersion,
        },
        warnings::{TranslationReport, TranslationWarning, WarningSink},
    };
}
