//! `PERFORM` and locking `SELECT ... INTO` in a trigger body, read from the
//! body's statement tree.

use pg2sqlite::{
    errors::Error,
    prelude::{Pg2Sqlite, Pg2SqliteOptions, UuidRepresentation},
    warnings::TranslationWarning,
};
use sql_traits::structs::Deployment;

use crate::helpers::{acting::ActingAs, catalogs::BothCatalogs};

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

fn translate_body_parserdb(
    declare: &str,
    body: &str,
) -> Result<(Vec<String>, Vec<TranslationWarning>), Error> {
    translate_body_over_parserdb(TABLE, declare, body)
}

/// Translates a trigger on `r` running `body`, with `schema` declaring `r` and
/// whatever else the body reads.
fn translate_body_over(
    schema: &str,
    declare: &str,
    body: &str,
) -> Result<(Vec<String>, Vec<TranslationWarning>), Error> {
    let report = BothCatalogs::default()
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

fn translate_body_over_parserdb(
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

/// An invoker body writes the view guarding the table, where SQLite counts
/// no changed row.
#[test]
fn found_after_a_write_through_a_view_is_refused() {
    let error = crate::helpers::translate_rls_sql(&claim_script("SECURITY INVOKER"))
        .expect_err("the UPDATE lands on a view");
    assert!(error.to_string().contains("lands on a view"), "{error}");
}

/// A second run of a volatile call may answer other rows than the first.
#[test]
fn found_after_a_read_calling_a_volatile_function_is_refused() {
    let declared = format!(
        "{TABLE} CREATE FUNCTION draw(low float8) RETURNS float8 LANGUAGE sql STABLE \
         AS $$ SELECT low + random() $$;
         CREATE FUNCTION draws() RETURNS SETOF float8 LANGUAGE sql STABLE
         AS $$ SELECT random() FROM r $$;
         CREATE FUNCTION through_draws() RETURNS SETOF float8 LANGUAGE sql STABLE
         AS $$ SELECT v FROM draws() AS d(v) $$;
         CREATE VIEW drawn AS SELECT id, random() AS v FROM r;
         CREATE VIEW over_drawn AS SELECT v FROM drawn;
         CREATE VIEW over_draws AS SELECT v FROM draws() AS d(v);"
    );
    for (schema, read, called) in [
        (TABLE, "PERFORM 1 FROM r WHERE random() < 0.5;", "random"),
        (TABLE, "PERFORM count(*) FROM r HAVING random() < 0.5;", "random"),
        (TABLE, "PERFORM gen_random_uuid() FROM r;", "gen_random_uuid"),
        (declared.as_str(), "PERFORM 1 FROM r WHERE draw(0) < 0.5;", "random"),
        (declared.as_str(), "PERFORM 1 FROM draws() AS d(v) WHERE v < 0.5;", "random"),
        (declared.as_str(), "PERFORM 1 FROM through_draws() AS d(v) WHERE v < 0.5;", "random"),
        (
            declared.as_str(),
            "PERFORM 1 FROM r WHERE EXISTS (SELECT 1 FROM draws() AS d(v) WHERE v < 0.5);",
            "random",
        ),
        (declared.as_str(), "PERFORM 1 FROM drawn WHERE v < 0.5;", "random"),
        (declared.as_str(), "PERFORM 1 FROM over_drawn WHERE v < 0.5;", "random"),
        (declared.as_str(), "PERFORM 1 FROM over_draws WHERE v < 0.5;", "random"),
    ] {
        let error = translate_body_over(
            schema,
            "",
            &format!("{read} IF FOUND THEN RAISE EXCEPTION 'found'; END IF;"),
        )
        .expect_err(read);
        assert!(error.to_string().contains(&format!("calls `{called}` a second time")), "{error}");
    }
}

/// A common table expression hides the view of its name.
#[test]
fn found_after_a_read_of_a_cte_named_as_a_volatile_view_translates() {
    translate_body_over(
        &format!("{TABLE} CREATE VIEW drawn AS SELECT random() AS v FROM r;"),
        "",
        "PERFORM 1 FROM (WITH drawn AS (SELECT id FROM r) SELECT id FROM drawn) AS d
           WHERE id = NEW.parent;
         IF FOUND THEN RAISE EXCEPTION 'found'; END IF;",
    )
    .expect("the query reads the stored rows");
}

/// The search for a volatile call answers for each acting role, one denied a
/// function the view calls and one whose branch of a body draws.
#[test]
fn reads_that_differ_by_role_are_searched_for_each_role() {
    let options = Pg2SqliteOptions::default()
        .with_deployment(
            Deployment::new("gateway", ["app", "anon"], []).expect("a valid deployment"),
        )
        .with_runtime_role_function("acting_role");
    let translate = |read: &str| {
        let schema = format!(
            "CREATE ROLE gateway; CREATE ROLE app; CREATE ROLE anon;
             CREATE TABLE n (id INTEGER PRIMARY KEY);
             GRANT SELECT, INSERT ON n TO app, anon;
             CREATE FUNCTION doubled(value INTEGER) RETURNS INTEGER LANGUAGE sql IMMUTABLE
               AS $$ SELECT value * 2 $$;
             REVOKE EXECUTE ON FUNCTION doubled(INTEGER) FROM PUBLIC;
             GRANT EXECUTE ON FUNCTION doubled(INTEGER) TO app;
             CREATE VIEW doubles AS SELECT public.doubled(id) AS v FROM n;
             GRANT SELECT ON doubles TO app, anon;
             CREATE FUNCTION own_ids() RETURNS SETOF INTEGER LANGUAGE sql STABLE
               AS $$ SELECT id FROM n WHERE current_user = 'app' $$;
             CREATE FUNCTION anon_draws() RETURNS SETOF FLOAT8 LANGUAGE sql STABLE
               AS $$ SELECT CASE WHEN current_user = 'anon' THEN random() ELSE 0.0 END FROM n $$;
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             BEGIN
               PERFORM 1 FROM {read};
               IF FOUND THEN RAISE EXCEPTION 'found'; END IF;
               RETURN NULL;
             END $$;
             CREATE TRIGGER t AFTER INSERT ON n FOR EACH ROW EXECUTE FUNCTION f();"
        );
        crate::helpers::translate_pg(&schema, &options)
    };
    for read in ["doubles WHERE v > 3", "own_ids() AS o(v) WHERE v > 3"] {
        translate(read).unwrap_or_else(|error| panic!("{read}: {error}"));
    }
    let error = translate("anon_draws() AS d(v) WHERE v < 0.5").expect_err("anon draws");
    assert!(error.to_string().contains("calls `random` a second time"), "{error}");
}

/// The body of a `SECURITY DEFINER` function is searched for volatile calls as
/// its owner, who alone may make the calls it makes.
#[test]
fn a_read_calling_a_definer_body_over_its_owners_functions_translates() {
    let options = Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("postgres", ["app"], []).expect("a valid deployment"))
        .acting_as("app");
    for (returned, body, read) in [
        ("INTEGER", "SELECT max(public.hidden(id)) FROM public.n", "id = visible()"),
        (
            "SETOF INTEGER",
            "SELECT id FROM public.n WHERE id IN (SELECT public.hidden_ids())",
            "id IN (SELECT visible())",
        ),
    ] {
        let schema = format!(
            "CREATE ROLE app; CREATE ROLE keeper BYPASSRLS;
             CREATE TABLE n (id INTEGER PRIMARY KEY);
             GRANT SELECT, INSERT ON n TO app; GRANT SELECT ON n TO keeper;
             CREATE FUNCTION hidden(value INTEGER) RETURNS INTEGER LANGUAGE sql STABLE
               AS $$ SELECT value + 0 $$;
             ALTER FUNCTION hidden(INTEGER) OWNER TO keeper;
             REVOKE EXECUTE ON FUNCTION hidden(INTEGER) FROM PUBLIC;
             CREATE FUNCTION hidden_ids() RETURNS SETOF INTEGER LANGUAGE sql STABLE
               SECURITY DEFINER SET search_path = pg_catalog, pg_temp
               AS $$ SELECT id FROM public.n $$;
             ALTER FUNCTION hidden_ids() OWNER TO keeper;
             REVOKE EXECUTE ON FUNCTION hidden_ids() FROM PUBLIC;
             CREATE FUNCTION visible() RETURNS {returned} LANGUAGE sql STABLE SECURITY DEFINER
               SET search_path = pg_catalog, pg_temp
               AS $$ {body} $$;
             ALTER FUNCTION visible() OWNER TO keeper;
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$
             DECLARE counted INTEGER;
             BEGIN
               SELECT count(*) INTO counted FROM n WHERE {read};
               IF counted > 5 THEN RAISE EXCEPTION 'full'; END IF;
               RETURN NULL;
             END $$;
             CREATE TRIGGER t AFTER INSERT ON n FOR EACH ROW EXECUTE FUNCTION f();"
        );
        crate::helpers::translate_pg(&schema, &options)
            .unwrap_or_else(|error| panic!("{returned}: {error}"));
    }
}

/// The search for a volatile call ends on a function returning a set through
/// itself.
#[test]
fn a_read_testing_a_set_returned_through_itself_is_refused() {
    let declared = format!(
        "{TABLE} CREATE FUNCTION nested() RETURNS SETOF UUID LANGUAGE sql STABLE \
         AS $$ SELECT id FROM r WHERE id IN (SELECT nested()) $$;"
    );
    let error = translate_body_over(
        &declared,
        "DECLARE n INTEGER;",
        "SELECT count(*) INTO n FROM r WHERE id IN (SELECT nested());",
    )
    .expect_err("the body calls itself");
    assert!(error.to_string().contains("nested"), "{error}");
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
        let error = translate_body_parserdb("", body).expect_err(body);
        assert!(error.to_string().contains(named), "{body}: {error}");
    }
}
