//! Tests for plpgsql function arm recursion into parameters, filter, over,
//! and within_group clauses.

use helpers::translate_sql;
use pg2sqlite::prelude::{Pg2SqliteOptions, UuidRepresentation};

use crate::helpers;

#[test]
fn plpgsql_trigger_translates_union_all_body() {
    let options = Pg2SqliteOptions::default()
        .with_uuid_representation(UuidRepresentation::Blob)
        .with_uuid_function_name("uuid");
    let raw = r#"
        CREATE TABLE log (id UUID, msg TEXT);
        CREATE OR REPLACE FUNCTION union_test()
        RETURNS TRIGGER AS $$
        BEGIN
            INSERT INTO log (id, msg)
            SELECT gen_random_uuid(), 'insert'
            UNION ALL
            SELECT gen_random_uuid(), 'duplicate';
            RETURN NEW;
        END;
        $$ LANGUAGE plpgsql;
        CREATE TRIGGER union_trigger
            AFTER INSERT ON log
            FOR EACH ROW
            EXECUTE FUNCTION union_test();
        "#;
    let sql = translate_sql(raw, &options).unwrap();
    let lower = sql.to_lowercase();
    let count = lower.matches("uuid()").count();
    assert!(
        count >= 2,
        "expected at least 2 uuid() occurrences in UNION ALL body, got {count}: {sql}"
    );
    let stmts = helpers::translate_pg(raw, &options).unwrap();
    helpers::apply_bare_statements(&stmts);
}
