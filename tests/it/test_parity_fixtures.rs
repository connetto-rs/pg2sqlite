//! sql-traits' parity fixtures replayed on the replica: every answer agrees
//! with PostgreSQL's recorded one or is a discrepancy the case's `known.toml`
//! lists for SQLite, and every listed one still occurs.

use pg2sqlite::parity::{Probe, case_options};
use sql_traits::parity::{Engine, Fixture, fixtures};

use crate::helpers::{catalogs::BothCatalogs, parity::replay};

#[test]
fn replica_answers_every_fixture_as_recorded() {
    let mut discrepancies = Vec::new();
    for fixture in fixtures() {
        let fixture = fixture.expect("every embedded case reads");
        let probes: Vec<Probe<'_>> = fixture
            .recorded
            .answer
            .iter()
            .map(|recorded| {
                Probe {
                    caller: &recorded.caller,
                    row: &recorded.row,
                    statement: &recorded.statement,
                }
            })
            .collect();
        let options = case_options(&fixture.case).expect("every case has a deployment");
        let replay = replay(&fixture.case, &options, &probes)
            .unwrap_or_else(|error| panic!("{}: {error:?}", fixture.case.name));
        discrepancies.extend(fixture.judge(
            Engine::Sqlite,
            replay.refusal.as_deref(),
            &replay.answers,
        ));
    }
    let report: Vec<String> = discrepancies.iter().map(ToString::to_string).collect();
    assert!(report.is_empty(), "{} discrepancies:\n{}", report.len(), report.join("\n"));
}

/// The schema of every fixture translates alike over the parsed catalog and
/// the server's, acting as each role its callers name, and only a schema
/// `known.toml` lists as refused is refused.
#[test]
fn every_fixture_translates_alike_over_both_catalogs() {
    for fixture in fixtures() {
        let Fixture { case, known, .. } = fixture.expect("every embedded case reads");
        let options = case_options(&case).expect("every case has a deployment");
        let batch = BothCatalogs::default().sql(&case.schema).expect("the schema parses");
        for role in case.config.acting_roles() {
            let translated = batch.translate_with_manifest(&options.clone().with_acting_role(role));
            assert_eq!(
                translated.is_err(),
                known.sqlite.refusal.is_some(),
                "{} as {role}: {:?}",
                case.name,
                translated.err()
            );
        }
    }
}
