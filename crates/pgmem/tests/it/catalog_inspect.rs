//! Reading a whole database from `pg_catalog`, as schema tools do: the queries of pgmig's
//! `inspect` (`catalog_inspect.sql`), many joins wide, on an empty database and on one with
//! several hundred objects, in and beside transactions with uncommitted DDL.
//!
//! The benchmark is an ignored test, because what it measures depends on the machine. It prints
//! the time of each query and a digest of its rows, so two builds can be compared:
//!
//! ```text
//! cargo test --release -p pgmem --test it catalog_inspect::bench -- --ignored --nocapture
//! cargo test -p pgmem --test it catalog_inspect::bench -- --ignored --nocapture
//! ```

use crate::support::{expect_code, setup, texts};
use postgres::Client;
use std::fmt::Write as _;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

fn on_postgres() -> bool {
    std::env::var_os("PGMEM_TEST_DSN").is_some()
}

type Rows = Vec<Vec<Option<String>>>;

/// The queries with their names, in the order `inspect` sends them.
fn queries() -> Vec<(&'static str, &'static str)> {
    let mut name = "";
    let mut out = Vec::new();
    for line in include_str!("catalog_inspect.sql").lines() {
        match line.strip_prefix("-- ") {
            Some(n) => name = n,
            None => out.push((name, line)),
        }
    }
    out
}

/// A schema of several hundred objects of every kind the queries read.
fn big_schema() -> String {
    let mut s = String::from(
        "CREATE SCHEMA app; CREATE SCHEMA audit; CREATE SCHEMA ext; CREATE EXTENSION citext SCHEMA ext;
         COMMENT ON SCHEMA app IS 'the application';
         CREATE SEQUENCE app.counter INCREMENT 5;
         CREATE TABLE app.schema_migrations (version bigint PRIMARY KEY, dirty boolean NOT NULL);",
    );
    for i in 0..30 {
        let _ = write!(
            s,
            "CREATE TYPE app.mood{i} AS ENUM ('sad', 'ok', 'happy{i}');
             CREATE DOMAIN app.positive{i} AS int4 DEFAULT {i} CONSTRAINT positive{i}_check CHECK (VALUE >= 0);
             COMMENT ON DOMAIN app.positive{i} IS 'domain {i}';
             CREATE TYPE app.pair{i} AS (a int4, b text COLLATE \"C\", m app.mood{i});
             CREATE FUNCTION app.next{i}(n int4, m app.mood{i} DEFAULT 'ok') RETURNS int4 LANGUAGE sql IMMUTABLE AS 'SELECT n + {i}';"
        );
    }
    for i in 0..100 {
        let (m, parent) = (i % 30, i / 2);
        let _ = write!(
            s,
            "CREATE TABLE app.t{i} (id serial PRIMARY KEY, name varchar(40) NOT NULL UNIQUE, mood app.mood{m} DEFAULT 'ok',
                 amount app.positive{m}, pair app.pair{m}, tags text[], n int4 DEFAULT app.next{m}(1) CHECK (n > {i}),
                 big int8 GENERATED ALWAYS AS IDENTITY, twice int4 GENERATED ALWAYS AS (n * 2) STORED,
                 parent_id int4 REFERENCES app.t{parent} ON DELETE CASCADE);
             CREATE INDEX t{i}_lower ON app.t{i} (lower(name)) WHERE n > 0;
             COMMENT ON TABLE app.t{i} IS 'table {i}';
             COMMENT ON COLUMN app.t{i}.name IS 'name {i}';"
        );
    }
    for i in 0..4 {
        let _ = write!(
            s,
            "CREATE TABLE audit.log{i} (id int8 NOT NULL, at date NOT NULL, note text, PRIMARY KEY (id, at)) PARTITION BY RANGE (at);
             CREATE INDEX log{i}_note ON audit.log{i} (note);"
        );
        for y in 2020..2026 {
            let next = y + 1;
            let _ = write!(s, "CREATE TABLE audit.log{i}_{y} PARTITION OF audit.log{i} FOR VALUES FROM ('{y}-01-01') TO ('{next}-01-01');");
        }
    }
    for i in 0..20 {
        let _ = write!(
            s,
            "CREATE VIEW app.v{i} AS SELECT t.id, t.mood, app.next{i}(t.n) AS n, p.name FROM app.t{i} t JOIN app.t0 p ON p.id = t.parent_id;
             CREATE MATERIALIZED VIEW app.mv{i} AS SELECT id, name FROM app.v{i};
             CREATE INDEX mv{i}_name ON app.mv{i} (name);"
        );
    }
    s
}

/// DDL that touches each kind of object the queries read.
const CHANGES: &str = "CREATE SCHEMA extra;
    CREATE TYPE extra.shade AS ENUM ('red', 'green');
    CREATE DOMAIN extra.short AS text CHECK (length(VALUE) < 10);
    CREATE TABLE extra.added (id serial PRIMARY KEY, c extra.shade, s extra.short, n int4 CHECK (n > 0));
    CREATE INDEX added_n ON extra.added (n);
    CREATE VIEW extra.seen AS SELECT id, c FROM extra.added;
    CREATE FUNCTION extra.f(c extra.shade) RETURNS int4 LANGUAGE sql AS 'SELECT 1';
    COMMENT ON TABLE extra.added IS 'uncommitted'";

fn digest(rows: &Rows) -> u64 {
    let mut h = DefaultHasher::new();
    rows.hash(&mut h);
    h.finish()
}

/// Times every query `reps` times and prints the medians with the rows' digests.
fn report(what: &str, c: &mut Client, reps: usize) {
    c.batch_execute("SET search_path = pg_catalog").expect("search_path");
    let mut total = Duration::ZERO;
    println!("== {what} ({} build)", if cfg!(debug_assertions) { "dev" } else { "release" });
    for (name, sql) in queries() {
        let mut times = Vec::new();
        let mut rows = Rows::new();
        for _ in 0..reps {
            let start = Instant::now();
            rows = texts(c, sql);
            times.push(start.elapsed());
        }
        times.sort();
        let median = times[times.len() / 2];
        total += median;
        println!("{:>10.2} ms {:>6} rows {:016x} {name}", median.as_secs_f64() * 1e3, rows.len(), digest(&rows));
    }
    println!("{:>10.2} ms in all", total.as_secs_f64() * 1e3);
    c.batch_execute("RESET search_path").expect("search_path");
}

#[test]
#[ignore = "a benchmark: prints times, see the module's documentation"]
fn bench() {
    let (db, mut c) = setup();
    report("empty database", &mut c, 5);
    c.batch_execute(&big_schema()).expect("schema");
    report("several hundred objects", &mut c, 1);
    let mut other = db.connect();
    other.batch_execute("BEGIN").expect("begin");
    other.batch_execute(CHANGES).expect("uncommitted DDL");
    report("the transaction with uncommitted DDL", &mut other, 1);
    report("another session beside it", &mut c, 1);
}

fn plain(c: &mut Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

/// An equality join gives the rows of the same join with a condition no index can serve.
#[test]
fn equality_joins_match_the_nested_loop() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION citext;
         CREATE TABLE l (id int4, i2 int2, i4 int4, n numeric, f float8, t text, ci citext, b char(4), a int4[]);
         CREATE TABLE r (id int4, i4 int4, i8 int8, n numeric, f float8, t text, ci citext, b char(6), a int4[]);
         INSERT INTO l VALUES (1, 1, 1, 1.0, 1, 'a', 'A', 'a', '{1}'), (2, 2, 2, 2, 2, 'b', 'b', 'b', '{2}'),
             (3, 2, 2, 2.50, 'NaN', 'b', 'B', 'b ', '{2,NULL}'), (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
             (5, -1, -1, -0.0, '-0', '', '', '', '{}');
         INSERT INTO r VALUES (1, 2, 2, 2.00, 2, 'b', 'b', 'b', '{2}'), (2, 1, 1, 1, 1, 'A', 'a', 'a', '{1}'),
             (3, 2, 2, 2.5, 'NaN', 'b', 'B', 'b', '{2,NULL}'), (4, NULL, NULL, NULL, NULL, NULL, NULL, NULL, NULL),
             (5, 0, 0, 0, 0, '', '', '', '{}'), (6, 7, 7, 7, 7, 'z', 'z', 'z', '{7}');",
    )
    .expect("tables");
    for on in [
        "l.i4 = r.i4",
        "l.i2 = r.i8",
        "r.i8 = l.i4",
        "l.i4 = r.n",
        "l.n = r.n",
        "l.f = r.f",
        "l.i4 = r.f",
        "l.t = r.t",
        "l.ci = r.ci",
        "l.ci = r.t",
        "l.t = r.ci",
        "l.b = r.b",
        "l.b = r.t",
        "l.a = r.a",
        "l.i4 = r.i4 AND l.t = r.t",
        "l.i4 = r.i4 AND r.id > 1 AND l.id < 3",
        "l.i4 = r.i4 AND l.i4 IS NOT NULL AND r.t IN ('b', NULL)",
        "l.id > 2 AND r.id < 3",
    ] {
        for kind in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
            // PostgreSQL has no plan for a FULL JOIN on a condition that is no plain equality.
            if kind == "FULL JOIN" && on_postgres() {
                continue;
            }
            for filter in ["true", "l.id < 4", "r.id IS NULL", "r.id > 1 AND l.id > 1", "l.t = 'b' OR r.t = 'b'", "coalesce(r.id, 9) > 2"] {
                let sql = |on: &str| format!("SELECT l.id, r.id FROM l {kind} r ON {on} WHERE {filter} ORDER BY 1, 2");
                let fast = plain(&mut c, &sql(on));
                assert_eq!(fast, plain(&mut c, &sql(&format!("({on}) IS TRUE"))), "{kind} ON {on} WHERE {filter}");
                let after =
                    format!("SELECT * FROM (SELECT l.id, r.id AS rid, l.t, r.t AS rt FROM l {kind} r ON {on} OFFSET 0) s WHERE {}", {
                        filter.replace("r.id", "rid").replace("r.t", "rt").replace("l.", "")
                    });
                assert_eq!(fast, plain(&mut c, &format!("SELECT id, rid FROM ({after}) s ORDER BY 1, 2")), "{kind} ON {on} WHERE {filter}");
            }
        }
    }
    // char(n) ignores trailing spaces, citext ignores case.
    assert_eq!(plain(&mut c, "SELECT count(*) FROM l JOIN r ON l.b = r.b"), [["6"]]);
    assert_eq!(plain(&mut c, "SELECT count(*) FROM l JOIN r ON l.ci = r.ci"), [["6"]]);
}

/// A condition that can fail is evaluated on no row it was spared before.
#[test]
fn conditions_that_can_fail_stay_in_place() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE n (id int4, v text); INSERT INTO n VALUES (1, '10'), (2, 'x'), (3, '30');
         CREATE TABLE ok (id int4, d int4); INSERT INTO ok VALUES (1, 1), (3, 0)",
    )
    .expect("tables");
    // PostgreSQL filters `n` before the join, so there the cast fails on 'x'.
    if !on_postgres() {
        let got = plain(&mut c, "SELECT n.id FROM n JOIN ok ON ok.id = n.id AND n.v::int4 > 5 ORDER BY 1");
        assert_eq!(got, [["1"], ["3"]]);
    }
    let got = plain(&mut c, "SELECT n.id FROM n JOIN ok ON ok.id = n.id WHERE CASE WHEN ok.d <> 0 THEN 10 / ok.d > 1 END");
    assert_eq!(got, [["1"]]);
    expect_code(c.batch_execute("SELECT 1 FROM n JOIN ok ON ok.id = n.id WHERE 10 / ok.d > 1"), "22012");
    expect_code(c.batch_execute("SELECT 1 FROM pg_class c WHERE c.oid = 'no_such_table'::regclass"), "42P01");
}

const NAMES: &str = "SELECT c.relname, a.attname FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
    LEFT JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 WHERE n.nspname = 'public' AND c.relkind = 'r' ORDER BY 1, 2";

/// What a session reads from the catalogs follows its transaction at every step, and no other's.
#[test]
fn catalog_reads_follow_the_transaction() {
    let (db, mut c) = setup();
    let mut other = db.connect();
    c.batch_execute("CREATE TABLE a (x int4)").expect("create");
    let before = [["a", "x"]];
    c.batch_execute("BEGIN").expect("begin");
    assert_eq!(plain(&mut c, NAMES), before);
    c.batch_execute("CREATE TABLE b (y int4)").expect("create");
    assert_eq!(plain(&mut c, NAMES), [["a", "x"], ["b", "y"]]);
    assert_eq!(plain(&mut other, NAMES), before);
    c.batch_execute("SAVEPOINT s; ALTER TABLE b ADD COLUMN z int4; DROP TABLE a").expect("change");
    assert_eq!(plain(&mut c, NAMES), [["b", "y"], ["b", "z"]]);
    assert_eq!(plain(&mut other, "SELECT relname FROM pg_class WHERE relname = 'b'"), Vec::<Vec<String>>::new());
    c.batch_execute("ROLLBACK TO s").expect("rollback to");
    assert_eq!(plain(&mut c, NAMES), [["a", "x"], ["b", "y"]]);
    c.batch_execute("ROLLBACK").expect("rollback");
    assert_eq!(plain(&mut c, NAMES), before);
    c.batch_execute("BEGIN; CREATE TABLE b (y int4); COMMIT").expect("commit");
    for s in [&mut c, &mut other] {
        assert_eq!(plain(s, NAMES), [["a", "x"], ["b", "y"]]);
    }
    // One prepared statement, run before and after a change.
    let count = c
        .prepare("SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE nspname = 'public'")
        .expect("prepare");
    let n: i64 = c.query_one(&count, &[]).expect("count").get(0);
    other.batch_execute("CREATE TABLE d (q int4)").expect("create");
    assert_eq!(c.query_one(&count, &[]).expect("count").get::<_, i64>(0), n + 1);
}

/// DDL in a function body is seen by the function's next query, though the calling query has
/// read the catalogs already.
#[test]
fn catalog_reads_in_functions_see_their_own_ddl() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE first (x int4);
         CREATE FUNCTION tables() RETURNS int8 LANGUAGE sql VOLATILE AS
             $$ SELECT count(*) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE nspname = 'public' AND relkind = 'r' $$;
         CREATE FUNCTION add_one(name text) RETURNS text LANGUAGE plpgsql AS $$
             DECLARE before int8; after int8;
             BEGIN
                 SELECT tables() INTO before;
                 EXECUTE format('CREATE TABLE %I (x int4)', name);
                 SELECT count(*) INTO after FROM pg_class c, pg_namespace n WHERE n.oid = c.relnamespace AND nspname = 'public' AND relkind = 'r';
                 RETURN before || ' ' || after || ' ' || tables();
             END $$;",
    )
    .expect("functions");
    let sql = "SELECT c.relname, add_one('added_' || c.relname) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace
        WHERE n.nspname = 'public' AND c.relname = 'first'";
    assert_eq!(plain(&mut c, sql), [["first", "1 2 2"]]);
    assert_eq!(plain(&mut c, "SELECT tables()"), [["2"]]);
}

/// A function with a `search_path` of its own reads catalog text made under that path.
#[test]
fn catalog_text_follows_a_functions_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; CREATE TYPE app.mood AS ENUM ('ok'); CREATE VIEW app.v AS SELECT 'ok'::app.mood AS m;
         CREATE FUNCTION def() RETURNS text LANGUAGE sql STABLE SET search_path = app, pg_catalog AS
             $$ SELECT definition FROM pg_views WHERE viewname = 'v' $$;",
    )
    .expect("schema");
    let got = plain(
        &mut c,
        "SELECT definition, def(), (SELECT definition FROM pg_views WHERE viewname = 'v') FROM pg_views WHERE viewname = 'v'",
    );
    assert_eq!(got, [[" SELECT 'ok'::app.mood AS m;", " SELECT 'ok'::mood AS m;", " SELECT 'ok'::app.mood AS m;"]]);
}

/// The time of the queries grows with the schema, not with its square. Before, one of them took
/// seconds here in a dev build. The bound is far above what it takes now, for slow machines.
#[test]
fn inspect_of_a_big_schema_is_fast() {
    if on_postgres() {
        return;
    }
    let (_db, mut c) = setup();
    c.batch_execute(&big_schema()).expect("schema");
    c.batch_execute("SET search_path = pg_catalog").expect("search_path");
    let start = Instant::now();
    let rows: usize = queries().iter().map(|(_, sql)| texts(&mut c, sql).len()).sum();
    let took = start.elapsed();
    assert!(rows > 3000, "{rows} rows");
    assert!(took < Duration::from_secs(30), "{took:?}");
}
