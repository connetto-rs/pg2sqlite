//! Round-two PL/pgSQL findings: R2-4 panic, T-A recheck, R2-5 TG_OP,
//! R2-13 variable in UPDATE/DELETE, R2-14 RAISE USING, R2-15 RETURN OLD,
//! and the WHILE/CASE message wording.

#![allow(missing_docs)]

use diesel::{RunQueryDsl, prelude::*};
use helpers::establish_connection;
use pg2sqlite::prelude::Pg2SqliteOptions;

use crate::helpers;

fn translate(sql: &str) -> Result<Vec<String>, pg2sqlite::errors::Error> {
    helpers::translate_pg(sql, &Pg2SqliteOptions::default())
}

fn apply_all(conn: &mut diesel::SqliteConnection, stmts: &[String]) {
    for s in stmts {
        diesel::sql_query(s.as_str())
            .execute(conn)
            .unwrap_or_else(|e| panic!("translated DDL/DML failed: {e}\n{s}"));
    }
}

// ── R2-15: RETURN OLD treated as no-op like RETURN NEW ───────────────────────

diesel::table! {
    r2_15_t (id) {
        id -> Integer,
        val -> Integer,
    }
}

#[test]
fn r2_15_return_old_in_trigger_body_translates_and_fires() {
    let sql = "
        CREATE TABLE r2_15_t (id INT PRIMARY KEY, val INT NOT NULL);

        CREATE FUNCTION r2_15_f() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        BEGIN
            IF NEW.val >= 0 THEN
                RETURN NEW;
            ELSE
                RETURN OLD;
            END IF;
        END;
        $$;

        CREATE TRIGGER r2_15_trg
        BEFORE INSERT ON r2_15_t
        FOR EACH ROW EXECUTE FUNCTION r2_15_f();
    ";

    // Currently fails: RETURN OLD is refused with
    // "RETURN OLD has no SQLite equivalent in a trigger body".
    let stmts = translate(sql).expect("RETURN OLD must translate as a no-op like RETURN NEW");

    let mut conn = establish_connection();
    apply_all(&mut conn, &stmts);

    // Positive val: RETURN NEW path fires, row lands.
    diesel::insert_into(r2_15_t::table)
        .values((r2_15_t::id.eq(1), r2_15_t::val.eq(5)))
        .execute(&mut conn)
        .expect("row with positive val must land");

    // Negative val: RETURN OLD path fires (no-op), row still lands.
    diesel::insert_into(r2_15_t::table)
        .values((r2_15_t::id.eq(2), r2_15_t::val.eq(-3)))
        .execute(&mut conn)
        .expect("row with negative val must also land");

    let count: i64 = r2_15_t::table.count().get_result(&mut conn).unwrap();
    assert_eq!(count, 2, "both rows must land");
}

// ── WHILE/CASE: message must not claim 'outside a trigger body'
// ───────────────

#[test]
fn while_in_trigger_body_message_names_plpgsql_limitation() {
    let sql = "
        CREATE TABLE while_t (id INT PRIMARY KEY, val INT);
        CREATE FUNCTION while_f() RETURNS TRIGGER LANGUAGE plpgsql AS $$
        DECLARE
            i INT := 0;
        BEGIN
            WHILE i < NEW.val LOOP
                i := i + 1;
            END LOOP;
            RETURN NEW;
        END;
        $$;
        CREATE TRIGGER while_trg
        AFTER INSERT ON while_t
        FOR EACH ROW EXECUTE FUNCTION while_f();
    ";

    let err = translate(sql).expect_err("WHILE inside trigger body must be refused").to_string();

    assert!(
        !err.contains("outside a trigger body"),
        "message must not falsely claim the loop is 'outside a trigger body'; got: {err}"
    );
    // The message must name what the limitation is (loop/procedural control).
    assert!(
        err.to_lowercase().contains("loop")
            || err.to_lowercase().contains("while")
            || err.to_lowercase().contains("procedural"),
        "message must name the limitation (loop/while/procedural), got: {err}"
    );
}
