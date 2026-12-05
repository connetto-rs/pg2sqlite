//! Reverse tab: translate SQLite DML back to PostgreSQL as it is typed.
//! The schema is rebuilt from the live PG editor contents on each run, not
//! carried through state.

use dioxus::prelude::*;

use crate::{
    components::{
        brand::{PostgresLogo, SqliteLogo},
        editor::{SqlEditor, SqlViewer},
        input_pane::ErrorCard,
        output_pane::EmptyOutput,
        sample_chip::SampleQueryChip,
    },
    samples::find_sample_by_sql,
    state::AppState,
    translator,
};

#[component]
pub fn ReversePanel() -> Element {
    let state: AppState = use_context();
    let outcome = use_memo(move || {
        let sqlite_input = state.reverse_input.read();
        if sqlite_input.trim().is_empty() {
            return None;
        }
        let options = state.options.read().to_options();
        Some(translator::reverse_translate(&sqlite_input, &state.pg_input.read(), &options))
    });

    // No schema to reverse against without a forward translation.
    if state.sqlite_output.read().is_none() {
        return rsx! { EmptyOutput {} };
    }

    rsx! {
        div { class: "tab-body split", role: "tabpanel",
            ReverseSampleQueriesStrip {}
            span { class: "split-title",
                SqliteLogo {}
                "SQLite"
            }
            div { class: "editor-box",
                SqlEditor {
                    value: state.reverse_input.read().clone(),
                    aria_label: "SQLite DML to translate to PostgreSQL".to_string(),
                    oninput: move |v| state.reverse_input.clone().set(v),
                }
            }
            span { class: "split-title",
                PostgresLogo {}
                "PostgreSQL"
            }
            match outcome() {
                None => rsx! {
                    p { class: "output-empty",
                        "Write SQLite DML against the translated schema, or pick a sample statement."
                    }
                },
                Some(Ok(pg_sql)) => rsx! {
                    div { class: "editor-box",
                        SqlViewer {
                            value: pg_sql,
                            aria_label: "PostgreSQL translation of the SQLite DML".to_string(),
                        }
                    }
                },
                Some(Err(error)) => rsx! { ErrorCard { error } },
            }
        }
    }
}

#[component]
fn ReverseSampleQueriesStrip() -> Element {
    let state: AppState = use_context();
    let Some(sample) = find_sample_by_sql(&state.pg_input.read()) else {
        return rsx! {};
    };
    if sample.reverse_queries.is_empty() {
        return rsx! {};
    }

    rsx! {
        div { class: "pills", role: "group", aria_label: "Sample SQLite statements",
            for query in sample.reverse_queries.iter() {
                SampleQueryChip {
                    label: query.label,
                    sql: query.sql,
                    kind: query.kind,
                    on_click: move |_| state.reverse_input.clone().set(query.sql.to_string()),
                }
            }
        }
    }
}
