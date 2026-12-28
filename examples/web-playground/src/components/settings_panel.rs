//! Settings sidebar exposing the live `WebOptions`, sliding in from the right.
//! Binds to `WebOptions` rather than `Pg2SqliteOptions` directly because the
//! upstream builder can only set, never clear, a field.

use dioxus::prelude::*;
use dioxus_free_icons::{
    Icon,
    icons::fa_solid_icons::{
        FaClock, FaCode, FaFingerprint, FaKey, FaLayerGroup, FaPlug, FaRotateLeft, FaShieldHalved,
        FaXmark,
    },
};
use pg2sqlite::prelude::{ArrayRepresentation, UuidRepresentation};

use crate::{
    state::{AppState, SessionVarEntry, WebOptions},
    strategies::{self, Preset},
};

/// The settings the loaded example ships with, or the defaults for any other
/// input.
fn starting_options(pg_input: &str) -> WebOptions {
    WebOptions::for_preset(
        strategies::find_by_sql(pg_input).map_or(Preset::Default, |example| example.preset),
    )
}

#[component]
pub fn SettingsPanel(open: Signal<bool>) -> Element {
    let state: AppState = use_context();
    let mut open = open;
    let mut options = state.options;
    let customised = *options.read() != starting_options(&state.pg_input.read());

    rsx! {
        aside {
            id: "settings",
            class: if open() { "sidebar open" } else { "sidebar" },
            aria_label: "Translation settings",
            div { class: "sidebar-head",
                h2 { "Settings" }
                div { class: "actions",
                    button {
                        r#type: "button",
                        class: "icon-link",
                        title: "Restore the settings this input starts with",
                        "aria-label": "Restore the settings this input starts with",
                        disabled: !customised,
                        onclick: move |_| options.set(starting_options(&state.pg_input.read())),
                        Icon { width: 13, height: 13, icon: FaRotateLeft }
                    }
                    button {
                        r#type: "button",
                        class: "icon-link",
                        title: "Close the settings",
                        "aria-label": "Close the settings",
                        onclick: move |_| open.set(false),
                        Icon { width: 14, height: 14, icon: FaXmark }
                    }
                }
            }
            UuidRepresentationSetting {}
            ArrayRepresentationSetting {}
            ReplicaFunctionsSetting {}
            TextSetting {
                title: "UUID function",
                icon: SettingIcon::Fingerprint,
                placeholder: "uuid",
                help: "The SQLite function gen_random_uuid() calls. Empty builds the value from SQLite's own functions.",
                value: options.read().uuid_function_name.clone(),
                on_input: move |value| options.write().uuid_function_name = value,
            }
            TextSetting {
                title: "UUID v7 function",
                icon: SettingIcon::Fingerprint,
                placeholder: "uuid7",
                help: "The SQLite function uuidv7() calls. Empty refuses uuidv7().",
                value: options.read().uuid_v7_function_name.clone(),
                on_input: move |value| options.write().uuid_v7_function_name = value,
            }
            TimeZoneSetting {}
            TextSetting {
                title: "RLS audit table",
                icon: SettingIcon::Shield,
                placeholder: "rls_violations",
                help: "The table recording written rows that row-level security hides from their writer. Empty emits no monitors.",
                value: options.read().rls_audit_table_name.clone(),
                on_input: move |value| options.write().rls_audit_table_name = value,
            }
            TextSetting {
                title: "Role function",
                icon: SettingIcon::Shield,
                placeholder: "acting_role",
                help: "The SQLite function answering the role the replica acts as, which is app here. Empty ignores grants.",
                value: options.read().role_function.clone(),
                on_input: move |value| options.write().role_function = value,
            }
            SessionVariablesSetting {}
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum SettingIcon {
    Fingerprint,
    Shield,
}

#[component]
fn TextSetting(
    title: &'static str,
    icon: SettingIcon,
    placeholder: &'static str,
    help: &'static str,
    value: String,
    on_input: EventHandler<String>,
) -> Element {
    rsx! {
        label { class: "setting",
            span { class: "choice-title",
                match icon {
                    SettingIcon::Fingerprint => rsx! { Icon { width: 12, height: 12, icon: FaFingerprint } },
                    SettingIcon::Shield => rsx! { Icon { width: 12, height: 12, icon: FaShieldHalved } },
                }
                "{title}"
            }
            input {
                r#type: "text",
                spellcheck: false,
                placeholder,
                value,
                oninput: move |evt| on_input.call(evt.value()),
            }
            span { class: "field-help", "{help}" }
        }
    }
}

#[component]
fn UuidRepresentationSetting() -> Element {
    let state: AppState = use_context();
    let mut options = state.options;
    let current = options.read().uuid_representation;

    rsx! {
        div { class: "setting",
            span { class: "choice-title",
                Icon { width: 12, height: 12, icon: FaKey }
                "UUID representation"
            }
            div { class: "segmented", role: "group", aria_label: "UUID representation",
                for (label, choice) in [
                    ("None", None),
                    ("Blob", Some(UuidRepresentation::Blob)),
                    ("Text", Some(UuidRepresentation::Text)),
                ]
                {
                    button {
                        r#type: "button",
                        class: if current == choice { "seg-option active" } else { "seg-option" },
                        "aria-pressed": (current == choice).to_string(),
                        onclick: move |_| options.write().uuid_representation = choice,
                        "{label}"
                    }
                }
            }
            p { class: "field-help",
                "Blob stores 16 bytes, Text the 36-character form. None refuses UUID columns."
            }
        }
    }
}

#[component]
fn ArrayRepresentationSetting() -> Element {
    let state: AppState = use_context();
    let mut options = state.options;
    let current = options.read().array_representation;

    rsx! {
        div { class: "setting",
            span { class: "choice-title",
                Icon { width: 12, height: 12, icon: FaLayerGroup }
                "Array representation"
            }
            div { class: "segmented", role: "group", aria_label: "Array representation",
                for (label, choice) in [("None", None), ("JSON", Some(ArrayRepresentation::Json))] {
                    button {
                        r#type: "button",
                        class: if current == choice { "seg-option active" } else { "seg-option" },
                        "aria-pressed": (current == choice).to_string(),
                        onclick: move |_| options.write().array_representation = choice,
                        "{label}"
                    }
                }
            }
            p { class: "field-help",
                "JSON stores an array as JSON text read through json1. None refuses array constructs."
            }
        }
    }
}

/// Whether the replica registers the `jsonb`, case folding and regex
/// functions the translation calls.
#[component]
fn ReplicaFunctionsSetting() -> Element {
    let state: AppState = use_context();
    let mut options = state.options;
    let current = options.read().replica_functions;

    rsx! {
        div { class: "setting",
            span { class: "choice-title",
                Icon { width: 12, height: 12, icon: FaPlug }
                "Replica functions"
            }
            div { class: "segmented", role: "group", aria_label: "Replica functions",
                for (label, choice) in [("Registered", true), ("None", false)] {
                    button {
                        r#type: "button",
                        class: if current == choice { "seg-option active" } else { "seg-option" },
                        "aria-pressed": (current == choice).to_string(),
                        onclick: move |_| options.write().replica_functions = choice,
                        "{label}"
                    }
                }
            }
            p { class: "field-help",
                "Registered names pg_jsonb, pg_lower, pg_upper and pg_regex_match, which the in-page database registers from pg2sqlite-runtime. None refuses jsonb, non-ASCII case folding and regular expressions."
            }
        }
    }
}

/// The server's `TimeZone`, naming PostgreSQL's refusal for one it does not
/// accept.
#[component]
fn TimeZoneSetting() -> Element {
    let state: AppState = use_context();
    let mut options = state.options;
    let current = options.read().time_zone.clone();
    let refusal = options.read().time_zone_error();

    rsx! {
        label { class: "setting",
            span { class: "choice-title",
                Icon { width: 12, height: 12, icon: FaClock }
                "Server time zone"
            }
            input {
                r#type: "text",
                spellcheck: false,
                placeholder: "UTC",
                value: current,
                oninput: move |evt| options.write().time_zone = evt.value(),
            }
            if let Some(refusal) = refusal {
                span { class: "setting-refusal", "{refusal}" }
            }
            span { class: "field-help",
                "The zone a timestamptz read and a temporal default answer in."
            }
        }
    }
}

/// Lists the current session-variable entries and lets the user add
/// or remove `current_setting('<name>')::<type> -> <sqlite_fn>()` pairs.
#[component]
fn SessionVariablesSetting() -> Element {
    let state: AppState = use_context();
    let mut options = state.options;
    let mut new_setting = use_signal(String::new);
    let mut new_type = use_signal(String::new);
    let mut new_function = use_signal(String::new);
    let incomplete = new_setting.read().is_empty() || new_function.read().is_empty();

    rsx! {
        div { class: "setting",
            span { class: "choice-title",
                Icon { width: 12, height: 12, icon: FaCode }
                "Session variables"
            }
            ul { class: "session-vars",
                for (idx, entry) in options.read().session_variables.iter().enumerate() {
                    li { key: "{entry.setting}",
                        code { "current_setting('{entry.setting}')::{entry.pg_type} → {entry.function}()" }
                        button {
                            r#type: "button",
                            class: "file-remove",
                            title: "Remove this session variable",
                            "aria-label": "Remove the session variable {entry.setting}",
                            onclick: move |_| {
                                options.write().session_variables.remove(idx);
                            },
                            Icon { width: 12, height: 12, icon: FaXmark }
                        }
                    }
                }
            }
            div { class: "session-var-form",
                input {
                    r#type: "text",
                    spellcheck: false,
                    placeholder: "app.user_id",
                    "aria-label": "Setting name",
                    value: new_setting(),
                    oninput: move |evt| new_setting.set(evt.value()),
                }
                input {
                    r#type: "text",
                    spellcheck: false,
                    placeholder: "text",
                    "aria-label": "PostgreSQL type",
                    value: new_type(),
                    oninput: move |evt| new_type.set(evt.value()),
                }
                input {
                    r#type: "text",
                    spellcheck: false,
                    placeholder: "current_app_user",
                    "aria-label": "SQLite function",
                    value: new_function(),
                    oninput: move |evt| new_function.set(evt.value()),
                }
                button {
                    r#type: "button",
                    class: "pill",
                    disabled: incomplete,
                    onclick: move |_| {
                        let pg_type = new_type.take();
                        options.write().session_variables.push(SessionVarEntry {
                            setting: new_setting.take(),
                            pg_type: if pg_type.is_empty() { "text".to_string() } else { pg_type },
                            function: new_function.take(),
                        });
                    },
                    "Add"
                }
            }
            p { class: "field-help",
                "Each "
                code { "current_setting" }
                " the schema reads, the PostgreSQL type of its value, and the SQLite function the in-page database answers it with."
            }
        }
    }
}
