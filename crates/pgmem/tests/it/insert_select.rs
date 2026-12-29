use crate::support::{TestDb, expect_code, message, setup};
use postgres::Client;
use postgres::types::Type;

fn insert_select_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE src (id int PRIMARY KEY, name text NOT NULL);
         CREATE TABLE dst (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO src (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    )
    .expect("setup");
    (db, c)
}

fn dst_count(c: &mut Client) -> i64 {
    c.query_one("SELECT count(*) FROM dst", &[]).expect("count").get(0)
}

#[test]
fn insert_select_basic() {
    let (_db, mut c) = insert_select_setup();
    let n = c.execute("INSERT INTO dst (id, name) SELECT id, name FROM src", &[]).expect("insert");
    assert_eq!(n, 3);
    assert_eq!(dst_count(&mut c), 3);
}

#[test]
fn insert_select_with_where() {
    let (_db, mut c) = insert_select_setup();
    c.execute("INSERT INTO dst (id, name) SELECT id, name FROM src WHERE id > 1", &[]).expect("insert");
    assert_eq!(dst_count(&mut c), 2);
}

#[test]
fn insert_select_returning() {
    let (_db, mut c) = insert_select_setup();
    let rows = c.query("INSERT INTO dst (id, name) SELECT id, name FROM src ORDER BY id RETURNING id", &[]).expect("insert");
    let mut ids: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
    ids.sort_unstable();
    assert_eq!(ids, vec![1, 2, 3]);
}

#[test]
fn insert_select_column_mismatch_errors() {
    let (_db, mut c) = insert_select_setup();
    let e = expect_code(c.execute("INSERT INTO dst (id) SELECT id, name FROM src", &[]), "42601");
    assert_eq!(message(&e), "INSERT has more expressions than target columns");
}

fn untyped_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (id bigint, ts timestamptz, n int)").expect("setup");
    (db, c)
}

#[test]
fn insert_select_untyped_literals_take_the_column_types() {
    let (_db, mut c) = untyped_setup();
    for sql in ["INSERT INTO u (id) SELECT NULL", "INSERT INTO u (id) SELECT '7'", "INSERT INTO u (id, n) SELECT '8', count(*) FROM u"] {
        assert_eq!(c.execute(sql, &[]).expect(sql), 1);
    }
    let ids: Vec<Option<i64>> = c.query("SELECT id FROM u ORDER BY id", &[]).expect("ids").iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, [Some(7), Some(8), None]);
    // A bad one fails without a row that needs it, and the error points at it.
    let e = expect_code(c.execute("INSERT INTO u (id) SELECT 'abc' WHERE false", &[]), "22P02");
    assert_eq!(position(&e), Some(27));
}

#[test]
fn insert_select_untyped_parameters_take_the_column_types() {
    let (_db, mut c) = untyped_setup();
    let s = c.prepare("INSERT INTO u (id, ts) SELECT $1, $2").expect("prepare");
    assert_eq!(s.params(), [Type::INT8, Type::TIMESTAMPTZ]);
    let s = c.prepare("INSERT INTO u (id, n) SELECT $1, $2 WHERE NOT EXISTS (SELECT 1 FROM u WHERE id = $1)").expect("prepare");
    assert_eq!(s.params(), [Type::INT8, Type::INT4]);
    assert_eq!(c.execute(&s, &[&1i64, &2i32]).expect("first"), 1);
    assert_eq!(c.execute(&s, &[&1i64, &2i32]).expect("second"), 0);
}

#[test]
fn insert_select_parameters_of_two_types_are_refused() {
    let (_db, mut c) = untyped_setup();
    for (sql, detail, at) in [
        ("INSERT INTO u (id, n) SELECT $1, $1", "bigint versus integer", 34),
        ("INSERT INTO u (id) SELECT $1 WHERE $1 = 5", "integer versus bigint", 27),
    ] {
        let e = expect_code(c.prepare(sql), "42P08");
        assert_eq!(message(&e), "inconsistent types deduced for parameter $1", "{sql}");
        assert_eq!(e.as_db_error().and_then(|e| e.detail()), Some(detail), "{sql}");
        assert_eq!(position(&e), Some(at), "{sql}");
    }
}

fn position(e: &postgres::Error) -> Option<u32> {
    match e.as_db_error()?.position()? {
        postgres::error::ErrorPosition::Original(n) => Some(*n),
        postgres::error::ErrorPosition::Internal { .. } => None,
    }
}
