//! A definer helper inlined as the set it returns, reading a table on which
//! the acting role holds no privilege.
//!
//! The translation leaves such a table out of the replica, so a helper
//! reading it is refused, naming the table and the grant that keeps it.

use pg2sqlite::prelude::Pg2SqliteOptions;
use sql_traits::structs::Deployment;

use crate::{helpers, helpers::acting::ActingAs};

/// `secret`, which `visible_ids()` reads as `owner_role`, `extra`, and `t`,
/// whose policy for `app` compares a column with what the helper returns.
fn script(extra: &str, policy: &str) -> String {
    format!(
        "CREATE ROLE app;
         CREATE ROLE owner_role;
         CREATE TABLE secret (id INT PRIMARY KEY, kind TEXT NOT NULL);
         CREATE FUNCTION visible_ids() RETURNS SETOF INT LANGUAGE sql STABLE SECURITY DEFINER
           SET search_path = pg_catalog, pg_temp AS $$ SELECT id FROM public.secret WHERE kind = 'x' $$;
         ALTER FUNCTION visible_ids() OWNER TO owner_role;
         GRANT SELECT ON secret TO owner_role;
         {extra}
         CREATE TABLE t (id INT PRIMARY KEY, owner INT NOT NULL);
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         CREATE POLICY p ON t {policy};
         GRANT SELECT, INSERT ON t TO app;"
    )
}

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default()
        .with_deployment(Deployment::new("app", ["app"], []).expect("a valid deployment"))
        .with_rls_audit_table_name("rls_audit")
        .acting_as("app")
}

const REFUSAL: &str = "Unsupported SQLite feature: visible_ids() cannot be translated as the set \
                       it returns: it reads secret, on which app holds no privilege, so the \
                       translation leaves it out of the replica. Grant app SELECT on it, under a \
                       policy hiding its rows if they are not the role's to read.";

fn refusal(pg: &str) -> String {
    match helpers::translate_pg(pg, &options()) {
        Ok(script) => panic!("translated:\n{}", script.join("\n")),
        Err(error) => error.to_string(),
    }
}

#[test]
fn a_read_policy_calling_a_helper_over_a_hidden_table_is_refused() {
    let pg = script("", "FOR SELECT TO app USING (owner IN (SELECT visible_ids()))");
    assert_eq!(refusal(&pg), REFUSAL);
}

/// A definer helper answering one value from a table the acting role holds
/// no privilege on is refused in place of the call, naming the table.
#[test]
fn a_read_policy_calling_a_value_helper_over_a_hidden_table_is_refused() {
    let pg = script(
        "CREATE FUNCTION secret_count() RETURNS BIGINT LANGUAGE sql STABLE SECURITY DEFINER
           SET search_path = pg_catalog, pg_temp AS $$ SELECT count(*) FROM public.secret $$;
         ALTER FUNCTION secret_count() OWNER TO owner_role;",
        "FOR SELECT TO app USING (owner < secret_count())",
    );
    assert_eq!(
        refusal(&pg),
        "Unsupported SQLite feature: secret_count() cannot be translated in place of the call: it \
         reads secret, on which app holds no privilege, so the translation leaves it out of the \
         replica. Grant app SELECT on it, under a policy hiding its rows if they are not the \
         role's to read. If the destination registers the function, write the call unqualified \
         and declare the bare name with with_user_defined_functions([\"secret_count\"])."
    );
}
