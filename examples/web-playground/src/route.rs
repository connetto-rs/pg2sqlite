//! The page the location hash selects, so a page and a card can be linked.

use dioxus::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};

/// The hash prefix of the strategies page.
pub const STRATEGIES: &str = "#/strategies";

#[derive(Clone, PartialEq)]
pub enum Route {
    Playground,
    /// The strategies page, scrolled to the group or card the anchor names.
    Strategies {
        anchor: Option<String>,
    },
}

impl Route {
    fn parse(hash: &str) -> Self {
        match hash.strip_prefix(STRATEGIES) {
            Some("" | "/") => Self::Strategies { anchor: None },
            Some(rest) => {
                rest.strip_prefix('/').map_or(Self::Playground, |anchor| {
                    Self::Strategies { anchor: Some(anchor.to_string()) }
                })
            }
            None => Self::Playground,
        }
    }
}

/// The hash a link to the strategies page, at `anchor` when given, carries.
pub fn strategies_href(anchor: Option<&str>) -> String {
    anchor.map_or_else(|| STRATEGIES.to_string(), |anchor| format!("{STRATEGIES}/{anchor}"))
}

fn current() -> Route {
    web_sys::window()
        .and_then(|window| window.location().hash().ok())
        .map_or(Route::Playground, |hash| Route::parse(&hash))
}

/// Opens the playground.
pub fn open_playground() {
    if let Some(window) = web_sys::window() {
        let _ = window.location().set_hash("/");
    }
}

/// The current route, following every hash change.
pub fn use_route() -> Signal<Route> {
    let route = use_signal(current);
    use_hook(move || {
        let mut route = route;
        let listener = Closure::<dyn FnMut()>::new(move || route.set(current()));
        if let Some(window) = web_sys::window() {
            let _ = window
                .add_event_listener_with_callback("hashchange", listener.as_ref().unchecked_ref());
        }
        // The listener lives as long as the page, as the app does.
        listener.forget();
    });
    route
}
