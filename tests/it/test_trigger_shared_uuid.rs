//! Generated assignments share one stored UUID across multiple `INSERT`s.

use diesel::prelude::*;
use helpers::establish_connection;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::{helpers, helpers::catalogs::BothCatalogs};

// Schema definitions for test tables
diesel::table! {
    /// Entities table with UUID primary key.
    entities (id) {
        /// Entity ID (UUID stored as BLOB).
        id -> Binary,
        /// Entity name.
        name -> Text,
    }
}

diesel::table! {
    /// Ownables table with UUID primary key referencing entities.
    ownables (id) {
        /// Ownable ID (UUID stored as BLOB), references entities(id).
        id -> Binary,
        /// Owner name.
        owner -> Text,
    }
}

diesel::table! {
    /// Staging table for triggering entity creation.
    entity_staging (rowid) {
        /// SQLite rowid.
        rowid -> Integer,
        /// Entity name.
        name -> Text,
        /// Owner name.
        owner -> Text,
    }
}

diesel::allow_tables_to_appear_in_same_query!(entities, ownables, entity_staging);

#[derive(Queryable, Selectable)]
#[diesel(table_name = entities)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Entity {
    /// Entity ID (UUID stored as BLOB).
    id: Vec<u8>,
    /// Entity name.
    #[allow(dead_code)]
    name: String,
}

#[derive(Queryable, Selectable)]
#[diesel(table_name = ownables)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct Ownable {
    /// Ownable ID (UUID stored as BLOB), references entities(id).
    id: Vec<u8>,
    /// Owner name.
    #[allow(dead_code)]
    owner: String,
}

/// A staging table insert.
#[derive(Insertable)]
#[diesel(table_name = entity_staging)]
#[diesel(check_for_backend(diesel::sqlite::Sqlite))]
struct EntityStagingInsert {
    /// Entity name.
    name: String,
    /// Owner name.
    owner: String,
}

/// Test that the translated trigger actually works in SQLite.
/// This validates that:
/// 1. The same UUID is used in both tables (entities and ownables)
/// 2. Foreign key constraints are satisfied
#[test]
fn test_trigger_shared_uuid_works_in_sqlite() {
    let pg_sql = "
        CREATE TABLE entities (
            id UUID PRIMARY KEY DEFAULT uuidv7(),
            name TEXT NOT NULL
        );

        CREATE TABLE ownables (
            id UUID PRIMARY KEY REFERENCES entities(id),
            owner TEXT NOT NULL
        );

        CREATE OR REPLACE FUNCTION create_entity_with_ownable()
        RETURNS TRIGGER AS $$
        DECLARE
            v_new_id UUID;
        BEGIN
            v_new_id := uuidv7();

            INSERT INTO entities (id, name) VALUES (v_new_id, NEW.name);
            INSERT INTO ownables (id, owner) VALUES (v_new_id, NEW.owner);

            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;

        -- This trigger runs on a staging table to create both entity and ownable
        CREATE TABLE entity_staging (
            name TEXT NOT NULL,
            owner TEXT NOT NULL
        );

        CREATE TRIGGER trigger_create_entity_ownable
            AFTER INSERT ON entity_staging
            FOR EACH ROW
            EXECUTE FUNCTION create_entity_with_ownable();
    ";

    let options = Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_v7_function_name("uuidv7");

    let translated =
        BothCatalogs::default().sql(pg_sql).unwrap().translate(&options).unwrap().into_vec();

    // Snapshot the translated SQL for consistency checking
    let translated_sql = translated.iter().map(ToString::to_string).collect::<Vec<_>>().join("\n");
    insta::assert_snapshot!("trigger_shared_uuid_works_in_sqlite", translated_sql);

    // Execute the translated schema
    let mut conn = establish_connection();
    for stmt in &translated {
        diesel::sql_query(stmt.to_string())
            .execute(&mut conn)
            .expect("Failed to execute statement");
    }

    // Insert via the staging table, which should trigger both INSERTs
    diesel::insert_into(entity_staging::table)
        .values(&EntityStagingInsert {
            name: "test_entity".to_string(),
            owner: "alice".to_string(),
        })
        .execute(&mut conn)
        .expect("Failed to insert into staging table");

    // Verify both tables have a row
    let entity_count: i64 = entities::table.count().get_result(&mut conn).unwrap();
    assert_eq!(entity_count, 1, "Expected 1 entity");

    let ownable_count: i64 = ownables::table.count().get_result(&mut conn).unwrap();
    assert_eq!(ownable_count, 1, "Expected 1 ownable");

    // Most importantly: verify they have the SAME UUID
    let entity: Entity = entities::table.select(Entity::as_select()).first(&mut conn).unwrap();
    let ownable: Ownable = ownables::table.select(Ownable::as_select()).first(&mut conn).unwrap();

    assert_eq!(entity.id, ownable.id, "Entity and ownable should have the same UUID");
}
