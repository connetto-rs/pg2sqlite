//! Test checks for enforcing NOT NULL on primary keys.

use pg2sqlite::prelude::*;

use crate::helpers::catalogs::BothCatalogs;

#[test]
fn test_pk_composite() {
    let sql = "
    CREATE TABLE test_composite (
        id1 INT,
        id2 TEXT,
        PRIMARY KEY (id1, id2)
    );
    ";
    let translator = BothCatalogs::default().sql(sql).unwrap();
    let translated = translator.translate(&Pg2SqliteOptions::default()).unwrap().into_vec();
    assert_eq!(translated.len(), 2, "the script leads with the dialect pragma");
    assert_eq!(
        translated[1].to_string(),
        "CREATE TABLE test_composite (id1 INTEGER CHECK (id1 BETWEEN -2147483648 AND \
         2147483647) NOT NULL, id2 TEXT NOT NULL, PRIMARY KEY (id1, id2)) STRICT"
    );
}
