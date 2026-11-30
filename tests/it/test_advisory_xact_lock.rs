//! A transaction-scoped advisory lock a trigger body takes with `PERFORM`,
//! which the writer firing the trigger already holds under SQLite.

use crate::helpers::{run_translated::run_translated_default, translate::assert_refused};

/// A `ledger` whose BEFORE INSERT trigger runs `body`, beside
/// `lock_asset(locked)`, whose body is `lock`, then `probe`.
fn ledger(lock: &str, body: &str, probe: &str) -> String {
    format!(
        "CREATE TABLE ledger (asset_id TEXT NOT NULL);
         CREATE FUNCTION lock_asset(locked TEXT) RETURNS VOID LANGUAGE plpgsql
         SET search_path = pg_catalog, pg_temp AS $$
         BEGIN {lock} END $$;
         CREATE FUNCTION guard() RETURNS trigger LANGUAGE plpgsql AS $$
         BEGIN {body} RETURN NEW; END $$;
         CREATE TRIGGER ledger_guard BEFORE INSERT ON ledger
           FOR EACH ROW EXECUTE FUNCTION guard();
         {probe}"
    )
}

/// The rows `ledger` holds after inserting asset `a` through a trigger
/// running `body`.
fn inserted(lock: &str, body: &str) -> Vec<Option<String>> {
    run_translated_default(&ledger(
        lock,
        body,
        "INSERT INTO ledger VALUES ('a'); SELECT asset_id FROM ledger;",
    ))
}

/// The helper asset-procedure-schema's ledger guards call, hashing the
/// asset into the lock's key.
#[test]
fn a_helper_locking_a_hashed_key_lets_the_write_through() {
    assert_eq!(
        inserted(
            "PERFORM pg_advisory_xact_lock(hashtextextended(locked::text, 0));",
            "PERFORM lock_asset(NEW.asset_id);",
        ),
        [Some("a".to_owned())]
    );
}

#[test]
fn the_two_key_form_qualified_by_pg_catalog_lets_the_write_through() {
    assert_eq!(
        inserted("", "PERFORM pg_catalog.pg_advisory_xact_lock(1, hashtext(NEW.asset_id));"),
        [Some("a".to_owned())]
    );
}

/// `PERFORM` of the one row the call answers sets `FOUND`.
#[test]
fn the_lock_sets_found() {
    assert_eq!(
        inserted(
            "",
            "PERFORM pg_advisory_xact_lock(7);
             IF NOT FOUND THEN RAISE EXCEPTION 'unlocked'; END IF;",
        ),
        [Some("a".to_owned())]
    );
}

/// A session lock outlives the transaction, a `try` form answers whether
/// another session holds the lock, and an unlock releases one early, none of
/// which the single writer stands for.
#[test]
fn the_other_advisory_lock_functions_stay_refused() {
    for (body, needle) in [
        ("PERFORM pg_advisory_lock(7);", "pg_advisory_lock()"),
        ("PERFORM pg_try_advisory_xact_lock(7);", "pg_try_advisory_xact_lock()"),
        ("PERFORM pg_advisory_unlock_all();", "pg_advisory_unlock_all()"),
    ] {
        assert_refused(&ledger("", body, ""), needle);
    }
}

/// PostgreSQL has no `pg_advisory_xact_lock` taking three keys or a named
/// one, nor one in another database, so each call fails there and is not
/// dropped here.
#[test]
fn a_call_no_lock_answers_stays_refused() {
    for body in [
        "PERFORM pg_advisory_xact_lock(1, 2, 3);",
        "PERFORM pg_advisory_xact_lock(key => 1);",
        "PERFORM other.pg_catalog.pg_advisory_xact_lock(1);",
    ] {
        assert_refused(&ledger("", body, ""), "pg_advisory_xact_lock");
    }
}

/// PostgreSQL computes the key before it takes the lock, so a key reading a
/// relation or calling a function the schema declares raises what they raise.
#[test]
fn a_key_reading_a_relation_or_a_declared_function_is_refused() {
    let declared = "CREATE FUNCTION asset_key(asset TEXT) RETURNS BIGINT LANGUAGE plpgsql AS $$
         BEGIN
             IF asset = '' THEN RAISE EXCEPTION 'empty asset'; END IF;
             RETURN length(asset);
         END $$;";
    for (body, extra) in [
        ("PERFORM pg_advisory_xact_lock((SELECT count(*) FROM ledger));", ""),
        ("PERFORM pg_advisory_xact_lock(asset_key(NEW.asset_id));", declared),
    ] {
        assert_refused(&format!("{extra}{}", ledger("", body, "")), "computes its key");
    }
}

/// A key calling a name the schema declares twice resolves to no single
/// function, so the call is refused rather than dropped.
#[test]
fn a_key_calling_an_overloaded_declared_name_is_refused() {
    let overloaded = "CREATE FUNCTION asset_key(asset TEXT) RETURNS BIGINT LANGUAGE sql
         AS $$ SELECT length(asset)::bigint $$;
         CREATE FUNCTION asset_key(asset INT) RETURNS BIGINT LANGUAGE sql
         AS $$ SELECT asset::bigint $$;";
    assert_refused(
        &format!(
            "{overloaded}{}",
            ledger("", "PERFORM pg_advisory_xact_lock(asset_key(NEW.asset_id));", "")
        ),
        "asset_key",
    );
}
