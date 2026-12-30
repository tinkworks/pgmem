use crate::support::{TestDb, expect_code, message, setup};
use postgres::Client;
use postgres::types::ToSql;

fn fixture() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, n int); INSERT INTO t (id, n) VALUES (1, 10), (2, NULL), (3, 30), (4, NULL), (5, 30)",
    )
    .expect("setup");
    (db, c)
}

fn ids(c: &mut Client, sql: &str, params: &[&(dyn ToSql + Sync)]) -> Vec<i32> {
    c.query(sql, params).unwrap_or_else(|e| panic!("{sql}: {e}")).iter().map(|r| r.get(0)).collect()
}

#[test]
fn is_distinct_truth() {
    let (_db, mut c) = fixture();
    for (sql, want) in [
        ("SELECT 1 IS DISTINCT FROM 1", false),
        ("SELECT 1 IS DISTINCT FROM 2", true),
        ("SELECT NULL IS DISTINCT FROM NULL", false),
        ("SELECT NULL IS DISTINCT FROM 1", true),
        ("SELECT 1 IS NOT DISTINCT FROM NULL", false),
        ("SELECT NULL IS NOT DISTINCT FROM NULL", true),
    ] {
        let got: bool = c.query_one(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).get(0);
        assert_eq!(got, want, "{sql}");
    }
}

#[test]
fn is_distinct_filter_includes_nulls() {
    let (_db, mut c) = fixture();
    assert_eq!(ids(&mut c, "SELECT id FROM t WHERE n IS DISTINCT FROM 30 ORDER BY id", &[]), [1, 2, 4]);
}

#[test]
fn is_not_distinct_null_safe_equality() {
    let (_db, mut c) = fixture();
    assert_eq!(ids(&mut c, "SELECT id FROM t WHERE n IS NOT DISTINCT FROM NULL ORDER BY id", &[]), [2, 4]);
}

/// #682: two row constructors are compared field by field, an untyped field as the type of the one opposite it.
#[test]
fn rows_are_compared_field_by_field() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE TABLE u (id int, m mood);
         INSERT INTO u VALUES (1, 'ok'), (2, NULL), (3, 'sad');",
    )
    .expect("schema");
    for (condition, want) in [
        ("(m, id) IS DISTINCT FROM ('ok', 1)", &[2, 3][..]),
        ("(m, id) IS NOT DISTINCT FROM ('ok', 1)", &[1]),
        ("('ok', id) IS NOT DISTINCT FROM (m, 1)", &[1]),
        ("(m, id) IS DISTINCT FROM (NULL, 2)", &[1, 3]),
        ("(m, id) IS NOT DISTINCT FROM (NULL, 2)", &[2]),
        ("ROW(m) IS NOT DISTINCT FROM ROW(NULL)", &[2]),
        ("(id, 1) IS NOT DISTINCT FROM (3.0, 1)", &[3]),
        ("ROW() IS DISTINCT FROM ROW()", &[]),
    ] {
        assert_eq!(ids(&mut c, &format!("SELECT id FROM u WHERE {condition} ORDER BY id"), &[]), want, "{condition}");
    }
    let parameters = c.prepare("SELECT id FROM u WHERE ($1, id) IS NOT DISTINCT FROM (m, $2)").expect("prepare");
    assert_eq!(parameters.params().iter().map(|t| t.name()).collect::<Vec<_>>(), ["mood", "int4"]);
    for (condition, code, want) in [
        ("(m, id) IS DISTINCT FROM ('bad', 1)", "22P02", "invalid input value for enum mood: \"bad\""),
        ("(m, id) IS DISTINCT FROM (NULL, 1, 2)", "42601", "unequal number of entries in row expressions"),
        ("(m, id) IS DISTINCT FROM (NULL, true)", "42883", "operator does not exist: integer = boolean"),
        // The fields of the left row are read before those of the right one.
        ("(id, no1) IS DISTINCT FROM (no2, 1)", "42703", "column \"no1\" does not exist"),
    ] {
        let e = expect_code(c.query(&format!("SELECT id FROM u WHERE {condition}"), &[]), code);
        assert_eq!(message(&e), want, "{condition}");
    }
}
