//! What REPEATABLE READ and SERIALIZABLE transactions see of the DDL others committed since their snapshot
//! (#404): names, definitions and constraints as they are now, rows as they were. Queries of `pg_class`
//! and the like read rows.

use crate::row_lock_waits::spawn_simple as spawn;
use crate::support::{TestDb, setup, sqlstate};
use postgres::{Client, SimpleQueryMessage};
use std::time::Duration;

const LEVELS: [&str; 2] = ["REPEATABLE READ", "SERIALIZABLE"];

/// The rows of `sql`, values separated by `|` and rows by a space, or its SQLSTATE.
fn shown(c: &mut Client, sql: &str) -> String {
    let rows = match c.simple_query(sql) {
        Err(e) => return sqlstate(&e),
        Ok(rows) => rows,
    };
    let row = |m: &SimpleQueryMessage| match m {
        SimpleQueryMessage::Row(r) => Some((0..r.len()).map(|i| r.get(i).unwrap_or("-")).collect::<Vec<_>>().join("|")),
        _ => None,
    };
    rows.iter().filter_map(row).collect::<Vec<_>>().join(" ")
}

/// B at `level` with a snapshot from before A committed `ddl`.
fn after(level: &str, setup_sql: &str, ddl: &str) -> (TestDb, Client, Client) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).unwrap_or_else(|e| panic!("{setup_sql}: {e}"));
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT 1")).expect("B's snapshot");
    a.batch_execute(ddl).unwrap_or_else(|e| panic!("{ddl}: {e}"));
    (db, a, b)
}

/// Runs `steps`, statements of B with what they show, after A's DDL.
fn check(setup_sql: &str, ddl: &str, steps: &[(&str, &str)]) {
    for level in LEVELS {
        let (_db, _a, mut b) = after(level, setup_sql, ddl);
        for (sql, expected) in steps {
            assert_eq!(shown(&mut b, sql), *expected, "{level}, A `{ddl}`, B `{sql}`");
        }
    }
}

const T: &str = "CREATE TABLE t (i int, v varchar(5)); INSERT INTO t VALUES (1, 'a'), (2, 'b')";
const ALL: &str = "SELECT * FROM t";

#[test]
fn rows_of_the_snapshot_are_read_by_the_newest_definition() {
    for (ddl, rows, with_new) in [
        ("ALTER TABLE t ADD x int", "1|a|- 2|b|-", "1|a|- 2|b|- 9|-|-"),
        ("ALTER TABLE t ADD x int DEFAULT 7", "1|a|7 2|b|7", "1|a|7 2|b|7 9|-|7"),
        ("ALTER TABLE t ADD x int NOT NULL DEFAULT length('abc')", "1|a|3 2|b|3", "1|a|3 2|b|3 9|-|3"),
        ("ALTER TABLE t ADD x text DEFAULT current_setting('server_encoding')", "1|a|UTF8 2|b|UTF8", "1|a|UTF8 2|b|UTF8 9|-|UTF8"),
        ("ALTER TABLE t ADD x int GENERATED ALWAYS AS (i + 1)", "1|a|2 2|b|3", "1|a|2 2|b|3 9|-|10"),
        ("ALTER TABLE t DROP v", "1 2", "1 2 9"),
        ("ALTER TABLE t DROP v; ALTER TABLE t ADD v text DEFAULT 'n'", "1|n 2|n", "1|n 2|n 9|n"),
        ("ALTER TABLE t ALTER v TYPE varchar(9)", "1|a 2|b", "1|a 2|b 9|-"),
        ("ALTER TABLE t ALTER v TYPE text", "1|a 2|b", "1|a 2|b 9|-"),
        ("INSERT INTO t VALUES (3, 'c'); ALTER TABLE t ADD x int", "1|a|- 2|b|-", "1|a|- 2|b|- 9|-|-"),
    ] {
        check(T, ddl, &[(ALL, rows), ("INSERT INTO t (i) VALUES (9)", ""), (ALL, with_new), ("COMMIT", "")]);
    }
}

/// PostgreSQL stores the rows again in a new file, as rows of the transaction that did.
#[test]
fn a_table_rewritten_since_the_snapshot_is_empty() {
    for (ddl, with_new) in [
        ("TRUNCATE t", "9|-"),
        ("TRUNCATE t; INSERT INTO t VALUES (5, 'x')", "9|-"),
        ("ALTER TABLE t ALTER i TYPE bigint", "9|-"),
        ("ALTER TABLE t ALTER v TYPE varchar(2)", "9|-"),
        ("ALTER TABLE t ADD x int GENERATED ALWAYS AS (i + 1) STORED", "9|-|10"),
        ("ALTER TABLE t ADD x serial", "9|-|3"),
        ("ALTER TABLE t ADD x int DEFAULT (random() * 0)::int", "9|-|0"),
        ("DROP TABLE t; CREATE TABLE t (i int, z int); INSERT INTO t VALUES (3, 3)", "9|-"),
    ] {
        check(
            T,
            ddl,
            &[
                (ALL, ""),
                ("UPDATE t SET i = 0", ""),
                ("DELETE FROM t", ""),
                ("INSERT INTO t (i) VALUES (9)", ""),
                (ALL, with_new),
                ("COMMIT", ""),
            ],
        );
    }
}

#[test]
fn composite_values_of_the_snapshot_have_the_newest_attributes() {
    let types = "CREATE TYPE c AS (a int, b int); CREATE TYPE o AS (p c, q int); CREATE DOMAIN d AS o; CREATE TABLE r (a int); \
        CREATE TABLE t (x c, y o[], z d, w r); INSERT INTO t VALUES ((1, 2), ARRAY[ROW(ROW(3, 4), 5)::o], ROW(ROW(6, 7), 8)::o, ROW(9))";
    for (ddl, first) in [
        ("ALTER TYPE c ADD ATTRIBUTE n int", "(1,2,)|"),
        ("ALTER TYPE c DROP ATTRIBUTE a", "(2)|"),
        ("ALTER TYPE c DROP ATTRIBUTE a; ALTER TYPE c ADD ATTRIBUTE a text; ALTER TYPE o DROP ATTRIBUTE q", "(2,)|"),
        ("ALTER TABLE r ADD b int; ALTER TABLE r DROP a", "(1,2)|"),
    ] {
        for level in LEVELS {
            let (_db, mut a, mut b) = after(level, types, ddl);
            let now = shown(&mut a, ALL);
            assert_eq!(shown(&mut b, ALL), now, "{level}, A `{ddl}`");
            assert!(now.starts_with(first), "{ddl}: {now}");
        }
    }
    check(types, "ALTER TYPE c RENAME ATTRIBUTE a TO n", &[("SELECT (x).n, (y[1]).p.n FROM t", "1|3"), ("SELECT (x).a FROM t", "42703")]);
}

#[test]
fn names_and_definitions_are_the_newest() {
    let more = format!(
        "{T}; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE FUNCTION p() RETURNS int LANGUAGE plpgsql AS \
         'BEGIN RETURN 1; END'; CREATE VIEW w AS SELECT i FROM t; CREATE TYPE e AS ENUM ('a'); CREATE TABLE te (e e); \
         INSERT INTO te VALUES ('a'); CREATE DOMAIN d AS int; CREATE TABLE td (d d); CREATE TABLE par (i int); \
         INSERT INTO par VALUES (1); CREATE TABLE pt (i int) PARTITION BY RANGE (i)"
    );
    for (ddl, steps) in [
        (
            "CREATE TABLE n (i int); INSERT INTO n VALUES (1)",
            &[("SELECT * FROM n", ""), ("INSERT INTO n VALUES (2)", ""), ("SELECT * FROM n", "2")][..],
        ),
        ("DROP TABLE td", &[("SELECT * FROM td", "42P01")]),
        ("ALTER TABLE td RENAME TO z", &[("SELECT * FROM z", ""), ("SELECT * FROM td", "42P01")]),
        ("CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'", &[("SELECT f()", "2")]),
        ("CREATE OR REPLACE FUNCTION p() RETURNS int LANGUAGE plpgsql AS 'BEGIN RETURN 2; END'", &[("SELECT p()", "2")]),
        ("CREATE OR REPLACE VIEW w AS SELECT i, v FROM t", &[("SELECT * FROM w", "1|a 2|b")]),
        ("ALTER TYPE e ADD VALUE 'b' BEFORE 'a'", &[("INSERT INTO te VALUES ('b')", ""), ("SELECT * FROM te ORDER BY 1", "b a")]),
        ("ALTER TYPE e RENAME VALUE 'a' TO 'z'", &[("SELECT * FROM te", "z")]),
        ("ALTER DOMAIN d ADD CHECK (value > 0)", &[("INSERT INTO td VALUES (-1)", "23514")]),
        ("ALTER TABLE t ADD CHECK (i > 0)", &[("INSERT INTO t VALUES (-1)", "23514")]),
        ("ALTER TABLE t ALTER i SET NOT NULL", &[("INSERT INTO t VALUES (NULL)", "23502")]),
        ("CREATE UNIQUE INDEX ON t (i)", &[("INSERT INTO t VALUES (1)", "23505")]),
        (
            "CREATE TABLE ch () INHERITS (par); INSERT INTO ch VALUES (2)",
            &[("SELECT * FROM par", "1"), ("INSERT INTO ch VALUES (3)", ""), ("SELECT * FROM par", "1 3")],
        ),
        (
            "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (9); INSERT INTO pt VALUES (1)",
            &[("INSERT INTO pt VALUES (3)", ""), ("SELECT * FROM pt", "3")],
        ),
        (
            "CREATE SCHEMA s; CREATE TABLE s.t (i int)",
            &[("CREATE TABLE s.n (i int)", ""), ("SELECT * FROM s.t", ""), ("COMMIT", ""), ("SELECT to_regclass('s.n')", "s.n")],
        ),
    ] {
        check(&more, ddl, steps);
    }
}

/// `REFRESH` stores the rows of a materialized view frozen, for every snapshot to see; `CONCURRENTLY` changes
/// only rows that differ, as an UPDATE does.
#[test]
fn a_refreshed_materialized_view_shows_its_newest_rows() {
    let m = format!("{T}; CREATE MATERIALIZED VIEW m AS SELECT i, v FROM t; CREATE UNIQUE INDEX ON m (i)");
    let change = "UPDATE t SET v = 'z' WHERE i = 1; INSERT INTO t VALUES (3, 'c')";
    let rows = "SELECT * FROM m ORDER BY 1";
    check(&m, &format!("{change}; REFRESH MATERIALIZED VIEW m"), &[(rows, "1|z 2|b 3|c"), (ALL, "1|a 2|b")]);
    check(&m, &format!("{change}; REFRESH MATERIALIZED VIEW CONCURRENTLY m"), &[(rows, "1|a 2|b")]);
    check(T, "CREATE MATERIALIZED VIEW m AS SELECT i, v FROM t", &[(rows, "1|a 2|b")]);
    let (_db, mut a) = setup();
    a.batch_execute(&format!("{m}; {change}; DELETE FROM t WHERE i = 2; INSERT INTO t VALUES (4, NULL)")).expect("setup");
    a.batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY m").expect("refresh");
    assert_eq!(shown(&mut a, rows), "1|z 3|c 4|-");
}

#[test]
fn queries_of_the_system_catalogs_read_the_snapshot() {
    let ddl = "CREATE TABLE n (i int); ALTER TABLE t ADD x int; CREATE VIEW w AS SELECT i FROM t; DROP TABLE gone";
    let columns = "SELECT count(*) FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0";
    let mine = "SELECT relname FROM pg_class WHERE relname IN ('n', 'w', 'gone', 'mine') ORDER BY 1";
    check(
        &format!("{T}; CREATE TABLE gone (i int)"),
        ddl,
        &[
            (mine, "gone"),
            ("SELECT to_regclass('n'), to_regclass('gone')", "n|-"),
            (columns, "2"),
            (ALL, "1|a|- 2|b|-"),
            ("SELECT pg_get_viewdef('w'::regclass)", "-"),
            ("SELECT count(*) FROM information_schema.tables WHERE table_name = 'n'", "0"),
            // Its own changes are there, next to those of the snapshot.
            ("CREATE TABLE mine (i int)", ""),
            (mine, "gone mine"),
            (columns, "2"),
            ("SAVEPOINT s", ""),
            ("DROP TABLE mine", ""),
            (mine, "gone"),
            ("ROLLBACK TO s", ""),
            (mine, "gone mine"),
            ("COMMIT", ""),
            (mine, "mine n w"),
        ],
    );
}

/// `ALTER TABLE` that rewrites a table stores the newest rows again, which are all B's then.
#[test]
fn a_rewrite_takes_the_rows_committed_since_the_snapshot() {
    let rows = "INSERT INTO t VALUES (3, 'c'); UPDATE t SET v = 'q' WHERE i = 1; DELETE FROM t WHERE i = 2";
    check(
        T,
        rows,
        &[
            (ALL, "1|a 2|b"),
            ("INSERT INTO t VALUES (4, 'd')", ""),
            ("ALTER TABLE t ADD x int", ""),
            (ALL, "1|a|- 2|b|- 4|d|-"),
            ("ALTER TABLE t ALTER i TYPE bigint", ""),
            ("SELECT * FROM t ORDER BY 1", "1|q|- 3|c|- 4|d|-"),
            ("UPDATE t SET v = 'z' WHERE i = 3", ""),
            ("COMMIT", ""),
            ("SELECT * FROM t ORDER BY 1", "1|q|- 3|z|- 4|d|-"),
        ],
    );
}

/// A statement that waited for the lock of a DDL statement runs by what that made, but keeps its snapshot.
#[test]
fn a_statement_that_waited_for_ddl_runs_by_the_new_definition() {
    let insert = "INSERT INTO t VALUES (9, 'n', 1)";
    let body = format!("{T}; CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN {insert}; END $$");
    for level in LEVELS {
        for (ddl, sql, outcome, rows) in [
            ("ALTER TABLE t ADD x int", insert, Ok(()), "1|a|- 2|b|- 9|n|1"),
            ("ALTER TABLE t ADD x int", "SELECT f()", Ok(()), "1|a|- 2|b|- 9|n|1"),
            ("INSERT INTO t VALUES (3, 'c'); ALTER TABLE t ADD x int", "UPDATE t SET x = 1", Ok(()), "1|a|1 2|b|1"),
            ("ALTER TABLE t ADD CHECK (i < 5)", "INSERT INTO t VALUES (9)", Err("23514"), ""),
            ("ALTER TABLE t RENAME TO z", "INSERT INTO t VALUES (9)", Err("42P01"), ""),
            ("DROP TABLE t", "SELECT * FROM t", Err("42P01"), ""),
            ("UPDATE t SET v = 'q'; ALTER TABLE t ADD x int", "UPDATE t SET x = 1", Err("40001"), ""),
        ] {
            let (_db, mut a, b) = after(level, &body, &format!("BEGIN; {ddl}"));
            let w = spawn(b, sql);
            assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "{level}, B `{sql}` did not wait for A `{ddl}`");
            a.batch_execute("COMMIT").expect("A commits");
            assert_eq!(w.outcome().map(|_| ()), outcome.map_err(str::to_owned), "{level}, A `{ddl}`, B `{sql}`");
            let mut b = w.join();
            if outcome.is_ok() {
                assert_eq!(shown(&mut b, ALL), rows, "{level}, A `{ddl}`, B `{sql}`");
                b.batch_execute("COMMIT").unwrap_or_else(|e| panic!("{level}, A `{ddl}`, B `{sql}`: {e}"));
            }
        }
    }
}

/// A stable default is evaluated once and is there for every row, also those the transaction that adds the
/// column does not see, and those only an older snapshot sees.
#[test]
fn a_stable_default_reaches_rows_outside_the_snapshot() {
    let empty = "CREATE TABLE t (i int)";
    let row = "INSERT INTO t VALUES (1)";
    for level in LEVELS {
        for not_null in ["", " NOT NULL"] {
            let add = format!("ALTER TABLE t ADD x text{not_null} DEFAULT current_setting('server_encoding')");
            let (_db, mut a, mut b) = after(level, empty, row);
            b.batch_execute(&format!("{add}; COMMIT")).unwrap_or_else(|e| panic!("{level}, `{add}`: {e}"));
            assert_eq!(shown(&mut a, ALL), "1|UTF8", "{level}, `{add}`");

            let (_db, _a, mut b) = after(level, &format!("{empty}; {row}"), &format!("DELETE FROM t; {add}"));
            assert_eq!(shown(&mut b, ALL), "1|UTF8", "{level}, older snapshot, `{add}`");
        }
    }
}

/// PostgreSQL evaluates it without rows too, but checks one of a domain with constraints row by row.
#[test]
fn a_stable_default_is_evaluated_in_an_empty_table() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN d AS int CHECK (value > 0); CREATE TABLE t (i int); CREATE TABLE p (i int) PARTITION BY RANGE (i)")
        .expect("setup");
    assert_eq!(shown(&mut c, "ALTER TABLE t ADD x text DEFAULT current_setting('no.such')"), "42704");
    assert_eq!(shown(&mut c, "ALTER TABLE p ADD x text DEFAULT current_setting('no.such')"), "");
    assert_eq!(shown(&mut c, "ALTER TABLE t ADD x d DEFAULT -length('a')"), "");
    c.batch_execute("INSERT INTO t VALUES (1, 1)").expect("row");
    assert_eq!(shown(&mut c, "ALTER TABLE t ADD y d DEFAULT -length('a')"), "23514");
    assert_eq!(shown(&mut c, "ALTER TABLE t ADD y d DEFAULT length('a')"), "");
    assert_eq!(shown(&mut c, ALL), "1|1|1");
}

/// A longer or unlimited string type leaves the rows alone, so others' rows are no conflict.
#[test]
fn a_longer_string_type_commits_next_to_new_rows() {
    let rows = "INSERT INTO t VALUES (3, 'c'); DELETE FROM t WHERE i = 2";
    for ty in ["varchar(9)", "varchar", "text"] {
        let alter = format!("ALTER TABLE t ALTER v TYPE {ty}");
        check(
            &format!("{T}; CREATE UNIQUE INDEX ON t (lower(v))"),
            rows,
            &[
                (&alter, ""),
                (ALL, "1|a 2|b"),
                ("INSERT INTO t VALUES (4, 'd')", ""),
                ("COMMIT", ""),
                ("SELECT * FROM t ORDER BY 1", "1|a 3|c 4|d"),
                ("INSERT INTO t VALUES (5, 'C')", "23505"),
            ],
        );
    }
}

#[test]
fn refresh_concurrently_keeps_a_row_with_nan() {
    let (_db, mut a) = setup();
    a.batch_execute(
        "CREATE TABLE f (i int, x float8); INSERT INTO f VALUES (1, 'NaN'), (2, 1);
         CREATE MATERIALIZED VIEW m AS SELECT * FROM f; CREATE UNIQUE INDEX ON m (i)",
    )
    .expect("setup");
    let before = shown(&mut a, "SELECT i, xmin::text FROM m ORDER BY i");
    a.batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY m").expect("refresh");
    assert_eq!(shown(&mut a, "SELECT i, xmin::text FROM m ORDER BY i"), before);
}

#[test]
fn refresh_concurrently_replaces_a_zero_with_a_negative_zero() {
    let (_db, mut a) = setup();
    a.batch_execute(
        "CREATE TABLE f (i int, x float8, y float4, z float8[]); INSERT INTO f VALUES (1, 0, 0, '{0}');
         CREATE MATERIALIZED VIEW m AS SELECT * FROM f; CREATE UNIQUE INDEX ON m (i);
         UPDATE f SET x = '-0', y = '-0', z = '{-0}'",
    )
    .expect("setup");
    a.batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY m").expect("refresh");
    assert_eq!(shown(&mut a, "SELECT x::text || ' ' || y::text || ' ' || z::text FROM m"), "-0 -0 {-0}");
}

#[test]
fn refresh_concurrently_replaces_a_row_that_differs_in_scale() {
    let (_db, mut a) = setup();
    a.batch_execute(
        "CREATE TABLE n (i int, x numeric); INSERT INTO n VALUES (1, 1.0);
         CREATE MATERIALIZED VIEW m AS SELECT * FROM n; CREATE UNIQUE INDEX ON m (i);
         UPDATE n SET x = 1.00",
    )
    .expect("setup");
    a.batch_execute("REFRESH MATERIALIZED VIEW CONCURRENTLY m").expect("refresh");
    assert_eq!(shown(&mut a, "SELECT x::text FROM m"), "1.00");
}
