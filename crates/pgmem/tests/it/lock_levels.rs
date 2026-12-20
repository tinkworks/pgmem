//! Statements that must not wait where PostgreSQL does not (#208), and the pins that the waits
//! which are right still happen. Every case is two sessions, run on pgmem and (with
//! `PGMEM_TEST_DSN`) on PostgreSQL: a statement that must not wait has to return while the
//! other session's transaction is still open, a statement that must wait is seen waiting in
//! `pg_locks` before the holder ends.
//!
//! One known difference: PostgreSQL locks only the partitions that survive pruning at plan
//! time, pgmem every partition of the table, so a lock on a partition the WHERE clause rules
//! out still makes pgmem wait. Those cases check PostgreSQL's behaviour on PostgreSQL and pin
//! the wait on pgmem.

use crate::row_lock_waits::{ints, spawn};
use crate::support::{TestDb, setup};
use postgres::Client;

fn partitioned(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE t (k int, v int) PARTITION BY LIST (k); \
         CREATE TABLE t1 PARTITION OF t FOR VALUES IN (1); CREATE TABLE t2 PARTITION OF t FOR VALUES IN (2); \
         INSERT INTO t VALUES (1, 10), (2, 20)",
    )
    .expect("setup");
}

fn plain(c: &mut Client) {
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 10), (2, 20)").expect("setup");
}

/// Session A runs `holder` in an open transaction, then session B runs `waiter`: B must return
/// at once, or be seen waiting until A ends. `Some(outcome)` is B's result.
#[track_caller]
fn run_pair(db: &TestDb, a: &mut Client, holder: &str, waiter: &'static str, waits: bool) {
    a.batch_execute(&format!("BEGIN; {holder}")).expect("holder");
    let w = spawn(db.connect(), waiter);
    if waits {
        w.assert_waiting(db);
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
        w.outcome().unwrap_or_else(|e| panic!("`{waiter}` after `{holder}` ended: {e}"));
    } else {
        w.outcome().unwrap_or_else(|e| panic!("`{waiter}` against `{holder}`: {e}"));
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
    w.join();
}

/// A statement against a partition the WHERE clause rules out: no wait on PostgreSQL; pgmem
/// still waits (it does not prune at plan time).
#[track_caller]
fn run_pair_pruned(holder: &str, waiter: &'static str) {
    let (db, mut a) = setup();
    partitioned(&mut a);
    run_pair(&db, &mut a, holder, waiter, !db.is_real_postgres());
}

#[track_caller]
fn run_pair_waits(setup_sql: fn(&mut Client), holder: &str, waiter: &'static str) {
    let (db, mut a) = setup();
    setup_sql(&mut a);
    run_pair(&db, &mut a, holder, waiter, true);
}

#[track_caller]
fn run_pair_free(setup_sql: fn(&mut Client), holder: &str, waiter: &'static str) {
    let (db, mut a) = setup();
    setup_sql(&mut a);
    run_pair(&db, &mut a, holder, waiter, false);
}

#[test]
fn truncating_one_partition_does_not_hold_up_reads_of_another() {
    run_pair_pruned("TRUNCATE t1", "SELECT v FROM t WHERE k = 2");
}

#[test]
fn truncating_one_partition_does_not_hold_up_updates_of_another() {
    run_pair_pruned("TRUNCATE t1", "UPDATE t SET v = 5 WHERE k = 2 RETURNING v");
}

#[test]
fn a_read_of_one_partition_does_not_hold_up_truncating_another() {
    run_pair_pruned("SELECT v FROM t WHERE k = 2", "TRUNCATE t1");
}

#[test]
fn an_update_of_one_partition_does_not_hold_up_truncating_another() {
    run_pair_pruned("UPDATE t SET v = 5 WHERE k = 2", "TRUNCATE t1");
}

#[test]
fn truncating_a_partition_waits_for_queries_that_can_read_it() {
    for reader in ["SELECT v FROM t WHERE k = 1", "SELECT v FROM t", "UPDATE t SET v = 5 WHERE k = 1", "UPDATE t SET v = 5"] {
        run_pair_waits(partitioned, reader, "TRUNCATE t1");
    }
}

#[test]
fn queries_that_can_read_a_truncated_partition_wait_for_it() {
    for query in
        ["SELECT v FROM t WHERE k = 1", "SELECT v FROM t", "UPDATE t SET v = 5 WHERE k = 1 RETURNING v", "UPDATE t SET v = 5 RETURNING v"]
    {
        run_pair_waits(partitioned, "TRUNCATE t1", query);
    }
}

#[test]
fn set_statistics_does_not_wait_for_a_reader_or_hold_one_up() {
    run_pair_free(plain, "SELECT * FROM t", "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100");
    run_pair_free(plain, "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100", "SELECT * FROM t");
    run_pair_free(plain, "SELECT * FROM t FOR SHARE", "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100");
}

/// SHARE UPDATE EXCLUSIVE does not conflict with ROW EXCLUSIVE either: writers go on.
#[test]
fn set_statistics_does_not_wait_for_a_writer_or_hold_one_up() {
    run_pair_free(plain, "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100", "INSERT INTO t VALUES (3, 30) RETURNING id");
    run_pair_free(plain, "INSERT INTO t VALUES (3, 30)", "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100");
}

/// SHARE UPDATE EXCLUSIVE still conflicts with itself, SHARE and the stronger locks.
#[test]
fn set_statistics_still_waits_where_postgres_waits() {
    run_pair_waits(plain, "CREATE INDEX ON t (v)", "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100");
    run_pair_waits(plain, "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100", "CREATE INDEX ON t (v)");
    run_pair_waits(plain, "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100", "ALTER TABLE t ALTER COLUMN v SET STATISTICS 50");
    run_pair_waits(plain, "ALTER TABLE t ALTER COLUMN v SET STATISTICS 100", "ALTER TABLE t ADD COLUMN z int");
}

/// The other ALTER TABLE subcommands PostgreSQL runs at SHARE UPDATE EXCLUSIVE.
#[test]
fn storage_parameters_and_cluster_on_do_not_wait_for_a_reader() {
    for stmt in [
        "ALTER TABLE t SET (fillfactor = 70)",
        "ALTER TABLE t RESET (fillfactor)",
        "ALTER TABLE t SET (autovacuum_enabled = false)",
        "ALTER TABLE t SET (fillfactor = 70, parallel_workers = 2)",
        "ALTER TABLE t CLUSTER ON t_pkey",
        "ALTER TABLE t SET WITHOUT CLUSTER",
    ] {
        run_pair_free(plain, "SELECT * FROM t", stmt);
    }
}

/// Subcommands PostgreSQL runs at ACCESS EXCLUSIVE still wait for a reader.
#[test]
fn stronger_alter_table_subcommands_still_wait_for_a_reader() {
    for stmt in [
        "ALTER TABLE t SET (user_catalog_table = true)",
        "ALTER TABLE t ALTER COLUMN v SET STORAGE plain",
        "ALTER TABLE t ALTER COLUMN v SET DEFAULT 1",
        "ALTER TABLE t ALTER COLUMN v SET NOT NULL",
        "ALTER TABLE t ADD CONSTRAINT c CHECK (v > 0)",
    ] {
        run_pair_waits(plain, "SELECT * FROM t", stmt);
    }
}

#[test]
fn set_statistics_changes_nothing_a_reader_sees() {
    let (db, mut a) = setup();
    plain(&mut a);
    a.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    let mut b = db.connect();
    b.batch_execute("ALTER TABLE t ALTER COLUMN v SET STATISTICS 100").expect("no wait");
    assert_eq!(ints(&mut a, "SELECT id FROM t ORDER BY id"), [1, 2]);
    a.batch_execute("COMMIT").expect("COMMIT");
}

#[test]
fn altering_view_options_waits_for_a_reader_of_the_view() {
    run_pair_waits(
        |c| c.batch_execute("CREATE TABLE t (id int); CREATE VIEW v AS SELECT id FROM t").expect("setup"),
        "SELECT * FROM v",
        "ALTER VIEW v SET (security_barrier = true)",
    );
}
