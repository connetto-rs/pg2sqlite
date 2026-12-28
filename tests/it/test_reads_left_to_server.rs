//! A replica leaving foreign key actions to the server names every construct it
//! keeps that reads what such an action changes. One marking the writes the
//! server derives runs those actions itself and names none.

use pg2sqlite::{
    prelude::{Pg2Sqlite, Pg2SqliteOptions},
    warnings::{KeptConstruct, TranslationWarning},
};
use sql_traits::structs::Deployment;

use crate::helpers::{
    acting::ActingAs,
    catalogs::{BothCatalogs, on_server},
};

/// Removing a user clears invitation acceptance, which the membership policy
/// reads through a helper.
const INVITATIONS: &str = "
CREATE ROLE app NOLOGIN;
CREATE TABLE users (id INT PRIMARY KEY);
CREATE TABLE invitations (id INT PRIMARY KEY, organization_id INT NOT NULL,
  email TEXT NOT NULL, accepted_by_id INT REFERENCES users (id) ON DELETE SET NULL);
CREATE TABLE memberships (organization_id INT NOT NULL, user_id INT NOT NULL,
  invitation_id INT REFERENCES invitations (id), PRIMARY KEY (organization_id, user_id));
CREATE FUNCTION pending_invitations() RETURNS TABLE (organization_id INT, id INT)
LANGUAGE sql STABLE AS $$
  SELECT invitation.organization_id, invitation.id FROM invitations invitation
  WHERE invitation.accepted_by_id IS NULL
$$;
ALTER TABLE memberships ENABLE ROW LEVEL SECURITY;
CREATE POLICY memberships_read ON memberships FOR SELECT TO app USING (true);
CREATE POLICY memberships_insert ON memberships FOR INSERT TO app
  WITH CHECK ((organization_id, invitation_id) IN (SELECT * FROM pending_invitations()));
GRANT SELECT ON users, invitations TO app;
GRANT SELECT, INSERT ON memberships TO app;
";

/// The options of the table owner, who names no acting role.
fn owner_options() -> Pg2SqliteOptions {
    let deployment = Deployment::new("postgres", ["app"], []).expect("a valid deployment");
    Pg2SqliteOptions::default()
        .with_foreign_keys_omitted()
        .with_deployment(deployment)
        .with_rls_audit_table_name("rls_audit")
}

fn options() -> Pg2SqliteOptions {
    owner_options().acting_as("app")
}

/// Returns each kept reader, the columns and table it reads, and the foreign
/// key writer.
fn readers_in(warnings: Vec<TranslationWarning>) -> Vec<(String, String, String, String)> {
    warnings
        .into_iter()
        .filter_map(|warning| {
            match warning {
                TranslationWarning::ReadsLeftToServer {
                    constructs,
                    read,
                    columns,
                    writer,
                    writer_name,
                    ..
                } => {
                    assert_eq!(writer, "FOREIGN KEY");
                    let read = format!("{} of {read}", columns.join(", "));
                    Some(constructs.into_iter().map(
                        move |KeptConstruct { construct, name, .. }| {
                            (construct, name, read.clone(), writer_name.clone())
                        },
                    ))
                }
                _ => None,
            }
        })
        .flatten()
        .collect()
}

fn owned(entries: &[(&str, &str, &str, &str)]) -> Vec<(String, String, String, String)> {
    entries
        .iter()
        .map(|(construct, name, read, writer)| {
            ((*construct).to_owned(), (*name).to_owned(), (*read).to_owned(), (*writer).to_owned())
        })
        .collect()
}

/// The functions a report of `warnings` naming `name` reads through.
fn through(warnings: &[TranslationWarning], name: &str) -> Vec<String> {
    warnings
        .iter()
        .find_map(|warning| {
            match warning {
                TranslationWarning::ReadsLeftToServer { constructs, through, .. }
                    if constructs.iter().any(|construct| construct.name == name) =>
                {
                    Some(through.clone())
                }
                _ => None,
            }
        })
        .unwrap_or_else(|| panic!("{name} in {warnings:#?}"))
}

#[test]
fn a_trigger_reading_the_stored_row_is_named_and_one_reading_an_inserted_row_is_not() {
    let pg = format!(
        "{INVITATIONS}
GRANT INSERT, UPDATE (email) ON invitations TO app;
CREATE FUNCTION refuse_reaccepting() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF OLD.accepted_by_id IS NOT NULL THEN
    RAISE EXCEPTION 'invitation already accepted';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER invitations_once BEFORE UPDATE ON invitations
  FOR EACH ROW EXECUTE FUNCTION refuse_reaccepting();
CREATE FUNCTION refuse_preaccepted() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.accepted_by_id IS NOT NULL THEN
    RAISE EXCEPTION 'invitations start open';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER invitations_open BEFORE INSERT ON invitations
  FOR EACH ROW EXECUTE FUNCTION refuse_preaccepted();
CREATE FUNCTION refuse_blank_email() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF NEW.email = '' THEN
    RAISE EXCEPTION 'invitations need an email';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER invitations_addressed BEFORE UPDATE ON invitations
  FOR EACH ROW EXECUTE FUNCTION refuse_blank_email();
CREATE FUNCTION refuse_change() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  RAISE EXCEPTION 'invitations do not change';
END
$$;
CREATE TRIGGER invitations_frozen AFTER UPDATE ON invitations
  FOR EACH ROW WHEN (OLD.* IS DISTINCT FROM NEW.*) EXECUTE FUNCTION refuse_change();
"
    );
    let warnings = stored_warnings(&pg, &options());
    assert_eq!(through(&warnings, "invitations_frozen"), Vec::<String>::new());
    let triggers: Vec<(String, String, String, String)> =
        readers_in(warnings).into_iter().filter(|(construct, ..)| construct == "TRIGGER").collect();
    assert_eq!(
        triggers,
        owned(&[
            (
                "TRIGGER",
                "invitations_once",
                "accepted_by_id of invitations",
                "invitations_accepted_by_id_fkey"
            ),
            (
                "TRIGGER",
                "invitations_frozen",
                "accepted_by_id of invitations",
                "invitations_accepted_by_id_fkey"
            ),
        ]),
    );
}

#[test]
fn a_reading_trigger_whose_drop_is_rolled_back_is_named() {
    let pg = format!(
        "{INVITATIONS}
GRANT UPDATE (email) ON invitations TO app;
CREATE FUNCTION refuse_reaccepting() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF OLD.accepted_by_id IS NOT NULL THEN
    RAISE EXCEPTION 'invitation already accepted';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER invitations_once BEFORE UPDATE ON invitations
  FOR EACH ROW EXECUTE FUNCTION refuse_reaccepting();
BEGIN; DROP TRIGGER invitations_once ON invitations; ROLLBACK;"
    );
    let named = readers_in(stored_warnings(&pg, &options()));
    assert!(named.iter().any(|(_, name, ..)| name == "invitations_once"), "{named:?}");
}

#[test]
fn readers_of_rows_a_cascade_removes_are_named() {
    let pg = "
CREATE TABLE memberships (organization_id INT NOT NULL, user_id INT NOT NULL,
  PRIMARY KEY (organization_id, user_id));
CREATE TABLE team_members (team_id INT NOT NULL, organization_id INT NOT NULL,
  user_id INT NOT NULL, PRIMARY KEY (team_id, user_id),
  FOREIGN KEY (organization_id, user_id) REFERENCES memberships (organization_id, user_id)
    ON DELETE CASCADE);
";
    let named = |options: &Pg2SqliteOptions| {
        readers_in(
            BothCatalogs::default()
                .sql(pg)
                .expect("fixture parses")
                .translate_with_report(options)
                .expect("fixture translates")
                .warnings,
        )
    };
    assert_eq!(
        named(&Pg2SqliteOptions::default().with_foreign_keys_omitted()),
        owned(&[(
            "PRIMARY KEY",
            "team_members_pkey",
            "team_id, user_id of team_members",
            "team_members_organization_id_user_id_fkey"
        )]),
    );
    assert_eq!(
        named(&Pg2SqliteOptions::default().with_server_derived_write_function("derived")),
        [],
        "the replica runs the cascade itself",
    );
}

#[test]
fn keys_declared_over_the_same_columns_keep_their_own_names() {
    let pg = INVITATIONS
        .replace(
            "CREATE TABLE users (id INT PRIMARY KEY);",
            "CREATE TABLE users (id INT PRIMARY KEY, handle INT UNIQUE);",
        )
        .replace(
            "accepted_by_id INT REFERENCES users (id) ON DELETE SET NULL);",
            "accepted_by_id INT REFERENCES users (handle) ON DELETE SET NULL,
  FOREIGN KEY (accepted_by_id) REFERENCES users (id),
  FOREIGN KEY (accepted_by_id) REFERENCES users (id));",
        )
        .replace(
            "GRANT SELECT ON users, invitations TO app;",
            "GRANT SELECT (id) ON users TO app;
GRANT SELECT ON invitations TO app;",
        );
    let deployment = Deployment::new("postgres", ["app"], []).expect("a valid deployment");
    let marking = Pg2SqliteOptions::default()
        .with_server_derived_write_function("derived")
        .with_deployment(deployment)
        .acting_as("app")
        .with_rls_audit_table_name("rls_audit");
    let warnings = stored_warnings(&pg, &marking);
    assert_eq!(
        readers_in(warnings),
        owned(&[
            (
                "FOREIGN KEY",
                "invitations_accepted_by_id_fkey1",
                "accepted_by_id of invitations",
                "invitations_accepted_by_id_fkey"
            ),
            (
                "FOREIGN KEY",
                "invitations_accepted_by_id_fkey2",
                "accepted_by_id of invitations",
                "invitations_accepted_by_id_fkey"
            ),
            (
                "POLICY",
                "memberships_insert",
                "accepted_by_id of invitations",
                "invitations_accepted_by_id_fkey"
            ),
        ]),
    );
}

#[test]
fn constructs_sharing_a_read_path_and_writer_share_one_warning() {
    let pg = INVITATIONS.replace(
        "accepted_by_id INT REFERENCES users (id) ON DELETE SET NULL);",
        "accepted_by_id INT UNIQUE REFERENCES users (id) ON DELETE CASCADE);",
    ) + "
CREATE TABLE seats (organization_id INT NOT NULL, invitation_id INT PRIMARY KEY);
ALTER TABLE seats ENABLE ROW LEVEL SECURITY;
CREATE POLICY seats_read ON seats FOR SELECT TO app USING (true);
CREATE POLICY seats_insert ON seats FOR INSERT TO app
  WITH CHECK ((organization_id, invitation_id) IN (SELECT * FROM pending_invitations()));
GRANT SELECT, INSERT ON seats TO app;";
    let messages: Vec<String> = stored_warnings(&pg, &options())
        .iter()
        .filter(|warning| matches!(warning, TranslationWarning::ReadsLeftToServer { .. }))
        .map(ToString::to_string)
        .collect();
    let changed = "which FOREIGN KEY invitations_accepted_by_id_fkey on invitations changes on \
                   the server alone, so the replica decides on them as they were before";
    assert_eq!(
        messages,
        [
            format!(
                "kept PRIMARY KEY invitations_pkey on invitations reads id of invitations, \
                 {changed}"
            ),
            format!(
                "kept UNIQUE invitations_accepted_by_id_key on invitations reads accepted_by_id \
                 of invitations, {changed}"
            ),
            format!(
                "kept POLICY memberships_insert on memberships, POLICY seats_insert on seats read \
                 accepted_by_id, id, organization_id of invitations through \
                 pending_invitations(), {changed}"
            ),
        ]
    );
}

/// The warnings of translating `pg` over the server's catalog, which stores
/// the `SELECT *` of the membership policy as the columns it reads.
fn stored_warnings(pg: &str, options: &Pg2SqliteOptions) -> Vec<TranslationWarning> {
    let batch = Pg2Sqlite::default().sql(pg).expect("fixture parses");
    on_server(&batch, |server| server.translate_with_report(options))
        .expect("fixture translates")
        .warnings
}

/// The warnings of a batch declaring `helpers`, a trigger whose function
/// runs `statements`, and the key clearing `invitations.accepted_by_id`.
fn helper_read_warnings(helpers: &str, statements: &str) -> Vec<TranslationWarning> {
    BothCatalogs::default()
        .sql(&format!(
            "CREATE TABLE users (id INT PRIMARY KEY);
CREATE TABLE invitations (id INT PRIMARY KEY,
  accepted_by_id INT REFERENCES users (id) ON DELETE SET NULL);
CREATE TABLE inspection_requests (id INT PRIMARY KEY);
{helpers}
CREATE FUNCTION check_invitation() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  {statements}
  RETURN NEW;
END
$$;
CREATE TRIGGER invitations_checked BEFORE UPDATE ON inspection_requests
  FOR EACH ROW EXECUTE FUNCTION check_invitation();"
        ))
        .expect("fixture parses")
        .translate_with_report(&Pg2SqliteOptions::default().with_foreign_keys_omitted())
        .expect("fixture translates")
        .warnings
}

#[test]
fn a_helper_reached_through_two_callers_names_the_first_read_path_once() {
    let warnings = helper_read_warnings(
        "CREATE FUNCTION inspect_invitation() RETURNS INT LANGUAGE sql STABLE AS $$
           SELECT accepted_by_id FROM invitations LIMIT 1
         $$;
         CREATE FUNCTION first_inspection() RETURNS INT LANGUAGE sql STABLE AS $$
           SELECT inspect_invitation()
         $$;
         CREATE FUNCTION second_inspection() RETURNS INT LANGUAGE sql STABLE AS $$
           SELECT inspect_invitation()
         $$;",
        "PERFORM first_inspection(); PERFORM second_inspection();",
    );
    assert_eq!(
        through(&warnings, "invitations_checked"),
        ["check_invitation", "first_inspection", "inspect_invitation"],
    );
    assert_eq!(
        readers_in(warnings),
        owned(&[(
            "TRIGGER",
            "invitations_checked",
            "accepted_by_id of invitations",
            "invitations_accepted_by_id_fkey",
        )]),
    );
}

#[test]
fn a_report_lists_only_columns_the_read_table_has() {
    let warnings = BothCatalogs::default()
        .sql(
            "CREATE TABLE teams (id INT PRIMARY KEY);
CREATE TABLE members (id INT PRIMARY KEY, user_id INT NOT NULL,
  team_id INT NOT NULL REFERENCES teams (id) ON DELETE CASCADE);
CREATE TABLE blocks (id INT PRIMARY KEY, user_id INT NOT NULL);
CREATE FUNCTION co_members() RETURNS TABLE (member_id INT) LANGUAGE sql STABLE AS $$
  SELECT 1
$$;
CREATE FUNCTION refuse_blocking_co_members() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM members WHERE members.user_id = new.user_id
    AND members.id IN (SELECT co_members.member_id FROM co_members())) THEN
    RAISE EXCEPTION 'co-members cannot be blocked';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER blocks_co_members BEFORE INSERT ON blocks
  FOR EACH ROW EXECUTE FUNCTION refuse_blocking_co_members();
CREATE FUNCTION refuse_blocking_anyone() RETURNS TRIGGER LANGUAGE plpgsql AS $$
BEGIN
  IF EXISTS (SELECT 1 FROM members WHERE new.user_id > 0) THEN
    RAISE EXCEPTION 'nobody can be blocked';
  END IF;
  RETURN NEW;
END
$$;
CREATE TRIGGER blocks_none BEFORE INSERT ON blocks
  FOR EACH ROW EXECUTE FUNCTION refuse_blocking_anyone();",
        )
        .expect("fixture parses")
        .translate_with_report(&Pg2SqliteOptions::default().with_foreign_keys_omitted())
        .expect("fixture translates")
        .warnings;
    let triggers: Vec<(String, String, String, String)> =
        readers_in(warnings).into_iter().filter(|(construct, ..)| construct == "TRIGGER").collect();
    assert_eq!(
        triggers,
        owned(&[
            ("TRIGGER", "blocks_co_members", "id, user_id of members", "members_team_id_fkey"),
            ("TRIGGER", "blocks_none", " of members", "members_team_id_fkey"),
        ]),
    );
}
