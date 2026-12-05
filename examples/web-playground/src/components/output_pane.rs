//! Right-hand pane: the translation and what can be done with it, one tab each.

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::fa_solid_icons::{
        FaCheck, FaCopy, FaDiagramProject, FaRightLeft, FaTableList, FaTerminal,
        FaTriangleExclamation,
    },
};

use crate::{
    clipboard,
    components::{
        brand::SqliteLogo, diagram_panel::DiagramsPanel, editor::SqlViewer,
        manifest_panel::ManifestPanel, query_panel::QueryPanel, reverse_panel::ReversePanel,
    },
    state::{AppState, TranslationStats},
};

#[derive(Clone, Copy, PartialEq, Eq)]
enum Tab {
    Sqlite,
    Diagrams,
    Query,
    Reverse,
    Manifest,
}

impl Tab {
    const ALL: [Self; 5] =
        [Self::Sqlite, Self::Diagrams, Self::Query, Self::Reverse, Self::Manifest];

    const fn label(self) -> &'static str {
        match self {
            Self::Sqlite => "SQLite",
            Self::Diagrams => "Diagrams",
            Self::Query => "Query",
            Self::Reverse => "Reverse",
            Self::Manifest => "Manifest",
        }
    }

    const fn describe(self) -> &'static str {
        match self {
            Self::Sqlite => "the SQLite translation",
            Self::Diagrams => "the PostgreSQL and SQLite schemas drawn side by side",
            Self::Query => "queries against the in-page database",
            Self::Reverse => "the translation of SQLite back to PostgreSQL",
            Self::Manifest => "where each table's rows are stored and how",
        }
    }
}

#[component]
fn TabIcon(tab: Tab) -> Element {
    match tab {
        Tab::Sqlite => rsx! { SqliteLogo {} },
        Tab::Diagrams => rsx! { Icon { width: 13, height: 13, icon: FaDiagramProject } },
        Tab::Query => rsx! { Icon { width: 13, height: 13, icon: FaTerminal } },
        Tab::Reverse => rsx! { Icon { width: 13, height: 13, icon: FaRightLeft } },
        Tab::Manifest => rsx! { Icon { width: 13, height: 13, icon: FaTableList } },
    }
}

#[component]
pub fn OutputPane(mut sql_open: Signal<bool>) -> Element {
    let state: AppState = use_context();
    let mut active_tab = use_signal(|| Tab::Sqlite);
    let mut copied = use_signal(|| false);
    use_effect(move || {
        state.sqlite_output.read();
        copied.set(false);
    });
    let tab = active_tab();
    let can_copy =
        tab == Tab::Sqlite && state.sqlite_output.read().is_some() && clipboard::available();

    rsx! {
        section { class: "pane output", aria_label: "Translation",
            div { class: "tabbar",
                div { class: "tabs", role: "tablist", aria_label: "Output",
                    for t in Tab::ALL {
                        button {
                            r#type: "button",
                            class: "tab",
                            role: "tab",
                            title: "Show {t.describe()}",
                            "aria-selected": (t == tab).to_string(),
                            // The diagrams take the whole width, the editor
                            // returning once another tab opens.
                            onclick: move |_| {
                                if t == Tab::Diagrams {
                                    sql_open.set(false);
                                } else if active_tab() == Tab::Diagrams {
                                    sql_open.set(true);
                                }
                                active_tab.set(t);
                            },
                            TabIcon { tab: t }
                            "{t.label()}"
                        }
                    }
                }
                if can_copy {
                    button {
                        r#type: "button",
                        class: if copied() { "icon-link copied" } else { "icon-link" },
                        title: "Copy the SQLite SQL to the clipboard",
                        "aria-label": "Copy the SQLite SQL to the clipboard",
                        onclick: move |_| {
                            if let Some(sql) = &*state.sqlite_output.read() {
                                clipboard::copy(sql);
                                copied.set(true);
                            }
                        },
                        if copied() {
                            Icon { width: 14, height: 14, icon: FaCheck }
                        } else {
                            Icon { width: 14, height: 14, icon: FaCopy }
                        }
                    }
                }
            }
            match tab {
                Tab::Sqlite => rsx! { SqliteTab {} },
                Tab::Diagrams => rsx! { DiagramsPanel {} },
                Tab::Query => rsx! { QueryPanel {} },
                Tab::Reverse => rsx! { ReversePanel {} },
                Tab::Manifest => rsx! { ManifestPanel {} },
            }
        }
    }
}

#[component]
fn SqliteTab() -> Element {
    let state: AppState = use_context();
    let Some(sqlite_sql) = state.sqlite_output.read().clone() else {
        return rsx! { EmptyOutput {} };
    };
    let stats = *state.stats.read();
    let apply_error = state.apply_error.read().clone();

    rsx! {
        div { class: "editor-box", role: "tabpanel",
            SqlViewer { value: sqlite_sql, aria_label: "Translated SQLite SQL".to_string() }
        }
        if let Some(apply_error) = apply_error {
            div { class: "apply-error", role: "alert",
                span { class: "apply-error-title",
                    Icon { width: 14, height: 14, icon: FaTriangleExclamation }
                    "The in-page SQLite refused the translation"
                }
                pre { "{apply_error}" }
            }
        }
        if let Some(stats) = stats {
            StatusLine { stats }
        }
    }
}

/// What a tab shows while there is no translation to work on.
#[component]
pub fn EmptyOutput() -> Element {
    let state: AppState = use_context();
    rsx! {
        p { class: "output-empty",
            if state.translation_error.read().is_some() {
                "The PostgreSQL on the left does not translate. The error is below it."
            } else {
                "Pick a sample, or paste or upload PostgreSQL on the left."
            }
        }
    }
}

#[component]
fn StatusLine(stats: TranslationStats) -> Element {
    rsx! {
        p { class: "pane-status",
            "{stats.statement_count} statement"
            if stats.statement_count != 1 { "s" }
            " in {format_ms(stats.elapsed_ms)} ms"
        }
    }
}

pub fn format_ms(ms: f64) -> String {
    if ms < 1.0 { format!("{ms:.2}") } else { format!("{ms:.1}") }
}
