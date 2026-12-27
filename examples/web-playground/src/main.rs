//! Browser WASM playground for pg2sqlite: translate, execute, and reverse
//! PostgreSQL/SQLite SQL in the browser.

mod clipboard;
mod components;
mod db;
mod diagram;
mod request;
mod route;
mod runner;
mod sample_sql;
mod samples;
mod state;
mod strategies;
mod translator;

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::{
        fa_brands_icons::FaGithub,
        fa_solid_icons::{
            FaArrowRightArrowLeft, FaBookOpen, FaChevronLeft, FaChevronRight, FaHeart, FaSliders,
        },
    },
};
use gloo_timers::future::TimeoutFuture;
use wasm_bindgen_futures::spawn_local;

use crate::{
    components::{
        brand::{PostgresLogo, SqliteLogo},
        input_pane::InputPane,
        output_pane::OutputPane,
        settings_panel::SettingsPanel,
        strategies_page::StrategiesPage,
    },
    route::Route,
    state::AppState,
};

const DEBOUNCE_MS: u32 = 700;
const REPO_URL: &str = "https://github.com/connetto-rs/pg2sqlite";
const SPONSOR_URL: &str = "https://github.com/sponsors/LucaCappelletti94";

fn main() {
    console_error_panic_hook::set_once();
    let _ = console_log::init_with_level(log::Level::Info);
    log::info!("pg2sqlite web demo booting");
    dioxus::launch(App);
}

#[component]
fn App() -> Element {
    // `use_context_provider` makes state reachable from any descendant without
    // prop-drilling.
    let state = use_context_provider(AppState::new);

    // Auto-translate: schedule a translation 700ms after the last edit, or
    // right away when `translate_now` moved (discrete edits). The snapshot
    // comparison in the spawned task discards a stale debounced run.
    let mut seen_translate_now = use_signal(|| 0u32);
    use_effect(move || {
        let input_snapshot = state.pg_input.read().clone();
        let opts_snapshot = state.options.read().clone();
        let generation = *state.translate_now.read();
        // Peek: subscribing would re-run the effect on its own write below.
        let immediate = generation != *seen_translate_now.peek();
        if immediate {
            seen_translate_now.set(generation);
        }

        spawn_local(async move {
            if !immediate {
                TimeoutFuture::new(DEBOUNCE_MS).await;
                // If the user typed more since the timer was set, a newer task
                // owns this input.
                if *state.pg_input.peek() != input_snapshot
                    || *state.options.peek() != opts_snapshot
                {
                    return;
                }
            }
            run_translate(state, &input_snapshot, &opts_snapshot);
        });
    });

    let mut settings_open = use_signal(|| false);
    let mut sql_open = use_signal(|| true);
    let route = route::use_route();

    rsx! {
        // Icons and manifest live here rather than a custom index.html so dx keeps generating the head.
        document::Link { rel: "icon", href: "/favicon.ico", sizes: "any" }
        document::Link { rel: "icon", r#type: "image/svg+xml", href: "/pg2sqlite.svg" }
        document::Link { rel: "icon", r#type: "image/png", sizes: "32x32", href: "/favicon-32.png" }
        document::Link { rel: "icon", r#type: "image/png", sizes: "16x16", href: "/favicon-16.png" }
        document::Link { rel: "apple-touch-icon", sizes: "180x180", href: "/apple-touch-icon.png" }
        document::Link { rel: "manifest", href: "/manifest.json" }
        document::Meta { name: "theme-color", content: "#336791" }
        document::Meta {
            name: "description",
            content: "Translate PostgreSQL DDL and queries into runnable SQLite, execute the result against an in-page database, and translate SQLite DML back to PostgreSQL. Entirely in the browser.",
        }
        main {
            class: "app",
            onkeydown: move |event| {
                if event.key() == Key::Escape {
                    settings_open.set(false);
                }
            },
            TopBar { settings_open, route }
            match route() {
                Route::Strategies { anchor } => rsx! {
                    StrategiesPage { anchor }
                },
                Route::Playground => rsx! {
                    if settings_open() {
                        div { class: "backdrop", onclick: move |_| settings_open.set(false) }
                    }
                    SettingsPanel { open: settings_open }
                    div { class: if sql_open() { "workspace" } else { "workspace sql-hidden" },
                        InputPane {}
                        button {
                            r#type: "button",
                            class: "divider",
                            title: if sql_open() { "Hide the PostgreSQL" } else { "Show the PostgreSQL" },
                            "aria-label": if sql_open() { "Hide the PostgreSQL" } else { "Show the PostgreSQL" },
                            "aria-expanded": sql_open().to_string(),
                            "aria-controls": "sql-pane",
                            onclick: move |_| sql_open.toggle(),
                            if sql_open() {
                                Icon { width: 10, height: 10, icon: FaChevronLeft }
                            } else {
                                Icon { width: 10, height: 10, icon: FaChevronRight }
                            }
                        }
                        OutputPane { sql_open }
                    }
                },
            }
        }
    }
}

#[component]
fn TopBar(settings_open: Signal<bool>, route: Signal<Route>) -> Element {
    let state: AppState = use_context();
    let mut settings_open = settings_open;
    // Sponsor heart pulses after a translation lands, so the ask follows the
    // tool doing something.
    let translated = state.sqlite_output.read().is_some();

    rsx! {
        header { class: "topbar",
            a { class: "brand", href: "#/", title: "Open the playground",
                PostgresLogo {}
                Icon {
                    width: 16,
                    height: 16,
                    icon: FaArrowRightArrowLeft,
                    class: "brand-arrow".to_string(),
                }
                SqliteLogo {}
                h1 { "pg2sqlite" }
            }
            p { class: "tagline",
                "Translate PostgreSQL to SQLite and execute the result in your browser."
            }
            nav { class: "topbar-actions", aria_label: "Project resources",
                a {
                    class: "icon-link",
                    href: route::STRATEGIES,
                    title: "Translation strategies",
                    "aria-label": "Translation strategies",
                    "aria-current": if matches!(route(), Route::Strategies { .. }) { "page" } else { "false" },
                    Icon { width: 15, height: 15, icon: FaBookOpen }
                }
                button {
                    hidden: matches!(route(), Route::Strategies { .. }),
                    r#type: "button",
                    class: "icon-link",
                    title: "Translation settings",
                    "aria-label": "Translation settings",
                    "aria-expanded": settings_open().to_string(),
                    "aria-controls": "settings",
                    onclick: move |_| settings_open.toggle(),
                    Icon { width: 15, height: 15, icon: FaSliders }
                }
                a {
                    class: "icon-link",
                    href: REPO_URL,
                    target: "_blank",
                    rel: "noopener noreferrer",
                    title: "pg2sqlite on GitHub. Opens in a new tab.",
                    "aria-label": "pg2sqlite on GitHub. Opens in a new tab.",
                    Icon { width: 15, height: 15, icon: FaGithub }
                }
                a {
                    class: if translated { "icon-link heartbtn heart-attention" } else { "icon-link heartbtn" },
                    href: SPONSOR_URL,
                    target: "_blank",
                    rel: "noopener noreferrer",
                    title: "Support this project. Opens in a new tab.",
                    "aria-label": "Support this project. Opens in a new tab.",
                    Icon { width: 15, height: 15, icon: FaHeart }
                }
            }
        }
    }
}

/// Clears every output signal so a fresh translation starts from a blank slate.
fn clear_results(mut state: AppState) {
    state.sqlite_output.set(None);
    state.translation_error.set(None);
    state.apply_error.set(None);
    state.apply_ok.set(false);
    state.stats.set(None);
    state.manifest.set(None);
    state.diagram_sources.set(None);
    state.query_result.set(None);
}

fn run_translate(mut state: AppState, pg_sql: &str, opts: &state::WebOptions) {
    // Empty input clears any prior output but doesn't drive an error.
    if pg_sql.trim().is_empty() {
        clear_results(state);
        return;
    }

    let options = opts.to_options();
    let now = || web_sys::window().and_then(|w| w.performance()).map_or(0.0, |p| p.now());

    match translator::translate(pg_sql, &options, now) {
        Ok(output) => {
            let session_var_funcs: Vec<String> =
                opts.session_variables.iter().map(|entry| entry.function.clone()).collect();
            let apply_result = db::reopen(
                opts.role_function(),
                &session_var_funcs,
                opts.replica_functions,
                &output.functions,
            )
            .and_then(|()| db::run_script(&output.sqlite_sql));
            if let Err(e) = &apply_result {
                log::warn!("apply to in-memory SQLite failed: {e}");
            }
            // Read before a query can change what the database holds.
            let diagram_sources = match (&apply_result, &output.manifest) {
                (Ok(()), Ok(manifest)) => {
                    Some(std::rc::Rc::new(db::with_conn(|connection| {
                        diagram::Sources::read(
                            output.postgres_schema,
                            output.statements,
                            manifest,
                            connection,
                        )
                    })))
                }
                _ => None,
            };
            state.apply_ok.set(apply_result.is_ok());
            state.apply_error.set(apply_result.err());
            state.sqlite_output.set(Some(output.sqlite_sql));
            state.translation_error.set(None);
            state.stats.set(Some(output.stats));
            state.manifest.set(Some(output.manifest));
            state.diagram_sources.set(diagram_sources);
            state.query_result.set(None);
        }
        Err(err) => {
            clear_results(state);
            state.translation_error.set(Some(err));
        }
    }
}
