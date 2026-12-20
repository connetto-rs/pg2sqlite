//! Replayed writes preserve their physical effects.

use diesel::prelude::*;

use super::{open, run, script};

diesel::table! { scratch (id) { id -> Integer, } }
diesel::table! { source (id) { id -> Integer, } }

#[test]
fn a_view_read_does_not_become_a_persistent_write() {
    let script = script(
        "CREATE TABLE source(id INT PRIMARY KEY);
         INSERT INTO source VALUES(1);
         CREATE TEMP TABLE scratch(id INT PRIMARY KEY);
         CREATE TEMP VIEW chosen AS SELECT scratch.id FROM scratch
             WHERE EXISTS(SELECT 1 FROM source);
         CREATE FUNCTION put_row() RETURNS trigger AS $$
             BEGIN INSERT INTO scratch VALUES(NEW.id); RETURN NEW; END;
         $$ LANGUAGE plpgsql;
         CREATE TRIGGER put_row INSTEAD OF INSERT ON chosen
             FOR EACH ROW EXECUTE FUNCTION put_row();
         INSERT INTO chosen VALUES(2);",
    );
    let files = tempfile::tempdir().expect("files");
    {
        let mut creating = open(&files);
        run(&mut creating, script.iter());
        assert_eq!(
            scratch::table.select(scratch::id).load::<i32>(&mut creating).expect("initial scratch"),
            [2]
        );
    }
    let mut reopened = open(&files);
    run(&mut reopened, script.connect().expect("temporary-only write"));
    assert_eq!(
        scratch::table.select(scratch::id).load::<i32>(&mut reopened).expect("replayed scratch"),
        [2]
    );
    assert_eq!(
        source::table.select(source::id).load::<i32>(&mut reopened).expect("persistent source"),
        [1]
    );
}
