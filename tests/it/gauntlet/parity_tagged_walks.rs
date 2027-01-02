//! Parity for `SECURITY DEFINER` helpers walking keys of several tables in one
//! recursion, each key beside the name of its table, the shape of
//! connetto-schema's generated `readable_<root>()`. A menu and a recipe share
//! one key, so a walk ignoring the table follows the edges of the wrong one.
//! The references close a cycle, one of them names no recipe, and a block on
//! the referenced row's organization stops the walk there.

use diesel::{prelude::*, sqlite::SqliteConnection};
use pg2sqlite::prelude::Pg2Sqlite;

use super::harness::{Caller, assert_caller_parity, caller_options, caller_replica_from_script};
use crate::helpers::{catalogs::on_server, postgres as postgres_harness};

const OWNER: &str = "CREATE ROLE tagged_walks_owner NOLOGIN BYPASSRLS;";

/// Repeatable, since roles outlive the database a case makes.
const PG_OWNER: &str = "DO $$ BEGIN CREATE ROLE tagged_walks_owner NOLOGIN BYPASSRLS; \
                        EXCEPTION WHEN duplicate_object THEN NULL; END $$;";

const SCHEMA: &str = r#"
CREATE TABLE recipes (
  namespace_id TEXT NOT NULL, id TEXT NOT NULL, organization TEXT NOT NULL, owner TEXT NOT NULL,
  PRIMARY KEY (namespace_id, id)
);
CREATE TABLE menus (
  namespace_id TEXT NOT NULL, "Id" TEXT NOT NULL, organization TEXT NOT NULL, owner TEXT NOT NULL,
  PRIMARY KEY (namespace_id, "Id")
);
CREATE TABLE recipe_uses (
  recipe_namespace_id TEXT NOT NULL, recipe_id TEXT NOT NULL,
  used_namespace_id TEXT NOT NULL, used_id TEXT NOT NULL,
  PRIMARY KEY (recipe_namespace_id, recipe_id, used_namespace_id, used_id),
  FOREIGN KEY (recipe_namespace_id, recipe_id) REFERENCES recipes (namespace_id, id),
  FOREIGN KEY (used_namespace_id, used_id) REFERENCES recipes (namespace_id, id)
);
CREATE TABLE courses (
  menu_namespace_id TEXT NOT NULL, menu_id TEXT NOT NULL, position INTEGER NOT NULL,
  recipe_namespace_id TEXT, recipe_id TEXT,
  PRIMARY KEY (menu_namespace_id, menu_id, position),
  CHECK ((recipe_namespace_id IS NULL) = (recipe_id IS NULL)),
  FOREIGN KEY (menu_namespace_id, menu_id) REFERENCES menus (namespace_id, "Id"),
  FOREIGN KEY (recipe_namespace_id, recipe_id) REFERENCES recipes (namespace_id, id)
);
CREATE TABLE recipe_menus (
  recipe_namespace_id TEXT NOT NULL, recipe_id TEXT NOT NULL,
  menu_namespace_id TEXT NOT NULL, menu_id TEXT NOT NULL,
  PRIMARY KEY (recipe_namespace_id, recipe_id, menu_namespace_id, menu_id),
  FOREIGN KEY (recipe_namespace_id, recipe_id) REFERENCES recipes (namespace_id, id),
  FOREIGN KEY (menu_namespace_id, menu_id) REFERENCES menus (namespace_id, "Id")
);
CREATE TABLE organization_blocks (
  organization TEXT NOT NULL, user_id TEXT NOT NULL, PRIMARY KEY (organization, user_id)
);

CREATE SCHEMA authz;

CREATE FUNCTION authz.caller_id() RETURNS TEXT
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT NULLIF(current_setting('app.user_id', true), '')
$$;

CREATE FUNCTION authz.blocking_organizations() RETURNS TABLE (organization TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT block.organization FROM public.organization_blocks block
  WHERE block.user_id = authz.caller_id()
$$;

CREATE FUNCTION authz.recipes_through_recipes() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

CREATE FUNCTION authz.readable_recipes() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.menus'::TEXT, root.namespace_id, root."Id" FROM public.menus root
      WHERE root.owner = authz.caller_id()
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.menus'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.menu_namespace_id AS carrier_namespace_id, reference.menu_id AS carrier_id
      FROM public.courses reference JOIN public.recipes target
        ON target.namespace_id = reference.recipe_namespace_id AND target.id = reference.recipe_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.menus'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target."Id" AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_menus reference JOIN public.menus target
        ON target.namespace_id = reference.menu_namespace_id AND target."Id" = reference.menu_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

CREATE FUNCTION authz.readable_menus() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.menus'::TEXT, root.namespace_id, root."Id" FROM public.menus root
      WHERE root.owner = authz.caller_id()
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.menus'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.menu_namespace_id AS carrier_namespace_id, reference.menu_id AS carrier_id
      FROM public.courses reference JOIN public.recipes target
        ON target.namespace_id = reference.recipe_namespace_id AND target.id = reference.recipe_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
      UNION ALL
      SELECT 'public.menus'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target."Id" AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_menus reference JOIN public.menus target
        ON target.namespace_id = reference.menu_namespace_id AND target."Id" = reference.menu_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.menus'
$$;

CREATE FUNCTION authz.followed_organizations() RETURNS TABLE (namespace_id TEXT, organization TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  SELECT recipe.namespace_id, recipe.organization FROM public.recipes recipe
  WHERE recipe.owner = authz.caller_id()
$$;

CREATE FUNCTION authz.recipes_through_followed() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.menus'::TEXT, root.namespace_id, root."Id" FROM public.menus root
      WHERE root.owner = authz.caller_id()
      UNION ALL
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE (target.namespace_id, target.organization) IN (SELECT * FROM authz.followed_organizations())
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

CREATE VIEW authz.followed_recipes WITH (security_barrier = true) AS
WITH followed AS MATERIALIZED (
  SELECT * FROM authz.followed_organizations()
)
SELECT recipe.namespace_id, recipe.id FROM public.recipes recipe
WHERE (recipe.namespace_id, recipe.organization) IN (SELECT * FROM followed);

CREATE FUNCTION authz.recipes_through_viewed() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE (root.owner = authz.caller_id()
        OR EXISTS (SELECT 1 FROM authz.followed_recipes reached
          WHERE reached.id = root.id AND reached.namespace_id = root.namespace_id))
        AND NOT (root.organization IN (SELECT * FROM authz.blocking_organizations()))
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE NOT (target.organization IN (SELECT * FROM authz.blocking_organizations()))
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

CREATE FUNCTION authz.recipes_through_unowned() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.menus'::TEXT, root.namespace_id, root."Id" FROM public.menus root
      WHERE root.owner = authz.caller_id()
      UNION ALL
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE target.owner = ''
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

CREATE FUNCTION authz.recipes_through_none() RETURNS TABLE (namespace_id TEXT, id TEXT)
LANGUAGE sql STABLE SECURITY DEFINER SET search_path = '' AS $$
  WITH RECURSIVE readable (root_table, namespace_id, id) AS (
    (
      SELECT 'public.menus'::TEXT, root.namespace_id, root."Id" FROM public.menus root
      WHERE root.owner = authz.caller_id()
      UNION ALL
      SELECT 'public.recipes'::TEXT, root.namespace_id, root.id FROM public.recipes root
      WHERE root.owner = authz.caller_id()
    )
    UNION
    SELECT carried.root_table, carried.namespace_id, carried.id
    FROM readable JOIN (
      SELECT 'public.recipes'::TEXT AS root_table, 'public.recipes'::TEXT AS carrier_table,
        target.namespace_id AS namespace_id, target.id AS id,
        reference.recipe_namespace_id AS carrier_namespace_id, reference.recipe_id AS carrier_id
      FROM public.recipe_uses reference JOIN public.recipes target
        ON target.namespace_id = reference.used_namespace_id AND target.id = reference.used_id
      WHERE false
    ) carried ON carried.carrier_table = readable.root_table
      AND carried.carrier_namespace_id = readable.namespace_id AND carried.carrier_id = readable.id
  )
  SELECT readable.namespace_id, readable.id FROM readable WHERE readable.root_table = 'public.recipes'
$$;

ALTER FUNCTION authz.caller_id() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.blocking_organizations() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.recipes_through_recipes() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.readable_recipes() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.readable_menus() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.followed_organizations() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.recipes_through_followed() OWNER TO tagged_walks_owner;
ALTER VIEW authz.followed_recipes OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.recipes_through_viewed() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.recipes_through_unowned() OWNER TO tagged_walks_owner;
ALTER FUNCTION authz.recipes_through_none() OWNER TO tagged_walks_owner;
REVOKE EXECUTE ON ALL FUNCTIONS IN SCHEMA authz FROM PUBLIC;
GRANT USAGE ON SCHEMA authz TO tagged_walks_owner;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO tagged_walks_owner;
GRANT SELECT ON ALL TABLES IN SCHEMA public TO tagged_walks_owner;

ALTER TABLE recipes ENABLE ROW LEVEL SECURITY;
ALTER TABLE menus ENABLE ROW LEVEL SECURITY;
CREATE POLICY menus_read ON menus FOR SELECT
  USING ((namespace_id, "Id") IN (SELECT * FROM authz.readable_menus()));
"#;

const PG_READER_GRANTS: &str = "
GRANT SELECT ON recipes, menus TO app;
GRANT USAGE ON SCHEMA authz TO app;
GRANT EXECUTE ON ALL FUNCTIONS IN SCHEMA authz TO app;
";

/// The policy over `recipes` of each case.
const CASES: [(&str, &str); 6] = [
    ("one table", "(namespace_id, id) IN (SELECT * FROM authz.recipes_through_recipes())"),
    ("two tables", "(namespace_id, id) IN (SELECT * FROM authz.readable_recipes())"),
    (
        "an added row in a set",
        "(namespace_id, id) IN (SELECT * FROM authz.recipes_through_followed())",
    ),
    (
        "an added row holding a value",
        "(namespace_id, id) IN (SELECT * FROM authz.recipes_through_unowned())",
    ),
    ("a root a view holds", "(namespace_id, id) IN (SELECT * FROM authz.recipes_through_viewed())"),
    ("no edge", "(namespace_id, id) IN (SELECT * FROM authz.recipes_through_none())"),
];

/// The callers each case reads as, `''` standing for none.
const CALLERS: [&str; 6] = ["cook", "host", "namesake", "blocked", "", "stranger"];

const RECIPES: [(&str, &str, &str, &str); 9] = [
    ("a", "r1", "o1", "cook"),
    ("a", "r2", "o1", "host"),
    ("a", "r3", "o1", ""),
    ("a", "r4", "o1", ""),
    ("a", "r5", "o2", ""),
    ("a", "r6", "o1", "blocked"),
    ("a", "r7", "o2", "blocked"),
    ("a", "shared", "o1", "namesake"),
    ("b", "r2", "o1", ""),
];
const MENUS: [(&str, &str, &str, &str); 2] = [("a", "shared", "o1", "host"), ("a", "m2", "o1", "")];
const RECIPE_USES: [(&str, &str, &str, &str); 6] = [
    ("a", "r1", "a", "r3"),
    ("a", "r3", "a", "r4"),
    ("a", "r4", "a", "r1"),
    ("a", "r2", "a", "r5"),
    ("a", "r6", "a", "r5"),
    ("a", "r5", "a", "r4"),
];
/// A course, as its menu's key, its position and the key of its recipe.
type Course<'a> = (&'a str, &'a str, i32, Option<(&'a str, &'a str)>);

const COURSES: [Course<'_>; 3] = [
    ("a", "shared", 1, Some(("a", "r3"))),
    ("a", "shared", 2, None),
    ("a", "m2", 1, Some(("b", "r2"))),
];
const RECIPE_MENUS: [(&str, &str, &str, &str); 1] = [("a", "r4", "a", "m2")];
const BLOCKS: [(&str, &str); 1] = [("o2", "blocked")];

mod schema {
    /// Declares the tables, `recipes` under `$recipes` and `menus` under
    /// `$menus`.
    macro_rules! tables {
        ($recipes:ident, $menus:ident) => {
            diesel::table! {
                $recipes (namespace_id, id) {
                    namespace_id -> Text,
                    id -> Text,
                    organization -> Text,
                    owner -> Text,
                }
            }
            diesel::table! {
                $menus (namespace_id, id) {
                    namespace_id -> Text,
                    #[sql_name = "Id"]
                    id -> Text,
                    organization -> Text,
                    owner -> Text,
                }
            }
            diesel::table! {
                recipe_uses (recipe_namespace_id, recipe_id, used_namespace_id, used_id) {
                    recipe_namespace_id -> Text,
                    recipe_id -> Text,
                    used_namespace_id -> Text,
                    used_id -> Text,
                }
            }
            diesel::table! {
                courses (menu_namespace_id, menu_id, position) {
                    menu_namespace_id -> Text,
                    menu_id -> Text,
                    position -> Integer,
                    recipe_namespace_id -> Nullable<Text>,
                    recipe_id -> Nullable<Text>,
                }
            }
            diesel::table! {
                recipe_menus (recipe_namespace_id, recipe_id, menu_namespace_id, menu_id) {
                    recipe_namespace_id -> Text,
                    recipe_id -> Text,
                    menu_namespace_id -> Text,
                    menu_id -> Text,
                }
            }
            diesel::table! {
                organization_blocks (organization, user_id) { organization -> Text, user_id -> Text, }
            }
        };
    }

    pub mod source {
        tables!(recipes, menus);
    }

    pub mod replica {
        tables!(recipes_rls, menus_rls);
    }
}

/// Seeds the rows through the path that bypasses the policies, the table owner
/// on PostgreSQL and the backing tables on SQLite.
macro_rules! seed {
    ($connection:expr, $schema:ident, $recipes:ident, $menus:ident) => {{
        use schema::$schema::{
            courses, organization_blocks, recipe_menus, recipe_uses, $menus as menus,
            $recipes as recipes,
        };
        for (namespace, id, organization, owner) in RECIPES {
            diesel::insert_into(recipes::table)
                .values((
                    recipes::namespace_id.eq(namespace),
                    recipes::id.eq(id),
                    recipes::organization.eq(organization),
                    recipes::owner.eq(owner),
                ))
                .execute($connection)
                .expect("seed recipes");
        }
        for (namespace, id, organization, owner) in MENUS {
            diesel::insert_into(menus::table)
                .values((
                    menus::namespace_id.eq(namespace),
                    menus::id.eq(id),
                    menus::organization.eq(organization),
                    menus::owner.eq(owner),
                ))
                .execute($connection)
                .expect("seed menus");
        }
        for (recipe_namespace, recipe, used_namespace, used) in RECIPE_USES {
            diesel::insert_into(recipe_uses::table)
                .values((
                    recipe_uses::recipe_namespace_id.eq(recipe_namespace),
                    recipe_uses::recipe_id.eq(recipe),
                    recipe_uses::used_namespace_id.eq(used_namespace),
                    recipe_uses::used_id.eq(used),
                ))
                .execute($connection)
                .expect("seed recipe uses");
        }
        for (menu_namespace, menu, position, recipe) in COURSES {
            diesel::insert_into(courses::table)
                .values((
                    courses::menu_namespace_id.eq(menu_namespace),
                    courses::menu_id.eq(menu),
                    courses::position.eq(position),
                    courses::recipe_namespace_id.eq(recipe.map(|(namespace, _)| namespace)),
                    courses::recipe_id.eq(recipe.map(|(_, id)| id)),
                ))
                .execute($connection)
                .expect("seed courses");
        }
        for (recipe_namespace, recipe, menu_namespace, menu) in RECIPE_MENUS {
            diesel::insert_into(recipe_menus::table)
                .values((
                    recipe_menus::recipe_namespace_id.eq(recipe_namespace),
                    recipe_menus::recipe_id.eq(recipe),
                    recipe_menus::menu_namespace_id.eq(menu_namespace),
                    recipe_menus::menu_id.eq(menu),
                ))
                .execute($connection)
                .expect("seed recipe menus");
        }
        for (organization, user) in BLOCKS {
            diesel::insert_into(organization_blocks::table)
                .values((
                    organization_blocks::organization.eq(organization),
                    organization_blocks::user_id.eq(user),
                ))
                .execute($connection)
                .expect("seed blocks");
        }
    }};
}

/// The recipes and menus a connection's reader sees, as
/// `<table> <namespace>/<id>`, in order.
macro_rules! visible {
    ($connection:expr) => {{
        use schema::source::{menus, recipes};
        let recipes = recipes::table
            .select((recipes::namespace_id, recipes::id))
            .order((recipes::namespace_id, recipes::id))
            .load::<(String, String)>($connection)
            .expect("read recipes");
        let menus = menus::table
            .select((menus::namespace_id, menus::id))
            .order((menus::namespace_id, menus::id))
            .load::<(String, String)>($connection)
            .expect("read menus");
        let named = |table: &'static str| {
            move |(namespace, id): (String, String)| format!("{table} {namespace}/{id}")
        };
        recipes
            .into_iter()
            .map(named("recipe"))
            .chain(menus.into_iter().map(named("menu")))
            .collect()
    }};
}

fn policy(predicate: &str) -> String {
    format!("CREATE POLICY recipes_read ON recipes FOR SELECT USING ({predicate});")
}

fn postgres(predicate: &str) -> postgres_harness::ServerDatabase {
    let mut connection = postgres_harness::fresh_database();
    for script in [PG_OWNER, SCHEMA, PG_READER_GRANTS, &policy(predicate)] {
        postgres_harness::apply(connection.connection(), script)
            .unwrap_or_else(|error| panic!("PostgreSQL refused the document: {error}"));
    }
    seed!(connection.connection(), source, recipes, menus);
    // A role switch has no typed DSL form.
    diesel::sql_query("SET ROLE app").execute(connection.connection()).expect("set role app");
    connection
}

/// The replica, whose `app.user_id` reads `caller`.
fn sqlite(predicate: &str, caller: &Caller) -> SqliteConnection {
    let batch =
        Pg2Sqlite::default().sql(&format!("{OWNER}{SCHEMA}{}", policy(predicate))).expect("parse");
    let translated = on_server(&batch, |server| server.translate(&caller_options()))
        .unwrap_or_else(|error| panic!("pg2sqlite refused the document: {error}"));
    caller_replica_from_script(translated, caller, |connection| {
        seed!(connection, replica, recipes_rls, menus_rls);
    })
}

#[test]
fn a_walk_over_keys_of_several_tables_keeps_the_rows_postgresql_keeps() {
    assert_caller_parity(
        &CASES,
        &CALLERS,
        postgres,
        sqlite,
        |connection| visible!(connection),
        |connection| visible!(connection),
    );
}
