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

use crate::inspect_schema::{queries, sequence_lookup, tables};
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
