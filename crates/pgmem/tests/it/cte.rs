use crate::support::{RawConn, setup};

fn cte_setup(c: &mut postgres::Client) {
    c.batch_execute(
        "CREATE TABLE orders (id int PRIMARY KEY, user_id int NOT NULL, amount int NOT NULL);
         INSERT INTO orders (id, user_id, amount) VALUES
             (1, 1, 10),
             (2, 1, 20),
             (3, 2, 5),
             (4, 3, 100);",
    )
    .expect("cte setup");
}

fn ids(c: &mut postgres::Client, sql: &str) -> Vec<i32> {
    c.query(sql, &[]).expect(sql).iter().map(|r| r.get(0)).collect()
}

#[test]
fn cte_simple() {
    let (_db, mut c) = setup();
    cte_setup(&mut c);
    let got = ids(&mut c, "WITH big AS (SELECT id, amount FROM orders WHERE amount > 15) SELECT id FROM big ORDER BY id");
    assert_eq!(got, [2, 4]);
}

#[test]
fn cte_multiple() {
    let (_db, mut c) = setup();
    cte_setup(&mut c);
    // Second CTE references the first.
    let got = ids(
        &mut c,
        "WITH big AS (SELECT id, amount FROM orders WHERE amount > 5),
              huge AS (SELECT id FROM big WHERE amount > 50)
         SELECT id FROM huge ORDER BY id",
    );
    assert_eq!(got, [4]);
}

#[test]
fn cte_aggregate_from_cte() {
    let (_db, mut c) = setup();
    cte_setup(&mut c);
    let n: i64 = c
        .query_one(
            "WITH per_user AS (SELECT user_id, sum(amount) AS total FROM orders GROUP BY user_id)
             SELECT count(*) FROM per_user WHERE total > 25",
            &[],
        )
        .expect("query")
        .get(0);
    assert_eq!(n, 2);
}

#[test]
fn cte_referenced_twice() {
    let (_db, mut c) = setup();
    cte_setup(&mut c);
    let got = ids(&mut c, "WITH small AS (SELECT id FROM orders WHERE amount < 50) SELECT id FROM small UNION ALL SELECT id FROM small");
    assert_eq!(got.len(), 6); // 3 small rows x 2 references
}

/// A statement whose WITH query has a constant is planned ahead of running it, which calls its
/// immutable functions once more.
#[test]
fn a_function_folded_with_a_constant_of_a_with_query_raises_its_notices_once() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE w (a int);
         CREATE FUNCTION f(x int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS $$ BEGIN RAISE NOTICE 'f %', x; RETURN 1 / x; END $$",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    for (sql, notices) in [
        ("WITH v AS (SELECT 1 AS a) INSERT INTO w SELECT f(5) + a FROM v", &["f 5"][..]),
        ("WITH v AS (SELECT 1 AS a), u AS (SELECT 2 AS b) INSERT INTO w SELECT f(5) + a + b FROM v, u", &["f 5"]),
        // The error of a column that is not read is found, then forgotten.
        ("WITH v AS (SELECT 1 AS a, 1 / 0 AS b, f(3) AS c) INSERT INTO w SELECT f(5) + a FROM v", &["f 5"]),
        ("WITH v AS MATERIALIZED (SELECT 1 AS a, f(3) AS c) INSERT INTO w SELECT f(5) + c + a FROM v", &["f 3", "f 5"]),
    ] {
        let r = raw.query(sql);
        assert_eq!((r.errors, r.notices), (Vec::new(), notices.iter().map(|n| (*n).to_owned()).collect()), "{sql}");
    }
    let r = raw.query("WITH v AS (SELECT 1 AS a) INSERT INTO w SELECT f(5) + a + f(0) FROM v");
    assert_eq!((r.errors, r.notices), (vec!["22012".to_owned()], vec!["f 5".to_owned(), "f 0".to_owned()]));
}
