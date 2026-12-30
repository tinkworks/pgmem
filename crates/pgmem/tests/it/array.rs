use crate::support::{TestDb, setup};
use postgres::Client;

fn fixture() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE users (id bigint PRIMARY KEY, name text NOT NULL);
         INSERT INTO users (id, name) VALUES (1, 'alice'), (2, 'bob'), (3, 'carol'), (4, 'dan')",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn array_any_bigint() {
    let (_db, mut c) = fixture();
    let ids: Vec<i64> = vec![1, 3];
    let rows = c.query("SELECT id, name FROM users WHERE id = ANY($1::bigint[]) ORDER BY id", &[&ids]).expect("query");
    let got: Vec<(i64, String)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(got, vec![(1, "alice".to_owned()), (3, "carol".to_owned())]);
}

#[test]
fn array_any_text() {
    let (_db, mut c) = fixture();
    let names = vec!["bob", "dan"];
    let rows = c.query("SELECT id FROM users WHERE name = ANY($1::text[]) ORDER BY id", &[&names]).expect("query");
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![2, 4]);
}

#[test]
fn array_empty_array_matches_nothing() {
    let (_db, mut c) = fixture();
    let got: i64 = c.query_one("SELECT count(*) FROM users WHERE id = ANY($1::bigint[])", &[&Vec::<i64>::new()]).expect("query").get(0);
    assert_eq!(got, 0);
}

#[test]
fn array_bigint_literal() {
    let (_db, mut c) = fixture();
    let rows = c.query("SELECT id FROM users WHERE id = ANY($1::bigint[]) ORDER BY id", &[&vec![2i64, 4]]).expect("query");
    let ids: Vec<i64> = rows.iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![2, 4]);
}

/// Bound and copied arrays take the column's type modifier, which RowDescription and
/// `pg_attribute` show.
#[test]
fn array_elements_take_the_columns_typmod() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE tm (v varchar(3)[], n numeric(10,2)[])").expect("create");
    c.execute("INSERT INTO tm (v) VALUES ($1)", &[&vec!["ab", "c  \u{20}"]]).expect("insert");
    let v: Vec<String> = c.query_one("SELECT v FROM tm", &[]).expect("query").get(0);
    assert_eq!(v, ["ab", "c  "]);
    let e = c.execute("INSERT INTO tm (v) VALUES ($1)", &[&vec!["abcd"]]).expect_err("too long");
    assert_eq!(e.code().map(postgres::error::SqlState::code), Some("22001"));
    let mut w = c.copy_in("COPY tm (n) FROM STDIN").expect("copy");
    std::io::Write::write_all(&mut w, b"{1.239,NULL,5}\n").expect("write");
    w.finish().expect("finish");
    let n: String = c.query_one("SELECT n::text FROM tm WHERE n IS NOT NULL", &[]).expect("query").get(0);
    assert_eq!(n, "{1.24,NULL,5.00}");
}

/// #547: an array of a domain over an array is read from text, converted to another one and kept apart
/// from an array of two dimensions.
#[test]
fn arrays_of_a_domain_over_an_array() {
    let (_db, mut c) = setup();
    c.batch_execute(
        r#"CREATE DOMAIN d AS integer[];
           CREATE DOMAIN d2 AS integer[];
           CREATE TABLE t (c d[]);
           INSERT INTO t VALUES (ARRAY['{1}'::d]);
           INSERT INTO t VALUES ('{"{1}"}');
           INSERT INTO t VALUES ('{"{1,2}","{3}"}');
           ALTER TABLE t ALTER COLUMN c TYPE d2[] USING c::d2[]"#,
    )
    .expect("setup");
    let rows: Vec<String> = c.query("SELECT c::text FROM t ORDER BY t.c", &[]).expect("query").iter().map(|r| r.get(0)).collect();
    assert_eq!(rows, [r#"{"{1}"}"#, r#"{"{1}"}"#, r#"{"{1,2}","{3}"}"#]);
    // Elements reach the client as arrays, also in the binary format.
    let first: Vec<Vec<i32>> = c.query("SELECT c[1]::integer[] FROM t ORDER BY c", &[]).expect("query").iter().map(|r| r.get(0)).collect();
    assert_eq!(first, [vec![1], vec![1], vec![1, 2]]);
}
