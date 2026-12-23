//! Manifest tab: where the translation stores each table's rows, how each
//! column is held, and the tables it adds for its own bookkeeping.

use dioxus::prelude::*;
use pg2sqlite::manifest::{
    ColumnStorage, HelperKind, Placement, RolePermissions, TableManifestEntry, VectorElement,
    ViewManifestEntry, WrapperKind,
};

use crate::{
    components::{input_pane::ErrorCard, output_pane::EmptyOutput},
    state::AppState,
};

#[component]
pub fn ManifestPanel() -> Element {
    let state: AppState = use_context();
    let manifest = state.manifest.read();
    let manifest = match manifest.as_ref() {
        None => return rsx! { EmptyOutput {} },
        Some(Err(error)) => return rsx! { ErrorCard { error: error.clone() } },
        Some(Ok(manifest)) => manifest,
    };

    rsx! {
        div { class: "tab-body manifest", role: "tabpanel",
            if manifest.tables.is_empty() {
                p { class: "output-empty", "The schema stores no rows the acting role may read." }
            }
            for entry in manifest.tables.iter() {
                {manifest_table(entry)}
            }
            for view in manifest.views.iter() {
                {manifest_view(view)}
            }
            if !manifest.helpers.is_empty() {
                section { class: "manifest-table",
                    h3 { "Tables the translation adds" }
                    table { class: "results-table",
                        tbody {
                            for helper in manifest.helpers.iter() {
                                tr { key: "{helper.name}",
                                    td { code { "{helper.name}" } "{placement_label(helper.placement)}" }
                                    td { "{helper_label(helper.kind)}" }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
}

fn manifest_table(entry: &TableManifestEntry) -> Element {
    rsx! {
        section { key: "{entry.logical}", class: "manifest-table",
            h3 {
                code { "{entry.logical}" }
                "{placement_label(entry.logical_placement)}"
                if entry.physical != entry.logical || entry.physical_placement != entry.logical_placement {
                    " stored in "
                    code { "{entry.physical}" }
                    "{placement_label(entry.physical_placement)}"
                }
                span { class: "manifest-wrapper", "{wrapper_label(entry.wrapper)}" }
            }
            if let Some(overlay) = &entry.overlay {
                p { class: "field-help", "Local writes overlay it from " code { "{overlay}" } "." }
            }
            if let Some(shared_write) = &entry.shared_write {
                p { class: "field-help", "Keys written for another author are listed in " code { "{shared_write}" } "." }
            }
            table { class: "results-table",
                tbody {
                    for column in entry.columns.iter() {
                        tr { key: "{column.name}",
                            td { code { "{column.name}" } }
                            td { "{storage_label(column.storage)}" }
                        }
                    }
                    for marker in entry.markers.iter() {
                        tr { key: "{marker}",
                            td { code { "{marker}" } }
                            td { "marks the rows a unique key leaves unbound" }
                        }
                    }
                }
            }
            {role_permissions(&entry.permissions)}
        }
    }
}

fn manifest_view(entry: &ViewManifestEntry) -> Element {
    rsx! {
        section { key: "{entry.name}", class: "manifest-table",
            h3 {
                code { "{entry.name}" }
                "{placement_label(entry.placement)}"
                span { class: "manifest-wrapper", "view" }
            }
            {role_permissions(&entry.permissions)}
        }
    }
}

/// What each acting role holds on a table or a view, nothing without one.
fn role_permissions(permissions: &[RolePermissions]) -> Element {
    rsx! {
        for held in permissions {
            p { key: "{held.role}", class: "field-help",
                code { "{held.role}" }
                " {permissions_label(held)}"
            }
        }
    }
}

fn permissions_label(held: &RolePermissions) -> String {
    let on_columns = [("SELECT", &held.select), ("INSERT", &held.insert), ("UPDATE", &held.update)]
        .into_iter()
        .filter(|(_, columns)| !columns.is_empty())
        .map(|(privilege, columns)| format!("{privilege} ({})", columns.join(", ")));
    let on_all = [("DELETE", held.delete), ("TRUNCATE", held.truncate)]
        .into_iter()
        .filter(|(_, holds)| *holds)
        .map(|(privilege, _)| privilege.to_owned());
    let held: Vec<String> = on_columns.chain(on_all).collect();
    if held.is_empty() {
        "holds no privilege".to_owned()
    } else {
        format!("holds {}", held.join(", "))
    }
}

/// Nothing for the main database, which a name lives in unless it says
/// otherwise.
const fn placement_label(placement: Placement) -> &'static str {
    match placement {
        Placement::Main => "",
        Placement::Attached => " (attached database)",
        Placement::Temp => " (temp)",
    }
}

const fn wrapper_label(wrapper: WrapperKind) -> &'static str {
    match wrapper {
        WrapperKind::Plain => "plain table",
        WrapperKind::RlsView => "row-level security view",
        WrapperKind::ReadOnly => "read-only",
        WrapperKind::PrivilegeView => "privilege view",
        WrapperKind::Gated => "write-gated",
        WrapperKind::ViewTable => "view held as a table",
    }
}

fn storage_label(storage: ColumnStorage) -> String {
    match storage {
        ColumnStorage::Direct => "as declared".to_owned(),
        ColumnStorage::MinorUnits { scale } => {
            format!("INTEGER minor units, divide by 10^{scale}")
        }
        ColumnStorage::UuidBlob => "UUID as 16-byte BLOB".to_owned(),
        ColumnStorage::UuidText => "UUID as text".to_owned(),
        ColumnStorage::JsonArray => "array as JSON text".to_owned(),
        ColumnStorage::Vector { dimensions, element } => {
            let element = match element {
                VectorElement::Float32 => "float32",
                VectorElement::Float16 => "float16",
            };
            match dimensions {
                Some(dimensions) => format!("BLOB of {dimensions} {element}"),
                None => format!("BLOB of {element}"),
            }
        }
    }
}

const fn helper_label(kind: HelperKind) -> &'static str {
    match kind {
        HelperKind::ReentryMarker => "trigger reentry marker",
        HelperKind::ForwardingMarker => "row-level security insert forwarding marker",
        HelperKind::TriggerRecords => "rows an AFTER UPDATE trigger reads",
        HelperKind::DeferredFirings => "deferred constraint trigger firings",
        HelperKind::DeferredChecks => "deferred checks run before commit",
        HelperKind::DeferredBarriers => "barrier failing a commit with firings queued",
        HelperKind::DefinerFrames => "SECURITY DEFINER owners running",
        HelperKind::BodyValues => "procedural body variables",
        HelperKind::BodyInputs => "rows a procedural body reads",
        HelperKind::FullTextKeys => "full-text rowid to key map",
        HelperKind::FullTextIndex => "FTS5 full-text index",
        HelperKind::VectorIndex => "sqlite-vec vector index",
        HelperKind::ReferencedKeyRecords => "keys awaiting a body's foreign key checks",
        HelperKind::StatementRefusals => "writes and reads each acting role may not run",
        HelperKind::RowSecurityAudit => "row-level security audit log",
    }
}
