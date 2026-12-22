//! Tests for function translation rewrites: random(), NOW() window
//! preservation, to_timestamp(), and timestamp variant functions.

use diesel::{RunQueryDsl, SqliteConnection, prelude::*};
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers::catalogs::BothCatalogs;

/// `random()` is rewritten onto SQLite's integer `random()` normalised into
/// PostgreSQL's `[0, 1)` domain. The properties asserted are the determinate
/// ones: every draw lands in the unit interval and 1000 draws cover it. The
/// chi-squared uniformity check is gone (R94): at p = 0.001 it failed a
/// correct implementation one run in a thousand by construction, and it was
/// testing SQLite's PRNG rather than this crate's translation.
#[test]
fn random_covers_the_unit_interval() -> Result<(), Box<dyn std::error::Error>> {
    let sql = "SELECT random() AS val";
    let options = Pg2SqliteOptions::default();
    let translated = BothCatalogs::default().sql(sql)?.translate(&options)?.into_vec();

    let mut conn = SqliteConnection::establish(":memory:")?;

    // Skip the leading dialect PRAGMA to reach the SELECT itself.
    let select_sql =
        translated.iter().find(|s| !s.to_string().starts_with("PRAGMA")).unwrap().to_string();

    #[derive(QueryableByName, Debug)]
    struct FloatResult {
        #[diesel(sql_type = diesel::sql_types::Double)]
        val: f64,
    }

    const N: u32 = 1000;
    let mut min_val = f64::MAX;
    let mut max_val = f64::MIN;

    for _ in 0..N {
        let results = diesel::sql_query(&select_sql).load::<FloatResult>(&mut conn)?;
        let val = results[0].val;
        assert!(
            (0.0..=1.0).contains(&val),
            "random() should produce value in [0.0, 1.0], got: {val}"
        );
        min_val = min_val.min(val);
        max_val = max_val.max(val);
    }

    // Range coverage: with 1000 samples from U[0,1], the chance the minimum
    // stays above 0.05 or the maximum below 0.95 is under 1e-22 each, which
    // is beyond hardware failure rates rather than a once-in-a-thousand
    // false positive.
    assert!(
        min_val < 0.05,
        "minimum value {min_val} suspiciously high, the distribution may not cover the range"
    );
    assert!(
        max_val > 0.95,
        "maximum value {max_val} suspiciously low, the distribution may not cover the range"
    );

    Ok(())
}
