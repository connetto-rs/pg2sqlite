//! Lossy-drop warnings emitted during translation.
//!
//! `LISTEN`/`UNLISTEN`/`NOTIFY` have no SQLite equivalent, so they are
//! dropped. The new `translate_with_report` API surfaces a
//! `TranslationWarning::LossyDrop` for each so callers know what was
//! discarded.

use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping},
    warnings::{DeclaredObject, DowngradeLocation, TranslationWarning},
};
use sql_traits::structs::{SessionSetting, SettingValue};
use sqlparser::ast::DataType;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

fn warnings_for(pg: &str) -> Vec<TranslationWarning> {
    warnings_under(pg, &Pg2SqliteOptions::default())
}

fn warnings_under(pg: &str, options: &Pg2SqliteOptions) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(options)
        .expect("translate")
        .warnings
}

fn assert_lossy_drop(warning: &TranslationWarning, expected_construct: &str) {
    match warning {
        TranslationWarning::LossyDrop { construct, .. } => {
            assert_eq!(*construct, expected_construct);
        }
        other => panic!("expected a LossyDrop warning, got {other:?}"),
    }
}

#[test]
fn translate_with_report_preserves_translated_statements() {
    let report = BothCatalogs::default()
        .sql("CREATE TABLE t (id INTEGER PRIMARY KEY);")
        .expect("parse")
        .translate_with_report(&Pg2SqliteOptions::default())
        .expect("translate");
    assert_eq!(report.script.files.len(), 1, "the CREATE TABLE alone");
    assert!(report.warnings.is_empty(), "nothing was dropped, got {:?}", report.warnings);
}

#[test]
fn mixed_statements_collect_warnings_in_order() {
    let warns = warnings_for(
        "CREATE TABLE t (id INTEGER PRIMARY KEY);\n\
         LISTEN ch;\n\
         NOTIFY ch, 'msg';",
    );
    assert_eq!(warns.len(), 2);
    assert_lossy_drop(&warns[0], "LISTEN");
    assert_lossy_drop(&warns[1], "NOTIFY");
}

/// An enum's labels live on in every column of the type, so its definition
/// drops nothing.
#[test]
fn create_type_enum_warns_nothing() {
    assert_eq!(warnings_for("CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');"), vec![]);
}

/// The downgrades a translation reports, each as its location, source and
/// target.
fn downgrades_for(pg: &str) -> Vec<(DowngradeLocation, String, String)> {
    downgrades_under(pg, &Pg2SqliteOptions::default())
}

/// The downgrades a translation under `options` reports, each as its
/// location, source and target.
fn downgrades_under(
    pg: &str,
    options: &Pg2SqliteOptions,
) -> Vec<(DowngradeLocation, String, String)> {
    warnings_under(pg, options)
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { location, from, to, .. } => {
                    Some((location, from, to))
                }
                _ => None,
            }
        })
        .collect()
}

/// Where each downgrade a translation reports happened.
fn locations_for(pg: &str) -> Vec<DowngradeLocation> {
    locations_under(pg, &Pg2SqliteOptions::default())
}

/// Where each downgrade a translation under `options` reports happened.
fn locations_under(pg: &str, options: &Pg2SqliteOptions) -> Vec<DowngradeLocation> {
    warnings_under(pg, options)
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { location, .. } => Some(location),
                _ => None,
            }
        })
        .collect()
}

fn locations_under_parserdb(pg: &str, options: &Pg2SqliteOptions) -> Vec<DowngradeLocation> {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_with_report(options)
        .expect("translate")
        .warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::LossyDowngrade { location, .. } => Some(location),
                _ => None,
            }
        })
        .collect()
}

/// The location of a column's downgrade.
fn column(table: &str, column: &str) -> DowngradeLocation {
    DowngradeLocation::Column { table: table.to_owned(), column: column.to_owned() }
}

/// The location of an index's downgrade.
fn index(table: &str, name: &str) -> DowngradeLocation {
    DowngradeLocation::Object(DeclaredObject::Index {
        table: table.to_owned(),
        name: name.to_owned(),
    })
}

/// The location of a downgraded expression held by `object`.
fn expression(object: Option<DeclaredObject>, text: &str) -> DowngradeLocation {
    DowngradeLocation::Expression { object, text: text.to_owned() }
}

/// SQLite has no zone-aware temporal type, so a `timetz` column becomes TEXT
/// holding whatever offset the writer put in it, and its values order as that
/// text rather than as times in UTC.
#[test]
fn a_time_with_time_zone_column_reports_the_zone_it_loses() {
    for (declared, from) in [
        ("TIMETZ", "TIME WITH TIME ZONE"),
        ("TIME WITH TIME ZONE", "TIME WITH TIME ZONE"),
        ("pg_catalog.timetz", "TIME WITH TIME ZONE"),
        ("TIMETZ(3)", "TIME(3) WITH TIME ZONE"),
    ] {
        let downgrades =
            downgrades_for(&format!("CREATE TABLE events (id INT PRIMARY KEY, at {declared});"));
        assert_eq!(downgrades.len(), 1, "{declared} should report one downgrade: {downgrades:?}");
        assert_eq!(downgrades[0].0, column("events", "at"));
        assert_eq!(downgrades[0].1, from, "{declared}");
        assert_eq!(downgrades[0].2, "TEXT");
    }
}

#[test]
fn a_view_table_column_reports_its_downgrade_once() {
    let options = Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .acting_as("app")
        .with_deployment(crate::helpers::deployment::deployment(["app"], []));
    assert_eq!(
        locations_under(
            "CREATE ROLE app;
             CREATE ROLE mover;
             CREATE TABLE events (id INT PRIMARY KEY, at TIMETZ);
             ALTER TABLE events OWNER TO mover;
             CREATE VIEW event_times AS SELECT id, at FROM events;
             ALTER VIEW event_times OWNER TO mover;
             GRANT SELECT ON event_times TO app;
             CREATE TABLE notes (id INT PRIMARY KEY);
             ALTER TABLE notes ADD COLUMN title TEXT;",
            &options,
        ),
        [column("event_times", "at")]
    );
}

#[test]
fn timestamptz_reports_timezone_loss_only_without_stored_text_checks() {
    for (declared, omit_checks) in [
        ("TIMESTAMPTZ", false),
        ("TIMESTAMP WITH TIME ZONE", false),
        ("TIMESTAMPTZ(3)", false),
        ("TIMESTAMPTZ", true),
        ("TIMESTAMP WITH TIME ZONE", true),
    ] {
        let options = if omit_checks {
            Pg2SqliteOptions::default().with_stored_text_checks_omitted()
        } else {
            Pg2SqliteOptions::default()
        };
        let downgrades = downgrades_under(
            &format!("CREATE TABLE events (id INT PRIMARY KEY, at {declared});"),
            &options,
        );
        if omit_checks {
            assert_eq!(downgrades.len(), 1, "{declared} omit_checks={omit_checks} {downgrades:?}");
            assert_eq!(
                downgrades[0].0,
                column("events", "at"),
                "{declared} omit_checks={omit_checks}"
            );
            assert_eq!(downgrades[0].2, "TEXT", "{declared} omit_checks={omit_checks}");
        } else {
            assert!(downgrades.is_empty(), "{declared} omit_checks={omit_checks} {downgrades:?}");
        }
    }
}

/// An operator class names its index, telling apart same-named columns of two
/// tables.
#[test]
fn an_operator_class_downgrade_names_its_index_and_the_class() {
    let downgrades = downgrades_for(
        "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT);
         CREATE TABLE tags (id INT PRIMARY KEY, title TEXT);
         CREATE INDEX notes_title ON notes (title text_pattern_ops);
         CREATE INDEX tags_title ON tags (title text_pattern_ops);",
    );
    assert!(
        downgrades.iter().all(|(_, from, _)| from.contains("text_pattern_ops")),
        "the warning should name the class that was dropped: {downgrades:?}"
    );
    let locations: Vec<_> = downgrades.into_iter().map(|(location, ..)| location).collect();
    assert_eq!(locations, [index("notes", "notes_title"), index("tags", "tags_title")]);
}

/// PostgreSQL refuses an operator class in a `PRIMARY KEY` or `UNIQUE`
/// constraint.
#[test]
fn an_operator_class_in_a_constraint_is_refused() {
    for constraint in ["UNIQUE", "PRIMARY KEY"] {
        let result = Pg2Sqlite::default()
            .sql(&format!(
                "CREATE TABLE notes (title TEXT, {constraint} (title text_pattern_ops));"
            ))
            .expect("parse")
            .translate_with_report(&Pg2SqliteOptions::default());
        assert!(result.is_err(), "{constraint} with an operator class translated: {result:?}");
    }
}

enum ExpectedExpressionLocations {
    Exact(Vec<DowngradeLocation>),
    Owner(Option<DeclaredObject>),
}

fn assert_expression_locations(
    name: &str,
    script: &str,
    audit: bool,
    expected: ExpectedExpressionLocations,
) {
    let options = if audit {
        Pg2SqliteOptions::default().with_rls_audit_table_name("rls_audit")
    } else {
        Pg2SqliteOptions::default()
    };
    let locations = locations_under_parserdb(script, &options);
    match expected {
        ExpectedExpressionLocations::Exact(expected) => assert_eq!(locations, expected, "{name}"),
        ExpectedExpressionLocations::Owner(expected) => {
            let owners: Vec<_> = locations
                .iter()
                .filter_map(|location| {
                    match location {
                        DowngradeLocation::Expression { object, .. } => Some(object),
                        _ => None,
                    }
                })
                .collect();
            assert!(!owners.is_empty(), "{name}");
            assert!(owners.iter().all(|owner| **owner == expected), "{name} {locations:?}");
        }
    }
}

#[test]
fn expression_downgrades_identify_the_owning_object() {
    use ExpectedExpressionLocations as Expected;
    let table = |name: &str| Some(DeclaredObject::Table { name: name.to_owned() });
    for (name, script, audit, expected) in [
        (
            "a_cast_downgrade_in_a_view_names_the_view",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT);
             CREATE VIEW recent AS SELECT CAST(title AS timestamptz) AS at FROM notes;",
            false,
            Expected::Exact(vec![expression(
                Some(DeclaredObject::View { name: "recent".to_owned() }),
                "CAST(title AS TIMESTAMP WITH TIME ZONE)",
            )]),
        ),
        (
            "a_cast_downgrade_in_a_check_names_the_table",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT \
             CHECK (CAST(title AS date) > DATE '2000-01-01'));",
            false,
            Expected::Exact(vec![expression(
                Some(DeclaredObject::Table { name: "notes".to_owned() }),
                "CAST(title AS DATE)",
            )]),
        ),
        (
            "a_cast_downgrade_in_a_partial_index_names_the_index",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT);
             CREATE INDEX dated ON notes (title) WHERE CAST(title AS date) > DATE '2000-01-01';",
            false,
            Expected::Exact(vec![expression(
                Some(DeclaredObject::Index { table: "notes".to_owned(), name: "dated".to_owned() }),
                "CAST(title AS DATE)",
            )]),
        ),
        (
            "a_cast_downgrade_in_a_policy_names_the_policy",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT);
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         CREATE POLICY fresh ON notes FOR SELECT USING (CAST(title AS date) > DATE '2000-01-01');",
            true,
            Expected::Owner(Some(DeclaredObject::Policy {
                table: "notes".to_owned(),
                name: "fresh".to_owned(),
            })),
        ),
        (
            "a_cast_downgrade_in_a_trigger_names_the_trigger",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT, day DATE);
         CREATE FUNCTION stamp() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN NEW.day := CAST(NEW.title AS date); RETURN NEW; END $$;
         CREATE TRIGGER notes_stamp BEFORE INSERT ON notes FOR EACH ROW EXECUTE FUNCTION stamp();",
            false,
            Expected::Owner(Some(DeclaredObject::Trigger {
                table: "notes".to_owned(),
                name: "notes_stamp".to_owned(),
            })),
        ),
        (
            "a_cast_downgrade_in_a_query_names_no_object",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT);
             SELECT CAST(title AS date) FROM notes;",
            false,
            Expected::Exact(vec![expression(None, "CAST(title AS DATE)")]),
        ),
        (
            "a_cast_downgrade_in_a_write_names_the_written_table",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT, at TIMESTAMP);
             CREATE TABLE log (id INT PRIMARY KEY, at TIMESTAMP);
             INSERT INTO log (id, at) SELECT id, CAST(title AS timestamp) FROM notes;
             UPDATE public.notes SET at = CAST(title AS timestamp);
             DELETE FROM log WHERE at < CAST((SELECT title FROM notes LIMIT 1) AS timestamp);
             WITH titled AS (SELECT id, title FROM notes)
             INSERT INTO log (id, at) SELECT id + 100, CAST(title AS timestamp) FROM titled;",
            false,
            Expected::Exact(vec![
                expression(table("log"), "CAST(title AS TIMESTAMP)"),
                expression(table("notes"), "CAST(title AS TIMESTAMP)"),
                expression(table("log"), "CAST((SELECT title FROM notes LIMIT 1) AS TIMESTAMP)"),
                expression(table("log"), "CAST(title AS TIMESTAMP)"),
            ]),
        ),
        (
            "a_cast_downgrade_in_a_write_through_a_view_names_the_view",
            "CREATE TABLE notes (id INT PRIMARY KEY, title TEXT, at TIMESTAMP);
             CREATE VIEW recent AS SELECT id, title, at FROM notes;
             UPDATE recent SET at = CAST(title AS timestamp);",
            false,
            Expected::Exact(vec![expression(
                Some(DeclaredObject::View { name: "recent".to_owned() }),
                "CAST(title AS TIMESTAMP)",
            )]),
        ),
    ] {
        assert_expression_locations(name, script, audit, expected);
    }
}

/// A warning renders each kind of location in its message.
#[test]
fn a_downgrade_location_renders_the_place_it_names() {
    let object = DowngradeLocation::Object;
    let cases = [
        (column("notes", "at"), "notes.at"),
        (index("notes", "dated"), "index dated on notes"),
        (object(DeclaredObject::Table { name: "notes".to_owned() }), "table notes"),
        (object(DeclaredObject::View { name: "recent".to_owned() }), "view recent"),
        (
            object(DeclaredObject::Policy { table: "notes".to_owned(), name: "fresh".to_owned() }),
            "policy fresh on notes",
        ),
        (
            object(DeclaredObject::Trigger { table: "notes".to_owned(), name: "stamp".to_owned() }),
            "trigger stamp on notes",
        ),
        (object(DeclaredObject::Function { name: "dated".to_owned() }), "function dated"),
        (
            expression(
                Some(DeclaredObject::View { name: "recent".to_owned() }),
                "CAST(title AS DATE)",
            ),
            "CAST(title AS DATE) in view recent",
        ),
        (expression(None, "CAST(title AS DATE)"), "CAST(title AS DATE)"),
        (DowngradeLocation::Script, "every connection that writes"),
    ];
    for (location, rendered) in cases {
        let warning = TranslationWarning::LossyDowngrade {
            construct: "CAST".to_owned(),
            from: "a".to_owned(),
            to: "b".to_owned(),
            location,
            reason: "c".to_owned(),
        };
        assert_eq!(warning.to_string(), format!("downgraded CAST at {rendered} from a to b: c"));
    }
}

/// A set the batch keeps is translated for its first caller alone, and a
/// helper called by another names the object calling the outer one. A client
/// may call both helpers, which then name themselves.
#[test]
fn a_downgrade_in_a_table_valued_helper_names_each_object_calling_it() {
    let options = Pg2SqliteOptions::default()
        .acting_as("app")
        .with_session_variable(SessionVariableMapping::new("app.email", "app_email"))
        .with_deployment(crate::helpers::deployment::deployment(
            ["app"],
            [SessionSetting::value("app.email", SettingValue::Scalar(DataType::Text))
                .expect("a custom setting name")],
        ));
    let locations = locations_under(
        "CREATE ROLE app;
         CREATE TABLE grants (note_id INT PRIMARY KEY, email TEXT);
         CREATE TABLE notes (id INT PRIMARY KEY);
         CREATE TABLE tags (id INT PRIMARY KEY, note_id INT);
         CREATE FUNCTION invited() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
         SET search_path = '' AS $$
           SELECT g.note_id FROM public.grants g
           WHERE g.email = lower(current_setting('app.email', true))
         $$;
         CREATE FUNCTION granted() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
         SET search_path = '' AS $$
           SELECT g.note_id FROM public.grants g WHERE g.note_id IN (SELECT public.invited())
         $$;
         GRANT SELECT ON grants, notes, tags TO app;
         ALTER TABLE notes ENABLE ROW LEVEL SECURITY;
         ALTER TABLE tags ENABLE ROW LEVEL SECURITY;
         CREATE POLICY notes_read ON notes FOR SELECT USING (id IN (SELECT granted()));
         CREATE POLICY tags_read ON tags FOR SELECT USING (note_id IN (SELECT granted()));",
        &options,
    );
    let policy = |table: &str, name: &str| {
        DeclaredObject::Policy { table: table.to_owned(), name: name.to_owned() }
    };
    let function = |name: &str| DeclaredObject::Function { name: name.to_owned() };
    let callers = [
        policy("notes", "notes_read"),
        policy("tags", "tags_read"),
        function("invited"),
        function("granted"),
    ]
    .map(|caller| expression(Some(caller), "lower(current_setting('app.email', true))"));
    assert!(locations.iter().all(|location| callers.contains(location)), "{locations:?}");
    assert!(callers.iter().all(|caller| locations.contains(caller)), "{locations:?}");
}

/// Foreign keys are enforced only under a connection setting, which no
/// table, column or index owns.
#[test]
fn the_foreign_key_pragma_downgrade_names_the_script() {
    assert_eq!(
        locations_for(
            "CREATE TABLE notes (id INT PRIMARY KEY);
             CREATE TABLE tags (id INT PRIMARY KEY, note INT REFERENCES notes (id));",
        ),
        [DowngradeLocation::Script]
    );
}

#[test]
fn nested_warning_contract_is_feature_independent() {
    assert_eq!(
        warnings_for("CREATE TABLE labels (value CHAR(3));"),
        vec![TranslationWarning::LossyDowngrade {
            construct: "CHAR".to_string(),
            from: "CHAR(3)".to_string(),
            to: "TEXT".to_string(),
            location: column("labels", "value"),
            reason: "SQLite stores the value as given, so it is no longer blank padded to the declared width."
                .to_string(),
        }]
    );
}
