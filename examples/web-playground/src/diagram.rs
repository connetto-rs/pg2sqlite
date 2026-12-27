//! The PostgreSQL schema beside the SQLite schema its translation builds, both
//! drawn by sql2mermaid, the SQLite relations the translation adds tinted
//! apart from the ones whose storage it restructures.

use std::{
    cell::OnceCell,
    collections::BTreeSet,
    sync::{Arc, Once},
};

use diesel::{connection::SimpleConnection as _, prelude::*, sqlite::SqliteConnection};
use mermaid_builder::prelude::{Color, StyleClassBuilder, StyleProperty};
use pg2sqlite::{
    manifest::{ColumnStorage, TableManifestEntry, TranslationManifest, WrapperKind},
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    script::Script,
};
use sql_traits::{
    prelude::{ParserDB, Relation, TableLike as _, ViewLike as _},
    structs::{DeclaredColumn, DeclaredVirtualTable, ParserDBIngestor},
};
use sql2mermaid::{
    Settings, Tint,
    svg::{Layout, Painter},
};
use sqlparser::{
    ast::{ObjectName, ObjectNamePart, Statement},
    dialect::SQLiteDialect,
};

use crate::{db, state::WebOptions};

diesel::view! {
    /// The columns of the table named by `arg` in the database `schema`.
    pragma_table_xinfo {
        name -> Text,
        #[sql_name = "type"]
        declared_type -> Text,
        /// 1 for a virtual table column hidden from `SELECT *`.
        hidden -> Integer,
        arg -> Text,
        schema -> Text,
    }
}

diesel::view! {
    /// Every table and view of every database.
    pragma_table_list {
        schema -> Text,
        name -> Text,
        /// `shadow` for a table a virtual table keeps.
        #[sql_name = "type"]
        kind -> Text,
    }
}

/// Why a schema cannot be drawn.
#[derive(Debug, thiserror::Error)]
pub enum DiagramError {
    #[error(transparent)]
    Translation(#[from] pg2sqlite::errors::Error),
    #[error(transparent)]
    Open(#[from] db::OpenError),
    #[error("the in-page SQLite refused the translation: {0}")]
    Apply(#[source] diesel::result::Error),
    #[error("the in-page SQLite does not report the virtual table `{table}`: {source}")]
    VirtualTable {
        table: String,
        #[source]
        source: diesel::result::Error,
    },
    #[error("the schema cannot be read: {0}")]
    Schema(#[from] sql_traits::errors::Error),
    #[error(transparent)]
    Diagram(#[from] sql2mermaid::Error),
    #[error("a tint cannot be written: {0}")]
    Tint(#[from] mermaid_builder::StyleClassError),
    #[error("the diagram font does not load: {0}")]
    Font(#[source] Arc<sql2mermaid::svg::Error>),
    #[error(transparent)]
    Draw(#[from] sql2mermaid::svg::Error),
}

/// One side of a pair as the page shows it.
#[derive(Clone, PartialEq, Eq)]
pub enum Picture {
    Svg(String),
    Failed(String),
}

impl From<Result<String, DiagramError>> for Picture {
    fn from(drawn: Result<String, DiagramError>) -> Self {
        match drawn {
            Ok(svg) => Self::Svg(svg),
            Err(error) => Self::Failed(error.to_string()),
        }
    }
}

/// A PostgreSQL schema and the SQLite schema it translates into, drawn.
#[derive(Clone, PartialEq, Eq)]
pub struct Pair {
    pub postgres: Picture,
    pub sqlite: Picture,
    /// Whether a relation of the SQLite side carries a tint.
    pub tinted: bool,
}

/// The SQLite schema with the tints its relations carry.
struct Tinted {
    schema: ParserDB,
    tints: Vec<Tint>,
}

/// What a pair is drawn from, read while the database the translation built
/// still holds only what the translation created.
pub struct Sources {
    postgres: Result<ParserDB, DiagramError>,
    sqlite: Result<Tinted, DiagramError>,
}

impl Sources {
    /// Reads the SQLite schema `statements` built in `connection`, the
    /// relations `manifest` does not name tinted as added and the ones whose
    /// storage it restructures tinted as changed.
    pub fn read(
        postgres: Result<ParserDB, pg2sqlite::errors::Error>,
        statements: Vec<Statement>,
        manifest: &TranslationManifest,
        connection: &mut SqliteConnection,
    ) -> Self {
        let sqlite = sqlite_schema(statements, connection).and_then(|schema| {
            let tints = tints(&schema, manifest)?;
            Ok(Tinted { schema, tints })
        });
        Self { postgres: postgres.map_err(DiagramError::from), sqlite }
    }

    /// Draws both schemas with one [`Settings`] and one [`Painter`], so they
    /// share their type and scale, their SVG ids `{id}-postgres` and
    /// `{id}-sqlite`, which `id` keeps apart from every other drawing of the
    /// page.
    pub fn draw(&self, id: &str) -> Pair {
        let postgres = match &self.postgres {
            Ok(schema) => draw(schema, &[], &format!("{id}-postgres")).into(),
            Err(error) => Picture::Failed(error.to_string()),
        };
        let sqlite = match &self.sqlite {
            Ok(Tinted { schema, tints }) => draw(schema, tints, &format!("{id}-sqlite")).into(),
            Err(error) => Picture::Failed(error.to_string()),
        };
        let tinted = self.sqlite.as_ref().is_ok_and(|Tinted { tints, .. }| !tints.is_empty());
        Pair { postgres, sqlite, tinted }
    }
}

/// The pair the strategies page shows for an example `translator` translated
/// into `script` under `options`, drawn under `id`, or `None` when the
/// translation neither adds nor restructures a relation, which the SQL beside
/// it already says.
pub fn example(
    translator: &Pg2Sqlite,
    script: Script,
    settings: &WebOptions,
    options: &Pg2SqliteOptions,
    id: &str,
) -> Option<Pair> {
    let sources = match built(translator, script, settings, options) {
        Ok(sources) => sources,
        Err(error) => {
            let failed = Picture::Failed(error.to_string());
            return Some(Pair { postgres: failed.clone(), sqlite: failed, tinted: false });
        }
    };
    match &sources.sqlite {
        Ok(Tinted { tints, .. }) if tints.is_empty() => None,
        _ => Some(sources.draw(id)),
    }
}

/// Builds `script` in a database of its own and reads the pair's sources.
fn built(
    translator: &Pg2Sqlite,
    script: Script,
    settings: &WebOptions,
    options: &Pg2SqliteOptions,
) -> Result<Sources, DiagramError> {
    let manifest = translator.translation_manifest(options)?;
    let session_functions: Vec<String> =
        settings.session_variables.iter().map(|entry| entry.function.clone()).collect();
    let mut connection = db::open(
        settings.role_function(),
        &session_functions,
        settings.replica_functions,
        &script.functions,
    )?;
    let sql: String = script.iter().map(|statement| format!("{statement};\n")).collect();
    connection.batch_execute(&sql).map_err(DiagramError::Apply)?;
    Ok(Sources::read(translator.build_schema(), script.into_vec(), &manifest, &mut connection))
}

/// The schema `statements` built in `connection`, each virtual table with the
/// columns and shadow tables `connection` reports for it.
fn sqlite_schema(
    statements: Vec<Statement>,
    connection: &mut SqliteConnection,
) -> Result<ParserDB, DiagramError> {
    let mut ingestor = ParserDBIngestor::new(&SQLiteDialect {}, "main".to_owned());
    for statement in statements {
        ingestor = match &statement {
            Statement::CreateVirtualTable { name, .. } => {
                let declared = declared_virtual_table(name, connection)?;
                ingestor.apply_virtual_table(statement, declared)?
            }
            _ => ingestor.apply_statement(statement)?,
        };
    }
    Ok(ingestor.finish())
}

/// What `connection` reports for the virtual table `name`.
fn declared_virtual_table(
    name: &ObjectName,
    connection: &mut SqliteConnection,
) -> Result<DeclaredVirtualTable, DiagramError> {
    let parts: Vec<&str> = name
        .0
        .iter()
        .filter_map(|part| {
            match part {
                ObjectNamePart::Identifier(identifier) => Some(identifier.value.as_str()),
                ObjectNamePart::Function(_) => None,
            }
        })
        .collect();
    let (database, table) = match parts.as_slice() {
        [database, table] => (*database, *table),
        [.., table] => ("main", *table),
        [] => ("main", ""),
    };
    let failed = |source| DiagramError::VirtualTable { table: table.to_owned(), source };
    let columns = pragma_table_xinfo::table
        .filter(pragma_table_xinfo::arg.eq(table))
        .filter(pragma_table_xinfo::schema.eq(database))
        .select((
            pragma_table_xinfo::name,
            pragma_table_xinfo::declared_type,
            pragma_table_xinfo::hidden,
        ))
        .load::<(String, String, i32)>(connection)
        .map_err(failed)?;
    let shadows = pragma_table_list::table
        .filter(pragma_table_list::kind.eq("shadow"))
        .filter(pragma_table_list::schema.eq(database))
        .select(pragma_table_list::name)
        .load::<String>(connection)
        .map_err(failed)?;
    // SQLite reads a shadow table's owner and suffix by splitting its name at
    // the last underscore.
    let suffixes = shadows.into_iter().filter_map(|shadow| {
        let (owner, suffix) = shadow.rsplit_once('_')?;
        owner.eq_ignore_ascii_case(table).then(|| suffix.to_owned())
    });
    Ok(DeclaredVirtualTable::new(
        columns.into_iter().map(|(name, declared_type, hidden)| {
            DeclaredColumn::new(name, declared_type, hidden == 1)
        }),
        suffixes,
    ))
}

/// Whether the translation stores `entry`'s rows otherwise than PostgreSQL:
/// behind a wrapper, under another name or database, or with a column held
/// as minor units.
fn restructured(entry: &TableManifestEntry) -> bool {
    entry.wrapper != WrapperKind::Plain
        || entry.physical != entry.logical
        || entry.physical_placement != entry.logical_placement
        || entry
            .columns
            .iter()
            .any(|column| matches!(column.storage, ColumnStorage::MinorUnits { .. }))
}

/// The name `relation` is stored under, `None` for a sequence.
fn relation_name<'db>(relation: &Relation<'db, ParserDB>) -> Option<&'db str> {
    match *relation {
        Relation::Table(table) | Relation::ForeignTable(table) => Some(table.table_name()),
        Relation::View(view) => Some(view.view_name()),
        Relation::MaterializedView(view) => Some(view.view_name()),
        Relation::Sequence(_) => None,
    }
}

/// The added tint on the relations of `schema` no entry of `manifest` names,
/// and the changed tint on the logical and physical relations of the entries
/// whose storage the translation restructures, each left out when it tints
/// nothing.
fn tints(schema: &ParserDB, manifest: &TranslationManifest) -> Result<Vec<Tint>, DiagramError> {
    let named: BTreeSet<&str> = manifest
        .tables
        .iter()
        .flat_map(|entry| [entry.logical.as_str(), entry.physical.as_str()])
        .collect();
    let changed_names: BTreeSet<&str> = manifest
        .tables
        .iter()
        .filter(|entry| restructured(entry))
        .flat_map(|entry| [entry.logical.as_str(), entry.physical.as_str()])
        .collect();
    let mut added = Vec::new();
    let mut changed = Vec::new();
    for relation in sql2mermaid::relations(schema) {
        let (Some(name), Some(label)) = (relation_name(&relation), sql2mermaid::label(&relation))
        else {
            continue;
        };
        if changed_names.contains(name) {
            changed.push(label);
        } else if !named.contains(name) {
            added.push(label);
        }
    }
    let mut tints = Vec::with_capacity(2);
    if !added.is_empty() {
        tints.push(Tint::new(class("added", (220, 252, 231), (22, 163, 74))?, added));
    }
    if !changed.is_empty() {
        tints.push(Tint::new(class("changed", (254, 243, 199), (217, 119, 6))?, changed));
    }
    Ok(tints)
}

/// The style class `name` filling with `fill` and stroking with `stroke`.
fn class(
    name: &str,
    fill: (u8, u8, u8),
    stroke: (u8, u8, u8),
) -> Result<StyleClassBuilder, mermaid_builder::StyleClassError> {
    StyleClassBuilder::default()
        .name(name)?
        .property(StyleProperty::Fill(Color::from(fill)))?
        .property(StyleProperty::Stroke(Color::from(stroke)))
}

thread_local! {
    static PAINTER: OnceCell<Result<Painter, Arc<sql2mermaid::svg::Error>>> = const { OnceCell::new() };
}

/// Draws every relation of `schema` as SVG under the id `id`, each of `tints`
/// on the relations it names.
fn draw(schema: &ParserDB, tints: &[Tint], id: &str) -> Result<String, DiagramError> {
    let diagram =
        sql2mermaid::diagram(schema, sql2mermaid::relations(schema), Settings::default(), tints)?;
    PAINTER.with(|cell| {
        let painter = cell
            .get_or_init(|| Painter::new().map_err(Arc::new))
            .as_ref()
            .map_err(|error| DiagramError::Font(Arc::clone(error)))?;
        Ok(painter.svg(&diagram.to_string(), Layout::fitting(&diagram), id)?)
    })
}

static FONT_FACES: Once = Once::new();

/// Adds the faces of the font the diagrams are measured with to the page,
/// once, so their text is set in it.
pub fn serve_font() {
    FONT_FACES.call_once(|| {
        let Some(document) = web_sys::window().and_then(|window| window.document()) else {
            return;
        };
        let (Some(head), Ok(style)) = (document.head(), document.create_element("style")) else {
            log::warn!("the page has no head to serve the diagram font from");
            return;
        };
        style.set_text_content(Some(&sql2mermaid::svg::font_faces()));
        if let Err(error) = head.append_child(&style) {
            log::warn!("the diagram font cannot be served: {error:?}");
        }
    });
}
