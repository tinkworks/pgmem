//! pgmig's `inspect` of a schema of many tables (#427), as the issue measured it: `n` tables,
//! each with a bigserial key, text, timestamptz and numeric columns, a foreign key to the table
//! before it, and an index; then the queries of `inspect` (`catalog_inspect.sql`) and the lookup
//! of each column default's sequence (`WHERE c.oid = to_regclass('public.t0001_id_seq')`, one
//! query per column with a `nextval` default). It times, so it is a benchmark and not a check
//! (the catalog rows those queries make are counted in `pgmem-exec`'s `catalog_views::keyed`
//! tests):
//!
//! ```text
//! cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(inspect_scaling_benchmark)' --no-capture
//! ```

use crate::inspect_schema::{queries, sequence_lookup, table, tables};
use pgmem::Embedded;
use std::time::Instant;

#[test]
#[ignore = "benchmark: run in a release build (see the module comment)"]
fn inspect_scaling_benchmark() {
    let queries = queries();
    println!("| Tables | CREATE | {} queries | a sequence lookup (mean) | queries and lookups |", queries.len());
    println!("| --: | --: | --: | --: | --: |");
    for n in [100_u32, 1_000] {
        let db = Embedded::new();
        let mut s = db.session();
        let start = Instant::now();
        for r in s.execute_batch(&tables(n)) {
            r.expect("schema");
        }
        let created = start.elapsed();
        s.query("SET search_path = pg_catalog").expect("search_path");
        let start = Instant::now();
        for q in &queries {
            s.query(q).expect(q);
        }
        let queried = start.elapsed();
        for i in 1..=n {
            assert_eq!(s.query(&sequence_lookup(i)).expect("lookup").rows.len(), 1);
        }
        let total = start.elapsed();
        let lookups = total - queried;
        println!(
            "| {n} | {:.0} ms | {:.0} ms | {:.2} ms | {:.0} ms |",
            created.as_secs_f64() * 1e3,
            queried.as_secs_f64() * 1e3,
            lookups.as_secs_f64() * 1e3 / f64::from(n),
            total.as_secs_f64() * 1e3
        );
    }
}

/// How the time to make the schema grows with it: in proportion, or a DDL statement does work for
/// every table there is (#435). In one transaction, and with a transaction for each statement.
///
/// ```text
/// cargo nextest run -p pgmem --test it --release --run-ignored only -E 'test(create_scaling_benchmark)' --no-capture
/// ```
#[test]
#[ignore = "benchmark: run in a release build (see the comment)"]
fn create_scaling_benchmark() {
    println!("| Tables | one transaction | a table | a transaction each | a table |");
    println!("| --: | --: | --: | --: | --: |");
    for n in [250_u32, 500, 1_000, 2_000, 4_000] {
        let schema = tables(n);
        let timed = |statements: &[&str]| {
            let db = Embedded::new();
            let mut s = db.session();
            let start = Instant::now();
            for r in statements.iter().flat_map(|sql| s.execute_batch(sql)) {
                r.expect("schema");
            }
            start.elapsed().as_secs_f64() * 1e3
        };
        let one = timed(&[&schema]);
        let ddl: Vec<&str> = schema.split(';').filter(|s| !matches!(*s, "BEGIN" | "COMMIT")).collect();
        let each = timed(&ddl);
        let table = |ms: f64| ms / f64::from(n);
        println!("| {n} | {one:.0} ms | {:.2} ms | {each:.0} ms | {:.2} ms |", table(one), table(each));
    }
}

/// Making a table costs about the same however many there are (#435): when every DDL statement read
/// or copied all of them, the late ones here took 6 times as long as the early ones.
#[test]
fn creating_a_table_stays_flat() {
    const BATCH: u32 = 40;
    const GAP: u32 = 1_000;
    for one_transaction in [true, false] {
        let db = Embedded::new();
        let mut s = db.session();
        let mut run = |sql: &str| s.execute_batch(sql).into_iter().for_each(|r| drop(r.expect("schema")));
        if one_transaction {
            run("BEGIN");
        }
        // The fastest of three batches: other tests run at the same time.
        let mut next = 1;
        let mut create = |tables: u32| {
            let start = Instant::now();
            for i in next..next + tables {
                table(i).split_inclusive(';').for_each(&mut run);
            }
            next += tables;
            start.elapsed().as_secs_f64()
        };
        let mut batches = || (0..3).map(|_| create(BATCH)).fold(f64::INFINITY, f64::min);
        let early = batches();
        create(GAP);
        let mut batches = || (0..3).map(|_| create(BATCH)).fold(f64::INFINITY, f64::min);
        let late = batches();
        let ratio = late / early;
        eprintln!("one transaction: {one_transaction}: {BATCH} tables {early:.3} s early, {late:.3} s late, ratio {ratio:.1}");
        assert!(ratio < 4.0, "{BATCH} tables took {early:.3} s first and {late:.3} s after {GAP} more ({ratio:.1}x)");
    }
}
