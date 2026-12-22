//! Test for RLS with multiple permissive policies per operation.
//!
//! Scenario: Multiple SELECT policies on the same table combine with OR,
//! allowing access if ANY policy matches.

use diesel::prelude::*;
use helpers::{set_session_department, set_session_user_id};
use rosetta_uuid::Uuid;

use crate::helpers;

mod schema {
    diesel::table! {
        /// Documents view with RLS filtering based on owner, public, or department.
        documents (id) {
            id -> Binary,
            owner_id -> Binary,
            is_public -> Bool,
            department -> Nullable<Text>,
            title -> Text,
        }
    }
}

use schema::documents;

#[derive(Queryable, Insertable, Selectable, Debug, Clone)]
#[diesel(table_name = documents)]
struct Document {
    id: Vec<u8>,
    owner_id: Vec<u8>,
    is_public: bool,
    department: Option<String>,
    title: String,
}

/// The `rls_multiple_policies.sql` fixture under the `authenticated` role,
/// fully granted.
const SQL: &str = concat!(
    "CREATE ROLE authenticated;\n",
    include_str!("../fixtures/rls_multiple_policies.sql"),
    "\nGRANT SELECT, INSERT, UPDATE, DELETE ON ALL TABLES IN SCHEMA public TO authenticated;",
);

fn translate_and_setup() -> diesel::SqliteConnection {
    helpers::apply_translated_ddl(SQL, &helpers::rls::options("authenticated", true))
}

#[test]
fn test_user_sees_union_of_all_matching() -> Result<(), Box<dyn std::error::Error>> {
    let mut connection = translate_and_setup();

    let alice = Uuid::new_v4();
    let bob = Uuid::new_v4();
    let charlie = Uuid::new_v4();

    // Alice creates her private doc
    set_session_user_id(&alice);
    set_session_department(Some("engineering"));
    diesel::insert_into(documents::table)
        .values(Document {
            id: Uuid::new_v4().as_bytes().to_vec(),
            owner_id: alice.as_bytes().to_vec(),
            is_public: false,
            department: None,
            title: "Alice's Private".to_string(),
        })
        .execute(&mut connection)?;

    // Bob creates a public doc
    set_session_user_id(&bob);
    set_session_department(None);
    diesel::insert_into(documents::table)
        .values(Document {
            id: Uuid::new_v4().as_bytes().to_vec(),
            owner_id: bob.as_bytes().to_vec(),
            is_public: true,
            department: None,
            title: "Bob's Public".to_string(),
        })
        .execute(&mut connection)?;

    // Charlie creates an engineering department doc
    set_session_user_id(&charlie);
    set_session_department(Some("engineering"));
    diesel::insert_into(documents::table)
        .values(Document {
            id: Uuid::new_v4().as_bytes().to_vec(),
            owner_id: charlie.as_bytes().to_vec(),
            is_public: false,
            department: Some("engineering".to_string()),
            title: "Engineering Team Doc".to_string(),
        })
        .execute(&mut connection)?;

    // Alice in engineering should see:
    // 1. Her own private doc (owner policy)
    // 2. Bob's public doc (public policy)
    // 3. Charlie's engineering doc (department policy)
    set_session_user_id(&alice);
    set_session_department(Some("engineering"));
    let visible = documents::table.select(Document::as_select()).load(&mut connection)?;
    assert_eq!(visible.len(), 3, "Alice should see 3 documents");

    let titles: Vec<_> = visible.iter().map(|d| d.title.as_str()).collect();
    assert!(titles.contains(&"Alice's Private"));
    assert!(titles.contains(&"Bob's Public"));
    assert!(titles.contains(&"Engineering Team Doc"));

    // Bob with no department should see:
    // 1. His own public doc (owner policy)
    // 2. Alice's private doc? No - it's not public and not his
    // So Bob sees only his public doc
    set_session_user_id(&bob);
    set_session_department(None);
    let visible = documents::table.select(Document::as_select()).load(&mut connection)?;
    assert_eq!(visible.len(), 1, "Bob should see 1 document (his own public)");
    assert_eq!(visible[0].title, "Bob's Public");

    Ok(())
}

// --- a FOR SELECT policy must OR with a FOR ALL policy on the read path ----

mod select_plus_for_all {
    use diesel::prelude::*;
    use pg2sqlite::prelude::Pg2SqliteOptions;

    use crate::helpers::catalogs::BothCatalogs;

    diesel::table! {
        /// The RLS backing table the translator emits for `mix1`.
        mix1_rls (id) {
            id -> Integer,
            owner -> Text,
        }
    }

    diesel::table! {
        /// The policy view the translator emits under the declared name.
        mix1 (id) {
            id -> Integer,
            owner -> Text,
        }
    }

    #[derive(Insertable)]
    #[diesel(table_name = mix1_rls)]
    struct Mix1Row {
        id: i32,
        owner: String,
    }

    const SCHEMA: &str = "\
CREATE TABLE mix1 (
    id INTEGER PRIMARY KEY,
    owner TEXT NOT NULL
);
ALTER TABLE mix1 ENABLE ROW LEVEL SECURITY;
CREATE POLICY mix1_sel ON mix1 FOR SELECT USING (true);
CREATE POLICY mix1_all ON mix1 FOR ALL USING (owner = 'alice');
";

    /// PostgreSQL ORs permissive policies, and both policies here are
    /// permissive and apply to SELECT, so every row is visible. The seed
    /// plays the system-load role, so triggers are applied after it, which
    /// mirrors the triggers-disabled authoritative-load contract.
    #[test]
    fn a_select_policy_and_a_for_all_policy_or_on_the_read_path() {
        let options = Pg2SqliteOptions::default().with_rls_audit_table_name("rls_violations");
        let statements = BothCatalogs::default()
            .sql(SCHEMA)
            .expect("parse")
            .translate(&options)
            .expect("translate")
            .into_vec();
        let mut connection = SqliteConnection::establish(":memory:").expect("open db");
        let (triggers, base): (Vec<_>, Vec<_>) = statements
            .iter()
            .map(ToString::to_string)
            .partition(|s| s.starts_with("CREATE TRIGGER"));
        for statement in &base {
            // Translated DDL (CREATE TABLE / VIEW), which the typed DSL
            // cannot express.
            diesel::sql_query(statement.clone()).execute(&mut connection).expect("apply DDL");
        }
        diesel::insert_into(mix1_rls::table)
            .values(&[
                Mix1Row { id: 1, owner: "alice".to_owned() },
                Mix1Row { id: 2, owner: "bob".to_owned() },
            ])
            .execute(&mut connection)
            .expect("seed the backing table");
        for statement in &triggers {
            diesel::sql_query(statement.clone()).execute(&mut connection).expect("apply triggers");
        }
        let visible: i64 =
            mix1::table.count().get_result(&mut connection).expect("count through the policy view");
        assert_eq!(
            visible, 2,
            "PostgreSQL ORs the permissive SELECT and FOR ALL policies, so both rows are visible"
        );
    }
}
