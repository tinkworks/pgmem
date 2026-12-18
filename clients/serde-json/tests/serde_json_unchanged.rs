//! Linking pgmem must leave the host program's `serde_json` as it is without pgmem: cargo unifies
//! features across the whole dependency graph, so a feature such as `arbitrary_precision` or
//! `preserve_order` enabled by pgmem would change `Number` and `Map` everywhere.

use serde_json::{Value, json};

#[test]
fn numbers_parse_to_f64() {
    // Without `arbitrary_precision` a number is an f64/i64/u64; with it, `Number` holds text and
    // this comparison fails.
    assert_eq!(serde_json::from_str::<Value>("1e300").expect("parse"), json!(1e300));
    assert_eq!(serde_json::from_str::<Value>("1.0").expect("parse"), json!(1.0));
    assert_eq!(serde_json::from_str::<Value>("100").expect("parse"), json!(100));
}

#[test]
fn objects_are_sorted_by_key() {
    // With `preserve_order` an object keeps insertion order instead of sorting its keys.
    let v: Value = serde_json::from_str(r#"{"b":1,"a":2}"#).expect("parse");
    assert_eq!(v.to_string(), r#"{"a":2,"b":1}"#);
}

#[test]
fn pgmem_runs_beside_it() {
    let base = pgmem::Embedded::new();
    let mut session = base.session();
    let out = session.query("SELECT '{\"b\": 1, \"a\": [1e2, 2.50]}'::jsonb").expect("query");
    assert_eq!(out.rows, vec![vec![Some(r#"{"a": [100, 2.50], "b": 1}"#.to_owned())]]);
}
