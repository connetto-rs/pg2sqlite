//! Placement follows lexical bindings rather than same-named storage.

use std::path::PathBuf;

use diesel::{connection::SimpleConnection, prelude::*, sqlite::SqliteConnection};
use pg2sqlite::{
    prelude::{Error, Pg2SqliteOptions, Script},
    script::FreshFiles,
};

use crate::helpers::{catalogs::BothCatalogs, replay::run};

mod schema {
    diesel::table! {
        virtual_summary (id) {
            id -> Integer,
            title -> Text,
        }
    }

    diesel::table! {
        forward_chain (id) {
            id -> Integer,
        }
    }

    diesel::table! {
        shared.papers (id) {
            id -> Integer,
            parent_id -> Nullable<Integer>,
            title -> Text,
        }
    }
}

use schema::{forward_chain, papers as shared_papers, virtual_summary};

const PAPERS: &str = "
    CREATE TABLE papers (id INT PRIMARY KEY, parent_id INT, title TEXT NOT NULL);
    INSERT INTO papers (id, parent_id, title) VALUES (1, NULL, 'seed');
";

/// A view whose only `papers` reference is a CTE.
const CTE_VIEW: &str = "
    CREATE VIEW virtual_summary AS
        WITH papers AS (SELECT 2 AS id, 'virtual' AS title)
        SELECT id, title FROM papers;
";

/// A forward recursive sibling named like the attached table. The sibling
/// binds the reference, so the view reads no cross-file storage.
const FORWARD_RECURSIVE_SIBLING: &str = "
    CREATE VIEW forward_chain AS
        WITH RECURSIVE a AS (SELECT id FROM papers), papers AS (SELECT 7 AS id)
        SELECT id FROM a;
";

fn options() -> Pg2SqliteOptions {
    Pg2SqliteOptions::default().with_attached_tables("shared", ["papers"])
}

fn translate(pg: &str) -> Result<Script<String>, Error> {
    BothCatalogs::default().sql(pg)?.translate_to_sql(&options())
}

/// A main and an attached database file, removed when dropped.
struct Files {
    main: PathBuf,
    shared: PathBuf,
}

impl Files {
    fn new(name: &str) -> Self {
        let directory = std::env::temp_dir();
        let stem = format!("pg2sqlite-placement-scope-{}-{name}", std::process::id());
        let files = Self {
            main: directory.join(format!("{stem}-main.db")),
            shared: directory.join(format!("{stem}-shared.db")),
        };
        files.remove();
        files
    }

    fn open(&self) -> SqliteConnection {
        SqliteConnection::establish(self.main.to_str().expect("utf-8 path")).expect("open main")
    }

    fn attach(&self, connection: &mut SqliteConnection) {
        connection
            .batch_execute(&format!("ATTACH '{}' AS shared", self.shared.display()))
            .expect("attach shared");
    }

    fn remove(&self) {
        let _ = std::fs::remove_file(&self.main);
        let _ = std::fs::remove_file(&self.shared);
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        self.remove();
    }
}

#[test]
fn lexical_cte_views_remain_in_the_main_file() {
    #[derive(Clone, Copy)]
    enum ExpectedRows {
        Ordinary((i32, &'static str)),
        Recursive(&'static [i32]),
    }
    for &(name, source, expected) in &[
        ("cte-view", CTE_VIEW, ExpectedRows::Ordinary((2, "virtual"))),
        ("forward-sibling", FORWARD_RECURSIVE_SIBLING, ExpectedRows::Recursive(&[7])),
    ] {
        std::panic::catch_unwind(|| {
            let check_view = |connection: &mut SqliteConnection| {
                match &expected {
                    ExpectedRows::Ordinary(rows) => {
                        assert_eq!(
                            virtual_summary::table
                                .order(virtual_summary::id)
                                .load::<(i32, String)>(connection)
                                .expect(name),
                            [(rows.0, rows.1.to_owned())],
                            "{name}"
                        );
                    }
                    ExpectedRows::Recursive(rows) => {
                        assert_eq!(
                            forward_chain::table
                                .select(forward_chain::id)
                                .order(forward_chain::id)
                                .load::<i32>(connection)
                                .expect(name),
                            *rows,
                            "{name}"
                        );
                    }
                }
            };
            let script = translate(&format!("{PAPERS}{source}")).expect(name);
            let files = Files::new(&format!("{name}-main"));
            let mut main_only = files.open();
            run(&mut main_only, script.initialize(FreshFiles::Main).expect(name));
            drop(main_only);
            let mut main_only = files.open();
            check_view(&mut main_only);

            let script = translate(&format!("{PAPERS}{source}")).expect(name);
            let files = Files::new(&format!("{name}-bootstrap"));
            let mut connection = files.open();
            files.attach(&mut connection);
            run(&mut connection, &script.into_vec());
            check_view(&mut connection);
            assert_eq!(
                shared_papers::table
                    .order(shared_papers::id)
                    .load::<(i32, Option<i32>, String)>(&mut connection)
                    .expect(name),
                [(1, None, "seed".to_owned())],
                "{name}"
            );
        })
        .unwrap_or_else(|_| panic!("{name}"));
    }
}

#[test]
fn a_nonrecursive_forward_read_keeps_its_attached_storage_on_reconnect() {
    let script = translate(&format!(
        "{PAPERS}
         CREATE VIEW forward_chain AS
             WITH a AS (SELECT id FROM papers), papers AS (SELECT 7 AS id)
             SELECT id FROM a;"
    ))
    .expect("translate");
    let files = Files::new("nonrecursive-forward");
    {
        let mut connection = files.open();
        files.attach(&mut connection);
        run(&mut connection, script.initialize(FreshFiles::Both).expect("initialize both files"));
        assert_eq!(
            forward_chain::table
                .select(forward_chain::id)
                .load::<i32>(&mut connection)
                .expect("read the attached table"),
            [1]
        );
    }
    let mut reopened = files.open();
    files.attach(&mut reopened);
    run(&mut reopened, script.connect().expect("connection program"));
    assert_eq!(
        forward_chain::table
            .select(forward_chain::id)
            .load::<i32>(&mut reopened)
            .expect("read the attached table after reconnect"),
        [1]
    );
}
