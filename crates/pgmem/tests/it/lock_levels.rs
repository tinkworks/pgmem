//! Statements that must not wait where PostgreSQL does not (#208), and the pins that the waits
//! which are right still happen. Every case is two sessions, run on pgmem and (with
//! `PGMEM_TEST_DSN`) on PostgreSQL: a statement that must not wait has to return while the
//! other session's transaction is still open, a statement that must wait is seen waiting in
//! `pg_locks` before the holder ends.
//!
//! Partitions: PostgreSQL locks a partitioned table and only the partitions its planner keeps
//! after pruning, so a statement on one partition does not wait for DDL on another. pgmem
//! prunes the locks the same way when the WHERE clause compares the partition key with
//! constants (`=`, `IN`); other predicates lock every partition (DESIGN.md), a known
//! difference those cases below do not cover.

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

/// `t` as above with a default partition `td`.
fn with_default(c: &mut Client) {
    partitioned(c);
    c.batch_execute("CREATE TABLE td PARTITION OF t DEFAULT").expect("setup");
}

/// Range partitions by date.
fn ranged(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE r (d date, v int) PARTITION BY RANGE (d); \
         CREATE TABLE r1 PARTITION OF r FOR VALUES FROM ('2024-01-01') TO ('2024-02-01'); \
         CREATE TABLE r2 PARTITION OF r FOR VALUES FROM ('2024-02-01') TO ('2024-03-01'); \
         INSERT INTO r VALUES ('2024-01-15', 1), ('2024-02-15', 2)",
    )
    .expect("setup");
}

/// Two levels: `m` by `a`, its partition `m1` by `b`.
fn nested(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE m (a int, b int, v int) PARTITION BY LIST (a); \
         CREATE TABLE m1 PARTITION OF m FOR VALUES IN (1) PARTITION BY LIST (b); \
         CREATE TABLE m11 PARTITION OF m1 FOR VALUES IN (1); CREATE TABLE m12 PARTITION OF m1 FOR VALUES IN (2); \
         CREATE TABLE m2 PARTITION OF m FOR VALUES IN (2); \
         INSERT INTO m VALUES (1, 1, 1), (1, 2, 2), (2, 1, 3)",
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

/// A statement against a partition the WHERE clause rules out does not wait.
#[track_caller]
fn run_pair_pruned(holder: &str, waiter: &'static str) {
    run_pair_free(partitioned, holder, waiter);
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

/// Whatever shape the comparison with the key takes, a partition it rules out is not locked.
#[test]
fn pruning_works_for_in_lists_aliases_other_conjuncts_and_deletes() {
    for query in [
        "SELECT v FROM t WHERE k IN (2)",
        "SELECT v FROM t WHERE 2 = k",
        "SELECT v FROM t AS x WHERE x.k = 2 AND v > 0",
        "SELECT v FROM t WHERE k = '2'",
        "SELECT v FROM t WHERE k = 2 AND k = 1",
        "DELETE FROM t WHERE k = 2 RETURNING v",
        "UPDATE t SET v = 7 WHERE k = 2 AND v = 20 RETURNING v",
        "SELECT v FROM t WHERE k = 3",
    ] {
        run_pair_pruned("TRUNCATE t1", query);
    }
}

/// A comparison that can match the partition keeps its lock.
#[test]
fn a_partition_the_where_clause_can_reach_is_still_locked() {
    for query in [
        "SELECT v FROM t WHERE k = 1 OR k = 2",
        "SELECT v FROM t WHERE k IN (1, 2)",
        "SELECT v FROM t WHERE k = 2 OR v = 10",
        "SELECT v FROM t WHERE v = 20",
        "SELECT v FROM t WHERE k > 0",
        "SELECT v FROM t WHERE k + 0 = 2",
        "DELETE FROM t WHERE k = 1 RETURNING v",
        "SELECT x.v FROM t x, t y WHERE x.k = 2 AND y.k = y.k",
    ] {
        run_pair_waits(partitioned, "TRUNCATE t1", query);
    }
}

/// An UPDATE of the key moves rows to the partition of the new value, which it locks then.
#[test]
fn updating_the_key_waits_for_the_partition_the_row_moves_to() {
    run_pair_waits(partitioned, "TRUNCATE t1", "UPDATE t SET k = 1 WHERE k = 2 RETURNING v");
}

/// The default partition holds whatever no other partition takes: a key value another
/// partition takes does not reach it, one it does not take does.
#[test]
fn the_default_partition_is_locked_only_for_keys_it_can_hold() {
    run_pair_free(with_default, "TRUNCATE td", "SELECT v FROM t WHERE k = 2");
    run_pair_free(with_default, "SELECT v FROM t WHERE k = 2", "TRUNCATE td");
    run_pair_waits(with_default, "TRUNCATE td", "SELECT v FROM t WHERE k = 3");
    run_pair_waits(with_default, "SELECT v FROM t WHERE k = 3", "TRUNCATE td");
    run_pair_waits(with_default, "TRUNCATE td", "SELECT v FROM t WHERE k IN (2, 3)");
}

#[test]
fn range_partitions_are_pruned_by_equality_on_the_key() {
    run_pair_free(ranged, "TRUNCATE r1", "SELECT v FROM r WHERE d = '2024-02-15'");
    run_pair_free(ranged, "SELECT v FROM r WHERE d = '2024-02-15'", "TRUNCATE r1");
    run_pair_waits(ranged, "TRUNCATE r1", "SELECT v FROM r WHERE d = '2024-01-15'");
    run_pair_waits(ranged, "TRUNCATE r1", "SELECT v FROM r");
}

#[test]
fn sub_partitions_are_pruned_level_by_level() {
    run_pair_free(nested, "TRUNCATE m11", "SELECT v FROM m WHERE a = 1 AND b = 2");
    run_pair_free(nested, "TRUNCATE m11", "SELECT v FROM m WHERE a = 2");
    run_pair_free(nested, "TRUNCATE m2", "SELECT v FROM m WHERE a = 1");
    run_pair_waits(nested, "TRUNCATE m11", "SELECT v FROM m WHERE a = 1");
    run_pair_waits(nested, "TRUNCATE m11", "SELECT v FROM m WHERE b = 1");
    run_pair_waits(nested, "TRUNCATE m11", "SELECT v FROM m WHERE a = 1 AND b = 1");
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
