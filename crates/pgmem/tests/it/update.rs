use crate::support::{expect_code, message, setup, texts};

#[test]
fn update_over_wire() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE accounts (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO accounts (id, name) VALUES (1, 'alice'), (2, 'bob')",
    )
    .expect("setup");
    let n = c.execute("UPDATE accounts SET name = $1 WHERE id = $2", &[&"ALICE", &1i32]).expect("update");
    assert_eq!(n, 1);
    let name: String = c.query_one("SELECT name FROM accounts WHERE id = $1", &[&1i32]).expect("select").get(0);
    assert_eq!(name, "ALICE");
}

/// RETURNING reflects the post-update row.
#[test]
fn update_returning_over_wire() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE accounts (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO accounts (id, name) VALUES (1, 'a'), (2, 'b'), (3, 'c')",
    )
    .expect("setup");
    let rows = c.query("UPDATE accounts SET name = $1 WHERE id >= $2 RETURNING id, name", &[&"X", &2i32]).expect("update");
    let mut got: Vec<(i32, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    got.sort();
    assert_eq!(got, vec![(2, "X".to_owned()), (3, "X".to_owned())]);
}

/// Changing a UNIQUE column to a colliding value rejects with SQLSTATE 23505.
#[test]
fn update_unique_violation_over_wire() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE accounts (id int PRIMARY KEY, name text NOT NULL);
         INSERT INTO accounts (id, name) VALUES (1, 'a'), (2, 'b')",
    )
    .expect("setup");
    expect_code(c.execute("UPDATE accounts SET id = $1 WHERE id = $2", &[&1i32, &2i32]), "23505");
    let id: i32 = c.query_one("SELECT id FROM accounts WHERE name = 'b'", &[]).expect("select").get(0);
    assert_eq!(id, 2, "original id unchanged");
}

/// Each row is changed before WHERE looks at the next, so what is wrong with an earlier row is reported
/// before an error of WHERE in a later one.
#[test]
fn update_reports_an_earlier_row_before_a_later_where_error() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (k int PRIMARY KEY, v int NOT NULL, CHECK (k < 100));
         INSERT INTO t VALUES (1, 8), (2, 0), (3, 1);
         CREATE TABLE d (k int UNIQUE DEFERRABLE, v int);
         INSERT INTO d VALUES (1, 8), (2, 0), (3, 1);
         CREATE TABLE m (k int, v int) PARTITION BY LIST (k);
         CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1, 2);
         CREATE TABLE m2 PARTITION OF m FOR VALUES IN (3);
         INSERT INTO m VALUES (1, 8), (2, 0)",
    )
    .expect("setup");
    let by_zero = "division by zero";
    for (update, returning, expected, text) in [
        ("t SET k = 3", "", "23505", "duplicate key value violates unique constraint \"t_pkey\""),
        ("t SET v = NULL", "", "23502", "null value in column \"v\" of relation \"t\" violates not-null constraint"),
        ("t SET k = 100", "", "23514", "new row for relation \"t\" violates check constraint \"t_k_check\""),
        ("t SET k = k", "RETURNING ('x' || k)::int", "22P02", "invalid input syntax for type integer: \"x1\""),
        ("m SET k = 9", "", "23514", "no partition of relation \"m\" found for row"),
        ("m1 SET k = 3", "", "23514", "new row for relation \"m1\" violates partition constraint"),
        // Nothing is wrong with the first row: the error of WHERE.
        ("t SET k = k + 10", "", "22012", by_zero),
        ("m SET k = 3", "", "22012", by_zero),
        // A deferrable constraint is checked at the end of the statement, which is not reached.
        ("d SET k = 3", "", "22012", by_zero),
    ] {
        let sql = format!("UPDATE {update} WHERE 1 / v >= 0 {returning}");
        let e = expect_code(c.batch_execute(&sql), expected);
        assert_eq!(message(&e), text, "{sql}");
    }
    // Nothing changed.
    let row = |k: &str, v: &str| vec![Some(k.to_owned()), Some(v.to_owned())];
    assert_eq!(texts(&mut c, "SELECT k::text, v::text FROM t ORDER BY k"), [row("1", "8"), row("2", "0"), row("3", "1")]);
    assert_eq!(texts(&mut c, "SELECT k::text, v::text FROM m1 ORDER BY k"), [row("1", "8"), row("2", "0")]);
}
