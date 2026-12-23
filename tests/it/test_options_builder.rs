//! Tests for `Pg2SqliteOptions` builder methods in `src/options.rs` and
//! `src/traits/translation_options.rs`.
//!
//! Covers:
//! - Default values
//! - Chained builder with all `with_*` methods
//! - `find_session_variable` -> finds correct mapping
//! - `find_session_variable` -> returns None for unknown settings

use pg2sqlite::prelude::{Pg2SqliteOptions, SessionVariableMapping};

/// The paired SQLite function, which is what most of these tests assert.
fn paired_function<'a>(options: &'a Pg2SqliteOptions, setting: &str) -> Option<&'a str> {
    options.find_session_variable(setting).map(|mapping| mapping.sqlite_function.as_str())
}

#[test]
fn find_session_variable_returns_none_for_unknown() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.user_id", "get_app_user"));

    let result = paired_function(&options, "app.unknown");
    assert_eq!(result, None);
}

#[test]
fn multiple_session_variables() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.tenant_id", "get_tenant"))
        .with_session_variable(SessionVariableMapping::new("app.department", "get_department"))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "get_user"));

    assert_eq!(options.get_session_variables().len(), 3);

    assert_eq!(paired_function(&options, "app.tenant_id"), Some("get_tenant"));
    assert_eq!(paired_function(&options, "app.department"), Some("get_department"));
    assert_eq!(paired_function(&options, "app.user_id"), Some("get_user"));
}

#[test]
fn duplicate_session_variable_mapping_last_wins() {
    let options = Pg2SqliteOptions::default()
        .with_session_variable(SessionVariableMapping::new("app.user_id", "old_user_func"))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "new_user_func"));

    assert_eq!(
        paired_function(&options, "app.user_id"),
        Some("new_user_func"),
        "latest mapping should override previous mapping for the same setting"
    );
}
