//! The translation strategies the strategies page explains, each with the
//! PostgreSQL it starts from, self-contained so the test crate can load it by
//! path without pulling in the wasm-only playground.

use crate::sample_sql::{
    CONSTRAINTS_SQL, FTS5_SQL, PGVECTOR_SQL, POSTGIS_SQL, RLS_SQL, SIMPLE_SQL,
};

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Group {
    Types,
    Extensions,
    Security,
    Procedural,
    Queries,
    Functions,
    Refusals,
}

impl Group {
    pub const ALL: [Self; 7] = [
        Self::Types,
        Self::Extensions,
        Self::Security,
        Self::Procedural,
        Self::Queries,
        Self::Functions,
        Self::Refusals,
    ];

    pub fn title(self) -> &'static str {
        match self {
            Self::Types => "Types",
            Self::Extensions => "Extensions",
            Self::Security => "Security",
            Self::Procedural => "Procedural code and constraints",
            Self::Queries => "Queries",
            Self::Functions => "Functions the replica registers",
            Self::Refusals => "Refusals",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Types => "types",
            Self::Extensions => "extensions",
            Self::Security => "security",
            Self::Procedural => "procedural",
            Self::Queries => "queries",
            Self::Functions => "functions",
            Self::Refusals => "refusals",
        }
    }

    pub fn glyph(self) -> Glyph {
        match self {
            Self::Types => Glyph::Shapes,
            Self::Extensions => Glyph::PuzzlePiece,
            Self::Security => Glyph::ShieldHalved,
            Self::Procedural => Glyph::Gears,
            Self::Queries => Glyph::Terminal,
            Self::Functions => Glyph::Plug,
            Self::Refusals => Glyph::Ban,
        }
    }
}

/// The Font Awesome icon a group or an example shows, named after the icon.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Glyph {
    Shapes,
    PuzzlePiece,
    ShieldHalved,
    Gears,
    Terminal,
    Plug,
    Ban,
    Key,
    Fingerprint,
    Coins,
    CalendarDays,
    ListOl,
    LayerGroup,
    MagnifyingGlass,
    Brain,
    MapLocationDot,
    UserLock,
    UserShield,
    Bolt,
    Hourglass,
    CircleHalfStroke,
    ArrowsRotate,
    Font,
    Lock,
    Code,
    TextHeight,
    Asterisk,
    SquareRootVariable,
    Infinity,
    TableCellsLarge,
    Sitemap,
}

/// The settings an example translates under.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Preset {
    /// The playground's defaults.
    Default,
    /// The defaults plus `app.user_id` read through `current_app_user()` and
    /// the `rls_violations` audit table.
    SessionUser,
    /// The defaults plus `acting_role()` answering the playground role, whose
    /// grants decide what the replica reads and writes.
    RoleFunction,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Outcome {
    /// Translates and the in-page database applies the result.
    Translates,
    /// Refused with an error whose message contains this text.
    Refused(&'static str),
}

#[derive(PartialEq, Eq)]
pub struct Strategy {
    /// Anchor on the strategies page, unique.
    pub id: &'static str,
    pub group: Group,
    pub glyph: Glyph,
    pub title: &'static str,
    /// Why the translation takes this shape.
    pub reason: &'static str,
    /// What still behaves differently, when something does.
    pub difference: Option<&'static str>,
    /// The Rust a diesel replica runs to register the functions the
    /// translation calls, when it calls any.
    pub registration: Option<&'static str>,
    pub sql: &'static str,
    pub preset: Preset,
    pub outcome: Outcome,
}

/// The examples in page order, grouped by [`Group`].
pub const STRATEGIES: &[Strategy] = &[
    Strategy {
        id: "serial",
        group: Group::Types,
        glyph: Glyph::Key,
        title: "Keys and STRICT tables",
        reason: "`SERIAL` becomes `INTEGER PRIMARY KEY AUTOINCREMENT` and every table is `STRICT`, so SQLite refuses a value of the wrong type as PostgreSQL does. A timestamp is text in the form PostgreSQL prints, held to that form by a `CHECK`.",
        difference: Some(
            "A rollback takes back the counter's step, which a PostgreSQL sequence keeps, and an insert supplying its own key moves the counter.",
        ),
        registration: None,
        sql: SIMPLE_SQL,
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "uuid",
        group: Group::Types,
        glyph: Glyph::Fingerprint,
        title: "UUIDs",
        reason: "Under the `Blob` setting a `uuid` is 16 bytes in a `BLOB` column, checked for length, and `gen_random_uuid()` builds a version 4 value from `randomblob` and `hex`, or calls the function the settings name. The `Text` setting stores lowercase hyphenated text instead.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE accounts (
    id UUID PRIMARY KEY DEFAULT gen_random_uuid(),
    email TEXT NOT NULL UNIQUE
);
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "numeric",
        group: Group::Types,
        glyph: Glyph::Coins,
        title: "Exact numbers",
        reason: "`NUMERIC(p,s)` is stored as an `INTEGER` count of its smallest unit, so 19.99 is stored as 1999, and a `CHECK` holds it to the declared precision. A floating point column would round where PostgreSQL is exact.",
        difference: Some(
            "A reader sees the scaled integer. The Manifest tab, from `translation_manifest`, names the scale that converts it back.",
        ),
        registration: None,
        sql: CONSTRAINTS_SQL,
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "dates",
        group: Group::Types,
        glyph: Glyph::CalendarDays,
        title: "Dates and times",
        reason: "SQLite has no date type, so dates and timestamps are text in the form PostgreSQL prints, and `timestamptz` is stored in UTC. Interval arithmetic becomes `datetime()` modifiers, and `infinity` keeps its meaning.",
        difference: Some(
            "Timestamps keep milliseconds, so the last three of the six fractional digits are zero.",
        ),
        registration: None,
        sql: "CREATE TABLE events (
    id INTEGER PRIMARY KEY,
    at TIMESTAMPTZ NOT NULL DEFAULT now(),
    day DATE NOT NULL
);

SELECT id, at + INTERVAL '1 day' FROM events WHERE day >= DATE '2024-01-01';
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "enum",
        group: Group::Types,
        glyph: Glyph::ListOl,
        title: "Enums",
        reason: "An enum column stores its label as `TEXT`, held to the declared labels by a `CHECK`, and an ordering follows the declaration through a `CASE`.",
        difference: Some(
            "A cast of text that is no label gives `NULL` where PostgreSQL raises an error.",
        ),
        registration: None,
        sql: "CREATE TYPE mood AS ENUM ('sad', 'ok', 'happy');

CREATE TABLE people (
    name TEXT PRIMARY KEY,
    mood mood NOT NULL
);

SELECT name FROM people ORDER BY mood;
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "array",
        group: Group::Types,
        glyph: Glyph::LayerGroup,
        title: "Arrays",
        reason: "Under the `Json` array setting an array is stored as JSON text, and `= ANY` becomes a lookup through `json_each`.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE posts (
    id INTEGER PRIMARY KEY,
    tags TEXT[] NOT NULL
);

SELECT id FROM posts WHERE 'rust' = ANY (tags);
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "fts5",
        group: Group::Extensions,
        glyph: Glyph::MagnifyingGlass,
        title: "Full-text search",
        reason: "A GIN index over `to_tsvector` becomes an FTS5 table reading the base table, kept in step by insert, update and delete triggers, and `@@ to_tsquery` becomes a `MATCH` on it.",
        difference: Some(
            "FTS5's default tokenizer does not stem, so a search for `translate` misses `translates`, which the `english` configuration finds.",
        ),
        registration: None,
        sql: FTS5_SQL,
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "pgvector",
        group: Group::Extensions,
        glyph: Glyph::Brain,
        title: "pgvector",
        reason: "A `vector` column is stored as a `BLOB` and mirrored by triggers into a sqlite-vec `vec0` table, and the distance operators become `vec_distance_*` calls.",
        difference: None,
        registration: None,
        sql: PGVECTOR_SQL,
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "postgis",
        group: Group::Extensions,
        glyph: Glyph::MapLocationDot,
        title: "PostGIS",
        reason: "A `geometry` column is a `BLOB` that SQLiteGIS reads, the `ST_*` functions keep their names, and a GiST index becomes a `CreateSpatialIndex` call.",
        difference: None,
        registration: None,
        sql: POSTGIS_SQL,
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "rls",
        group: Group::Security,
        glyph: Glyph::UserLock,
        title: "Row-level security",
        reason: "The table moves to `documents_rls`, a view under the original name shows the rows the `SELECT` policies let through, and triggers check every write against the `WITH CHECK` policies. `current_setting('app.user_id')` reads the replica's `current_app_user()` function.",
        difference: Some("A blind `UPDATE` or `DELETE` is held to the `SELECT` policies too."),
        registration: None,
        sql: RLS_SQL,
        preset: Preset::SessionUser,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "grants",
        group: Group::Security,
        glyph: Glyph::UserShield,
        title: "Grants",
        reason: "`acting_role()` answers `app`, which may read `id` and `name` and insert. The table moves to `salaries_rls`, and triggers on the view under the original name refuse the writes `app` holds no privilege for. `pg2sqlite_statement_refusals` lists what `app` may not read or write, which the authorizer of `pg2sqlite-runtime` refuses before any row.",
        difference: Some(
            "Without the authorizer, `amount` reads as stored, `NULL` in a row the server delivers.",
        ),
        registration: None,
        sql: "CREATE ROLE app;
CREATE ROLE payroll;

CREATE TABLE salaries (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    amount INTEGER NOT NULL
);

ALTER TABLE salaries OWNER TO payroll;
GRANT SELECT (id, name), INSERT ON salaries TO app;
",
        preset: Preset::RoleFunction,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "plpgsql-trigger",
        group: Group::Procedural,
        glyph: Glyph::Bolt,
        title: "PL/pgSQL triggers",
        reason: "A `BEFORE UPDATE` trigger assigning to `NEW` becomes an `AFTER UPDATE` trigger updating the row it just wrote, and a reentry table keeps that update from firing the trigger again.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE items (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL,
    updated_at TIMESTAMP
);

CREATE FUNCTION touch() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    NEW.updated_at := now();
    RETURN NEW;
END
$$;

CREATE TRIGGER items_touch BEFORE UPDATE ON items
    FOR EACH ROW EXECUTE FUNCTION touch();
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "deferred-trigger",
        group: Group::Procedural,
        glyph: Glyph::Hourglass,
        title: "Deferred constraint triggers",
        reason: "SQLite has no deferred triggers. Each write queues a check row, and clearing the queue before `COMMIT` runs the checks, which raise the trigger's own message.",
        difference: Some(
            "The checks run at a translated `COMMIT` or at the `before_commit` statements an application runs before its own, and an autocommit write that queues one fails.",
        ),
        registration: None,
        sql: "CREATE TABLE accounts (
    id INTEGER PRIMARY KEY,
    balance INTEGER NOT NULL
);

CREATE FUNCTION check_balance() RETURNS trigger LANGUAGE plpgsql AS $$
BEGIN
    IF (SELECT sum(balance) FROM accounts) <> 0 THEN
        RAISE EXCEPTION 'books do not balance';
    END IF;
    RETURN NULL;
END
$$;

CREATE CONSTRAINT TRIGGER balanced AFTER INSERT OR UPDATE ON accounts
    DEFERRABLE INITIALLY DEFERRED
    FOR EACH ROW EXECUTE FUNCTION check_balance();
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "nulls-not-distinct",
        group: Group::Procedural,
        glyph: Glyph::CircleHalfStroke,
        title: "NULLS NOT DISTINCT",
        reason: "SQLite counts two NULLs in a unique key as distinct, so a companion unique index over `scope IS NULL` and `ifnull(scope, 0)` makes them collide.",
        difference: Some("`ON CONFLICT (name, scope) DO UPDATE` aborts on a repeated NULL key."),
        registration: None,
        sql: "CREATE TABLE tags (
    name TEXT NOT NULL,
    scope TEXT,
    UNIQUE NULLS NOT DISTINCT (name, scope)
);
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "upsert",
        group: Group::Queries,
        glyph: Glyph::ArrowsRotate,
        title: "Upsert and RETURNING",
        reason: "SQLite has `ON CONFLICT ... DO UPDATE` and `RETURNING` with the same meaning, so they pass through, beside the table's added checks.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE counters (
    name TEXT PRIMARY KEY,
    hits INTEGER NOT NULL DEFAULT 0
);

INSERT INTO counters (name) VALUES ('home')
    ON CONFLICT (name) DO UPDATE SET hits = counters.hits + 1
    RETURNING hits;
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "ilike",
        group: Group::Queries,
        glyph: Glyph::Font,
        title: "ILIKE",
        reason: "Under the `C` collation PostgreSQL folds ASCII letters only, as SQLite's `lower()` does, so `ILIKE` becomes `lower(name) LIKE lower(pattern)` and the collation becomes `BINARY`.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT COLLATE \"C\" NOT NULL
);

SELECT id FROM users WHERE name ILIKE 'a%';
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "row-locks",
        group: Group::Queries,
        glyph: Glyph::Lock,
        title: "Row locks",
        reason: "SQLite locks the whole database for a write, so `FOR UPDATE SKIP LOCKED` is dropped.",
        difference: Some(
            "Two connections can read the same row, since nothing locks it before the write.",
        ),
        registration: None,
        sql: "CREATE TABLE jobs (
    id INTEGER PRIMARY KEY,
    state TEXT NOT NULL
);

SELECT id FROM jobs WHERE state = 'queued' LIMIT 1 FOR UPDATE SKIP LOCKED;
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "jsonb",
        group: Group::Functions,
        glyph: Glyph::Code,
        title: "jsonb",
        reason: "A `jsonb` column stores the text PostgreSQL prints, so `'1.0'::jsonb = '1'::jsonb` holds through a collation comparing by value, and `->>` reads the text PostgreSQL extracts through a function. The replica registers both from `pg2sqlite-runtime`, and the translation refuses `jsonb` until they are named.",
        difference: Some("Strings inside a document order bytewise."),
        registration: Some(
            "let jsonb = JsonbFunctions::new(\"pg_jsonb\", \"pg_jsonb_text\", \"pg_jsonb\");
jsonb.register(&mut connection)?;
let options = Pg2SqliteOptions::default().with_jsonb_functions(jsonb);",
        ),
        sql: "CREATE TABLE settings (
    id INTEGER PRIMARY KEY,
    doc JSONB NOT NULL
);

SELECT doc ->> 'theme' FROM settings WHERE doc = '{\"theme\": \"dark\"}';
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "case-folding",
        group: Group::Functions,
        glyph: Glyph::TextHeight,
        title: "Case folding",
        reason: "SQLite's `lower()` folds ASCII letters only, so `Zoë` and `ZOË` would stay apart where a UTF-8 server folds them together. The replica registers functions folding as glibc does, and the translation refuses `lower`, `upper` and `ILIKE` over such text until they are named.",
        difference: None,
        registration: Some(
            "let folding = CaseFoldFunctions::new(\"pg_lower\", \"pg_upper\");
folding.register(&mut connection)?;
let options = Pg2SqliteOptions::default().with_case_fold_functions(folding);",
        ),
        sql: "CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    name TEXT NOT NULL
);

SELECT id FROM users WHERE lower(name) = 'zoë';
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "regex",
        group: Group::Functions,
        glyph: Glyph::Asterisk,
        title: "Regular expressions",
        reason: "SQLite has no regular expressions of its own, so `~` with a constant pattern calls a function the replica registers, which matches as PostgreSQL does.",
        difference: Some(
            "A pattern outside the subset the function compiles, or one that is no constant, is refused.",
        ),
        registration: Some(
            "let regex = RegexFunctions::new(\"pg_regex_match\");
regex.register(&mut connection)?;
let options = Pg2SqliteOptions::default().with_regex_functions(regex);",
        ),
        sql: "CREATE TABLE users (
    id INTEGER PRIMARY KEY,
    email TEXT NOT NULL CHECK (email ~ '^[^@]+@[^@]+$')
);
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "sql-functions",
        group: Group::Functions,
        glyph: Glyph::SquareRootVariable,
        title: "SQL functions",
        reason: "SQLite has no `CREATE FUNCTION`, so a `LANGUAGE sql` function becomes a table-valued function running its translated body, which every connection registers from the script before it runs any part.",
        difference: Some(
            "The database file holds no function, so each connection registers them again.",
        ),
        registration: Some(
            "let script = Pg2Sqlite::default().sql(pg_sql)?.translate(&options)?;
script.register_functions(&mut connection)?;",
        ),
        sql: "CREATE TABLE orders (
    id INTEGER PRIMARY KEY,
    customer TEXT NOT NULL,
    total INTEGER NOT NULL
);

CREATE FUNCTION customer_total(who TEXT) RETURNS BIGINT
    LANGUAGE sql STABLE
    AS $$ SELECT sum(total) FROM orders WHERE customer = who $$;

SELECT customer_total('ada');
",
        preset: Preset::Default,
        outcome: Outcome::Translates,
    },
    Strategy {
        id: "unbounded-numeric",
        group: Group::Refusals,
        glyph: Glyph::Infinity,
        title: "Unbounded NUMERIC",
        reason: "An exact number is stored as an integer count of its smallest unit, which takes a declared scale.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE prices (
    id INTEGER PRIMARY KEY,
    amount NUMERIC NOT NULL
);
",
        preset: Preset::Default,
        outcome: Outcome::Refused("without a precision and scale"),
    },
    Strategy {
        id: "partitioning",
        group: Group::Refusals,
        glyph: Glyph::TableCellsLarge,
        title: "Partitioning",
        reason: "One SQLite table in place of the partitions would drop the routing PostgreSQL does, so the translation refuses.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE measurements (
    at DATE NOT NULL,
    value INTEGER
) PARTITION BY RANGE (at);
",
        preset: Preset::Default,
        outcome: Outcome::Refused("SQLite has no partitioned tables"),
    },
    Strategy {
        id: "inheritance",
        group: Group::Refusals,
        glyph: Glyph::Sitemap,
        title: "Table inheritance",
        reason: "A query over a parent table reads its children's rows too, which no SQLite table does.",
        difference: None,
        registration: None,
        sql: "CREATE TABLE cities (
    name TEXT PRIMARY KEY,
    population INTEGER
);

CREATE TABLE capitals (
    country TEXT NOT NULL
) INHERITS (cities);
",
        preset: Preset::Default,
        outcome: Outcome::Refused("INHERITS"),
    },
];

/// The example whose PostgreSQL is `pg_sql`, if one is.
#[must_use]
pub fn find_by_sql(pg_sql: &str) -> Option<&'static Strategy> {
    STRATEGIES.iter().find(|strategy| strategy.sql == pg_sql)
}

/// The example `id` names, if one does.
#[must_use]
pub fn find(id: &str) -> Option<&'static Strategy> {
    STRATEGIES.iter().find(|strategy| strategy.id == id)
}
