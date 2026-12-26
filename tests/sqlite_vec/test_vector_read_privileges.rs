//! The `vec0` index of a vector column the acting role may not read, refused
//! while SQLite prepares the query naming it.

use diesel::connection::SimpleConnection;
use pg2sqlite::prelude::Pg2SqliteOptions;
use pg2sqlite_runtime::statement_refusals::Authorizer;
use sql_traits::structs::Deployment;

use crate::{
    helpers::{acting::ActingAs, catalogs::BothCatalogs},
    support::apply_vec_statements,
};

const SCHEMA: &str = "
CREATE ROLE gateway; CREATE ROLE alice; CREATE ROLE bob;
CREATE EXTENSION vector;
CREATE TABLE items (id INT PRIMARY KEY, label TEXT, embedding vector(2));
GRANT SELECT ON items TO alice;
GRANT SELECT (id, label) ON items TO bob;";

#[test]
fn a_role_reads_no_vector_index_of_a_column_it_may_not_read() {
    for (role, reads) in [("alice", true), ("bob", false)] {
        let options = Pg2SqliteOptions::default()
            .with_deployment(
                Deployment::new("gateway", ["alice", "bob"], []).expect("a deployment"),
            )
            .acting_as(role)
            .with_rls_audit_table_name("rls_audit");
        let script = BothCatalogs::default()
            .sql(SCHEMA)
            .expect("parse")
            .translate(&options)
            .unwrap_or_else(|error| panic!("{role}: {error}"));
        let statements: Vec<String> = script.iter().map(ToString::to_string).collect();
        let mut connection = apply_vec_statements(&statements);
        let authorizer = Authorizer::load(&mut connection, role).expect("the record");
        authorizer.install(&mut connection);
        for query in [
            "SELECT count(*) FROM items_embedding_vec",
            "SELECT id_id FROM items_embedding_vec WHERE embedding MATCH '[1, 0]' AND k = 1",
        ] {
            let ran = connection.batch_execute(query);
            let refused = ran.as_ref().err().map(|error| authorizer.refusal(error));
            let expected =
                (!reads).then(|| Some("42501: permission denied for table items".to_owned()));
            assert_eq!(refused, expected, "{role}: {query}: {ran:?}");
        }
        connection.batch_execute("SELECT id, label FROM items").expect("the readable columns");
    }
}
