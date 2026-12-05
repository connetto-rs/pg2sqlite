//! The headline example pills that seed the editor and the settings, beside a
//! link to every example on the strategies page. The active pill is derived
//! from the editor contents, so it self-clears when the user types.

use dioxus::prelude::*;
use dioxus_free_icons::{Icon, icons::fa_solid_icons::FaBookOpen};

use crate::{
    components::strategies_page::GlyphIcon,
    route,
    state::AppState,
    strategies::{self, Strategy},
};

/// The examples the pills offer, by strategy id.
const HEADLINES: [&str; 3] = ["serial", "rls", "fts5"];

#[component]
pub fn SamplePicker() -> Element {
    let state: AppState = use_context();
    let active = strategies::find_by_sql(&state.pg_input.read()).map(|example| example.id);

    rsx! {
        div { class: "pills", role: "group", aria_label: "Examples",
            for example in HEADLINES.into_iter().filter_map(strategies::find) {
                ExamplePill { example, active: active == Some(example.id) }
            }
            a {
                class: "pill",
                href: route::strategies_href(None),
                title: "Every example, with the strategy behind it",
                Icon { width: 12, height: 12, icon: FaBookOpen }
                "More examples"
            }
        }
    }
}

#[component]
fn ExamplePill(example: &'static Strategy, active: bool) -> Element {
    let state: AppState = use_context();

    rsx! {
        button {
            r#type: "button",
            class: if active { "pill active" } else { "pill" },
            aria_label: "Load the {example.title} example",
            "aria-pressed": active.to_string(),
            onclick: move |_| state.load_example(example.sql, example.preset),
            GlyphIcon { glyph: example.glyph, size: 12 }
            "{example.title}"
        }
    }
}
