//! The translation strategies, each a PostgreSQL example beside the SQLite the
//! bundled translator turns it into.

use std::sync::{LazyLock, OnceLock};

use dioxus::prelude::*;
use dioxus_code::{
    CodeTheme, Language, SourceCode, Theme,
    advanced::{CodeThemeStyles, HighlightedSource},
};
use dioxus_free_icons::{
    Icon,
    icons::fa_solid_icons::{
        FaArrowsRotate, FaAsterisk, FaBan, FaBolt, FaBrain, FaCalendarDays, FaCheck,
        FaCircleHalfStroke, FaCode, FaCoins, FaFingerprint, FaFont, FaGears, FaHourglass,
        FaInfinity, FaKey, FaLayerGroup, FaLink, FaListOl, FaLock, FaMagnifyingGlass,
        FaMapLocationDot, FaPlay, FaPlug, FaPuzzlePiece, FaShapes, FaShieldHalved, FaSitemap,
        FaSquareRootVariable, FaTableCellsLarge, FaTerminal, FaTextHeight, FaUserLock,
        FaUserShield,
    },
};
use gloo_timers::future::TimeoutFuture;

use crate::{
    clipboard,
    components::{
        brand::{PostgresLogo, SqliteLogo},
        diagram_panel::DiagramPair,
        input_pane::ErrorCard,
    },
    diagram::{self, Pair},
    route,
    state::{AppState, TranslationError, WebOptions},
    strategies::{Glyph, Group, Outcome, STRATEGIES, Strategy},
    translator,
};

/// One example's code, highlighted once as HTML so a visit renders it by
/// `innerHTML` instead of one component per token, and the diagrams of a
/// translation adding or restructuring a relation.
#[derive(Clone, PartialEq)]
struct Rendered {
    postgres: String,
    sqlite: Result<String, TranslationError>,
    diagrams: Option<Pair>,
}

/// Each example's translation and highlighting, computed at most once per
/// page load, by the card's first visit.
static RENDERED: LazyLock<Vec<OnceLock<Rendered>>> =
    LazyLock::new(|| STRATEGIES.iter().map(|_| OnceLock::new()).collect());

/// The example at `index` in [`STRATEGIES`], translated, highlighted and
/// drawn.
fn rendered(index: usize) -> &'static Rendered {
    RENDERED[index].get_or_init(|| {
        let strategy = &STRATEGIES[index];
        let settings = WebOptions::for_preset(strategy.preset);
        let options = settings.to_options();
        let translated = translator::translate_example(strategy.sql, &options);
        let sqlite = translated
            .as_ref()
            .map(|(_, script)| highlighted(&translator::initialization(script)))
            .map_err(Clone::clone);
        Rendered {
            postgres: highlighted(strategy.sql.trim_end()),
            sqlite,
            diagrams: translated.ok().and_then(|(translator, script)| {
                diagram::example(
                    &translator,
                    script,
                    &settings,
                    &options,
                    &format!("diagram-{}", strategy.id),
                )
            }),
        }
    })
}

/// `sql` as the HTML `dioxus_code::Code` renders inside its `code` element.
fn highlighted(sql: &str) -> String {
    let source: HighlightedSource = SourceCode::new(Language::Sql, sql).into();
    let mut html = String::with_capacity(sql.len() * 2);
    for segment in source.segments() {
        match segment.tag() {
            Some(tag) => {
                html.push_str("<span class=\"a-");
                html.push_str(tag);
                html.push_str("\">");
                escape_into(&mut html, segment.text());
                html.push_str("</span>");
            }
            None => escape_into(&mut html, segment.text()),
        }
    }
    html
}

fn escape_into(html: &mut String, text: &str) {
    for character in text.chars() {
        match character {
            '&' => html.push_str("&amp;"),
            '<' => html.push_str("&lt;"),
            '>' => html.push_str("&gt;"),
            other => html.push(other),
        }
    }
}

fn code_theme() -> CodeTheme {
    CodeTheme::system(Theme::GITHUB_LIGHT, Theme::GITHUB_DARK)
}

/// The address of the page at `anchor`, for sending to someone.
fn shareable_url(anchor: &str) -> Option<String> {
    let location = web_sys::window()?.location();
    let origin = location.origin().ok()?;
    let path = location.pathname().ok()?;
    Some(format!("{origin}{path}{}", route::strategies_href(Some(anchor))))
}

#[component]
pub fn StrategiesPage(anchor: Option<String>) -> Element {
    // Cards fill in one at a time, the anchored one first, each after a
    // timer started once the previous one is done, so the page paints between
    // them. The anchor is scrolled to when it changes and again once every
    // card above it has its final height.
    let mut filled = use_signal(|| RENDERED.iter().filter(|cell| cell.get().is_some()).count());
    let anchored = anchor.clone();
    use_hook(move || {
        let first = anchored
            .as_deref()
            .and_then(|anchor| STRATEGIES.iter().position(|strategy| strategy.id == anchor));
        spawn(async move {
            for index in first.into_iter().chain(0..STRATEGIES.len()) {
                if RENDERED[index].get().is_some() {
                    continue;
                }
                TimeoutFuture::new(1).await;
                rendered(index);
                *filled.write() += 1;
            }
        });
    });
    let mut scrolled_for = use_signal(|| None::<(Option<String>, bool)>);
    use_effect(use_reactive!(|anchor| {
        let key = (anchor.clone(), filled() == STRATEGIES.len());
        if scrolled_for.peek().as_ref() == Some(&key) {
            return;
        }
        scrolled_for.set(Some(key));
        let Some(anchor) = anchor else {
            return;
        };
        if let Some(element) = web_sys::window()
            .and_then(|window| window.document())
            .and_then(|document| document.get_element_by_id(&format!("s-{anchor}")))
        {
            element.scroll_into_view();
        }
    }));
    let theme = code_theme();

    rsx! {
        CodeThemeStyles { theme }
        div { id: "strategies", class: "strategies-page",
            nav { class: "strategies-toc", aria_label: "Strategies",
                for group in Group::ALL {
                    a { class: "toc-group", href: route::strategies_href(Some(group.slug())),
                        GlyphIcon { glyph: group.glyph(), size: 12 }
                        "{group.title()}"
                    }
                    for strategy in STRATEGIES.iter().filter(|strategy| strategy.group == group) {
                        a { class: "toc-card", href: route::strategies_href(Some(strategy.id)),
                            GlyphIcon { glyph: strategy.glyph, size: 11 }
                            "{strategy.title}"
                        }
                    }
                }
            }
            div { class: "strategies-list",
                h2 { class: "strategies-title", "Translation strategies" }
                p { class: "strategies-lede",
                    "How pg2sqlite gives each PostgreSQL construct a SQLite form with the same meaning, and where it refuses. The SQLite side of every card is what the translator in this page produces."
                }
                for group in Group::ALL {
                    section { id: "s-{group.slug()}", class: "strategy-group",
                        h3 {
                            a { class: "anchor-title", href: route::strategies_href(Some(group.slug())),
                                GlyphIcon { glyph: group.glyph(), size: 15 }
                                "{group.title()}"
                            }
                        }
                        for (index, strategy) in STRATEGIES.iter().enumerate().filter(|(_, strategy)| strategy.group == group) {
                            StrategyCard { index, strategy, filled, theme_classes: theme.classes() }
                        }
                    }
                }
            }
        }
    }
}

#[component]
fn StrategyCard(
    index: usize,
    strategy: &'static Strategy,
    filled: Signal<usize>,
    theme_classes: String,
) -> Element {
    let state: AppState = use_context();
    // Read to rerender when the page task fills another card.
    filled();
    let code = RENDERED[index].get();
    let mut copied = use_signal(|| false);
    let link = route::strategies_href(Some(strategy.id));

    rsx! {
        article { id: "s-{strategy.id}", class: "strategy-card",
            header { class: "strategy-head",
                h4 {
                    a { class: "anchor-title", href: "{link}", title: "Link to this example",
                        GlyphIcon { glyph: strategy.glyph, size: 14 }
                        "{strategy.title}"
                    }
                }
                div { class: "strategy-actions",
                    if clipboard::available() {
                        button {
                            r#type: "button",
                            class: if copied() { "icon-link copied" } else { "icon-link" },
                            title: "Copy a link to this example",
                            "aria-label": "Copy a link to the {strategy.title} example",
                            onclick: move |_| {
                                if let Some(url) = shareable_url(strategy.id) {
                                    clipboard::copy(&url);
                                    copied.set(true);
                                }
                            },
                            if copied() {
                                Icon { width: 12, height: 12, icon: FaCheck }
                            } else {
                                Icon { width: 12, height: 12, icon: FaLink }
                            }
                        }
                    }
                    if strategy.outcome == Outcome::Translates {
                        button {
                            r#type: "button",
                            class: "pill try-it",
                            title: "Open this example in the playground",
                            onclick: move |_| {
                                state.load_example(strategy.sql, strategy.preset);
                                route::open_playground();
                            },
                            Icon { width: 10, height: 10, icon: FaPlay }
                            "Try it"
                        }
                    }
                }
            }
            p { class: "strategy-reason", InlineCode { text: strategy.reason } }
            div { class: "strategy-sides",
                match code.cloned() {
                    Some(code) => rsx! {
                        figure { class: "strategy-side",
                            figcaption { PostgresLogo {} "PostgreSQL" }
                            HighlightedCode { html: code.postgres, theme_classes: theme_classes.clone() }
                        }
                        figure { class: "strategy-side",
                            figcaption { SqliteLogo {} "SQLite" }
                            match code.sqlite {
                                Ok(html) => rsx! { HighlightedCode { html, theme_classes: theme_classes.clone() } },
                                Err(error) => rsx! { ErrorCard { error } },
                            }
                        }
                    },
                    None => rsx! {
                        p { class: "code-pending", "Translating…" }
                    },
                }
            }
            if let Some(pair) = code.and_then(|code| code.diagrams.clone()) {
                DiagramPair { pair }
            }
            if let Some(registration) = strategy.registration {
                figure { class: "strategy-side strategy-registration",
                    figcaption {
                        Icon { width: 12, height: 12, icon: FaPlug }
                        "Registering them on a diesel connection, with pg2sqlite's diesel feature"
                    }
                    pre { class: "dxc registration", code { "{registration}" } }
                }
            }
            if let Some(difference) = strategy.difference {
                p { class: "strategy-difference",
                    span { class: "difference-badge", "Differs" }
                    InlineCode { text: difference }
                }
            }
        }
    }
}

#[component]
fn HighlightedCode(html: String, theme_classes: String) -> Element {
    rsx! {
        pre { class: "dxc {theme_classes}", "data-language": "sql",
            code { dangerous_inner_html: html }
        }
    }
}

/// `text` with its backtick-quoted spans set as code.
#[component]
fn InlineCode(text: &'static str) -> Element {
    rsx! {
        for (index, part) in text.split('`').enumerate() {
            if index % 2 == 1 {
                code { "{part}" }
            } else {
                "{part}"
            }
        }
    }
}

#[component]
pub fn GlyphIcon(glyph: Glyph, size: u32) -> Element {
    match glyph {
        Glyph::Shapes => rsx! { Icon { width: size, height: size, icon: FaShapes } },
        Glyph::PuzzlePiece => rsx! { Icon { width: size, height: size, icon: FaPuzzlePiece } },
        Glyph::ShieldHalved => rsx! { Icon { width: size, height: size, icon: FaShieldHalved } },
        Glyph::Gears => rsx! { Icon { width: size, height: size, icon: FaGears } },
        Glyph::Terminal => rsx! { Icon { width: size, height: size, icon: FaTerminal } },
        Glyph::Plug => rsx! { Icon { width: size, height: size, icon: FaPlug } },
        Glyph::Ban => rsx! { Icon { width: size, height: size, icon: FaBan } },
        Glyph::Key => rsx! { Icon { width: size, height: size, icon: FaKey } },
        Glyph::Fingerprint => rsx! { Icon { width: size, height: size, icon: FaFingerprint } },
        Glyph::Coins => rsx! { Icon { width: size, height: size, icon: FaCoins } },
        Glyph::CalendarDays => rsx! { Icon { width: size, height: size, icon: FaCalendarDays } },
        Glyph::ListOl => rsx! { Icon { width: size, height: size, icon: FaListOl } },
        Glyph::LayerGroup => rsx! { Icon { width: size, height: size, icon: FaLayerGroup } },
        Glyph::MagnifyingGlass => {
            rsx! { Icon { width: size, height: size, icon: FaMagnifyingGlass } }
        }
        Glyph::Brain => rsx! { Icon { width: size, height: size, icon: FaBrain } },
        Glyph::MapLocationDot => {
            rsx! { Icon { width: size, height: size, icon: FaMapLocationDot } }
        }
        Glyph::UserLock => rsx! { Icon { width: size, height: size, icon: FaUserLock } },
        Glyph::UserShield => rsx! { Icon { width: size, height: size, icon: FaUserShield } },
        Glyph::Bolt => rsx! { Icon { width: size, height: size, icon: FaBolt } },
        Glyph::Hourglass => rsx! { Icon { width: size, height: size, icon: FaHourglass } },
        Glyph::CircleHalfStroke => {
            rsx! { Icon { width: size, height: size, icon: FaCircleHalfStroke } }
        }
        Glyph::ArrowsRotate => rsx! { Icon { width: size, height: size, icon: FaArrowsRotate } },
        Glyph::Font => rsx! { Icon { width: size, height: size, icon: FaFont } },
        Glyph::Lock => rsx! { Icon { width: size, height: size, icon: FaLock } },
        Glyph::Code => rsx! { Icon { width: size, height: size, icon: FaCode } },
        Glyph::TextHeight => rsx! { Icon { width: size, height: size, icon: FaTextHeight } },
        Glyph::Asterisk => rsx! { Icon { width: size, height: size, icon: FaAsterisk } },
        Glyph::SquareRootVariable => {
            rsx! { Icon { width: size, height: size, icon: FaSquareRootVariable } }
        }
        Glyph::Infinity => rsx! { Icon { width: size, height: size, icon: FaInfinity } },
        Glyph::TableCellsLarge => {
            rsx! { Icon { width: size, height: size, icon: FaTableCellsLarge } }
        }
        Glyph::Sitemap => rsx! { Icon { width: size, height: size, icon: FaSitemap } },
    }
}
