//! The Diagrams tab, and the pair of drawings it shares with the strategies
//! page.

use dioxus::prelude::*;

use crate::{
    components::{
        brand::{PostgresLogo, SqliteLogo},
        input_pane::ErrorCard,
        output_pane::EmptyOutput,
    },
    diagram::{self, Pair, Picture},
    state::AppState,
};

#[component]
pub fn DiagramsPanel() -> Element {
    let state: AppState = use_context();
    let pair = use_memo(move || {
        state.diagram_sources.read().as_ref().map(|sources| sources.draw("diagram"))
    });
    if let Some(Err(error)) = state.manifest.read().as_ref() {
        return rsx! { ErrorCard { error: error.clone() } };
    }
    if state.apply_error.read().is_some() {
        return rsx! {
            p { class: "output-empty",
                "The in-page SQLite refused the translation, so it holds no schema to draw. The SQLite tab shows why."
            }
        };
    }
    let Some(pair) = pair() else {
        return rsx! { EmptyOutput {} };
    };
    rsx! {
        div { class: "tab-body diagrams", role: "tabpanel", DiagramPair { pair } }
    }
}

/// The PostgreSQL schema beside the SQLite schema, with the key to the tints
/// when the SQLite side carries one.
#[component]
pub fn DiagramPair(pair: Pair) -> Element {
    use_hook(diagram::serve_font);
    rsx! {
        div { class: "diagram-pair",
            DiagramSide { picture: pair.postgres, sqlite: false }
            DiagramSide { picture: pair.sqlite, sqlite: true }
        }
        if pair.tinted {
            p { class: "diagram-legend",
                span { class: "swatch added" }
                "Added by the translation"
                span { class: "swatch changed" }
                "Rows stored otherwise than in PostgreSQL"
            }
        }
    }
}

#[component]
fn DiagramSide(picture: Picture, sqlite: bool) -> Element {
    rsx! {
        figure { class: "diagram-side",
            figcaption {
                if sqlite {
                    SqliteLogo {}
                    "SQLite"
                } else {
                    PostgresLogo {}
                    "PostgreSQL"
                }
            }
            match picture {
                Picture::Svg(svg) => rsx! {
                    div { class: "diagram", dangerous_inner_html: svg }
                },
                Picture::Failed(message) => rsx! {
                    p { class: "diagram-failed", role: "alert", "{message}" }
                },
            }
        }
    }
}
