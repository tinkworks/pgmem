//! The cost of looking a row up by key (#421), as the issue measured it: `pgmem::Embedded`, a
//! table `t (id serial PRIMARY KEY, k int, v text)` filled with `generate_series`, the mean time
//! of a batch of statements at 1,000 and 16,000 rows. It times, so it is a benchmark and not a
//! check (the rows a lookup reads are counted in `pgmem-exec`'s `keyscan` tests):
//!
//! ```text
//! cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(select_by_key_benchmark)' --no-capture
//! ```

use pgmem::Embedded;
use std::time::Instant;

/// Mean milliseconds per statement of `n` statements, `sql` building the one for an id.
fn mean_ms(s: &mut pgmem::EmbeddedSession, rows: i32, n: i32, sql: impl Fn(i32) -> String) -> f64 {
    let start = Instant::now();
    for i in 0..n {
        s.query(&sql(1 + (i * 7919) % rows)).expect("statement");
    }
    start.elapsed().as_secs_f64() * 1000.0 / f64::from(n)
}

#[test]
#[ignore = "benchmark: run in a release build (see the module comment)"]
fn select_by_key_benchmark() {
    println!(
        "| Rows | SELECT v WHERE id = N | UPDATE ... WHERE id = N | ... FOR UPDATE | self-join on id | count(*) WHERE k = N (200, total) |"
    );
    println!("| --: | --: | --: | --: | --: | --: |");
    for rows in [1_000, 16_000] {
        let db = Embedded::new();
        let mut s = db.session();
        s.query("CREATE TABLE t (id serial PRIMARY KEY, k int, v text)").expect("create");
        s.query("CREATE INDEX ON t (k)").expect("index");
        s.query(&format!("INSERT INTO t (k, v) SELECT i, 'x' FROM generate_series(1, {rows}) i")).expect("fill");
        let select = mean_ms(&mut s, rows, 500, |i| format!("SELECT v FROM t WHERE id = {i}"));
        let update = mean_ms(&mut s, rows, 500, |i| format!("UPDATE t SET v = 'y' WHERE id = {i}"));
        let lock = mean_ms(&mut s, rows, 500, |i| format!("SELECT v FROM t WHERE id = {i} FOR UPDATE"));
        let join = mean_ms(&mut s, rows, 200, |i| format!("SELECT a.v FROM t a JOIN t b ON b.id = a.id WHERE a.id = {i}"));
        let count = mean_ms(&mut s, rows, 200, |i| format!("SELECT count(*) FROM t WHERE k = {i}")) * 200.0;
        println!("| {rows} | {select:.3} ms | {update:.3} ms | {lock:.3} ms | {join:.3} ms | {count:.1} ms |");
    }
}
