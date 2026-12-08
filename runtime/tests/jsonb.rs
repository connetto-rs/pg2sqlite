//! The `jsonb` collation's order on text that is not `jsonb`.

use core::cmp::Ordering;

use pg2sqlite_runtime::JsonbFunctions;

/// The host collation places malformed documents after every valid document.
#[test]
fn text_jsonb_does_not_read_sorts_after_every_document() {
    for document in ["null", "false", "1.00", "\"text\"", "[]", "{}"] {
        assert_eq!(JsonbFunctions::compare(document, "{bad"), Ordering::Less);
        assert_eq!(JsonbFunctions::compare("{bad", document), Ordering::Greater);
    }
    assert_eq!(JsonbFunctions::compare("{bad", "{worse"), Ordering::Less);
}
