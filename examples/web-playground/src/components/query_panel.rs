//! Query tab: run a query against the populated in-memory SQLite.
//! PG inputs go through `pg2sqlite::Pg2Sqlite::translate` first. SQLite inputs
//! are passed verbatim.

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::fa_solid_icons::{FaPlay, FaTriangleExclamation},
};

use crate::{
    components::{
        editor::{SqlEditor, SqlViewer},
        map::{Map, extract_lonlat},
        output_pane::{EmptyOutput, format_ms},
        results_table::ResultsTable,
        sample_chip::SampleQueryChip,
    },
    runner::{self, QueryOutcome},
    samples::find_sample_by_sql,
    state::{AppState, QueryDialect, QueryDisplay},
    translator,
};

#[component]
pub fn QueryPanel() -> Element {
    let state: AppState = use_context();

    if state.sqlite_output.read().is_none() {
        return rsx! { EmptyOutput {} };
    }
    // A query needs the translated schema applied, or its tables do not exist.
    if !*state.apply_ok.read() {
        return rsx! {
            p { class: "output-empty",
                "The in-page SQLite refused the translation, so there is no database to query. The SQLite tab shows why."
            }
        };
    }

    let query = state.query_input.read().clone();
    let run_disabled = query.trim().is_empty();
    let display = state.query_result.read().clone();

    rsx! {
        div { class: "tab-body", role: "tabpanel",
            div { class: "tab-toolbar",
                SampleQueriesStrip {}
                DialectToggle {}
            }
            SqlEditor {
                value: query,
                aria_label: "Query SQL".to_string(),
                oninput: move |v| state.query_input.clone().set(v),
            }
            div { class: "tab-actions",
                button {
                    r#type: "button",
                    class: "pill run",
                    disabled: run_disabled,
                    onclick: move |_| run_query(state),
                    Icon { width: 12, height: 12, icon: FaPlay }
                    "Run"
                }
            }
            if let Some(display) = display {
                QueryDisplayCard { display: display }
            }
        }
    }
}

#[component]
fn DialectToggle() -> Element {
    let state: AppState = use_context();
    let mut query_dialect = state.query_dialect;
    let current = query_dialect();

    rsx! {
        div { class: "segmented", role: "group", aria_label: "Query dialect",
            for (label, dialect) in [("PostgreSQL", QueryDialect::Postgres), ("SQLite", QueryDialect::Sqlite)] {
                button {
                    r#type: "button",
                    class: if current == dialect { "seg-option active" } else { "seg-option" },
                    title: "Write the query in {label}",
                    "aria-pressed": (current == dialect).to_string(),
                    onclick: move |_| query_dialect.set(dialect),
                    "{label}"
                }
            }
        }
    }
}

#[component]
fn QueryDisplayCard(display: QueryDisplay) -> Element {
    let state: AppState = use_context();
    let dialect = *state.query_dialect.read();
    let show_rewrite = dialect == QueryDialect::Postgres
        && state.query_input.read().as_str() != display.effective_sql;

    rsx! {
        div { class: "query-display",
            if show_rewrite {
                div { class: "query-rewrite",
                    span { class: "query-rewrite-label", "Translated as:" }
                    div { class: "query-rewrite-viewer",
                        SqlViewer {
                            value: display.effective_sql.clone(),
                            aria_label: "Translated SQLite SQL".to_string(),
                        }
                    }
                }
            }
            match display.outcome {
                QueryOutcome::Rows { result, elapsed_ms } => {
                    // Only plot when the result actually exposes lon / lat
                    // columns, otherwise the map would show arbitrary
                    // numeric pairs.
                    let points = extract_lonlat(&result.columns, &result.rows);
                    rsx! {
                        p { class: "query-stats",
                            "Returned {result.rows.len()} row"
                            if result.rows.len() != 1 { "s" }
                            " in {format_ms(elapsed_ms)} ms."
                        }
                        ResultsTable { result: result }
                        if !points.is_empty() {
                            Map { points: points }
                        }
                    }
                },
                QueryOutcome::Affected { rows, elapsed_ms } => rsx! {
                    p { class: "query-stats",
                        "Affected {rows} row"
                        if rows != 1 { "s" }
                        " in {format_ms(elapsed_ms)} ms."
                    }
                },
                QueryOutcome::Error(msg) => rsx! {
                    div { class: "query-error",
                        div { class: "query-error-header",
                            Icon { width: 14, height: 14, icon: FaTriangleExclamation, class: "btn-icon".to_string() }
                            span { class: "query-error-badge", "SQLite runtime" }
                        }
                        pre { class: "query-error-message", "{msg}" }
                    }
                },
            }
        }
    }
}

#[component]
fn SampleQueriesStrip() -> Element {
    let state: AppState = use_context();
    let Some(sample) = find_sample_by_sql(&state.pg_input.read()) else {
        return rsx! {};
    };
    if sample.queries.is_empty() {
        return rsx! {};
    }

    rsx! {
        div { class: "pills", role: "group", aria_label: "Sample queries",
            for query in sample.queries.iter() {
                SampleQueryChip {
                    label: query.label,
                    sql: query.sql,
                    kind: query.kind,
                    on_click: move |_| {
                        state.query_dialect.clone().set(query.dialect);
                        state.query_input.clone().set(query.sql.to_string());
                        run_query(state);
                    },
                }
            }
        }
    }
}

fn run_query(state: AppState) {
    let raw_query = state.query_input.read().clone();
    let dialect = *state.query_dialect.read();

    let effective_sql = match dialect {
        QueryDialect::Sqlite => raw_query.clone(),
        QueryDialect::Postgres => {
            let options = state.options.read().to_options();
            let pg_schema = state.pg_input.read().clone();
            match translator::translate_query(&raw_query, &pg_schema, &options) {
                Ok(sql) => sql,
                Err(err) => {
                    state.query_result.clone().set(Some(QueryDisplay {
                        effective_sql: raw_query.clone(),
                        outcome: QueryOutcome::Error(format!(
                            "Translation failed ({}): {}",
                            err.category.label(),
                            err.message
                        )),
                    }));
                    return;
                }
            }
        }
    };

    let outcome = runner::run(&effective_sql);
    state.query_result.clone().set(Some(QueryDisplay { effective_sql, outcome }));
}
