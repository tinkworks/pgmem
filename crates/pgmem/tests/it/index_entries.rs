//! A row's entries in indexes that enforce nothing: storing the row computes their expressions and
//! predicates, and fails when they do (#853).

use crate::support::{expect_code, message, setup, text_value};
use postgres::Client;

/// Each statement fails with 22012, and `t` still has `rows` rows.
fn all_divide_by_zero(c: &mut Client, statements: &[&str], rows: &str) {
    for sql in statements {
        let e = c.batch_execute(sql).expect_err(sql);
        assert_eq!(message(&e), "division by zero", "{sql}");
        expect_code(Err::<(), _>(e), "22012");
    }
    assert_eq!(text_value(c, "SELECT count(*)::text FROM t").as_deref(), Some(rows));
}

#[test]
fn an_index_expression_that_fails_refuses_the_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, a int); CREATE INDEX ON t ((10 / a)); INSERT INTO t VALUES (1, 1);
         CREATE TABLE s (id int, a int); INSERT INTO s VALUES (1, 0), (2, 0)",
    )
    .expect("setup");
    all_divide_by_zero(
        &mut c,
        &[
            "INSERT INTO t VALUES (2, 0)",
            "INSERT INTO t SELECT id + 1, a FROM s",
            "INSERT INTO t VALUES (2, 0) ON CONFLICT DO NOTHING",
            "INSERT INTO t VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = 0",
            "UPDATE t SET a = 0",
            "MERGE INTO t USING s ON t.id = s.id WHEN MATCHED THEN UPDATE SET a = s.a",
            "MERGE INTO t USING s ON t.id = s.id WHEN NOT MATCHED THEN INSERT VALUES (s.id, s.a)",
        ],
        "1",
    );
    // A row that is skipped gets no entry, and NULL does not fail.
    c.batch_execute("INSERT INTO t VALUES (1, 0) ON CONFLICT DO NOTHING; INSERT INTO t VALUES (3, NULL)").expect("no failing entry");
}

#[test]
fn an_index_predicate_is_computed_before_the_expressions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int, b int); CREATE INDEX ON t (a) WHERE 10 / a > 0; CREATE INDEX ON t ((10 / b)) WHERE a > 5;
         INSERT INTO t VALUES (1, 0)",
    )
    .expect("the predicate leaves the row out");
    all_divide_by_zero(&mut c, &["INSERT INTO t VALUES (0, 1)", "UPDATE t SET a = 0", "UPDATE t SET a = 6"], "1");
}

#[test]
fn a_partition_computes_its_index_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (k int, a int) PARTITION BY LIST (k); CREATE INDEX ON t ((10 / a));
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1); CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2);
         CREATE INDEX ON t2 ((10 / (a - 1))); INSERT INTO t VALUES (1, 1)",
    )
    .expect("setup");
    // The last one moves the row to the partition with an index of its own.
    all_divide_by_zero(
        &mut c,
        &["INSERT INTO t VALUES (1, 0)", "INSERT INTO t1 VALUES (1, 0)", "UPDATE t SET a = 0", "UPDATE t SET k = 2"],
        "1",
    );
}

#[test]
fn a_referential_action_computes_index_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1);
         CREATE TABLE t (a int REFERENCES p ON UPDATE CASCADE); CREATE INDEX ON t ((10 / a)); INSERT INTO t VALUES (1)",
    )
    .expect("setup");
    all_divide_by_zero(&mut c, &["UPDATE p SET id = 0"], "1");
}

#[test]
fn copy_computes_index_entries() {
    use std::io::Write;
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE INDEX ON t ((10 / a))").expect("setup");
    let mut w = c.copy_in("COPY t FROM STDIN").expect("COPY");
    w.write_all(b"1\n0\n").expect("rows");
    expect_code(w.finish(), "22012");
}

/// Indexes get their entries in the order of their creation, so that of the first failing one is reported.
#[test]
fn the_oldest_failing_index_is_reported() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE u (a int, b int); CREATE UNIQUE INDEX ON u (a); CREATE INDEX ON u ((10 / b)); INSERT INTO u VALUES (1, 1);
         CREATE TABLE v (a int, b int); CREATE INDEX ON v ((10 / b)); CREATE UNIQUE INDEX ON v (a); INSERT INTO v VALUES (1, 1)",
    )
    .expect("setup");
    expect_code(c.batch_execute("INSERT INTO u VALUES (1, 0)"), "23505");
    expect_code(c.batch_execute("INSERT INTO v VALUES (1, 0)"), "22012");
    // CHECK constraints come first.
    c.batch_execute("ALTER TABLE v ADD CHECK (b <> 0)").expect("CHECK");
    expect_code(c.batch_execute("INSERT INTO v VALUES (1, 0)"), "23514");
}

/// An UPDATE that changes no indexed column adds no entries (HOT). A BRIN index does not count.
#[test]
fn an_update_of_other_columns_computes_no_entries() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN $1; END';
         CREATE TABLE t (a int, b int, c int, d int); CREATE INDEX ON t (f(a)); CREATE INDEX ON t (b);
         CREATE INDEX ON t USING brin (c); INSERT INTO t VALUES (1, 1, 1, 1);
         CREATE OR REPLACE FUNCTION f(int) RETURNS int LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN $1 / 0; END'",
    )
    .expect("setup");
    c.batch_execute("UPDATE t SET d = 2; UPDATE t SET c = 2; UPDATE t SET a = 1").expect("no indexed column changes");
    expect_code(c.batch_execute("UPDATE t SET b = 2"), "22012");
    expect_code(c.batch_execute("UPDATE t SET a = 2"), "22012");
}

/// The expression keeps the functions it was created with, whatever the search path is.
#[test]
fn an_index_expression_does_not_depend_on_the_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s; CREATE FUNCTION s.f(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 10 / $1';
         SET search_path = s, public; CREATE TABLE public.t (a int); CREATE INDEX ON public.t (f(a)); SET search_path = ''",
    )
    .expect("setup");
    c.batch_execute("INSERT INTO public.t VALUES (1)").expect("insert");
    expect_code(c.batch_execute("INSERT INTO public.t VALUES (0)"), "22012");
}
