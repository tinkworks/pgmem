use crate::support::{RawConn, TestDb, expect_code, message, setup};
use postgres::Client;

fn truncate_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int PRIMARY KEY, n int NOT NULL);
         CREATE TABLE b (id int PRIMARY KEY, n int NOT NULL);
         INSERT INTO a (id, n) VALUES (1, 10), (2, 20);
         INSERT INTO b (id, n) VALUES (3, 30), (4, 40)",
    )
    .expect("setup");
    (db, c)
}

fn count(c: &mut Client, table: &str) -> i64 {
    c.query_one(&format!("SELECT count(*) FROM {table}"), &[]).expect("count").get(0)
}

#[test]
fn truncate_single_table() {
    let (_db, mut c) = truncate_setup();
    c.execute("TRUNCATE a", &[]).expect("truncate");
    assert_eq!(count(&mut c, "a"), 0);
    assert_eq!(count(&mut c, "b"), 2, "b untouched");
}

#[test]
fn truncate_table_keyword() {
    let (_db, mut c) = truncate_setup();
    c.execute("TRUNCATE TABLE a", &[]).expect("truncate");
    assert_eq!(count(&mut c, "a"), 0);
}

#[test]
fn truncate_multiple() {
    let (_db, mut c) = truncate_setup();
    c.execute("TRUNCATE a, b RESTART IDENTITY CASCADE", &[]).expect("truncate");
    assert_eq!(count(&mut c, "a"), 0);
    assert_eq!(count(&mut c, "b"), 0);
}

#[test]
fn truncate_unknown_table() {
    let (_db, mut c) = truncate_setup();
    let e = expect_code(c.execute("TRUNCATE nonexistent", &[]), "42P01");
    assert_eq!(message(&e), r#"relation "nonexistent" does not exist"#);
}

/// CASCADE sends a notice for each table it adds: those that reference the named tables, by OID (here
/// the order of creation, the reverse of the names), then those that reference these, and so on.
#[test]
fn truncate_cascade_notices() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p1 (id int PRIMARY KEY);
         CREATE TABLE p2 (id int PRIMARY KEY);
         CREATE TABLE z (id int PRIMARY KEY, p int REFERENCES p2);
         CREATE TABLE y (id int PRIMARY KEY, p int REFERENCES p1, z int REFERENCES z);
         CREATE TABLE d (id int PRIMARY KEY, y int REFERENCES y, d int REFERENCES d);
         CREATE TABLE b (z int REFERENCES z);
         CREATE TABLE a (d int REFERENCES d, p int REFERENCES p1);
         INSERT INTO p2 VALUES (1);
         INSERT INTO z VALUES (1, 1);
         INSERT INTO b VALUES (1)",
    )
    .expect("schema");
    let mut raw = RawConn::connect(&db, &mut c);
    for (sql, cascaded) in [
        ("TRUNCATE p2 CASCADE", &["z", "y", "b", "d", "a"][..]),
        ("TRUNCATE p1 CASCADE", &["y", "a", "d"]),
        ("TRUNCATE p1, p2 CASCADE", &["z", "y", "a", "d", "b"]),
        ("TRUNCATE p2, z, b CASCADE", &["y", "d", "a"]),
        ("TRUNCATE a CASCADE", &[]),
    ] {
        let r = raw.query(sql);
        assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
        let expected: Vec<String> = cascaded.iter().map(|t| format!("truncate cascades to table \"{t}\"")).collect();
        assert_eq!(r.notices, expected, "{sql}");
    }
    for table in ["p2", "z", "b"] {
        assert_eq!(count(&mut c, table), 0, "{table}");
    }
    // Without CASCADE, the first table by OID is the one reported.
    let e = expect_code(c.batch_execute("TRUNCATE p1"), "0A000");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("Table \"y\" references \"p1\"."));
}
