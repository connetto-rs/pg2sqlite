//! One call translating a batch for several acting roles answers, for each
//! role, what translating the batch for that role alone answers, and a
//! statement translated on its own reads a helper's set as a batch does.

use pg2sqlite::prelude::{Pg2Sqlite, Pg2SqliteOptions, SessionVariableMapping, Translator};
use sqlparser::{dialect::PostgreSqlDialect, parser::Parser};

use crate::helpers::deployment::{caller, deployment};

const PG: &str = "
CREATE ROLE member;
CREATE ROLE steward;
CREATE ROLE checker BYPASSRLS;
CREATE TABLE members (org INT NOT NULL, member_id INT NOT NULL, admin BOOLEAN NOT NULL,
  PRIMARY KEY (org, member_id));
CREATE TABLE admissions (org INT NOT NULL, member_id INT NOT NULL, PRIMARY KEY (org, member_id));
GRANT SELECT, INSERT, DELETE ON members TO member, steward;
GRANT SELECT ON members TO checker;
GRANT SELECT, INSERT ON admissions TO member, steward, checker;
CREATE FUNCTION administered() RETURNS SETOF INT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = public AS $$
  SELECT org FROM members WHERE member_id = current_setting('app.user_id', true)::INT AND admin
$$;
ALTER FUNCTION administered() OWNER TO checker;
ALTER TABLE members ENABLE ROW LEVEL SECURITY;
CREATE POLICY members_own ON members TO member
  USING (member_id = current_setting('app.user_id', true)::INT);
CREATE POLICY members_administered ON members TO steward
  USING (org IN (SELECT administered()));
CREATE FUNCTION keep_an_admin() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  IF NOT EXISTS (SELECT 1 FROM public.members WHERE org = OLD.org AND admin) THEN
    RAISE EXCEPTION 'organization % would lose its last admin', OLD.org
      USING ERRCODE = 'check_violation';
  END IF;
  RETURN NULL;
END
$$;
ALTER FUNCTION keep_an_admin() OWNER TO checker;
CREATE TRIGGER members_keep_admin AFTER DELETE ON members
  FOR EACH ROW EXECUTE FUNCTION keep_an_admin();
CREATE FUNCTION admit() RETURNS trigger
LANGUAGE plpgsql SECURITY DEFINER SET search_path = '' AS $$
BEGIN
  INSERT INTO public.admissions VALUES (NEW.org, NEW.member_id);
  RETURN NEW;
END
$$;
ALTER FUNCTION admit() OWNER TO checker;
CREATE TRIGGER members_admit AFTER INSERT ON members
  FOR EACH ROW EXECUTE FUNCTION admit();
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(deployment(["member", "steward"], [caller("app.user_id", "int")]))
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user"))
        .with_rls_audit_table_name("rls_audit")
        .with_rls_exemption_function("member_write_exempt")
        .with_delivery_function("member_write_exempt")
}

fn translator() -> Pg2Sqlite {
    Pg2Sqlite::default().sql(PG).expect("parse")
}

#[test]
fn each_role_gets_the_translation_it_gets_alone() {
    let roles = ["steward", "member", "steward"];
    let together = translator()
        .translate_with_manifest_as(&options(), roles)
        .unwrap_or_else(|error| panic!("{error}"));
    let alone: Vec<_> = roles
        .iter()
        .map(|role| {
            translator()
                .translate_with_manifest(&options().with_acting_role(*role))
                .unwrap_or_else(|error| panic!("{role}: {error}"))
        })
        .collect();
    assert_ne!(alone[0], alone[1], "the roles read the batch alike");
    assert_eq!(together, alone);
}

#[test]
fn a_role_the_deployment_does_not_declare_fails_as_it_fails_alone() {
    let alone = translator()
        .translate_with_manifest(&options().with_acting_role("checker"))
        .expect_err("checker is no acting role");
    let together = translator()
        .translate_with_manifest_as(&options(), ["member", "checker"])
        .expect_err("checker is no acting role");
    assert_eq!(together.to_string(), alone.to_string());
}

#[test]
fn a_batch_that_does_not_build_fails_as_it_fails_alone() {
    let batch = || Pg2Sqlite::default().sql(&format!("{PG} DROP FUNCTION administered();"));
    let alone = batch()
        .expect("parse")
        .translate_with_manifest(&options().with_acting_role("steward"))
        .expect_err("a policy calls the dropped helper");
    let together = batch()
        .expect("parse")
        .translate_with_manifest_as(&options(), ["steward", "member"])
        .expect_err("a policy calls the dropped helper");
    assert_eq!(together.to_string(), alone.to_string());
}

#[test]
fn a_statement_translated_on_its_own_reads_the_set_a_batch_reads() {
    const QUERY: &str = "SELECT org FROM admissions WHERE org IN (SELECT administered())";
    let options = options().with_acting_role("member");
    let schema = translator().build_schema().expect("schema");
    let Ok([statement]) =
        <[_; 1]>::try_from(Parser::parse_sql(&PostgreSqlDialect {}, QUERY).expect("parse"))
    else {
        panic!("one statement")
    };
    let alone = statement.translate(&schema, &options).expect("the query translates");
    let batch = Pg2Sqlite::default()
        .sql(QUERY)
        .expect("parse")
        .translate_to_sql_with_schema(&schema, &options)
        .expect("the batch translates")
        .into_vec();
    let alone: Vec<_> = alone.iter().map(ToString::to_string).collect();
    assert!(batch.ends_with(&alone), "{alone:?} alone, {batch:?} in a batch");
}
