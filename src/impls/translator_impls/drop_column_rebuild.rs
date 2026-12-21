//! Table names and the declarations rebuilt from the catalog.

use sql_traits::{
    structs::{ConstraintDeferral, SequenceParameters, TargetName},
    traits::{
        CheckConstraintLike, ColumnCollation, ColumnLike, DataTypeLike, DatabaseLike,
        ForeignKeyLike, IdentityGeneration, IndexLike, SequenceLike, TableIndexLike, TableLike,
        UniqueIndexLike, UserDefinedTypeLike,
    },
};
use sqlparser::ast::{
    CheckConstraint, ColumnDef, ColumnOption, ColumnOptionDef, ConstraintCharacteristics,
    ConstraintReferenceMatchKind, CreateTable, CreateTableOptions, DataType, DeferrableInitial,
    Expr, ForeignKeyConstraint, GeneratedAs, Ident, IndexColumn, KeyOrIndexDisplay,
    NullsDistinctOption, ObjectName, OrderByExpr, OrderByOptions, PrimaryKeyConstraint,
    ReferentialAction, SequenceOptions, SqlOption, TableConstraint, UniqueConstraint,
};

#[cfg(not(feature = "std"))]
use crate::no_std::prelude::*;
use crate::{
    errors::Error,
    impls::{
        ast_builder::blank_create_table,
        function_helpers::number_literal,
        object_name::{
            declared_column_ident, last_ident_value_or_display, quoted_ident, stored_table_name,
            target_object_name, written_ident,
        },
        translator_impls::{create_table::TableKind, table_constraint::exclusion_refusal},
        type_kind::TypeKind,
    },
};

/// The name SQLite files an object under, which folds ASCII case.
pub(crate) fn fold(name: &ObjectName) -> String {
    last_ident_value_or_display(name).to_ascii_lowercase()
}

type Table<DB> = <DB as DatabaseLike>::Table;
type Column<DB> = <DB as DatabaseLike>::Column;

/// The `CREATE TABLE` the catalog holds for `table`, with its serial columns
/// declared serial.
///
/// The statement carries what the catalog keeps of the table, so a clause
/// PostgreSQL applies once and forgets, such as `LIKE`, the query of `CREATE
/// TABLE ... AS` or a written default such as `NOT DEFERRABLE`, leaves no
/// trace, and every constraint is a table constraint.
///
/// # Errors
///
/// Returns the refusal of a table SQLite has no form for, inheriting,
/// typed, partitioned, a partition or one with an exclusion constraint, and
/// the lookup errors reading the table.
pub(crate) fn as_declared<DB: sql_traits::traits::DatabaseLike>(
    table: &Table<DB>,
    schema: &DB,
) -> Result<CreateTable, Error> {
    let name = stored_table_name(table);
    refuse_unbuildable(table, &name, schema)?;
    let mut declared = blank_create_table(name);
    declared.temporary = table.is_temporary();
    declared.unlogged = table.is_unlogged();
    let parameters: Vec<SqlOption> = table
        .storage_parameters()
        .map(|(key, value)| {
            SqlOption::KeyValue {
                key: ObjectName::from(vec![Ident::new(key)]),
                value: Expr::Identifier(Ident::new(value)),
            }
        })
        .collect();
    if !parameters.is_empty() {
        declared.table_options = CreateTableOptions::With(parameters);
    }
    for column in table.columns(schema)? {
        declared.columns.push(column_def(column, schema)?);
    }
    for index in table.unique_indices(schema)? {
        declared.constraints.push(unique_constraint(index, schema)?);
    }
    for key in table.foreign_keys(schema)? {
        declared.constraints.push(foreign_key_constraint(key, schema)?);
    }
    for check in table.check_constraints(schema)? {
        declared.constraints.push(TableConstraint::Check(CheckConstraint {
            name: check.constraint_name(schema)?.map(|name| quoted_ident(&name)),
            expr: Box::new(check.expression(schema).clone()),
            no_inherit: check.no_inherit(),
            enforced: (!check.is_enforced()).then_some(false),
            on_conflict: None,
        }));
    }
    Ok(declared)
}

/// Refuses `table`, stored as `name`, when SQLite has no form for it, as
/// inheriting, typed, partitioned, a partition or holding an exclusion
/// constraint.
fn refuse_unbuildable<DB: sql_traits::traits::DatabaseLike>(
    table: &Table<DB>,
    name: &ObjectName,
    schema: &DB,
) -> Result<(), Error> {
    let of_type = table.of_type(schema)?.map(|of_type| {
        let target = TargetName::new(of_type.name(), of_type.name_is_quoted());
        target_object_name(&match of_type.schema() {
            Some(qualifier) => target.with_schema(qualifier, of_type.schema_is_quoted()),
            None => target,
        })
    });
    let kind = if table.inherits_from(schema)?.next().is_some() {
        Some(TableKind::Inheriting)
    } else if table.partition_root(schema)?.is_some() {
        Some(TableKind::Partition)
    } else if let Some(of_type) = &of_type {
        Some(TableKind::Typed(of_type))
    } else if table.partition_strategy().is_some() {
        Some(TableKind::Partitioned)
    } else {
        None
    };
    if let Some(kind) = kind {
        return Err(kind.refusal(name));
    }
    if let Some(exclusion) = table.exclusion_indices(schema)?.next() {
        let constraint = exclusion.constraint_name(schema)?.unwrap_or_default();
        return Err(exclusion_refusal(&format_args!("EXCLUDE constraint {constraint}")));
    }
    Ok(())
}

/// The `PRIMARY KEY` or `UNIQUE` table constraint `index` declares.
fn unique_constraint<DB: sql_traits::traits::DatabaseLike>(
    index: &<DB as DatabaseLike>::UniqueIndex,
    schema: &DB,
) -> Result<TableConstraint, Error> {
    let name = index.constraint_name(schema)?.map(|name| quoted_ident(&name));
    let columns = index
        .columns(schema)?
        .map(|column| {
            IndexColumn {
                column: OrderByExpr {
                    expr: Expr::Identifier(declared_column_ident(column)),
                    options: OrderByOptions { sort: None, nulls_first: None },
                    with_fill: None,
                },
                operator_class: None,
            }
        })
        .collect();
    let include = index.include_columns(schema)?.map(declared_column_ident).collect();
    let characteristics = characteristics(index.deferral(schema), true);
    Ok(if index.is_primary_key(schema)? {
        TableConstraint::PrimaryKey(PrimaryKeyConstraint {
            name,
            index_name: None,
            index_type: None,
            columns,
            include,
            index_options: Vec::new(),
            characteristics,
            on_conflict: None,
        })
    } else {
        TableConstraint::Unique(UniqueConstraint {
            name,
            index_name: None,
            index_type_display: KeyOrIndexDisplay::None,
            index_type: None,
            columns,
            include,
            index_options: Vec::new(),
            characteristics,
            nulls_distinct: if index.nulls_distinct() {
                NullsDistinctOption::None
            } else {
                NullsDistinctOption::NotDistinct
            },
            on_conflict: None,
        })
    })
}

/// The `FOREIGN KEY` table constraint `key` declares, its defaults left
/// unwritten.
fn foreign_key_constraint<DB: sql_traits::traits::DatabaseLike>(
    key: &<DB as DatabaseLike>::ForeignKey,
    schema: &DB,
) -> Result<TableConstraint, Error> {
    let action = |action| (action != ReferentialAction::NoAction).then_some(action);
    Ok(TableConstraint::ForeignKey(ForeignKeyConstraint {
        name: key.constraint_name(schema)?.map(|name| quoted_ident(&name)),
        index_name: None,
        columns: key.host_columns(schema)?.map(declared_column_ident).collect(),
        foreign_table: target_object_name(&key.referenced_table_name()),
        referred_columns: key
            .referenced_column_names()
            .map(|(name, quoted)| written_ident(name, quoted))
            .collect(),
        on_delete: action(key.on_delete(schema)),
        on_update: action(key.on_update(schema)),
        match_kind: Some(key.match_kind(schema))
            .filter(|kind| *kind != ConstraintReferenceMatchKind::Simple),
        characteristics: characteristics(key.deferral(schema), key.is_enforced(schema)),
    }))
}

/// The characteristics a constraint with `deferral` declares, none for the
/// default PostgreSQL stores alike with and without a written clause.
fn characteristics(
    deferral: ConstraintDeferral,
    enforced: bool,
) -> Option<ConstraintCharacteristics> {
    let initially = match deferral {
        ConstraintDeferral::NotDeferrable => None,
        ConstraintDeferral::InitiallyImmediate => Some(DeferrableInitial::Immediate),
        ConstraintDeferral::InitiallyDeferred => Some(DeferrableInitial::Deferred),
    };
    (initially.is_some() || !enforced).then_some(ConstraintCharacteristics {
        deferrable: initially.map(|_| true),
        initially,
        enforced: (!enforced).then_some(false),
    })
}

/// The declaration of `column`, a serial one as `serial`.
fn column_def<DB: sql_traits::traits::DatabaseLike>(
    column: &Column<DB>,
    schema: &DB,
) -> Result<ColumnDef, Error> {
    let serial = column.is_serial(schema);
    let data_type = if serial {
        DataType::Custom(ObjectName::from(vec![Ident::new("serial")]), Vec::new())
    } else {
        column.data_type(schema).spelled(schema).into_owned()
    };
    let mut options = Vec::new();
    let mut push = |name: Option<Ident>, option| options.push(ColumnOptionDef { name, option });
    if let ColumnCollation::Named(collation) = column.collation(schema)? {
        push(None, ColumnOption::Collation(target_object_name(collation.name())));
    }
    if !column.is_nullable(schema)? {
        let name = column.not_null_constraint_name(schema)?.map(|name| quoted_ident(&name));
        push(name, ColumnOption::NotNull);
    }
    if let Some(default) = column.default_expression().filter(|_| !serial) {
        push(None, ColumnOption::Default(default.clone()));
    }
    if let Some(expression) = column.generation_expression() {
        push(
            None,
            ColumnOption::Generated {
                generated_as: GeneratedAs::Always,
                sequence_options: None,
                generation_expr: Some(expression.clone()),
                generation_expr_mode: column.generation_storage(schema),
                generated_keyword: true,
            },
        );
    }
    if let Some(generation) = column.identity_generation(schema) {
        let sequence_options = column
            .identity_sequence(schema)
            .map(|sequence| {
                unlike_defaults(sequence.parameters(), column.data_type(schema), schema)
            })
            .filter(|options| !options.is_empty());
        push(
            None,
            ColumnOption::Generated {
                generated_as: match generation {
                    IdentityGeneration::Always => GeneratedAs::Always,
                    IdentityGeneration::ByDefault => GeneratedAs::ByDefault,
                },
                sequence_options,
                generation_expr: None,
                generation_expr_mode: None,
                generated_keyword: true,
            },
        );
    }
    Ok(ColumnDef { name: declared_column_ident(column), data_type, options })
}

/// The options of an identity sequence with `parameters` that differ from
/// the ones PostgreSQL gives the sequence of an identity column of
/// `data_type` declaring none.
///
/// The defaults follow the column type, since a `LIKE ... INCLUDING
/// IDENTITY` copy keeps the maximum of its source in a `bigint` sequence.
fn unlike_defaults<DB: sql_traits::traits::DatabaseLike>(
    parameters: SequenceParameters,
    data_type: &DB::DataType,
    schema: &DB,
) -> Vec<SequenceOptions> {
    let number = |value: i64| number_literal(&value.to_string());
    let type_max = matches!(
        TypeKind::of(data_type, schema),
        TypeKind::Integer(width) if width.max() == parameters.max_value()
    );
    let mut options = Vec::new();
    if parameters.increment() != 1 {
        options.push(SequenceOptions::IncrementBy(number(parameters.increment()), true));
    }
    if parameters.min_value() != 1 {
        options.push(SequenceOptions::MinValue(Some(number(parameters.min_value()))));
    }
    if !type_max {
        options.push(SequenceOptions::MaxValue(Some(number(parameters.max_value()))));
    }
    if parameters.start() != 1 {
        options.push(SequenceOptions::StartWith(number(parameters.start()), true));
    }
    if parameters.cache() != 1 {
        options.push(SequenceOptions::Cache(number(parameters.cache())));
    }
    if parameters.cycles() {
        options.push(SequenceOptions::Cycle(false));
    }
    options
}

#[cfg(all(test, feature = "std"))]
mod tests {
    use sql_traits::{structs::ParserDB, traits::DatabaseLike};
    use sqlparser::{ast::SqliteTableOption, dialect::PostgreSqlDialect};

    use super::*;
    use crate::{
        options::{Pg2SqliteOptions, TranslationContext},
        traits::translator::TranslatorWithContext,
    };

    #[test]
    fn a_table_written_with_like_or_as_translates_to_a_strict_table_of_its_columns() {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE notes (id INT PRIMARY KEY, body TEXT NOT NULL);
             CREATE TABLE liked (LIKE notes);
             CREATE TABLE copied AS SELECT id, body FROM notes;
             CREATE TABLE emptied AS SELECT id, body FROM notes WITH NO DATA;",
        )
        .expect("schema");
        for name in ["liked", "copied", "emptied"] {
            let translated = rebuilt(&schema, name).expect(name);
            let columns: Vec<&str> =
                translated.columns.iter().map(|column| column.name.value.as_str()).collect();
            assert_eq!(columns, ["id", "body"], "{name}");
            assert!(translated.query.is_none(), "{name}: {translated}");
            assert_eq!(
                translated.sqlite_table_options.options,
                [SqliteTableOption::Strict],
                "{name}: {translated}"
            );
        }
    }

    /// The stored table `name` of `schema`.
    fn stored<'s>(schema: &'s ParserDB, name: &str) -> &'s Table<ParserDB> {
        schema.tables().find(|table| table.table_name() == name).expect("stored table")
    }

    /// The translation of the rebuilt `name` of `schema`.
    fn rebuilt(schema: &ParserDB, name: &str) -> Result<CreateTable, Error> {
        let options = Pg2SqliteOptions::default();
        let context = TranslationContext::new(&options);
        as_declared(stored(schema, name), schema)
            .and_then(|declared| declared.translate_with_warnings(schema, &context, &mut |_| {}))
    }

    #[test]
    fn a_rebuilt_table_omits_only_unenforced_checks() {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE checks (id INT PRIMARY KEY CHECK (id > 0),
             value INT CHECK (value > 0) NOT ENFORCED,
             CHECK (value < 0) NOT ENFORCED);",
        )
        .unwrap();
        let declared = as_declared(stored(&schema, "checks"), &schema).unwrap();
        assert_eq!(
            declared.constraints.iter().filter(|constraint| {
                matches!(constraint, TableConstraint::Check(check) if check.enforced == Some(false))
            }).count(),
            2
        );
        let translated = rebuilt(&schema, "checks").unwrap().to_string();
        assert!(translated.contains("CHECK (id > 0)"), "{translated}");
        assert!(!translated.contains("CHECK (value > 0)"), "{translated}");
        assert!(!translated.contains("CHECK (value < 0)"), "{translated}");
        assert!(!translated.contains("ENFORCED"), "{translated}");
    }

    #[test]
    fn a_rebuilt_table_declares_what_the_catalog_holds() {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            r#"CREATE TABLE stored (
                 id INT PRIMARY KEY,
                 code TEXT COLLATE "C" NOT NULL,
                 doubled INT GENERATED ALWAYS AS (id * 2) STORED,
                 UNIQUE NULLS NOT DISTINCT (code)
               ) WITH (fillfactor = 70);
               CREATE TABLE deferred (
                 id INT PRIMARY KEY,
                 parent INT REFERENCES deferred (id) DEFERRABLE INITIALLY DEFERRED
               );
               CREATE TABLE counted (
                 id INT GENERATED BY DEFAULT AS IDENTITY
                   (INCREMENT BY 2 MINVALUE 0 MAXVALUE 1000 START WITH 3 CACHE 10 CYCLE)
                   PRIMARY KEY
               );
               CREATE TABLE small_counted (id SMALLINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY);
               CREATE TABLE big_counted (id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY);"#,
        )
        .expect("schema");
        for (name, expected) in [
            (
                "stored",
                r#"CREATE TABLE stored (id INT CONSTRAINT stored_id_not_null NOT NULL, code TEXT COLLATE "C" CONSTRAINT stored_code_not_null NOT NULL, doubled INT GENERATED ALWAYS AS (id * 2) STORED, CONSTRAINT stored_pkey PRIMARY KEY (id), CONSTRAINT stored_code_key UNIQUE NULLS NOT DISTINCT (code)) WITH (fillfactor = 70)"#,
            ),
            (
                "deferred",
                "CREATE TABLE deferred (id INT CONSTRAINT deferred_id_not_null NOT NULL, parent INT, CONSTRAINT deferred_pkey PRIMARY KEY (id), CONSTRAINT deferred_parent_fkey FOREIGN KEY (parent) REFERENCES deferred(id) DEFERRABLE INITIALLY DEFERRED)",
            ),
            (
                "counted",
                "CREATE TABLE counted (id INT CONSTRAINT counted_id_not_null NOT NULL GENERATED BY DEFAULT AS IDENTITY ( INCREMENT BY 2 MINVALUE 0 MAXVALUE 1000 START WITH 3 CACHE 10 CYCLE ), CONSTRAINT counted_pkey PRIMARY KEY (id))",
            ),
            (
                "small_counted",
                "CREATE TABLE small_counted (id SMALLINT CONSTRAINT small_counted_id_not_null NOT NULL GENERATED ALWAYS AS IDENTITY, CONSTRAINT small_counted_pkey PRIMARY KEY (id))",
            ),
            (
                "big_counted",
                "CREATE TABLE big_counted (id BIGINT CONSTRAINT big_counted_id_not_null NOT NULL GENERATED ALWAYS AS IDENTITY, CONSTRAINT big_counted_pkey PRIMARY KEY (id))",
            ),
        ] {
            let declared = as_declared(stored(&schema, name), &schema).expect(name);
            assert_eq!(declared.to_string(), expected, "{name}");
        }
    }

    #[test]
    fn a_rebuilt_table_sqlite_has_no_form_for_is_refused() {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE parent (id INT);
             CREATE TABLE child () INHERITS (parent);
             CREATE TYPE pair AS (a INT);
             CREATE SCHEMA app;
             CREATE TYPE app.pair AS (a INT);
             CREATE TABLE typed OF pair;
             CREATE TABLE app_typed OF app.pair;
             CREATE TABLE booked (
               room INT,
               during TSRANGE,
               CONSTRAINT no_overlap EXCLUDE USING gist (during WITH &&)
             );",
        )
        .expect("schema");
        for (name, expected) in [
            ("child", "INHERITS"),
            ("typed", "OF pair "),
            ("app_typed", "OF app.pair "),
            ("booked", "EXCLUDE constraint no_overlap"),
        ] {
            let refusal = as_declared(stored(&schema, name), &schema).expect_err(name).to_string();
            assert!(refusal.contains(expected), "{name}: {refusal}");
        }
    }

    #[test]
    fn a_rebuilt_table_refuses_only_what_the_catalog_holds() {
        let schema = ParserDB::parse(
            &PostgreSqlDialect {},
            "CREATE TABLE spelled (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 1) PRIMARY KEY);
             CREATE TABLE started (id INTEGER GENERATED ALWAYS AS IDENTITY (START WITH 5) PRIMARY KEY);
             CREATE TABLE keyed (id INT PRIMARY KEY NOT DEFERRABLE);
             CREATE TABLE unique_immediate (id INT UNIQUE NOT DEFERRABLE INITIALLY IMMEDIATE);",
        )
        .expect("schema");
        for name in ["spelled", "keyed", "unique_immediate"] {
            rebuilt(&schema, name).expect(name);
        }
        let refusal = rebuilt(&schema, "started").expect_err("START WITH 5 is refused").to_string();
        assert!(refusal.contains("GENERATED AS IDENTITY"), "{refusal}");
    }
}
