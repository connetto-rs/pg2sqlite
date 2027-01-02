//! Parity for every condition a `SECURITY DEFINER` helper's grant arm holds
//! and for the walks its set grows along: a joined row, an anti-join, a time
//! bound, a principal beside the caller, a delimited set, a caller gate, a
//! scalar compared as sent or lowered, a row cap lifted for a request acting
//! through no installation, a returned key capped by another helper's set, a
//! column capped by another helper's set beside the caller, a column kept
//! outside another helper's set, that set holding `NULL` or not, a setting
//! left unset or carried, read through `NULLIF` or as sent, a caller or a
//! carried setting, a carried setting beside a column another helper's set
//! caps, a walk down two edge tables kept to a selection, a walk up a tree
//! feeding a grantee set, a walk down an edge table no key orients, following
//! the edges a state, a time bound and another helper's set leave it, and a
//! walk following the edges a lifted row cap leaves it. Then for a parent arm
//! a lifted row cap keeps to, a parent arm a kind, a time bound and another
//! helper's set keep to, a parent arm kept outside another helper's pairs,
//! that helper keeping rows or none, an arm reading another helper's rows,
//! for a helper read in `FROM`, as its rows, its columns under an alias, and
//! its rows correlated with the row a policy reads, for a helper's one value
//! read as a scalar subquery, and for a test of whether another table holds a
//! row the request matches, written in an arm beside an arm reading the same
//! set through another column, or in a helper the arm inlines, and for arms
//! comparing two columns with the rows of one view.
//! Each helper guards the same table under a policy of its own, which both
//! engines read before any request and then under every request state. An
//! insert checked against a helper's one value is accepted, refused, or
//! stopped by a second row as PostgreSQL decides it.

// `register_impl` takes an unwind-safe closure, which a poisoning mutex is.
use std::sync::{Arc, Mutex};

use diesel::{data_types::PgTimestamp, pg::PgConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::{
    Pg2Sqlite, Pg2SqliteOptions, Script, SessionVariableMapping, postgres_error,
};
use sql_traits::structs::{Deployment, SessionSetting, SetPacking, SettingValue};
use sqlparser::ast::DataType;
use sqlstate::pg;

use super::harness::apply_with_seed;
use crate::helpers::{
    catalogs::{BothCatalogs, on_server},
    postgres as postgres_harness,
};

/// The owner every helper runs as, exempt from the policies it reads past.
const OWNER: &str = "CREATE ROLE conditions_owner NOLOGIN BYPASSRLS;";

/// [`OWNER`] for PostgreSQL, where roles outlive the database a case makes.
const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE conditions_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object OR unique_violation THEN NULL; END $$;";

const SCHEMA: &str = "
CREATE TABLE orgs (id TEXT PRIMARY KEY, state TEXT NOT NULL, closed_at TIMESTAMPTZ);
CREATE TABLE docs (
  id TEXT PRIMARY KEY,
  org_id TEXT NOT NULL REFERENCES orgs (id),
  kind TEXT NOT NULL,
  archived_at TIMESTAMPTZ
);
CREATE TABLE doc_parents (
  id TEXT PRIMARY KEY REFERENCES docs (id),
  parent_id TEXT NOT NULL REFERENCES docs (id)
);
CREATE TABLE attachments (
  id TEXT PRIMARY KEY REFERENCES docs (id),
  doc_id TEXT NOT NULL REFERENCES docs (id)
);
CREATE TABLE members (
  org_id TEXT NOT NULL REFERENCES orgs (id),
  user_id TEXT NOT NULL,
  role TEXT,
  PRIMARY KEY (org_id, user_id)
);
CREATE TABLE grants (
  doc_id TEXT NOT NULL REFERENCES docs (id),
  grantee TEXT NOT NULL,
  org_id TEXT NOT NULL REFERENCES orgs (id),
  expires_at TIMESTAMPTZ,
  PRIMARY KEY (doc_id, grantee)
);
CREATE TABLE blocks (
  org_id TEXT NOT NULL REFERENCES orgs (id),
  user_id TEXT NOT NULL,
  state TEXT NOT NULL,
  until_at TIMESTAMPTZ,
  PRIMARY KEY (org_id, user_id)
);
CREATE TABLE links (id TEXT PRIMARY KEY, doc_id TEXT NOT NULL REFERENCES docs (id), revoked_at TIMESTAMPTZ);
CREATE TABLE permissions (
  installation_id TEXT NOT NULL,
  org_id TEXT NOT NULL REFERENCES orgs (id),
  kind TEXT NOT NULL,
  PRIMARY KEY (installation_id, org_id, kind)
);
CREATE TABLE teams (id TEXT PRIMARY KEY, parent_id TEXT REFERENCES teams (id));
CREATE TABLE team_members (
  team_id TEXT NOT NULL REFERENCES teams (id),
  user_id TEXT NOT NULL,
  PRIMARY KEY (team_id, user_id)
);
CREATE TABLE invitations (
  doc_id TEXT NOT NULL REFERENCES docs (id),
  email TEXT NOT NULL,
  PRIMARY KEY (doc_id, email)
);
CREATE TABLE doc_links (
  id TEXT PRIMARY KEY,
  parent_id TEXT NOT NULL REFERENCES docs (id),
  child_id TEXT NOT NULL REFERENCES docs (id),
  org_id TEXT NOT NULL REFERENCES orgs (id),
  state TEXT NOT NULL,
  ended_at TIMESTAMPTZ
);

CREATE SCHEMA authz;

CREATE FUNCTION authz.caller_id() RETURNS TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT NULLIF(current_setting('app.user_id', true), '')
$$;
CREATE FUNCTION authz.installation_id() RETURNS TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT NULLIF(current_setting('app.installation_id', true), '')
$$;
CREATE FUNCTION authz.link_ids() RETURNS TEXT[]
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT string_to_array(NULLIF(current_setting('app.link_ids', true), ''), ',')
$$;

CREATE FUNCTION authz.member_orgs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT member.org_id FROM public.members member
  JOIN public.orgs org ON org.id = member.org_id
  WHERE member.user_id = authz.caller_id() AND member.role IS NOT NULL AND org.state = 'active'
    AND (org.closed_at IS NULL OR org.closed_at > now())
$$;

CREATE FUNCTION authz.granted_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee IN (authz.caller_id(), authz.installation_id())
    AND (grant_row.expires_at IS NULL OR grant_row.expires_at > now())
    AND NOT EXISTS (
      SELECT 1 FROM public.blocks block
      WHERE block.org_id = grant_row.org_id AND block.user_id = grant_row.grantee
        AND block.state = 'active' AND (block.until_at IS NULL OR block.until_at > now())
    )
$$;

CREATE FUNCTION authz.linked_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT link.doc_id FROM public.links link
  WHERE link.id = ANY (authz.link_ids()) AND link.revoked_at IS NULL
$$;

CREATE FUNCTION authz.signed_in_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'page' AND current_setting('app.user_id', true) <> ''
    AND current_setting('app.user_id', true) <> 'u3'
$$;

CREATE FUNCTION authz.leveled_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'file' AND NULLIF(current_setting('app.level', true), '')::int <> '7'
$$;

CREATE FUNCTION authz.listed_org_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.org_id IN (
    SELECT jsonb_array_elements_text(NULLIF(current_setting('app.org_ids', true), '')::jsonb))
$$;

CREATE FUNCTION authz.invited_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT invitation.doc_id FROM public.invitations invitation
  WHERE invitation.email = NULLIF(current_setting('app.verified_email', true), '')
$$;

CREATE FUNCTION authz.lowered_invited_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT invitation.doc_id FROM public.invitations invitation
  WHERE invitation.email = lower(current_setting('app.verified_email', true))
$$;

CREATE FUNCTION authz.capped_kinds() RETURNS TABLE (org_id TEXT, kind TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT permission.org_id, permission.kind FROM public.permissions permission
  WHERE permission.installation_id = authz.installation_id()
$$;

CREATE FUNCTION authz.capped_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'page'
    AND (authz.installation_id() IS NULL
      OR (doc.org_id, 'page') IN (SELECT * FROM authz.capped_kinds()))
$$;

CREATE FUNCTION authz.administered_orgs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT member.org_id FROM public.members member
  JOIN public.orgs org ON org.id = member.org_id
  WHERE member.user_id = authz.caller_id() AND org.state = 'active'
    AND (authz.installation_id() IS NULL
      OR (org.id, 'page') IN (SELECT * FROM authz.capped_kinds()))
$$;

CREATE FUNCTION authz.kinds_for(wanted TEXT) RETURNS TABLE (org_id TEXT, kind TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT permission.org_id, permission.kind FROM public.permissions permission
  WHERE permission.installation_id = authz.installation_id() AND wanted = 'page'
$$;

CREATE FUNCTION authz.spaced_kinds() RETURNS TABLE (\"org id\" TEXT, kind TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT permission.org_id, permission.kind FROM public.permissions permission
  WHERE permission.installation_id = authz.installation_id()
$$;

CREATE FUNCTION authz.capped_files() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'file'
    AND (authz.installation_id() IS NULL
      OR (doc.org_id, 'file') IN (SELECT * FROM authz.kinds_for('file')))
$$;

CREATE FUNCTION authz.reachable_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT grant_row.doc_id FROM public.grants grant_row
    WHERE grant_row.grantee = authz.caller_id()
    UNION
    SELECT child.id FROM reached CROSS JOIN LATERAL (
      SELECT parent.id FROM public.doc_parents parent WHERE parent.parent_id = reached.id
      UNION ALL
      SELECT attachment.id FROM public.attachments attachment WHERE attachment.doc_id = reached.id
    ) child
  )
  SELECT doc.id FROM public.docs doc
  WHERE doc.id IN (SELECT id FROM reached)
    AND (authz.installation_id() IS NULL
      OR (doc.org_id, doc.kind) IN (SELECT * FROM authz.capped_kinds()))
$$;

CREATE FUNCTION authz.caller_teams() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT member.team_id FROM public.team_members member WHERE member.user_id = authz.caller_id()
    UNION
    SELECT team.parent_id FROM public.teams team JOIN reached ON team.id = reached.id
  )
  SELECT id FROM reached
$$;

CREATE FUNCTION authz.team_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee IN (SELECT authz.caller_teams())
$$;

CREATE FUNCTION authz.called_orgs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT org.id FROM authz.member_orgs() org(id)
$$;

CREATE FUNCTION authz.granted_pages() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'page' AND doc.id IN (SELECT authz.granted_docs())
$$;

CREATE FUNCTION authz.blocked_orgs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT block.org_id FROM public.blocks block
  WHERE block.user_id = authz.caller_id() AND block.state = 'active'
$$;

CREATE FUNCTION authz.unblocked_pages() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'page' AND NOT (doc.org_id = ANY (ARRAY(SELECT authz.blocked_orgs())))
$$;

CREATE FUNCTION authz.non_team_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee NOT IN (SELECT authz.caller_teams())
$$;

CREATE FUNCTION authz.member_granted_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee = authz.caller_id() AND grant_row.org_id IN (SELECT authz.member_orgs())
$$;

CREATE FUNCTION authz.uninstalled_grants() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee = authz.caller_id() AND authz.installation_id() IS NULL
$$;

CREATE FUNCTION authz.never_installed_files() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'file' AND current_setting('app.installation_id', true) IS NULL
$$;

CREATE FUNCTION authz.installed_grants() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee = authz.caller_id() AND authz.installation_id() IS NOT NULL
$$;

CREATE FUNCTION authz.ever_installed_files() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'file' AND current_setting('app.installation_id', true) IS NOT NULL
$$;

CREATE FUNCTION authz.signed_in_or_installed_pages() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.kind = 'page'
    AND ((SELECT authz.caller_id()) IS NOT NULL OR (SELECT authz.installation_id()) IS NOT NULL)
$$;

CREATE FUNCTION authz.installed_member_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.org_id IN (SELECT authz.member_orgs()) AND authz.installation_id() IS NOT NULL
  UNION
  SELECT grant_row.doc_id FROM public.grants grant_row
  WHERE grant_row.grantee IN (SELECT authz.member_orgs())
$$;

CREATE FUNCTION authz.linked_down_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT grant_row.doc_id FROM public.grants grant_row
    WHERE grant_row.grantee = authz.caller_id()
    UNION
    SELECT link.child_id FROM public.doc_links link
    JOIN reached ON reached.id = link.parent_id
    WHERE link.state = 'active' AND (link.ended_at IS NULL OR link.ended_at > now())
      AND NOT (link.org_id = ANY (ARRAY(SELECT authz.blocked_orgs())))
  )
  SELECT reached.id FROM reached
$$;

CREATE FUNCTION authz.capped_linked_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE reached (id) AS (
    SELECT grant_row.doc_id FROM public.grants grant_row
    WHERE grant_row.grantee = authz.caller_id()
    UNION
    SELECT link.child_id FROM public.doc_links link
    JOIN reached ON reached.id = link.parent_id
    WHERE (SELECT authz.installation_id()) IS NULL
      OR (link.org_id, 'page') IN (SELECT * FROM authz.capped_kinds())
  )
  SELECT reached.id FROM reached
$$;

CREATE FUNCTION authz.capped_member_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.org_id IN (SELECT authz.member_orgs())
    AND ((SELECT authz.installation_id()) IS NULL
      OR (doc.org_id, doc.kind) IN (SELECT * FROM authz.capped_kinds()))
$$;

CREATE FUNCTION authz.kept_member_files() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.org_id IN (SELECT authz.member_orgs())
    AND doc.kind = 'file' AND (doc.archived_at IS NULL OR doc.archived_at > now())
    AND doc.id NOT IN (SELECT authz.granted_docs())
$$;

CREATE FUNCTION authz.uncapped_member_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.org_id IN (SELECT authz.member_orgs())
    AND (doc.org_id, doc.kind) NOT IN (SELECT * FROM authz.capped_kinds())
$$;

CREATE FUNCTION authz.unfiled_member_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.org_id IN (SELECT authz.member_orgs())
    AND (doc.org_id, doc.kind) NOT IN (SELECT * FROM authz.kinds_for('file'))
$$;

CREATE FUNCTION authz.acting_org() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT member.org_id FROM public.members member
  WHERE member.user_id = authz.caller_id() AND member.role IS NULL
  UNION ALL
  SELECT permission.org_id FROM public.permissions permission
  WHERE permission.installation_id = authz.installation_id() AND authz.caller_id() IS NULL
$$;

CREATE FUNCTION authz.unblocked_granted_docs() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc
  WHERE doc.id IN (SELECT authz.granted_docs())
    AND NOT EXISTS (
      SELECT 1 FROM public.blocks block
      WHERE block.user_id = authz.caller_id() AND block.state = 'active'
        AND (block.until_at IS NULL OR block.until_at > now())
    )
  UNION
  SELECT doc.id FROM public.docs doc WHERE doc.org_id IN (SELECT authz.granted_docs())
$$;

CREATE FUNCTION authz.listed_active_org() RETURNS BOOLEAN
LANGUAGE sql STABLE SET search_path = '' AS $$
  SELECT EXISTS (
    SELECT 1 FROM public.orgs org
    WHERE org.id IN (
        SELECT jsonb_array_elements_text(NULLIF(current_setting('app.org_ids', true), '')::jsonb))
      AND org.state = 'active' AND (org.closed_at IS NULL OR org.closed_at > now())
  )
$$;

CREATE FUNCTION authz.listed_active_org_files() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT doc.id FROM public.docs doc WHERE doc.kind = 'file' AND (SELECT authz.listed_active_org())
$$;

ALTER FUNCTION authz.caller_id() OWNER TO conditions_owner;
ALTER FUNCTION authz.installation_id() OWNER TO conditions_owner;
ALTER FUNCTION authz.link_ids() OWNER TO conditions_owner;
ALTER FUNCTION authz.member_orgs() OWNER TO conditions_owner;
ALTER FUNCTION authz.administered_orgs() OWNER TO conditions_owner;
ALTER FUNCTION authz.granted_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.linked_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.signed_in_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.leveled_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.listed_org_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.invited_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.lowered_invited_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.capped_kinds() OWNER TO conditions_owner;
ALTER FUNCTION authz.capped_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.kinds_for(TEXT) OWNER TO conditions_owner;
ALTER FUNCTION authz.spaced_kinds() OWNER TO conditions_owner;
ALTER FUNCTION authz.capped_files() OWNER TO conditions_owner;
ALTER FUNCTION authz.reachable_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.caller_teams() OWNER TO conditions_owner;
ALTER FUNCTION authz.team_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.called_orgs() OWNER TO conditions_owner;
ALTER FUNCTION authz.granted_pages() OWNER TO conditions_owner;
ALTER FUNCTION authz.blocked_orgs() OWNER TO conditions_owner;
ALTER FUNCTION authz.unblocked_pages() OWNER TO conditions_owner;
ALTER FUNCTION authz.non_team_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.member_granted_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.uninstalled_grants() OWNER TO conditions_owner;
ALTER FUNCTION authz.never_installed_files() OWNER TO conditions_owner;
ALTER FUNCTION authz.installed_grants() OWNER TO conditions_owner;
ALTER FUNCTION authz.ever_installed_files() OWNER TO conditions_owner;
ALTER FUNCTION authz.signed_in_or_installed_pages() OWNER TO conditions_owner;
ALTER FUNCTION authz.installed_member_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.linked_down_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.capped_linked_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.capped_member_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.kept_member_files() OWNER TO conditions_owner;
ALTER FUNCTION authz.uncapped_member_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.unfiled_member_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.acting_org() OWNER TO conditions_owner;
ALTER FUNCTION authz.unblocked_granted_docs() OWNER TO conditions_owner;
ALTER FUNCTION authz.listed_active_org() OWNER TO conditions_owner;
ALTER FUNCTION authz.listed_active_org_files() OWNER TO conditions_owner;
CREATE VIEW authz.viewed_docs AS
SELECT held.doc_id FROM public.grants held WHERE held.grantee = authz.caller_id();
ALTER VIEW authz.viewed_docs OWNER TO conditions_owner;
CREATE FUNCTION authz.viewed_attachments() RETURNS SETOF TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT attachment.id FROM public.attachments attachment
  WHERE attachment.id IN (SELECT * FROM authz.viewed_docs)
  UNION
  SELECT attachment.id FROM public.attachments attachment
  WHERE attachment.doc_id IN (SELECT * FROM authz.viewed_docs)
$$;
ALTER FUNCTION authz.viewed_attachments() OWNER TO conditions_owner;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA authz FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO conditions_owner;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO conditions_owner;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO conditions_owner;

ALTER TABLE docs ENABLE ROW LEVEL SECURITY;
";

/// The reader role's rights on PostgreSQL, which the cluster creates.
const PG_READER_GRANTS: &str = "
GRANT SELECT, INSERT ON docs TO app;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
";

/// Each helper's policy over `docs`, one case per condition it carries or
/// place its rows are read in.
const CASES: [(&str, &str); 40] = [
    ("a joined row", "org_id IN (SELECT authz.member_orgs())"),
    ("a row cap over a joined row", "org_id IN (SELECT authz.administered_orgs())"),
    ("an anti-join, time bounds and a principal", "id IN (SELECT authz.granted_docs())"),
    ("a delimited set", "id = ANY (ARRAY(SELECT authz.linked_docs()))"),
    ("a caller gate", "id IN (SELECT authz.signed_in_docs())"),
    ("a caller gate in the declared type", "id IN (SELECT authz.leveled_docs())"),
    ("a JSON array set", "id IN (SELECT authz.listed_org_docs())"),
    ("a scalar", "id IN (SELECT authz.invited_docs())"),
    ("a lowered scalar", "id IN (SELECT authz.lowered_invited_docs())"),
    ("a lifted row cap", "id IN (SELECT authz.capped_docs())"),
    ("a lifted row cap over no row", "id IN (SELECT authz.capped_files())"),
    ("a walk down kept to a selection", "id IN (SELECT authz.reachable_docs())"),
    ("a walk up feeding a grantee set", "id IN (SELECT authz.team_docs())"),
    ("a walk down edges a condition filters", "id IN (SELECT authz.linked_down_docs())"),
    ("a walk down edges a lifted row cap filters", "id IN (SELECT authz.capped_linked_docs())"),
    ("a parent row a lifted row cap keeps", "id IN (SELECT authz.capped_member_docs())"),
    (
        "a parent row a kind, a time bound and another helper's set keep",
        "id IN (SELECT authz.kept_member_files())",
    ),
    ("a parent row outside another helper's pairs", "id IN (SELECT authz.uncapped_member_docs())"),
    (
        "a parent row outside pairs a helper keeps none of",
        "id IN (SELECT authz.unfiled_member_docs())",
    ),
    ("a returned key capped by another helper's set", "id IN (SELECT authz.granted_pages())"),
    ("a column outside another helper's set", "id IN (SELECT authz.unblocked_pages())"),
    ("a column outside a set holding NULL", "id IN (SELECT authz.non_team_docs())"),
    ("a column capped beside the caller", "id IN (SELECT authz.member_granted_docs())"),
    ("a setting left unset through NULLIF", "id IN (SELECT authz.uninstalled_grants())"),
    ("a setting left unset as sent", "id IN (SELECT authz.never_installed_files())"),
    ("a setting carried through NULLIF", "id IN (SELECT authz.installed_grants())"),
    ("a setting carried as sent", "id IN (SELECT authz.ever_installed_files())"),
    ("a caller or a carried setting", "id IN (SELECT authz.signed_in_or_installed_pages())"),
    (
        "a carried setting beside a column another helper's set caps",
        "id IN (SELECT authz.installed_member_docs())",
    ),
    ("an arm reading another helper's rows", "org_id IN (SELECT authz.called_orgs())"),
    ("a set helper's rows", "org_id IN (SELECT member_orgs FROM authz.member_orgs())"),
    ("a set helper's rows under an alias", "org_id IN (SELECT o FROM authz.member_orgs() o)"),
    ("a table helper's column", "kind IN (SELECT capped.kind FROM authz.capped_kinds() capped)"),
    (
        "a table helper's columns renamed",
        "(org_id, kind) IN (SELECT o, k FROM authz.capped_kinds() AS capped (o, k))",
    ),
    (
        "a table helper's column named with a space",
        "(org_id, kind) IN (SELECT \"org id\", kind FROM authz.spaced_kinds())",
    ),
    (
        "a table helper's rows correlated",
        "EXISTS (SELECT 1 FROM authz.capped_kinds() capped \
         WHERE capped.org_id = docs.org_id AND capped.kind = docs.kind)",
    ),
    ("a helper's one value", "org_id = (SELECT authz.acting_org())"),
    ("a table test in the arm", "id IN (SELECT authz.unblocked_granted_docs())"),
    ("a table test in an inlined helper", "id IN (SELECT authz.listed_active_org_files())"),
    ("a view's rows read through two columns", "id IN (SELECT authz.viewed_attachments())"),
];

/// What a request carries, `''` standing for a setting it sends empty and
/// `None` for one the session never set, which no request reproduces once
/// the setting was set.
#[derive(Debug, Clone, Copy)]
struct Request {
    user: Option<&'static str>,
    installation: Option<&'static str>,
    links: Option<&'static str>,
    orgs: Option<&'static str>,
    level: Option<&'static str>,
    email: Option<&'static str>,
}

/// The cases reading a table helper's rows through `*`, which PostgreSQL
/// stores as the column list it expands to, so the parsed catalog holds the
/// policy as written and these run over the server catalog alone.
const STARRED_CASES: [(&str, &str); 4] = [
    ("a table helper's rows", "(org_id, kind) IN (SELECT * FROM authz.capped_kinds())"),
    (
        "a table helper's rows excluded",
        "(org_id, kind) NOT IN (SELECT * FROM authz.capped_kinds())",
    ),
    ("a table helper's argument", "(org_id, kind) IN (SELECT * FROM authz.kinds_for('page'))"),
    (
        "a table helper keeping no row for its argument",
        "(org_id, kind) NOT IN (SELECT * FROM authz.kinds_for('file'))",
    ),
];

/// What a session holds before any request, the user the harness sets on
/// every connection and no other setting.
const UNSENT: Request = Request {
    user: Some(postgres_harness::DEFAULT_SESSION_USER),
    installation: None,
    links: None,
    orgs: None,
    level: None,
    email: None,
};

/// A request with nothing set but `user`, `installation` and `links`.
const fn request(user: &'static str, installation: &'static str, links: &'static str) -> Request {
    Request {
        user: Some(user),
        installation: Some(installation),
        links: Some(links),
        orgs: Some(""),
        level: Some(""),
        email: Some(""),
    }
}

/// A request with nothing set but `level`.
const fn leveled(level: &'static str) -> Request {
    Request { level: Some(level), ..request("", "", "") }
}

/// A request with nothing set but `email`.
const fn emailed(email: &'static str) -> Request {
    Request { email: Some(email), ..request("", "", "") }
}

const REQUESTS: [Request; 16] = [
    request("", "", ""),
    request("u1", "", ""),
    request("u2", "", ""),
    request("u3", "", ""),
    request("u1", "i1", ""),
    request("", "i1", ""),
    request("", "", "l1,l2"),
    request("u2", "", "l1"),
    Request { orgs: Some("[\"o2\"]"), ..request("", "", "") },
    Request { orgs: Some("[\"o1\", \"o9\"]"), ..request("u1", "", "") },
    Request { orgs: Some("[\"o3\"]"), ..request("", "", "") },
    leveled("07"),
    leveled("8"),
    emailed("eve@example.com"),
    emailed("Eve@Example.COM"),
    emailed("mallory@example.com"),
];

/// An instant well before the test runs, or well after.
#[derive(Debug, Clone, Copy)]
enum Stamp {
    Past,
    Future,
}

/// 2000-01-01 and 2100-01-01 at midnight UTC.
const PG_PAST: PgTimestamp = PgTimestamp(0);
const PG_FUTURE: PgTimestamp = PgTimestamp(36_525 * 86_400 * 1_000_000);
const STORED_PAST: &str = "2000-01-01 00:00:00.000000+00:00";
const STORED_FUTURE: &str = "2100-01-01 00:00:00.000000+00:00";

const ORGS: [(&str, &str, Option<Stamp>); 4] = [
    ("o1", "active", None),
    ("o2", "suspended", None),
    ("o3", "active", Some(Stamp::Past)),
    ("o4", "active", Some(Stamp::Future)),
];
const DOCS: [(&str, &str, &str, Option<Stamp>); 8] = [
    ("d1", "o1", "page", None),
    ("d2", "o1", "file", None),
    ("d3", "o2", "page", None),
    ("d4", "o1", "page", None),
    ("d5", "o1", "file", Some(Stamp::Past)),
    ("d6", "o2", "file", None),
    ("d7", "o3", "page", None),
    ("d8", "o4", "file", Some(Stamp::Future)),
];
const DOC_PARENTS: [(&str, &str); 1] = [("d4", "d1")];
const ATTACHMENTS: [(&str, &str); 1] = [("d5", "d4")];
const MEMBERS: [(&str, &str, Option<&str>); 6] = [
    ("o1", "u1", Some("admin")),
    ("o2", "u2", Some("admin")),
    ("o2", "u1", Some("admin")),
    ("o3", "u1", Some("admin")),
    ("o4", "u1", Some("admin")),
    ("o4", "u2", None),
];
const GRANTS: [(&str, &str, &str, Option<Stamp>); 8] = [
    ("d1", "u1", "o1", None),
    ("d3", "u2", "o2", Some(Stamp::Past)),
    ("d6", "u2", "o2", Some(Stamp::Future)),
    ("d2", "i1", "o1", None),
    ("d3", "t2", "o2", None),
    ("d6", "u1", "o2", None),
    ("d4", "u2", "o1", None),
    ("d5", "", "o1", None),
];
const BLOCKS: [(&str, &str, &str, Option<Stamp>); 3] = [
    ("o2", "u1", "active", None),
    ("o1", "u1", "lifted", None),
    ("o1", "u2", "active", Some(Stamp::Past)),
];
const LINKS: [(&str, &str, Option<Stamp>); 2] =
    [("l1", "d2", None), ("l2", "d3", Some(Stamp::Past))];
const PERMISSIONS: [(&str, &str, &str); 1] = [("i1", "o1", "page")];
const TEAMS: [(&str, Option<&str>); 3] = [("t1", None), ("t2", Some("t1")), ("t3", Some("t2"))];
const TEAM_MEMBERS: [(&str, &str); 1] = [("t3", "u2")];
const INVITATIONS: [(&str, &str); 4] =
    [("d1", "eve@example.com"), ("d2", "Eve@Example.COM"), ("d3", "bob@example.com"), ("d6", "")];
const DOC_LINKS: [(&str, &str, &str, &str, Option<Stamp>); 8] = [
    ("d1", "d2", "o1", "active", None),
    ("d1", "d5", "o2", "active", None),
    ("d1", "d4", "o1", "revoked", None),
    ("d2", "d7", "o1", "active", Some(Stamp::Past)),
    ("d2", "d8", "o1", "active", Some(Stamp::Future)),
    ("d8", "d1", "o1", "active", None),
    ("d4", "d5", "o3", "active", None),
    ("d4", "d8", "o1", "active", None),
];

mod schema {
    /// Declares the tables, every instant column holding `$instant`.
    macro_rules! tables {
        ($instant:ident) => {
            diesel::table! { orgs (id) { id -> Text, state -> Text, closed_at -> Nullable<$instant>, } }
            diesel::table! {
                docs (id) { id -> Text, org_id -> Text, kind -> Text, archived_at -> Nullable<$instant>, }
            }
            diesel::table! { doc_parents (id) { id -> Text, parent_id -> Text, } }
            diesel::table! { attachments (id) { id -> Text, doc_id -> Text, } }
            diesel::table! {
                members (org_id, user_id) { org_id -> Text, user_id -> Text, role -> Nullable<Text>, }
            }
            diesel::table! {
                grants (doc_id, grantee) {
                    doc_id -> Text,
                    grantee -> Text,
                    org_id -> Text,
                    expires_at -> Nullable<$instant>,
                }
            }
            diesel::table! {
                blocks (org_id, user_id) {
                    org_id -> Text,
                    user_id -> Text,
                    state -> Text,
                    until_at -> Nullable<$instant>,
                }
            }
            diesel::table! {
                links (id) { id -> Text, doc_id -> Text, revoked_at -> Nullable<$instant>, }
            }
            diesel::table! {
                permissions (installation_id, org_id, kind) {
                    installation_id -> Text,
                    org_id -> Text,
                    kind -> Text,
                }
            }
            diesel::table! { teams (id) { id -> Text, parent_id -> Nullable<Text>, } }
            diesel::table! { team_members (team_id, user_id) { team_id -> Text, user_id -> Text, } }
            diesel::table! { invitations (doc_id, email) { doc_id -> Text, email -> Text, } }
            diesel::table! {
                doc_links (id) {
                    id -> Text,
                    parent_id -> Text,
                    child_id -> Text,
                    org_id -> Text,
                    state -> Text,
                    ended_at -> Nullable<$instant>,
                }
            }
        };
    }

    pub mod source {
        tables!(Timestamptz);
    }

    pub mod replica {
        tables!(Text);
        diesel::table! {
            /// The table behind the `docs` view.
            docs_rls (id) { id -> Text, org_id -> Text, kind -> Text, archived_at -> Nullable<Text>, }
        }
    }
}

#[declare_sql_function]
extern "SQL" {
    /// PostgreSQL's `set_config`, which sets `name` to `value` for the session.
    fn set_config(
        name: diesel::sql_types::Text,
        value: diesel::sql_types::Text,
        is_local: diesel::sql_types::Bool,
    ) -> diesel::sql_types::Text;
    /// The replica's stand-in for `current_setting('app.user_id', true)`.
    fn app_user_id() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.installation_id',
    /// true)`.
    fn app_installation_id() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.link_ids', true)`.
    fn app_link_ids() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.org_ids', true)`.
    fn app_org_ids() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.level', true)`.
    fn app_level() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
    /// The replica's stand-in for `current_setting('app.verified_email',
    /// true)`.
    fn app_verified_email() -> diesel::sql_types::Nullable<diesel::sql_types::Text>;
}

/// Seeds the rows through the path that bypasses the policy, the table owner
/// on PostgreSQL and the backing table on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $docs:ident, $past:expr, $future:expr) => {{
        use schema::$schema::{
            attachments, blocks, doc_links, doc_parents, grants, invitations, links, members, orgs,
            permissions, team_members, teams,
        };
        let stamp = |stamp: Option<Stamp>| {
            stamp.map(|stamp| {
                match stamp {
                    Stamp::Past => $past,
                    Stamp::Future => $future,
                }
            })
        };
        for (id, state, closed) in ORGS {
            diesel::insert_into(orgs::table)
                .values((orgs::id.eq(id), orgs::state.eq(state), orgs::closed_at.eq(stamp(closed))))
                .execute($connection)
                .expect("seed orgs");
        }
        for (id, org, kind, archived) in DOCS {
            diesel::insert_into(schema::$schema::$docs::table)
                .values((
                    schema::$schema::$docs::id.eq(id),
                    schema::$schema::$docs::org_id.eq(org),
                    schema::$schema::$docs::kind.eq(kind),
                    schema::$schema::$docs::archived_at.eq(stamp(archived)),
                ))
                .execute($connection)
                .expect("seed docs");
        }
        for (id, parent) in DOC_PARENTS {
            diesel::insert_into(doc_parents::table)
                .values((doc_parents::id.eq(id), doc_parents::parent_id.eq(parent)))
                .execute($connection)
                .expect("seed doc parents");
        }
        for (id, doc) in ATTACHMENTS {
            diesel::insert_into(attachments::table)
                .values((attachments::id.eq(id), attachments::doc_id.eq(doc)))
                .execute($connection)
                .expect("seed attachments");
        }
        for (org, user, role) in MEMBERS {
            diesel::insert_into(members::table)
                .values((
                    members::org_id.eq(org),
                    members::user_id.eq(user),
                    members::role.eq(role),
                ))
                .execute($connection)
                .expect("seed members");
        }
        for (doc, grantee, org, expiry) in GRANTS {
            diesel::insert_into(grants::table)
                .values((
                    grants::doc_id.eq(doc),
                    grants::grantee.eq(grantee),
                    grants::org_id.eq(org),
                    grants::expires_at.eq(stamp(expiry)),
                ))
                .execute($connection)
                .expect("seed grants");
        }
        for (org, user, state, until) in BLOCKS {
            diesel::insert_into(blocks::table)
                .values((
                    blocks::org_id.eq(org),
                    blocks::user_id.eq(user),
                    blocks::state.eq(state),
                    blocks::until_at.eq(stamp(until)),
                ))
                .execute($connection)
                .expect("seed blocks");
        }
        for (id, doc, revoked) in LINKS {
            diesel::insert_into(links::table)
                .values((
                    links::id.eq(id),
                    links::doc_id.eq(doc),
                    links::revoked_at.eq(stamp(revoked)),
                ))
                .execute($connection)
                .expect("seed links");
        }
        for (installation, org, kind) in PERMISSIONS {
            diesel::insert_into(permissions::table)
                .values((
                    permissions::installation_id.eq(installation),
                    permissions::org_id.eq(org),
                    permissions::kind.eq(kind),
                ))
                .execute($connection)
                .expect("seed permissions");
        }
        for (id, parent) in TEAMS {
            diesel::insert_into(teams::table)
                .values((teams::id.eq(id), teams::parent_id.eq(parent)))
                .execute($connection)
                .expect("seed teams");
        }
        for (team, user) in TEAM_MEMBERS {
            diesel::insert_into(team_members::table)
                .values((team_members::team_id.eq(team), team_members::user_id.eq(user)))
                .execute($connection)
                .expect("seed team members");
        }
        for (doc, email) in INVITATIONS {
            diesel::insert_into(invitations::table)
                .values((invitations::doc_id.eq(doc), invitations::email.eq(email)))
                .execute($connection)
                .expect("seed invitations");
        }
        for (position, (parent, child, org, state, ended)) in DOC_LINKS.into_iter().enumerate() {
            diesel::insert_into(doc_links::table)
                .values((
                    doc_links::id.eq(format!("k{position}")),
                    doc_links::parent_id.eq(parent),
                    doc_links::child_id.eq(child),
                    doc_links::org_id.eq(org),
                    doc_links::state.eq(state),
                    doc_links::ended_at.eq(stamp(ended)),
                ))
                .execute($connection)
                .expect("seed doc links");
        }
    }};
}

/// The docs a connection's reader sees, in order.
fn visible<C>(connection: &mut C) -> Vec<String>
where
    C: diesel::Connection,
    String: diesel::deserialize::FromSqlRow<diesel::sql_types::Text, C::Backend>,
    for<'q> diesel::dsl::Order<
        diesel::dsl::Select<schema::source::docs::table, schema::source::docs::id>,
        schema::source::docs::id,
    >: diesel::query_dsl::LoadQuery<'q, C, String>,
{
    use schema::source::docs;
    docs::table.select(docs::id).order(docs::id).load(connection).expect("read docs")
}

fn deployment() -> Deployment {
    let unset = |name: &str, value| {
        SessionSetting::value(name, value).expect("a custom setting name").may_be_unset()
    };
    Deployment::new(
        "authenticator",
        ["app"],
        [
            unset("app.user_id", SettingValue::Caller(DataType::Text)),
            unset(
                "app.installation_id",
                SettingValue::Principal { kind: "installation".into(), identity: DataType::Text },
            ),
            unset(
                "app.link_ids",
                SettingValue::Set {
                    element: DataType::Text,
                    packing: SetPacking::Delimited(",".into()),
                },
            ),
            unset(
                "app.org_ids",
                SettingValue::Set { element: DataType::Text, packing: SetPacking::JsonArray },
            ),
            unset("app.level", SettingValue::Caller(DataType::Int(None))),
            unset("app.verified_email", SettingValue::Scalar(DataType::Text)),
        ],
    )
    .expect("a valid deployment")
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_rls_audit_table_name("rls_audit")
        .with_session_variable(SessionVariableMapping::new("app.user_id", "app_user_id"))
        .with_session_variable(SessionVariableMapping::new(
            "app.installation_id",
            "app_installation_id",
        ))
        .with_session_variable(SessionVariableMapping::new("app.link_ids", "app_link_ids"))
        .with_session_variable(SessionVariableMapping::new("app.org_ids", "app_org_ids"))
        .with_session_variable(SessionVariableMapping::new("app.level", "app_level"))
        .with_session_variable(SessionVariableMapping::new(
            "app.verified_email",
            "app_verified_email",
        ))
        .with_deployment(deployment())
}

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY docs_read ON docs FOR SELECT USING ({predicate});")
}

fn postgres(policy: &str) -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    for script in [PG_OWNER, SCHEMA, PG_READER_GRANTS, policy] {
        postgres_harness::apply(connection.connection(), script)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the document: {error}"));
    }
    seed!(connection.connection(), source, docs, PG_PAST, PG_FUTURE);
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE app").execute(connection.connection()).expect("set role app");
    connection
}

/// The translation of `policy` over both catalogs.
fn over_both(policy: &str) -> Script {
    BothCatalogs::default()
        .sql(&format!("{OWNER}{SCHEMA}{policy}"))
        .expect("parse")
        .translate(&options())
        .unwrap_or_else(|error| panic!("pg2sqlite refused {policy}: {error}"))
}

/// The translation of `policy` over the server catalog alone.
fn over_server(policy: &str) -> Script {
    let batch = Pg2Sqlite::default().sql(&format!("{OWNER}{SCHEMA}{policy}")).expect("parse");
    on_server(&batch, |server| server.translate(&options()))
        .unwrap_or_else(|error| panic!("pg2sqlite refused {policy}: {error}"))
}

/// The replica `translate` makes of `policy`, whose settings read what
/// `request` holds.
fn sqlite(
    policy: &str,
    request: &Arc<Mutex<Request>>,
    translate: fn(&str) -> Script,
) -> SqliteConnection {
    let translated = translate(policy);
    let mut connection = SqliteConnection::establish(":memory:").expect("open SQLite");
    translated.register_functions(&mut connection).expect("register helper functions");
    let translated = translated.into_vec();
    let read = |pick: fn(&Request) -> Option<&'static str>| {
        let request = Arc::clone(request);
        move || pick(&request.lock().expect("the request lock")).map(str::to_owned)
    };
    app_user_id_utils::register_impl(&mut connection, read(|request| request.user))
        .expect("register app_user_id");
    app_installation_id_utils::register_impl(&mut connection, read(|request| request.installation))
        .expect("register app_installation_id");
    app_link_ids_utils::register_impl(&mut connection, read(|request| request.links))
        .expect("register app_link_ids");
    app_org_ids_utils::register_impl(&mut connection, read(|request| request.orgs))
        .expect("register app_org_ids");
    app_level_utils::register_impl(&mut connection, read(|request| request.level))
        .expect("register app_level");
    app_verified_email_utils::register_impl(&mut connection, read(|request| request.email))
        .expect("register app_verified_email");
    apply_with_seed(&mut connection, &translated, |connection| {
        seed!(connection, replica, docs_rls, STORED_PAST, STORED_FUTURE);
    });
    connection
}

/// Sets every setting `request` carries.
///
/// # Panics
///
/// Panics on a setting `request` leaves never set, which a session that set
/// it cannot return to.
fn send(connection: &mut PgConnection, request: Request) {
    for (name, value) in [
        ("app.user_id", request.user),
        ("app.installation_id", request.installation),
        ("app.link_ids", request.links),
        ("app.org_ids", request.orgs),
        ("app.level", request.level),
        ("app.verified_email", request.email),
    ] {
        let value = value.unwrap_or_else(|| panic!("{name} cannot be unset once set"));
        diesel::select(set_config(name, value, false))
            .execute(connection)
            .unwrap_or_else(|error| panic!("set {name}: {error}"));
    }
}

#[test]
fn every_helper_condition_keeps_the_rows_postgresql_keeps() {
    assert_cases(&CASES, over_both);
}

#[test]
fn every_starred_helper_condition_keeps_the_rows_postgresql_keeps() {
    assert_cases(&STARRED_CASES, over_server);
}

/// Asserts that the replica `translate` makes keeps the rows PostgreSQL
/// keeps under each of `cases` and every request, and that some request
/// keeps a row.
fn assert_cases(cases: &[(&str, &str)], translate: fn(&str) -> Script) {
    for (case, predicate) in cases {
        let read = policy(predicate);
        let mut source = postgres(&read);
        let current = Arc::new(Mutex::new(UNSENT));
        let mut replica = sqlite(&read, &current, translate);
        let expected = visible(source.connection());
        assert_eq!(visible(&mut replica), expected, "{case} before any request");
        let mut kept_any = !expected.is_empty();
        for request in REQUESTS {
            send(source.connection(), request);
            *current.lock().expect("the request lock") = request;
            let expected = visible(source.connection());
            kept_any |= !expected.is_empty();
            assert_eq!(visible(&mut replica), expected, "{case} under {request:?}");
        }
        assert!(kept_any, "{case} keeps no row under any request, which measures nothing");
    }
}

/// Inserts a page of `$org` under `$id` into the `docs` of `$schema`.
macro_rules! insert_page {
    ($connection:expr, $schema:ident, $id:expr, $org:expr) => {{
        use schema::$schema::docs;
        diesel::insert_into(docs::table)
            .values((docs::id.eq($id), docs::org_id.eq($org), docs::kind.eq("page")))
            .execute($connection)
    }};
}

/// What became of an insert, the policy accepting or refusing it, or the
/// check stopped by a scalar subquery answering a second row.
fn outcome(result: QueryResult<usize>) -> &'static str {
    match result {
        Ok(_) => "inserted",
        Err(error) => {
            let message = error.to_string();
            // PostgreSQL reports the SQLSTATE beside its message, the replica
            // within it.
            let sqlstate = match &error {
                diesel::result::Error::DatabaseError(_, information) => information.sqlstate(),
                _ => None,
            }
            .or_else(|| postgres_error(&message).map(|refusal| refusal.sqlstate()));
            match sqlstate {
                Some(pg::CARDINALITY_VIOLATION) => "more than one row",
                Some(pg::INSUFFICIENT_PRIVILEGE) => "refused",
                _ => panic!("the insert failed otherwise: {message}"),
            }
        }
    }
}

#[test]
fn an_insert_checked_against_a_helpers_one_value_ends_as_on_postgresql() {
    let mut seen = Vec::new();
    for predicate in
        ["org_id = (SELECT authz.acting_org())", "org_id = (SELECT authz.member_orgs())"]
    {
        let check =
            format!("CREATE POLICY docs_insert ON docs FOR INSERT WITH CHECK ({predicate});");
        let mut source = postgres(&check);
        let current = Arc::new(Mutex::new(UNSENT));
        let mut replica = sqlite(&check, &current, over_both);
        for (index, request) in REQUESTS.into_iter().enumerate() {
            send(source.connection(), request);
            *current.lock().expect("the request lock") = request;
            for org in ["o1", "o4"] {
                let id = format!("n{index}{org}");
                let expected = outcome(insert_page!(source.connection(), source, &id, org));
                let replicated = outcome(insert_page!(&mut replica, replica, &id, org));
                assert_eq!(
                    replicated, expected,
                    "{predicate} inserting into {org} under {request:?}"
                );
                seen.push(expected);
            }
        }
    }
    for ended in ["inserted", "refused", "more than one row"] {
        assert!(seen.contains(&ended), "no insert ended {ended}, which measures nothing");
    }
}
