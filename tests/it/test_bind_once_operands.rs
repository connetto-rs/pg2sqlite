//! Operands a lowering names more than once, with translated SQL run raw as the
//! output under test.

use diesel::{QueryableByName, prelude::*, sql_query, sql_types::BigInt};
use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions};

use crate::helpers::catalogs::BothCatalogs;

#[derive(QueryableByName)]
struct Row {
    #[diesel(sql_type = BigInt)]
    r: i64,
}

fn translate(pg: &str, options: &Pg2SqliteOptions) -> Vec<String> {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(options)
        .expect("translate")
        .into_vec()
        .into_iter()
        .filter(|statement| !statement.starts_with("PRAGMA"))
        .collect()
}

#[test]
fn chained_xor_grows_linearly_and_answers() {
    let source =
        format!("SELECT {} AS r", (1..=12).map(|n| n.to_string()).collect::<Vec<_>>().join(" # "));
    let statements = translate(&source, &Pg2SqliteOptions::default());
    let emitted = statements.last().expect("a query");
    assert!(
        emitted.len() < 40 * source.len(),
        "{} bytes for {} source bytes",
        emitted.len(),
        source.len()
    );
    let mut connection = SqliteConnection::establish(":memory:").expect("connect");
    let value = sql_query(emitted).get_result::<Row>(&mut connection).expect("run").r;
    assert_eq!(value, 12);
}

#[test]
fn queries_refuse_a_repeated_volatile_operand() {
    let message = refusal_parserdb("SELECT random() # 7 AS r;");
    assert!(message.contains("reads"), "{message}");
}

fn refusal(pg: &str) -> String {
    BothCatalogs::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

fn refusal_parserdb(pg: &str) -> String {
    Pg2Sqlite::default()
        .sql(pg)
        .expect("parse")
        .translate_to_sql(&Pg2SqliteOptions::default())
        .expect_err("translation should be refused")
        .to_string()
}

#[test]
fn definitions_refuse_a_repeated_operand_that_repeats() {
    let message = refusal("CREATE TABLE t (a INT, b INT, c INT, CHECK (a # b # c > 0));");
    assert!(message.contains("exponentially"), "{message}");
}
