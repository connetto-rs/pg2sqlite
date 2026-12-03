//! `PERFORM` and locking `SELECT ... INTO` in a trigger body, read from the
//! body's statement tree.

use diesel::connection::SimpleConnection;
use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation},
    warnings::TranslationWarning,
};

const TABLE: &str = "CREATE TABLE r (id UUID PRIMARY KEY, parent UUID);";

/// The trigger statement the translation emits.
fn trigger(statements: &[String]) -> &str {
    statements
        .iter()
        .find(|statement| statement.starts_with("CREATE TRIGGER"))
        .expect("a trigger is emitted")
}

fn translate_body(
    declare: &str,
    body: &str,
) -> Result<(Vec<String>, Vec<TranslationWarning>), Error> {
    translate_body_over(TABLE, declare, body)
}

/// Translates a trigger on `r` running `body`, with `schema` declaring `r` and
/// whatever else the body reads.
fn translate_body_over(
    schema: &str,
    declare: &str,
    body: &str,
) -> Result<(Vec<String>, Vec<TranslationWarning>), Error> {
    let report = Pg2Sqlite::default()
        .sql(&format!(
            "{schema}
            CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ {declare} BEGIN {body} RETURN NULL; END $$;
            CREATE TRIGGER t AFTER INSERT ON r FOR EACH ROW EXECUTE FUNCTION f();"
        ))?
        .translate_with_report(
            &Pg2SqliteOptions::default().with_uuid_representation(UuidRepresentation::Blob),
        )?;
    Ok((report.script.iter().map(ToString::to_string).collect(), report.warnings))
}

#[test]
fn perform_runs_its_query() {
    let (statements, _) =
        translate_body("", "PERFORM 1 FROM r WHERE id = NEW.parent;").expect("PERFORM translates");
    assert!(
        trigger(&statements).contains("SELECT 1 FROM r WHERE id = NEW.parent"),
        "{statements:?}"
    );
}

#[test]
fn perform_of_a_call_runs_the_call() {
    let (statements, _) = translate_body("", "PERFORM lower('A');").expect("PERFORM translates");
    assert!(trigger(&statements).contains("SELECT lower('A')"), "{statements:?}");
}

#[test]
fn a_locking_select_into_reads_without_the_lock_and_says_why() {
    for lock in [
        "FOR UPDATE",
        "FOR NO KEY UPDATE",
        "FOR SHARE",
        "FOR KEY SHARE",
        "FOR UPDATE NOWAIT",
        "FOR SHARE SKIP LOCKED",
        "FOR NO KEY UPDATE OF r",
    ] {
        let (statements, warnings) = translate_body(
            "DECLARE x UUID;",
            &format!(
                "SELECT id INTO x FROM r WHERE id = NEW.parent {lock}; \
                 UPDATE r SET parent = x WHERE id = NEW.id;"
            ),
        )
        .unwrap_or_else(|error| panic!("{lock}: {error}"));
        let trigger = trigger(&statements);
        let (_, body) = trigger.split_once(" BEGIN ").expect("the trigger has a body");
        assert!(!body.contains(" FOR "), "{lock}: {trigger}");
        assert!(
            warnings.iter().any(|warning| matches!(
                warning,
                TranslationWarning::LossyDrop { construct, .. } if construct == "FOR UPDATE / FOR SHARE"
            )),
            "{lock}: {warnings:?}"
        );
    }
}

fn claim_script(security: &str) -> String {
    format!(
        "CREATE ROLE claimer BYPASSRLS;
         CREATE TABLE invitations (id INTEGER PRIMARY KEY, accepted_by INTEGER);
         ALTER TABLE invitations ENABLE ROW LEVEL SECURITY;
         CREATE POLICY invitations_all ON invitations USING (true) WITH CHECK (true);
         CREATE TABLE memberships (member INTEGER PRIMARY KEY, invitation INTEGER);
         CREATE FUNCTION accept_invitation() RETURNS trigger LANGUAGE plpgsql {security} AS $$
         BEGIN
           UPDATE public.invitations SET accepted_by = NEW.member
             WHERE id = NEW.invitation AND accepted_by IS NULL;
           IF NOT FOUND THEN
             RAISE EXCEPTION 'invitation is no longer available';
           END IF;
           RETURN NULL;
         END $$;
         ALTER FUNCTION accept_invitation() OWNER TO claimer;
         CREATE TRIGGER memberships_accept AFTER INSERT ON memberships
           FOR EACH ROW WHEN (NEW.invitation IS NOT NULL) EXECUTE FUNCTION accept_invitation();"
    )
}

/// A definer whose owner bypasses row-level security writes the table's
/// backing storage, so the first membership claims the invitation and every
/// later one is refused.
#[test]
fn found_after_a_definer_update_past_row_level_security_claims_once() {
    let mut connection =
        crate::helpers::apply_rls_sql(&claim_script("SECURITY DEFINER")).expect("applies");
    connection.batch_execute("INSERT INTO invitations (id) VALUES (1)").expect("seed");

    connection.batch_execute("INSERT INTO memberships VALUES (10, 1)").expect("first claim");
    for second in
        ["INSERT INTO memberships VALUES (11, 1)", "INSERT INTO memberships VALUES (12, 2)"]
    {
        let error = connection.batch_execute(second).expect_err(second);
        assert!(error.to_string().contains("no longer available"), "{second}: {error}");
    }
}

/// An invoker body writes the view guarding the table, where SQLite counts
/// no changed row.
#[test]
fn found_after_a_write_through_a_view_is_refused() {
    let error = crate::helpers::translate_rls_sql(&claim_script("SECURITY INVOKER"))
        .expect_err("the UPDATE lands on a view");
    assert!(error.to_string().contains("lands on a view"), "{error}");
}

/// The emitted trigger tests an `IF` condition again on each statement it
/// guards, so the upsert idiom would see its own `INSERT` and run the `ELSE`
/// branch too.
#[test]
fn a_condition_written_under_its_own_if_is_refused() {
    let error = translate_body(
        "",
        "PERFORM 1 FROM r WHERE id = NEW.parent; \
         IF NOT FOUND THEN INSERT INTO r (id) VALUES (NEW.parent); \
         ELSE UPDATE r SET parent = NULL WHERE id = NEW.parent; END IF;",
    )
    .expect_err("the ELSE guard reads what the THEN branch wrote");
    assert!(error.to_string().contains("an IF condition reads `r`"), "{error}");

    translate_body(
        "",
        "PERFORM 1 FROM r WHERE id = NEW.parent; \
         IF NOT FOUND THEN INSERT INTO r (id) VALUES (NEW.parent); END IF;",
    )
    .expect("a write that is the last statement its guard covers translates");
}

/// A binding that reads one a write made unreadable fails only where it is
/// read.
#[test]
fn a_binding_over_an_unreadable_one_fails_only_its_readers() {
    translate_body(
        "DECLARE b UUID; nb UUID;",
        "SELECT parent INTO b FROM r WHERE id = NEW.id; nb := b; \
         UPDATE r SET parent = nb WHERE id = NEW.id; \
         UPDATE r SET parent = NULL WHERE id = NEW.parent;",
    )
    .expect("the last UPDATE reads neither b nor nb");

    let error = translate_body(
        "DECLARE b UUID; nb UUID;",
        "SELECT parent INTO b FROM r WHERE id = NEW.id; nb := b; \
         UPDATE r SET parent = nb WHERE id = NEW.id; \
         UPDATE r SET parent = nb WHERE id = NEW.parent;",
    )
    .expect_err("nb reads b, which reads the updated table");
    assert!(error.to_string().contains("`b` reads `r`"), "{error}");
}

/// A nested block's `found` shadows PostgreSQL's only inside that block.
#[test]
fn found_declared_in_a_nested_block_is_refused() {
    let error = translate_body(
        "",
        "PERFORM 1 FROM r WHERE id = NEW.parent; \
         DECLARE found int; BEGIN found := 1; END; \
         IF FOUND THEN UPDATE r SET parent = NULL WHERE id = NEW.id; END IF;",
    )
    .expect_err("which found the IF reads is not tracked");
    assert!(error.to_string().contains("a nested block declares `found`"), "{error}");
}

/// A nested block declaring a name still in scope is refused, since reads go
/// by name.
#[test]
fn a_nested_block_redeclaring_a_variable_in_scope_is_refused() {
    let error = translate_body(
        "DECLARE x int := 1;",
        "DECLARE x int := 2; BEGIN UPDATE r SET parent = NULL WHERE x = 2; END;",
    )
    .expect_err("the inner x shadows the outer one");
    assert!(error.to_string().contains("declares `x` again"), "{error}");
}

/// A write to a table invalidates a variable read through a view over it.
#[test]
fn a_variable_read_through_a_view_is_stale_after_a_write_to_its_table() {
    let error = translate_body_over(
        &format!("{TABLE} CREATE VIEW rv AS SELECT id, parent FROM r;"),
        "DECLARE x UUID;",
        "SELECT parent INTO x FROM rv WHERE id = NEW.id; \
         UPDATE r SET parent = NULL WHERE id = NEW.id; \
         UPDATE r SET parent = x WHERE id = NEW.parent;",
    )
    .expect_err("x reads r through rv");
    assert!(error.to_string().contains("`x` reads `r`"), "{error}");
}

/// PostgreSQL rejects a bare `SELECT` and the set-returning `RETURN` forms in
/// a trigger function, so translating them as `PERFORM` would accept a body
/// that never runs.
#[test]
fn forms_postgres_rejects_in_a_trigger_body_are_refused() {
    for (body, named) in [
        ("SELECT 1 FROM r WHERE id = NEW.parent;", "without INTO"),
        ("RETURN NEXT NEW;", "RETURN NEXT"),
        ("RETURN NEXT;", "RETURN NEXT"),
        ("RETURN QUERY SELECT * FROM r;", "RETURN QUERY"),
        ("RETURN QUERY EXECUTE 'SELECT * FROM r';", "RETURN QUERY"),
    ] {
        let error = translate_body("", body).expect_err(body);
        assert!(error.to_string().contains(named), "{body}: {error}");
    }
}
