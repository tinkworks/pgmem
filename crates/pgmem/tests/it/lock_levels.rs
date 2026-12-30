//! Statements that must not wait where PostgreSQL does not (#208), and the pins that the waits
//! which are right still happen. Every case is two sessions, run on pgmem and (with
//! `PGMEM_TEST_DSN`) on PostgreSQL: a statement that must not wait has to return while the
//! other session's transaction is still open, a statement that must wait is seen waiting in
//! `pg_locks` before the holder ends.
//!
//! Partitions: PostgreSQL locks a partitioned table and only the partitions its planner keeps
//! after pruning, so a statement on one partition does not wait for DDL on another. pgmem
//! prunes the locks the same way when the WHERE clause compares the partition key with
//! constants or bound parameters (`=`, `IN`); other predicates lock every partition
//! (DESIGN.md), a known difference those cases below do not cover.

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

// Partition keys sent as bound parameters (#414). Drivers send `WHERE k = $1` over the
// extended protocol; PostgreSQL plans a custom plan with the bound values (each execution of
// an unnamed statement, and the first five of a named one) and prunes with them before it
// locks partitions. A forced generic plan prunes only at run time, after it has locked every
// partition (`AcquireExecutorLocks`), and so does a value that is known only while the query
// runs: a subquery or a volatile function.

/// Values bound to `$1`, `$2`, ... of one statement.
type Params = Vec<Box<dyn postgres::types::ToSql + Sync + Send>>;

fn refs(params: &Params) -> Vec<&(dyn postgres::types::ToSql + Sync)> {
    params.iter().map(|p| &**p as &(dyn postgres::types::ToSql + Sync)).collect()
}

fn int_params(values: &[i32]) -> Params {
    values.iter().map(|v| Box::new(*v) as Box<dyn postgres::types::ToSql + Sync + Send>).collect()
}

fn one<T: postgres::types::ToSql + Sync + Send + 'static>(v: T) -> Params {
    vec![Box::new(v)]
}

fn date(s: &str) -> jiff::civil::Date {
    s.parse().expect("date")
}

/// Text keys: `s1` holds 'a', `s2` holds 'b'.
fn text_keyed(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE s (k text, v int) PARTITION BY LIST (k); \
         CREATE TABLE s1 PARTITION OF s FOR VALUES IN ('a'); CREATE TABLE s2 PARTITION OF s FOR VALUES IN ('b'); \
         INSERT INTO s VALUES ('a', 1), ('b', 2)",
    )
    .expect("setup");
}

/// Session A runs `holder` in an open transaction; session B, after `prelude`, runs `waiter`
/// with `params` over the extended protocol.
#[track_caller]
fn bound_waiter(setup_sql: fn(&mut Client), prelude: &str, holder: &str, waiter: &'static str, params: Params, waits: bool) {
    let (db, mut a) = setup();
    setup_sql(&mut a);
    a.batch_execute(&format!("BEGIN; {holder}")).expect("holder");
    let mut b = db.connect();
    b.batch_execute(prelude).expect("prelude");
    let w = crate::row_lock_waits::spawn_with(b, waiter, move |c, sql| {
        c.query(sql, &refs(&params)).map(|rows| rows.iter().map(|r| r.get(0)).collect())
    });
    finish(&db, &mut a, &w, waits, &format!("`{waiter}` against `{holder}`"));
    w.join();
}

/// B must return at once, or be seen waiting until A rolls back.
#[track_caller]
fn finish(db: &TestDb, a: &mut Client, w: &crate::row_lock_waits::Waiter, waits: bool, what: &str) {
    if waits {
        w.assert_waiting(db);
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
        w.outcome().unwrap_or_else(|e| panic!("{what}, after A ended: {e}"));
    } else {
        w.outcome().unwrap_or_else(|e| panic!("{what}: {e}"));
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
}

/// Session A runs `holder` with `params` over the extended protocol in an open transaction;
/// session B then runs `waiter`.
#[track_caller]
fn bound_holder(setup_sql: fn(&mut Client), holder: &str, params: &Params, waiter: &'static str, waits: bool) {
    let (db, mut a) = setup();
    setup_sql(&mut a);
    a.batch_execute("BEGIN").expect("BEGIN");
    a.query(holder, &refs(params)).unwrap_or_else(|e| panic!("`{holder}`: {e}"));
    let w = spawn(db.connect(), waiter);
    finish(&db, &mut a, &w, waits, &format!("`{waiter}` against `{holder}`"));
    w.join();
}

#[test]
fn a_bound_key_does_not_wait_for_truncating_another_partition() {
    for (query, params) in [
        ("SELECT v FROM t WHERE k = $1", int_params(&[2])),
        ("SELECT v FROM t WHERE $1 = k", int_params(&[2])),
        ("SELECT v FROM t WHERE k = $1::int", int_params(&[2])),
        ("SELECT v FROM t WHERE k = $1::bigint", one(2_i64)),
        ("SELECT v FROM t WHERE k IN ($1, $2)", int_params(&[2, 3])),
        ("SELECT x.v FROM t AS x WHERE x.k = $1 AND v > $2", int_params(&[2, 0])),
        ("SELECT v FROM t WHERE k = $1 FOR UPDATE", int_params(&[2])),
        ("UPDATE t SET v = $2 WHERE k = $1 RETURNING v", int_params(&[2, 5])),
        ("DELETE FROM t WHERE k = $1 RETURNING v", int_params(&[2])),
    ] {
        bound_waiter(partitioned, "", "TRUNCATE t1", query, params, false);
    }
}

#[test]
fn a_bound_key_does_not_hold_up_truncating_another_partition() {
    for query in ["SELECT v FROM t WHERE k = $1", "UPDATE t SET v = 5 WHERE k = $1", "DELETE FROM t WHERE k = $1"] {
        bound_holder(partitioned, query, &int_params(&[2]), "TRUNCATE t1", false);
    }
}

/// A bound value the locked partition can hold, and a value known only while the query runs
/// (a subquery, a volatile function), still wait as on PostgreSQL.
#[test]
fn a_bound_key_that_can_reach_the_locked_partition_still_waits() {
    for (query, params) in [
        ("SELECT v FROM t WHERE k = $1", int_params(&[1])),
        ("SELECT v FROM t WHERE k IN ($1, $2)", int_params(&[2, 1])),
        ("SELECT v FROM t WHERE k = $1 OR k = $2", int_params(&[2, 1])),
        ("SELECT v FROM t WHERE k = (SELECT $1::int)", int_params(&[2])),
        ("SELECT v FROM t WHERE k = $1 + (random() * 0)::int", int_params(&[2])),
        ("UPDATE t SET v = 5 WHERE k = $1 RETURNING v", int_params(&[1])),
        ("UPDATE t SET k = $2 WHERE k = $1 RETURNING v", int_params(&[2, 1])),
        ("DELETE FROM t WHERE k = $1 RETURNING v", int_params(&[1])),
    ] {
        bound_waiter(partitioned, "", "TRUNCATE t1", query, params, true);
    }
    bound_holder(partitioned, "SELECT v FROM t WHERE k = $1", &int_params(&[1]), "TRUNCATE t1", true);
}

#[test]
fn bound_text_and_date_keys_prune_list_and_range_partitions() {
    bound_waiter(text_keyed, "", "TRUNCATE s1", "SELECT v FROM s WHERE k = $1", one("b"), false);
    bound_waiter(text_keyed, "", "TRUNCATE s1", "UPDATE s SET v = 3 WHERE k = $1 RETURNING v", one("b"), false);
    bound_holder(text_keyed, "SELECT v FROM s WHERE k = $1", &one("b"), "TRUNCATE s1", false);
    bound_waiter(text_keyed, "", "TRUNCATE s1", "SELECT v FROM s WHERE k = $1", one("a"), true);
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d = $1", one(date("2024-02-15")), false);
    bound_waiter(ranged, "", "TRUNCATE r1", "DELETE FROM r WHERE d = $1 RETURNING v", one(date("2024-02-15")), false);
    bound_holder(ranged, "SELECT v FROM r WHERE d = $1", &one(date("2024-02-15")), "TRUNCATE r1", false);
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d = $1", one(date("2024-01-15")), true);
}

#[test]
fn bound_keys_prune_the_default_partition_and_sub_partitions() {
    bound_waiter(with_default, "", "TRUNCATE td", "SELECT v FROM t WHERE k = $1", int_params(&[2]), false);
    bound_holder(with_default, "SELECT v FROM t WHERE k = $1", &int_params(&[2]), "TRUNCATE td", false);
    bound_waiter(with_default, "", "TRUNCATE td", "SELECT v FROM t WHERE k = $1", int_params(&[3]), true);
    bound_waiter(nested, "", "TRUNCATE m11", "SELECT v FROM m WHERE a = $1 AND b = $2", int_params(&[1, 2]), false);
    bound_waiter(nested, "", "TRUNCATE m11", "UPDATE m SET v = 0 WHERE a = $1 AND b = $2 RETURNING v", int_params(&[1, 2]), false);
    bound_waiter(nested, "", "TRUNCATE m2", "SELECT v FROM m WHERE a = $1", int_params(&[1]), false);
    bound_waiter(nested, "", "TRUNCATE m11", "SELECT v FROM m WHERE a = $1", int_params(&[1]), true);
    bound_waiter(nested, "", "TRUNCATE m11", "SELECT v FROM m WHERE a = $1 AND b = $2", int_params(&[1, 1]), true);
}

/// PREPARE / EXECUTE plans a custom plan with EXECUTE's arguments, so it prunes with them
/// too; a custom plan forced with `plan_cache_mode` does the same over the protocol.
#[test]
fn prepared_statements_prune_with_their_arguments() {
    for (prepare, execute) in [
        ("PREPARE p(int) AS SELECT v FROM t WHERE k = $1", "EXECUTE p(2)"),
        ("PREPARE p(int) AS UPDATE t SET v = 5 WHERE k = $1 RETURNING v", "EXECUTE p(2)"),
        ("PREPARE p(int) AS DELETE FROM t WHERE k = $1 RETURNING v", "EXECUTE p(2)"),
    ] {
        let (db, mut a) = setup();
        partitioned(&mut a);
        let mut b = db.connect();
        b.batch_execute(prepare).expect("PREPARE");
        a.batch_execute("BEGIN; TRUNCATE t1").expect("holder");
        let w = crate::row_lock_waits::spawn_simple(b, execute);
        w.outcome().unwrap_or_else(|e| panic!("`{prepare}; {execute}`: {e}"));
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
        let mut b = w.join();
        b.batch_execute("DEALLOCATE p; PREPARE p(int) AS SELECT v FROM t WHERE k = $1").expect("PREPARE");
        a.batch_execute("BEGIN; TRUNCATE t1").expect("holder");
        let w = crate::row_lock_waits::spawn_simple(b, "EXECUTE p(1)");
        w.assert_waiting(&db);
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
        w.outcome().expect("EXECUTE p(1)");
        w.join();
    }
    bound_waiter(
        partitioned,
        "SET plan_cache_mode = force_custom_plan",
        "TRUNCATE t1",
        "SELECT v FROM t WHERE k = $1",
        int_params(&[2]),
        false,
    );
}

/// A generic plan locks every partition it may scan when it starts (PostgreSQL 18
/// `AcquireExecutorLocks`), so with `plan_cache_mode = force_generic_plan` a bound key waits.
#[test]
fn a_forced_generic_plan_locks_every_partition() {
    let generic = "SET plan_cache_mode = force_generic_plan";
    bound_waiter(partitioned, generic, "TRUNCATE t1", "SELECT v FROM t WHERE k = $1", int_params(&[2]), true);
    bound_waiter(partitioned, generic, "TRUNCATE t1", "UPDATE t SET v = 5 WHERE k = $1 RETURNING v", int_params(&[2]), true);
}

/// Two sessions that each truncate one partition and then read the other's by a bound key
/// deadlock: one of them fails with 40P01.
#[test]
fn a_deadlock_through_bound_keys_is_detected() {
    let (db, mut c) = setup();
    partitioned(&mut c);
    let start = std::sync::Arc::new(std::sync::Barrier::new(2));
    let run = |own: &'static str, other: i32| {
        let mut c = db.connect();
        let start = std::sync::Arc::clone(&start);
        std::thread::spawn(move || {
            c.batch_execute(&format!("SET deadlock_timeout = '50ms'; BEGIN; TRUNCATE {own}")).expect("first lock");
            start.wait();
            let r = c.query("SELECT v FROM t WHERE k = $1", &[&other]).map(|_| ()).map_err(|e| crate::support::sqlstate(&e));
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
            r
        })
    };
    let (a, b) = (run("t1", 2), run("t2", 1));
    let outcomes = [a.join().expect("A"), b.join().expect("B")];
    let failed: Vec<_> = outcomes.iter().filter_map(|o| o.as_ref().err()).collect();
    assert_eq!(failed, ["40P01"], "{outcomes:?}");
}

/// Integer ranges with a default partition: `n1` holds 0 to 9, `n2` 10 to 19, `nd` the rest.
fn int_ranges(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE n (k int, v int) PARTITION BY RANGE (k); \
         CREATE TABLE n1 PARTITION OF n FOR VALUES FROM (0) TO (10); CREATE TABLE n2 PARTITION OF n FOR VALUES FROM (10) TO (20); \
         CREATE TABLE nd PARTITION OF n DEFAULT; INSERT INTO n VALUES (5, 1), (15, 2), (25, 3)",
    )
    .expect("setup");
}

fn int_array(values: &[Option<i32>]) -> Params {
    one(values.to_vec())
}

/// `k = ANY($1)` with an array, as sqlx sends a list: PostgreSQL's custom plan prunes with its
/// elements (`match_clause_to_partition_key`); NULL elements match nothing, a NULL array
/// reaches no partition.
#[test]
fn a_bound_array_prunes_like_an_in_list() {
    for (query, params) in [
        ("SELECT v FROM t WHERE k = ANY($1)", int_array(&[Some(2)])),
        ("SELECT v FROM t WHERE k = ANY($1)", int_array(&[Some(2), Some(3)])),
        ("SELECT v FROM t WHERE k = ANY($1)", int_array(&[None, Some(2)])),
        ("SELECT v FROM t WHERE k = ANY($1::int[])", int_array(&[Some(2)])),
        ("SELECT v FROM t WHERE k = ANY($1)", one(None::<Vec<i32>>)),
        ("UPDATE t SET v = 0 WHERE k = ANY($1) RETURNING v", int_array(&[Some(2)])),
        ("DELETE FROM t WHERE k = ANY($1) RETURNING v", int_array(&[Some(2)])),
    ] {
        bound_waiter(partitioned, "", "TRUNCATE t1", query, params, false);
    }
    bound_holder(partitioned, "SELECT v FROM t WHERE k = ANY($1)", &int_array(&[Some(2)]), "TRUNCATE t1", false);
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = ANY($1)", int_array(&[Some(2), Some(1)]), true);
}

/// `OR` of comparisons with the key is the union of what each arm reaches; an arm that is
/// NULL reaches nothing, an arm that does not compare the key reaches everything.
#[test]
fn an_or_of_bound_keys_prunes_to_the_union() {
    for (query, params) in [
        ("SELECT v FROM t WHERE k = $1 OR k = $2", int_params(&[2, 3])),
        ("SELECT v FROM t WHERE (k = $1 AND v > 0) OR k IN ($2, $3)", int_params(&[2, 2, 3])),
        ("DELETE FROM t WHERE k = $1 OR k = $2 RETURNING v", int_params(&[2, 3])),
    ] {
        bound_waiter(partitioned, "", "TRUNCATE t1", query, params, false);
    }
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = $1 OR v = $2", int_params(&[2, 20]), true);
}

/// Ranges of bound values prune range partitions by their bounds, and list partitions by their
/// values; the default partition is reached by a range that leaves the other partitions, and
/// always by a range on list partitions (`get_matching_list_bounds`).
#[test]
fn bound_ranges_prune_range_and_list_partitions() {
    let d = |a: &str, b: &str| -> Params { vec![Box::new(date(a)), Box::new(date(b))] };
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d BETWEEN $1 AND $2", d("2024-02-01", "2024-02-20"), false);
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d BETWEEN SYMMETRIC $2 AND $1", d("2024-02-01", "2024-02-20"), false);
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d > $1", one(date("2024-02-01")), false);
    bound_waiter(ranged, "", "TRUNCATE r1", "UPDATE r SET v = 0 WHERE d >= $1 RETURNING v", one(date("2024-02-01")), false);
    bound_waiter(ranged, "", "TRUNCATE r2", "SELECT v FROM r WHERE d < $1", one(date("2024-02-01")), false);
    bound_waiter(ranged, "", "TRUNCATE r2", "DELETE FROM r WHERE d <= $1 RETURNING v", one(date("2024-01-31")), false);
    bound_holder(ranged, "SELECT v FROM r WHERE d < $1", &one(date("2024-02-01")), "TRUNCATE r2", false);
    bound_waiter(ranged, "", "TRUNCATE r1", "SELECT v FROM r WHERE d < $1", one(date("2024-02-01")), true);
    bound_waiter(ranged, "", "TRUNCATE r2", "SELECT v FROM r WHERE d <= $1", one(date("2024-02-01")), true);
    bound_waiter(int_ranges, "", "TRUNCATE nd", "SELECT v FROM n WHERE k >= $1 AND k < $2", int_params(&[10, 20]), false);
    bound_waiter(int_ranges, "", "TRUNCATE n1", "SELECT v FROM n WHERE k > $1", int_params(&[15]), false);
    bound_waiter(int_ranges, "", "TRUNCATE nd", "SELECT v FROM n WHERE k > $1", int_params(&[15]), true);
    bound_waiter(int_ranges, "", "TRUNCATE nd", "SELECT v FROM n WHERE k = $1", int_params(&[25]), true);
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k > $1", int_params(&[1]), false);
    bound_waiter(with_default, "", "TRUNCATE td", "SELECT v FROM t WHERE k > $1", int_params(&[1]), true);
    bound_waiter(nested, "", "TRUNCATE m11", "SELECT v FROM m WHERE a = $1 AND b >= $2", int_params(&[1, 2]), false);
}

/// A NULL bound to a strict comparison makes it NULL, which PostgreSQL's custom plan folds to a
/// constant and prunes every partition with (`gen_partprune_steps_internal`).
#[test]
fn a_null_bound_key_reaches_no_partition() {
    let null = || one(None::<i32>);
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = $1", null(), false);
    bound_waiter(partitioned, "", "TRUNCATE t2", "SELECT v FROM t WHERE k < $1", null(), false);
    bound_waiter(partitioned, "", "TRUNCATE t1", "DELETE FROM t WHERE k = $1 RETURNING v", null(), false);
    let mixed: Params = vec![Box::new(None::<i32>), Box::new(2)];
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k IN ($1, $2)", mixed, false);
    // A NULL element makes `= ALL` false or NULL for every row: no partition (CONTRADICT).
    let mixed: Params = vec![Box::new(vec![Some(2), None::<i32>])];
    bound_waiter(partitioned, "", "TRUNCATE t2", "SELECT v FROM t WHERE k = ALL ($1)", mixed, false);
    run_pair_free(partitioned, "TRUNCATE t2", "SELECT v FROM t WHERE k = ALL (ARRAY[2, NULL])");
}

/// A custom plan folds immutable arithmetic on bound values into a constant before it prunes.
#[test]
fn arithmetic_on_a_bound_key_is_folded_before_pruning() {
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = $1 + 0", int_params(&[2]), false);
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = $1 * 2 - $2", int_params(&[2, 2]), false);
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k = $1 - 1", int_params(&[2]), true);
}

/// Pruning leaves out only partitions without a matching row: the rows read and written are
/// those of the whole table.
#[test]
fn pruning_with_bound_values_keeps_every_matching_row() {
    let rows = |c: &mut Client, sql: &str, params: Params| -> Vec<i32> {
        let mut out: Vec<i32> = c.query(sql, &refs(&params)).expect(sql).iter().map(|r| r.get(0)).collect();
        out.sort_unstable();
        out
    };
    let (_db, mut c) = setup();
    partitioned(&mut c);
    int_ranges(&mut c);
    assert_eq!(rows(&mut c, "SELECT v FROM t WHERE k = ANY($1)", int_array(&[Some(1), Some(2)])), [10, 20]);
    assert_eq!(rows(&mut c, "SELECT v FROM t WHERE k = $1", one(None::<i32>)), Vec::<i32>::new());
    assert_eq!(rows(&mut c, "SELECT v FROM n WHERE k >= $1 AND k < $2", int_params(&[10, 20])), [2]);
    assert_eq!(rows(&mut c, "SELECT v FROM n WHERE k > $1", int_params(&[9])), [2, 3]);
    assert_eq!(rows(&mut c, "UPDATE n SET v = v + 10 WHERE k BETWEEN $1 AND $2 RETURNING v", int_params(&[5, 15])), [11, 12]);
    assert_eq!(rows(&mut c, "DELETE FROM n WHERE k < $1 + 0 OR k = $2 RETURNING v", int_params(&[10, 25])), [3, 11]);
    assert_eq!(rows(&mut c, "DELETE FROM t WHERE k = $1 OR k = $2 RETURNING v", int_params(&[2, 3])), [20]);
    assert_eq!(rows(&mut c, "SELECT v FROM n", Vec::new()), [12]);
    assert_eq!(rows(&mut c, "SELECT v FROM t", Vec::new()), [10]);
}

/// Constants prune the same way as bound values: ranges, `OR`, `BETWEEN`, `ANY` of an array and
/// casts within the key's operator family (`gen_partprune_steps`), and still wait where they
/// can reach the locked partition.
#[test]
fn constant_ranges_ors_and_arrays_prune_too() {
    for query in [
        "SELECT v FROM t WHERE k > 1",
        "SELECT v FROM t WHERE k >= 2 AND k < 5",
        "SELECT v FROM t WHERE k = 2 OR k = 3",
        "SELECT v FROM t WHERE k BETWEEN 2 AND 3",
        "SELECT v FROM t WHERE k = ANY(ARRAY[2, 3])",
        "SELECT v FROM t WHERE k = ANY('{2,3}')",
        "SELECT v FROM t WHERE k = ANY('{2,3}'::int[])",
        "SELECT v FROM t WHERE k = 2::bigint",
        "DELETE FROM t WHERE k = 2 OR k = 3 RETURNING v",
        "UPDATE t SET v = 0 WHERE k > 1 RETURNING v",
    ] {
        run_pair_pruned("TRUNCATE t1", query);
    }
    run_pair_free(ranged, "TRUNCATE r1", "SELECT v FROM r WHERE d >= '2024-02-01'");
    run_pair_free(ranged, "TRUNCATE r1", "SELECT v FROM r WHERE d BETWEEN '2024-02-01' AND '2024-02-20'");
    run_pair_free(ranged, "SELECT v FROM r WHERE d < '2024-02-01'", "TRUNCATE r2");
    run_pair_free(int_ranges, "TRUNCATE nd", "SELECT v FROM n WHERE k >= 10 AND k < 20");
    run_pair_waits(int_ranges, "TRUNCATE nd", "SELECT v FROM n WHERE k > 15");
    run_pair_waits(with_default, "TRUNCATE td", "SELECT v FROM t WHERE k > 1");
    run_pair_waits(partitioned, "TRUNCATE t1", "SELECT v FROM t WHERE k = ANY(ARRAY[2, 1])");
    run_pair_waits(partitioned, "TRUNCATE t1", "SELECT v FROM t WHERE k <= 1 OR k = 2");
}

/// Range partitions open at an end: `mm1` from MINVALUE to 10, `mm2` from 10 to MAXVALUE.
fn open_ranges(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE mm (k int, v int) PARTITION BY RANGE (k); \
         CREATE TABLE mm1 PARTITION OF mm FOR VALUES FROM (MINVALUE) TO (10); \
         CREATE TABLE mm2 PARTITION OF mm FOR VALUES FROM (10) TO (MAXVALUE); \
         INSERT INTO mm VALUES (5, 5), (15, 15), (-100, 1); \
         CREATE TABLE mc (a int, b int, v int) PARTITION BY RANGE (a, b); \
         CREATE TABLE mc1 PARTITION OF mc FOR VALUES FROM (MINVALUE, MINVALUE) TO (10, MAXVALUE); \
         CREATE TABLE mc2 PARTITION OF mc FOR VALUES FROM (10, MAXVALUE) TO (MAXVALUE, MAXVALUE); \
         INSERT INTO mc VALUES (5, 5, 1), (20, 0, 2)",
    )
    .expect("setup");
}

/// A partition bounded by MINVALUE or MAXVALUE holds the keys up to or from its finite bound.
#[test]
fn partitions_bounded_by_minvalue_and_maxvalue_are_reached() {
    for (holder, query) in [
        ("TRUNCATE mm1", "SELECT v FROM mm WHERE k = 5"),
        ("TRUNCATE mm1", "SELECT v FROM mm WHERE k < 0"),
        ("TRUNCATE mm1", "DELETE FROM mm WHERE k = 5 RETURNING v"),
        ("TRUNCATE mm2", "SELECT v FROM mm WHERE k = 1000"),
        ("TRUNCATE mm2", "UPDATE mm SET v = 0 WHERE k > 10 RETURNING v"),
        ("TRUNCATE mc1", "SELECT v FROM mc WHERE a = 5 AND b = 5"),
        ("TRUNCATE mc2", "SELECT v FROM mc WHERE a = 20 AND b = 0"),
    ] {
        run_pair_waits(open_ranges, holder, query);
    }
    run_pair_waits(open_ranges, "SELECT v FROM mm WHERE k = 5", "TRUNCATE mm1");
    bound_waiter(open_ranges, "", "TRUNCATE mm1", "SELECT v FROM mm WHERE k = $1", int_params(&[5]), true);
    run_pair_free(open_ranges, "TRUNCATE mm1", "SELECT v FROM mm WHERE k >= 10");
    run_pair_free(open_ranges, "TRUNCATE mm2", "SELECT v FROM mm WHERE k < 10");
    run_pair_free(open_ranges, "TRUNCATE mc2", "SELECT v FROM mc WHERE a = 5 AND b = 5");
    let (_db, mut c) = setup();
    open_ranges(&mut c);
    assert_eq!(ints(&mut c, "DELETE FROM mm WHERE k = 5 RETURNING v"), [5]);
    assert_eq!(ints(&mut c, "UPDATE mm SET v = 2 WHERE k < 0 RETURNING v"), [2]);
    assert_eq!(ints(&mut c, "DELETE FROM mm WHERE k > 10 RETURNING v"), [15]);
}

/// A list partition for NULL.
fn with_null(c: &mut Client) {
    partitioned(c);
    c.batch_execute("CREATE TABLE tn PARTITION OF t FOR VALUES IN (NULL); INSERT INTO t VALUES (NULL, 0)").expect("setup");
}

/// `<>` and `NOT IN` prune list partitions (PostgreSQL 18 partprune.c uses the negator of `=`
/// for list partitioning only), `IS NULL` reaches the partition for NULL (the default
/// partition without one, of a range level too), and `NOT` is pushed into its argument as
/// `eval_const_expressions` does.
#[test]
fn not_equal_not_in_is_null_and_not_prune() {
    for query in [
        "SELECT v FROM t WHERE k <> 1",
        "SELECT v FROM t WHERE k NOT IN (1)",
        "SELECT v FROM t WHERE k NOT IN (1, 3)",
        "SELECT v FROM t WHERE k NOT IN (1, NULL)",
        "SELECT v FROM t WHERE NOT (k = 1)",
        "SELECT v FROM t WHERE NOT (k IN (1) OR v < 0)",
        "SELECT v FROM t WHERE k IS NULL",
        "DELETE FROM t WHERE k <> 1 RETURNING v",
    ] {
        run_pair_pruned("TRUNCATE t1", query);
    }
    bound_waiter(partitioned, "", "TRUNCATE t1", "SELECT v FROM t WHERE k <> $1", int_params(&[1]), false);
    run_pair_free(with_null, "TRUNCATE t1", "SELECT v FROM t WHERE k IS NULL");
    run_pair_free(with_null, "TRUNCATE tn", "SELECT v FROM t WHERE k IS NOT NULL");
    run_pair_free(with_null, "TRUNCATE tn", "SELECT v FROM t WHERE k <> 1");
    run_pair_free(int_ranges, "TRUNCATE n1", "SELECT v FROM n WHERE k IS NULL");
    run_pair_waits(with_null, "TRUNCATE tn", "SELECT v FROM t WHERE k IS NULL");
    run_pair_waits(with_default, "TRUNCATE td", "SELECT v FROM t WHERE k <> 1");
    run_pair_waits(int_ranges, "TRUNCATE n1", "SELECT v FROM n WHERE k <> 5");
    run_pair_waits(int_ranges, "TRUNCATE nd", "SELECT v FROM n WHERE k IS NULL");
    run_pair_waits(partitioned, "TRUNCATE t1", "SELECT v FROM t WHERE NOT (k = 2)");
}

fn with_other(c: &mut Client) {
    partitioned(c);
    c.batch_execute("CREATE TABLE u (id int); INSERT INTO u VALUES (10), (20)").expect("setup");
}

/// In a join each table is pruned by the conditions on it alone (its `baserestrictinfo`): the
/// WHERE clause, the ON condition of an inner join, and the ON condition of an outer join for
/// its nullable side. `DELETE ... USING` and `UPDATE ... FROM` prune their target and the
/// tables they read the same way.
#[test]
fn joins_prune_each_table_by_its_own_conditions() {
    for query in [
        "SELECT t.v FROM t JOIN u ON u.id = t.v WHERE t.k = 2",
        "SELECT t.v FROM t, u WHERE u.id = t.v AND t.k = 2",
        "SELECT t.v FROM u JOIN t ON u.id = t.v AND t.k = 2",
        "SELECT t.v FROM t LEFT JOIN u ON u.id = t.v WHERE t.k = 2",
        "SELECT u.id FROM u LEFT JOIN t ON t.v = u.id AND t.k = 2",
        "SELECT u.id FROM u LEFT JOIN t ON t.v = u.id WHERE t.k = 2",
        "DELETE FROM t USING u WHERE t.v = u.id AND t.k = 2 RETURNING t.v",
        "UPDATE t SET v = 20 FROM u WHERE t.v = u.id AND t.k = 2 RETURNING t.v",
        "DELETE FROM u USING t WHERE u.id = t.v AND t.k = 2 RETURNING u.id",
    ] {
        run_pair_free(with_other, "TRUNCATE t1", query);
    }
    bound_waiter(with_other, "", "TRUNCATE t1", "SELECT t.v FROM t JOIN u ON u.id = t.v WHERE t.k = $1", int_params(&[2]), false);
    bound_waiter(with_other, "", "TRUNCATE t1", "DELETE FROM t USING u WHERE t.v = u.id AND t.k = $1", int_params(&[2]), false);
    run_pair_free(with_other, "DELETE FROM t USING u WHERE t.v = u.id AND t.k = 2", "TRUNCATE t1");
    for query in [
        "SELECT t.v FROM t LEFT JOIN u ON u.id = t.v AND t.k = 2",
        "SELECT u.id FROM u LEFT JOIN t ON t.v = u.id WHERE t.k IS NULL",
        "SELECT t.v FROM t JOIN u ON u.id = t.v WHERE t.k = 2 OR u.id = 1",
        "DELETE FROM t USING u WHERE t.v = u.id AND t.k = 1",
    ] {
        run_pair_waits(with_other, "TRUNCATE t1", query);
    }
}

/// In `plan_cache_mode = auto` a prepared statement with parameters gets custom plans for its
/// first five executions; the sixth also plans a generic plan (`choose_custom_plan`, plan
/// cache.c), which opens every partition the parameters could reach. Later executions go back
/// to custom plans when they cost less than the generic one, as they do on tables without
/// statistics.
#[test]
fn the_sixth_execution_of_a_prepared_statement_locks_every_partition() {
    type Run = fn(&mut Client, &postgres::Statement) -> Result<Vec<i32>, postgres::Error>;
    let run = |execute: Run| {
        let (db, mut a) = setup();
        partitioned(&mut a);
        let mut b = db.connect();
        b.batch_execute("PREPARE p(int) AS SELECT v FROM t WHERE k = $1").expect("PREPARE");
        let s = b.prepare("SELECT v FROM t WHERE k = $1").expect("prepare");
        for _ in 0..5 {
            execute(&mut b, &s).expect("one of the first five executions");
        }
        for (nth, waits) in [("sixth", true), ("seventh", false)] {
            a.batch_execute("BEGIN; TRUNCATE t1").expect("holder");
            let s = s.clone();
            let w = crate::row_lock_waits::spawn_with(b, "", move |c, _| execute(c, &s));
            if waits {
                w.assert_waiting(&db);
                a.batch_execute("ROLLBACK").expect("ROLLBACK");
                w.outcome().unwrap_or_else(|e| panic!("{nth} execution: {e}"));
            } else {
                w.outcome().unwrap_or_else(|e| panic!("{nth} execution: {e}"));
                a.batch_execute("ROLLBACK").expect("ROLLBACK");
            }
            b = w.join();
        }
    };
    run(|c, _| c.simple_query("EXECUTE p(2)").map(|_| vec![]));
    run(|c, s| c.query(s, &[&2_i32]).map(|_| vec![]));
}

/// A query of one table with `LIMIT` and no `ORDER BY` costs about one row's fetch in both
/// plans, so the custom plans' planning charge (`cached_plan_cost`) makes the generic plan
/// cheaper: from the sixth execution on PostgreSQL keeps it and locks every partition.
#[test]
fn a_prepared_query_with_limit_keeps_locking_every_partition_from_the_sixth_execution() {
    type Run = fn(&mut Client, &postgres::Statement) -> Result<Vec<i32>, postgres::Error>;
    let run = |execute: Run| {
        let (db, mut a) = setup();
        partitioned(&mut a);
        let mut b = db.connect();
        b.batch_execute("PREPARE p(int) AS SELECT v FROM t WHERE k = $1 LIMIT 1").expect("PREPARE");
        let s = b.prepare("SELECT v FROM t WHERE k = $1 LIMIT 1").expect("prepare");
        for _ in 0..5 {
            execute(&mut b, &s).expect("one of the first five executions");
        }
        for nth in ["sixth", "seventh", "eighth"] {
            a.batch_execute("BEGIN; TRUNCATE t1").expect("holder");
            let s = s.clone();
            let w = crate::row_lock_waits::spawn_with(b, "", move |c, _| execute(c, &s));
            w.assert_waiting(&db);
            a.batch_execute("ROLLBACK").expect("ROLLBACK");
            w.outcome().unwrap_or_else(|e| panic!("{nth} execution: {e}"));
            b = w.join();
        }
    };
    run(|c, _| c.simple_query("EXECUTE p(2)").map(|_| vec![]));
    run(|c, s| c.query(s, &[&2_i32]).map(|_| vec![]));
}

/// A known difference (DESIGN.md, partitions): once ANALYZE has told PostgreSQL that the partitions
/// are tiny, scanning them all costs less than planning again, so it keeps the generic plan and
/// locks every partition after the sixth execution too. pgmem has no statistics and prunes again.
#[test]
fn a_prepared_query_on_tiny_analyzed_partitions_prunes_again_only_in_pgmem() {
    type Run = fn(&mut Client, &postgres::Statement) -> Result<Vec<i32>, postgres::Error>;
    let run = |execute: Run| {
        let (db, mut a) = setup();
        partitioned(&mut a);
        a.batch_execute("ANALYZE t").expect("ANALYZE");
        let mut b = db.connect();
        b.batch_execute("PREPARE p(int) AS SELECT v FROM t WHERE k = $1").expect("PREPARE");
        let s = b.prepare("SELECT v FROM t WHERE k = $1").expect("prepare");
        for _ in 0..6 {
            execute(&mut b, &s).expect("one of the first six executions");
        }
        a.batch_execute("BEGIN; TRUNCATE t1").expect("holder");
        let w = crate::row_lock_waits::spawn_with(b, "", move |c, _| execute(c, &s));
        if db.is_real_postgres() {
            w.assert_waiting(&db);
            a.batch_execute("ROLLBACK").expect("ROLLBACK");
            w.outcome().expect("seventh execution");
        } else {
            w.outcome().expect("seventh execution");
            a.batch_execute("ROLLBACK").expect("ROLLBACK");
        }
    };
    run(|c, _| c.simple_query("EXECUTE p(2)").map(|_| vec![]));
    run(|c, s| c.query(s, &[&2_i32]).map(|_| vec![]));
}

/// `h` hashed on `k` into three partitions, `hm` on `(a, b)` into two.
fn hashed(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE h (k int, v int) PARTITION BY HASH (k); \
         CREATE TABLE h0 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 0); \
         CREATE TABLE h1 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 1); \
         CREATE TABLE h2 PARTITION OF h FOR VALUES WITH (MODULUS 3, REMAINDER 2); \
         INSERT INTO h SELECT k, k FROM generate_series(0, 11) k; INSERT INTO h VALUES (NULL, 100); \
         CREATE TABLE hm (a int, b int) PARTITION BY HASH (a, b); \
         CREATE TABLE hm0 PARTITION OF hm FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
         CREATE TABLE hm1 PARTITION OF hm FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
         INSERT INTO hm SELECT a, b FROM generate_series(0, 3) a, generate_series(0, 3) b; INSERT INTO hm VALUES (1, NULL)",
    )
    .expect("setup");
}

/// The partition of `table` each row `sql` selects is in, by its first column.
fn partition_of(setup_sql: fn(&mut Client), sql: &str) -> Vec<(Option<i32>, String)> {
    let (_db, mut c) = setup();
    setup_sql(&mut c);
    c.query(sql, &[]).expect("partition_of").iter().map(|r| (r.get(0), r.get(1))).collect()
}

/// A hash level is pruned only by `=` or `IS NULL` on every key column, ANDed
/// (`get_matching_hash_bounds`); `OR` and `IN` unite such partitions. Its operator class has
/// no `<`, so inequalities and `<>` reach every partition, as in PostgreSQL.
#[test]
fn hash_partitions_prune_by_equality_and_is_null() {
    let of = partition_of(hashed, "SELECT k, tableoid::regclass::text FROM h ORDER BY k");
    let part = |k: Option<i32>| of.iter().find(|(x, _)| *x == k).map(|(_, p)| p.clone()).expect("partition");
    let others = |ks: &[Option<i32>]| -> Vec<String> {
        ["h0", "h1", "h2"].iter().map(|p| (*p).to_owned()).filter(|p| !ks.iter().any(|k| part(*k) == *p)).collect()
    };
    let one = Some(1);
    // Two keys in different partitions, for OR and IN.
    let two = (0..12).map(Some).find(|k| part(*k) != part(one)).expect("another partition");
    assert_eq!(two, Some(2), "the queries below name 1 and 2");
    for p in others(&[one]) {
        run_pair_free(hashed, &format!("TRUNCATE {p}"), "SELECT v FROM h WHERE k = 1");
    }
    for p in others(&[None]) {
        run_pair_free(hashed, &format!("TRUNCATE {p}"), "SELECT v FROM h WHERE k IS NULL");
    }
    for p in others(&[one, two]) {
        for query in
            ["SELECT v FROM h WHERE k = 1 OR k = 2", "SELECT v FROM h WHERE k IN (1, 2)", "SELECT v FROM h WHERE k = ANY (ARRAY[1, 2])"]
        {
            run_pair_free(hashed, &format!("TRUNCATE {p}"), query);
        }
    }
    let far = &others(&[one])[0];
    for query in [
        "SELECT v FROM h WHERE k < 2",
        "SELECT v FROM h WHERE k <> 1",
        "SELECT v FROM h WHERE k BETWEEN 1 AND 1",
        "SELECT v FROM h WHERE k = 1 OR v = 3",
    ] {
        run_pair_waits(hashed, &format!("TRUNCATE {far}"), query);
    }
    let of = partition_of(hashed, "SELECT b, tableoid::regclass::text FROM hm WHERE a = 1 AND b IS NULL");
    let other = if of[0].1 == "hm0" { "TRUNCATE hm1" } else { "TRUNCATE hm0" };
    run_pair_free(hashed, other, "SELECT a FROM hm WHERE a = 1 AND b IS NULL");
    run_pair_waits(hashed, other, "SELECT a FROM hm WHERE a = 1");
    run_pair_waits(hashed, other, "SELECT a FROM hm WHERE a = 1 AND b < 2");
    // `b IN (NULL)` is `b = NULL`: no partition.
    run_pair_free(hashed, "TRUNCATE hm0, hm1", "SELECT a FROM hm WHERE a = 1 AND b IN (NULL)");
}

/// Range partitions on `(a, k)`, and the same with a default partition.
fn ranged_two(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE mr (a int, k int) PARTITION BY RANGE (a, k); \
         CREATE TABLE mr1 PARTITION OF mr FOR VALUES FROM (MINVALUE, MINVALUE) TO (5, 0); \
         CREATE TABLE mr2 PARTITION OF mr FOR VALUES FROM (5, 0) TO (10, MAXVALUE); \
         CREATE TABLE mrd PARTITION OF mr DEFAULT; \
         INSERT INTO mr VALUES (1, 1), (5, -1), (5, 1), (7, 7), (12, 0)",
    )
    .expect("setup");
}

/// A range key of several columns is pruned by a prefix of them: `=` on the leading columns
/// and one comparison after (`gen_prune_steps_from_opexps`, `get_matching_range_bounds`). A
/// prefix shorter than the key also reaches the default partition.
#[test]
fn multi_column_range_partitions_prune_by_a_prefix() {
    for (holder, query) in [
        ("TRUNCATE mr2", "SELECT a FROM mr WHERE a < 3"),
        ("TRUNCATE mr1", "SELECT a FROM mr WHERE a = 7"),
        ("TRUNCATE mr2", "SELECT a FROM mr WHERE a = 5 AND k < 0"),
        ("TRUNCATE mr1", "SELECT a FROM mr WHERE a = 5 AND k >= 0"),
        ("TRUNCATE mrd", "SELECT a FROM mr WHERE a = 5 AND k = 1"),
        ("TRUNCATE mr1", "SELECT a FROM mr WHERE a = 7 OR a = 12"),
    ] {
        run_pair_free(ranged_two, holder, query);
    }
    for (holder, query) in [
        ("TRUNCATE mr1", "SELECT a FROM mr WHERE a = 5"),
        ("TRUNCATE mr2", "SELECT a FROM mr WHERE a = 5"),
        ("TRUNCATE mrd", "SELECT a FROM mr WHERE a = 7"),
        ("TRUNCATE mr1", "SELECT a FROM mr WHERE k = 1"),
        ("TRUNCATE mrd", "SELECT a FROM mr WHERE a IS NULL"),
    ] {
        run_pair_waits(ranged_two, holder, query);
    }
}

/// `t` and `u` as above, and `q` partitioned like `t` with a default partition `qd`.
fn with_two(c: &mut Client) {
    with_other(c);
    c.batch_execute(
        "CREATE TABLE q (k int, v int) PARTITION BY LIST (k); \
         CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1); CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2); \
         CREATE TABLE qd PARTITION OF q DEFAULT; INSERT INTO q VALUES (1, 10), (2, 20)",
    )
    .expect("setup");
}

/// A condition above an outer join restricts its nullable side only when it is strict: an
/// `IS NULL` holds for the NULL-extended rows, so it prunes nothing below the join, whether it
/// is in the WHERE clause, the ON of a later join or the ON of an enclosing outer join. Under
/// `FULL JOIN ... USING` a merged column is `COALESCE` of both sides: only `merged = constant`
/// prunes them, both (`reconsider_full_join_clause`).
#[test]
fn conditions_that_hold_for_null_extended_rows_do_not_prune() {
    for query in [
        "SELECT count(*)::int FROM u LEFT JOIN q ON u.id = q.k JOIN u AS p ON q.k IS NULL",
        "SELECT count(*)::int FROM u LEFT JOIN (u AS w LEFT JOIN q ON q.k = w.id) ON u.id = w.id AND q.k IS NULL",
        "SELECT count(*)::int FROM t FULL JOIN q ON t.k = q.k JOIN u ON q.k IS NULL",
        "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE k > 1",
        "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE k IN (2, 3)",
    ] {
        run_pair_waits(with_two, "TRUNCATE q1", query);
    }
    run_pair_waits(with_two, "TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE k > 1");
    run_pair_free(with_two, "TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE k = 2");
    for query in [
        "SELECT count(*)::int FROM u LEFT JOIN q ON u.id = q.k JOIN u AS p ON q.k = 2",
        "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE q.k = 2",
        "SELECT count(*)::int FROM t FULL JOIN q USING (k) WHERE k = 2",
        "SELECT count(*)::int FROM t JOIN q USING (k) WHERE q.k = 2",
    ] {
        run_pair_free(with_two, "TRUNCATE q1", query);
    }
}

/// `t`, `u` and `q` as above, `b` partitioned like `t` on a `bigint` key, `r` like `t`.
fn with_mixed(c: &mut Client) {
    with_two(c);
    c.batch_execute(
        "CREATE TABLE b (k bigint, x int) PARTITION BY LIST (k); \
         CREATE TABLE b1 PARTITION OF b FOR VALUES IN (1); CREATE TABLE b2 PARTITION OF b FOR VALUES IN (2); \
         CREATE TABLE bd PARTITION OF b DEFAULT; INSERT INTO b VALUES (1, 1), (2, 2); \
         CREATE TABLE r (k int, y int) PARTITION BY LIST (k); \
         CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1); CREATE TABLE r2 PARTITION OF r FOR VALUES IN (2); \
         CREATE TABLE rd PARTITION OF r DEFAULT; INSERT INTO r VALUES (1, 1), (2, 2)",
    )
    .expect("setup");
}

/// A merged USING column of an outer join is the preserved side's column coerced to the
/// common type (`buildMergedJoinVar`, parse_clause.c): `int8(t.k)` for an `int` and a
/// `bigint` column is no partition key and in no class with `t.k`, so it prunes neither
/// table, and `COALESCE(int8(t.k), b.k)` does not match the join clause `t.k = b.k`
/// (`reconsider_full_join_clause`). That function also needs `COALESCE(l, r)` in the order of
/// the FULL JOIN's `l = r` as written. An outer join is reduced only by a strict condition:
/// `<> ALL` over an empty array is true for NULL (`is_strict_saop`), and `int || int[]` is
/// `array_prepend`, not strict. A merged column of nested FULL JOINs carries its constant
/// through both (`COALESCE(COALESCE(t.k, r.k), q.k) = 2`).
#[test]
fn merged_columns_prune_only_as_the_planner_matches_them() {
    for (holder, query) in [
        ("TRUNCATE t1", "SELECT count(*)::int FROM t LEFT JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE b1", "SELECT count(*)::int FROM t LEFT JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM b RIGHT JOIN t USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE b1", "SELECT count(*)::int FROM t FULL JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN q ON q.k = t.k WHERE COALESCE(t.k, q.k) = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN q ON t.k = q.k WHERE COALESCE(q.k, t.k) = 2"),
        (
            "TRUNCATE t2",
            "SELECT count(*)::int FROM u LEFT JOIN t ON t.k = u.id WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ('{}'::int[])",
        ),
        (
            "TRUNCATE t2",
            "SELECT count(*)::int FROM u LEFT JOIN t ON t.k = u.id WHERE (t.k = 1 OR t.k IS NULL) AND (t.k || ARRAY[0]) IS NOT NULL",
        ),
    ] {
        run_pair_waits(with_mixed, holder, query);
    }
    for (holder, query) in [
        ("TRUNCATE b1", "SELECT count(*)::int FROM t JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t JOIN b USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM b LEFT JOIN t USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t LEFT JOIN q USING (k) WHERE k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t LEFT JOIN q USING (k) WHERE k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t FULL JOIN q ON t.k = q.k WHERE COALESCE(t.k, q.k) = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t FULL JOIN q ON q.k = t.k WHERE COALESCE(q.k, t.k) = 2"),
        (
            "TRUNCATE t2",
            "SELECT count(*)::int FROM u LEFT JOIN t ON t.k = u.id WHERE (t.k = 1 OR t.k IS NULL) AND t.k <> ALL ('{2}'::int[])",
        ),
        ("TRUNCATE t1", "SELECT count(*)::int FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2"),
        ("TRUNCATE r1", "SELECT count(*)::int FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM (t FULL JOIN r USING (k)) FULL JOIN q USING (k) WHERE k = 2"),
    ] {
        run_pair_free(with_mixed, holder, query);
    }
}

/// Equalities of a join domain (WHERE and inner join conditions) make equivalence classes,
/// and a constant in one reaches every column in it (`generate_base_implied_equalities`); an
/// outer join's `outer = inner` carries a constant from the preserved side to the nullable
/// one (`reconsider_outer_join_clauses`), never back. A strict condition on the nullable side
/// makes the join an inner one first (`reduce_outer_joins`).
#[test]
fn equivalence_classes_carry_constants_to_joined_tables() {
    for (holder, query) in [
        ("TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q ON q.k = t.k WHERE t.k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t, q WHERE q.k = t.k AND t.k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q USING (k) WHERE k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t, u, q WHERE t.k = u.id AND u.id = q.k AND t.k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t, u, q WHERE t.k = u.id AND u.id = q.k AND u.id = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t LEFT JOIN q ON q.k = t.k WHERE t.k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t LEFT JOIN q ON q.k = t.k WHERE q.k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t LEFT JOIN q ON t.k = q.k WHERE t.k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t LEFT JOIN q ON q.k = t.k AND t.k = 2 WHERE q.v > 0"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM u LEFT JOIN (q JOIN t ON t.k = q.k AND q.k = 2) ON u.id = q.v"),
        ("TRUNCATE t1", "DELETE FROM t USING q WHERE t.k = q.k AND q.k = 2"),
        ("TRUNCATE t1", "UPDATE t SET v = t.v FROM q WHERE t.k = q.k AND q.k = 2"),
        ("TRUNCATE t1, t2", "SELECT v FROM t WHERE v > NULL"),
    ] {
        run_pair_free(with_two, holder, query);
    }
    bound_waiter(with_two, "", "TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q ON q.k = t.k WHERE t.k = $1", int_params(&[2]), false);
    for (holder, query) in [
        ("TRUNCATE t1", "SELECT count(*)::int FROM t LEFT JOIN q ON q.k = t.k AND q.k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q ON q.k = t.k WHERE t.k > 1"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q ON q.k = t.k + 0 WHERE t.k = 2"),
        ("TRUNCATE q1", "SELECT count(*)::int FROM t JOIN q ON q.k = t.k WHERE t.k = 1 OR t.k = 2"),
        ("TRUNCATE t1", "SELECT count(*)::int FROM t, u WHERE t.v > NULL"),
    ] {
        run_pair_waits(with_two, holder, query);
    }
}

/// An UPDATE that sets the key is pruned by its WHERE clause like any other, and locks the
/// partition a row moves to when it routes the row there (`ExecFindPartition`).
#[test]
fn an_update_of_the_key_locks_only_where_rows_go() {
    run_pair_free(partitioned, "TRUNCATE t1", "UPDATE t SET k = 2 WHERE k = 2 RETURNING v");
    run_pair_free(partitioned, "TRUNCATE t1", "UPDATE t SET k = k, v = 0 WHERE k = 2 RETURNING v");
    run_pair_free(with_default, "TRUNCATE t1", "UPDATE t SET k = 7 WHERE k = 2 RETURNING v");
    run_pair_free(partitioned, "UPDATE t SET k = 2 WHERE k = 2", "TRUNCATE t1");
    bound_waiter(partitioned, "", "TRUNCATE t1", "UPDATE t SET k = $2 WHERE k = $1 RETURNING v", int_params(&[2, 2]), false);
    run_pair_waits(with_default, "TRUNCATE td", "UPDATE t SET k = 7 WHERE k = 2 RETURNING v");
    run_pair_waits(partitioned, "UPDATE t SET k = 1 WHERE k = 2", "TRUNCATE t1");
    let (_db, mut c) = setup();
    with_default(&mut c);
    assert_eq!(ints(&mut c, "UPDATE t SET k = 7 WHERE k = 2 RETURNING v"), [20]);
    assert_eq!(ints(&mut c, "SELECT v FROM td"), [20]);
}

/// PostgreSQL folds constant expressions while it plans, so their errors come first even when
/// the WHERE clause then reaches no partition.
#[test]
fn errors_of_constant_expressions_come_before_pruning() {
    let (_db, mut c) = setup();
    partitioned(&mut c);
    for sql in [
        "SELECT v FROM t WHERE k < 11 * 2147483647 AND k IN (NULL)",
        "DELETE FROM t WHERE k < 11 * 2147483647 AND k IN (NULL)",
        "UPDATE t SET v = 0 WHERE k = 2147483647 + 1 AND k IN (NULL)",
    ] {
        crate::support::expect_code(c.query(sql, &[]), "22003");
    }
    // Also when an upper level leaves out the partition whose own key overflows.
    c.batch_execute(
        "CREATE TABLE s (a int, k int) PARTITION BY LIST (a); \
         CREATE TABLE s1 PARTITION OF s FOR VALUES IN (1) PARTITION BY RANGE (k); \
         CREATE TABLE s11 PARTITION OF s1 FOR VALUES FROM (0) TO (10); INSERT INTO s VALUES (1, 1)",
    )
    .expect("setup");
    for sql in ["SELECT k FROM s WHERE a > NULL AND k > 3 + 2147483647", "DELETE FROM s WHERE a > NULL AND k > 3 + 2147483647"] {
        crate::support::expect_code(c.query(sql, &[]), "22003");
    }
    // And on a hash or range level of several columns, after a conjunct that folds to NULL.
    c.batch_execute(
        "CREATE TABLE hk (a int, k int) PARTITION BY HASH (a, k); \
         CREATE TABLE hk0 PARTITION OF hk FOR VALUES WITH (MODULUS 2, REMAINDER 0); \
         CREATE TABLE hk1 PARTITION OF hk FOR VALUES WITH (MODULUS 2, REMAINDER 1); \
         CREATE TABLE rk (a int, k int) PARTITION BY RANGE (a, k); \
         CREATE TABLE rk1 PARTITION OF rk FOR VALUES FROM (0, 0) TO (10, 10); INSERT INTO hk VALUES (1, 1)",
    )
    .expect("setup");
    for table in ["hk", "rk"] {
        for sql in [
            format!("SELECT k FROM {table} WHERE k = NULL * 2 AND (a = 1 OR k < 3 + 2147483647)"),
            format!("DELETE FROM {table} WHERE k = NULL * 2 AND (a = 1 OR k < 3 + 2147483647)"),
            format!("UPDATE {table} SET a = a WHERE k = NULL * 2 AND (a = 1 OR k < 3 + 2147483647)"),
        ] {
            crate::support::expect_code(c.query(sql.as_str(), &[]), "22003");
        }
    }
    // A conjunct that folds to false ends the folding of the conjuncts after it.
    for table in ["t", "hk", "rk"] {
        assert!(c.query(&format!("SELECT k FROM {table} WHERE 1 = 0 AND k < 3 + 2147483647"), &[]).expect("after false").is_empty());
        for sql in [
            format!("SELECT k FROM {table} WHERE k = 1 AND (1 = 1 OR k < 3 + 2147483647)"),
            format!("SELECT k FROM {table} WHERE k = 1 AND NOT (1 = 0 AND k < 3 + 2147483647)"),
        ] {
            c.query(sql.as_str(), &[]).unwrap_or_else(|e| panic!("{sql}: {e}"));
        }
        crate::support::expect_code(c.query(&format!("SELECT k FROM {table} WHERE k < 3 + 2147483647 AND 1 = 0"), &[]), "22003");
    }
}

/// The strongest lock on each table below a parent after DDL on the parent, as `child:mode`.
fn locks_below(ddl: &str) -> String {
    locks_on(
        &["c", "gc", "q1", "q2", "r1"],
        "CREATE TABLE p (i int, k int, v text, CONSTRAINT ck CHECK (k < 100)); CREATE TABLE c () INHERITS (p); CREATE TABLE gc () INHERITS (c); \
         ALTER TABLE p ADD CONSTRAINT nv CHECK (k < 200) NOT VALID; ALTER TABLE p ADD CONSTRAINT uq UNIQUE (k); \
         CREATE TABLE q (i int, k int NOT NULL, v text, CONSTRAINT ck CHECK (k < 100)) PARTITION BY RANGE (k); \
         CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k); CREATE TABLE q2 PARTITION OF q1 DEFAULT; \
         ALTER TABLE q ADD CONSTRAINT nv CHECK (k < 200) NOT VALID; ALTER TABLE q ADD CONSTRAINT uqq UNIQUE (k); \
         CREATE TABLE r (k int PRIMARY KEY) PARTITION BY RANGE (k); CREATE TABLE r1 PARTITION OF r DEFAULT; CREATE TABLE plain (k int)",
        ddl,
    )
}

/// The strongest lock on each of `tables` after `ddl`, as `table:mode`.
fn locks_on(tables: &[&str], setup_sql: &str, ddl: &str) -> String {
    let (_db, mut c) = setup();
    c.batch_execute(setup_sql).expect("setup");
    c.batch_execute(&format!("BEGIN; {ddl}")).unwrap_or_else(|e| panic!("{ddl}: {e}"));
    let rows = c
        .query(
            "SELECT DISTINCT ON (c.relname) c.relname || ':' || replace(l.mode, 'Lock', '') \
             FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
             WHERE l.pid = pg_backend_pid() AND c.relname = ANY ($1) \
             AND l.mode IN ('AccessExclusiveLock', 'ShareRowExclusiveLock', 'ShareLock', 'ShareUpdateExclusiveLock') \
             ORDER BY c.relname, array_position(ARRAY['AccessExclusiveLock', 'ShareRowExclusiveLock', 'ShareLock'], l.mode)",
            &[&tables],
        )
        .expect("pg_locks");
    rows.iter().map(|r| r.get::<_, String>(0)).collect::<Vec<_>>().join(" ")
}

#[test]
fn ddl_on_a_parent_locks_the_children_it_changes() {
    for action in [
        "ADD CHECK (i > 0)",
        "ADD CHECK (i > 0) NOT VALID",
        "ALTER i SET NOT NULL",
        "ADD COLUMN z int",
        "DROP COLUMN v",
        "ALTER v TYPE varchar",
        "ALTER v SET DEFAULT 'x'",
        "DROP CONSTRAINT ck",
        "RENAME COLUMN v TO w",
        "RENAME CONSTRAINT ck TO ck2",
    ] {
        assert_eq!(locks_below(&format!("ALTER TABLE p {action}")), "c:AccessExclusive gc:AccessExclusive", "{action}");
        assert_eq!(locks_below(&format!("ALTER TABLE q {action}")), "q1:AccessExclusive q2:AccessExclusive", "{action}");
    }
    let sue = "ShareUpdateExclusive";
    let sre = "ShareRowExclusive";
    for (ddl, locks) in [
        ("ALTER TABLE p ALTER v SET STATISTICS 5", format!("c:{sue} gc:{sue}")),
        ("ALTER TABLE p VALIDATE CONSTRAINT nv", format!("c:{sue} gc:{sue}")),
        ("ALTER TABLE q VALIDATE CONSTRAINT nv", format!("q1:{sue} q2:{sue}")),
        ("ALTER TABLE p ADD PRIMARY KEY (i)", "c:AccessExclusive gc:AccessExclusive".to_owned()),
        ("ALTER TABLE q ADD PRIMARY KEY (i, k)", "q1:AccessExclusive q2:AccessExclusive".to_owned()),
        ("ALTER TABLE q ADD PRIMARY KEY (k)", "q1:AccessExclusive q2:AccessExclusive".to_owned()),
        ("ALTER TABLE q ADD UNIQUE (k)", "q1:AccessExclusive q2:AccessExclusive".to_owned()),
        ("ALTER TABLE p ADD UNIQUE (k)", "c:AccessExclusive gc:AccessExclusive".to_owned()),
        ("ALTER TABLE p ADD CHECK (i > 0) NO INHERIT", "c:AccessExclusive gc:AccessExclusive".to_owned()),
        ("ALTER TABLE p ADD FOREIGN KEY (k) REFERENCES r", format!("c:{sre} gc:{sre} r1:{sre}")),
        ("ALTER TABLE q DROP CONSTRAINT uqq", "q1:AccessExclusive q2:AccessExclusive".to_owned()),
        ("CREATE INDEX ON q (i)", "q1:Share q2:Share".to_owned()),
        ("ALTER TABLE q ADD FOREIGN KEY (k) REFERENCES r", format!("q1:{sre} q2:{sre} r1:{sre}")),
        ("ALTER TABLE plain ADD FOREIGN KEY (k) REFERENCES r", format!("r1:{sre}")),
        ("ALTER TABLE plain ADD COLUMN z int REFERENCES r", format!("r1:{sre}")),
        ("CREATE TABLE n (k int REFERENCES r)", format!("r1:{sre}")),
    ] {
        assert_eq!(locks_below(ddl), locks, "{ddl}");
    }
}

#[test]
fn ddl_on_a_parent_leaves_the_children_it_does_not_change() {
    for ddl in [
        "ALTER TABLE ONLY p ADD CHECK (i > 0) NO INHERIT",
        "ALTER TABLE p ALTER k DROP NOT NULL",
        "ALTER TABLE q ALTER k SET NOT NULL",
        "ALTER TABLE ONLY p ALTER v SET DEFAULT 'x'",
        "ALTER TABLE p ALTER v SET COMPRESSION pglz",
        "ALTER TABLE p VALIDATE CONSTRAINT ck",
        "ALTER TABLE ONLY p ADD UNIQUE (k)",
        "ALTER TABLE p DROP CONSTRAINT uq",
        "ALTER TABLE p RENAME CONSTRAINT uq TO uq2",
        "ALTER TABLE p ENABLE ROW LEVEL SECURITY",
        "ALTER TABLE q RENAME CONSTRAINT uqq TO uq2",
        "CREATE INDEX ON p (i)",
        "CREATE INDEX ON ONLY q (i)",
    ] {
        assert_eq!(locks_below(ddl), "", "{ddl}");
    }
}

/// A row trigger on a partitioned table has a clone on every partition, whose table the DDL locks at
/// the level of the partitioned one.
#[test]
fn trigger_ddl_locks_the_partitions_with_clones() {
    let setup = "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
        CREATE TABLE q (k int, v int) PARTITION BY LIST (k); CREATE TABLE q1 PARTITION OF q DEFAULT PARTITION BY LIST (v); \
        CREATE TABLE q2 PARTITION OF q1 DEFAULT; CREATE TRIGGER r AFTER INSERT ON q FOR EACH ROW EXECUTE FUNCTION f(); \
        CREATE TRIGGER s AFTER INSERT ON q FOR EACH STATEMENT EXECUTE FUNCTION f(); \
        CREATE TABLE st (k int) PARTITION BY LIST (k); CREATE TABLE st1 PARTITION OF st DEFAULT; \
        CREATE TRIGGER s AFTER INSERT ON st FOR EACH STATEMENT EXECUTE FUNCTION f(); \
        CREATE TABLE pk (k int PRIMARY KEY) PARTITION BY LIST (k); CREATE TABLE pk1 PARTITION OF pk DEFAULT; \
        CREATE TABLE fk (k int REFERENCES pk) PARTITION BY LIST (k); CREATE TABLE fk1 PARTITION OF fk DEFAULT; \
        CREATE TABLE du (k int UNIQUE DEFERRABLE) PARTITION BY LIST (k); CREATE TABLE du1 PARTITION OF du DEFAULT; \
        CREATE TABLE n (k int PRIMARY KEY) PARTITION BY LIST (k); CREATE TABLE na PARTITION OF n DEFAULT PARTITION BY LIST (k); \
        CREATE TABLE na1 PARTITION OF na DEFAULT; CREATE TABLE nf (k int REFERENCES n); \
        CREATE TABLE p (k int); CREATE TABLE c () INHERITS (p); CREATE TRIGGER r AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION f()";
    let tables = ["q", "q1", "q2", "st1", "pk1", "fk1", "du1", "na1", "p", "c"];
    let all = |mode: &str| format!("q:{mode} q1:{mode} q2:{mode}");
    let (sre, ae) = (all("ShareRowExclusive"), all("AccessExclusive"));
    let (table, below) = ("q:ShareRowExclusive", "q1:ShareRowExclusive q2:ShareRowExclusive");
    for (ddl, locks) in [
        ("CREATE TRIGGER n AFTER INSERT ON q FOR EACH ROW EXECUTE FUNCTION f()", sre.as_str()),
        ("CREATE OR REPLACE TRIGGER r AFTER INSERT ON q FOR EACH ROW EXECUTE FUNCTION f()", &sre),
        ("CREATE TRIGGER n AFTER INSERT ON q FOR EACH STATEMENT EXECUTE FUNCTION f()", table),
        ("CREATE TRIGGER n AFTER INSERT ON q1 FOR EACH ROW EXECUTE FUNCTION f()", below),
        ("DROP TRIGGER r ON q", &ae),
        ("DROP TRIGGER IF EXISTS r ON q", &ae),
        ("DROP TRIGGER s ON q", "q:AccessExclusive"),
        ("DROP TRIGGER IF EXISTS nope ON q", ""),
        ("ALTER TRIGGER r ON q RENAME TO r2", &ae),
        ("ALTER TRIGGER s ON q RENAME TO s2", &ae),
        ("ALTER TABLE q DISABLE TRIGGER r", &sre),
        ("ALTER TABLE q ENABLE TRIGGER r", &sre),
        ("ALTER TABLE q ENABLE ALWAYS TRIGGER r", &sre),
        ("ALTER TABLE q DISABLE TRIGGER USER", &sre),
        ("ALTER TABLE q DISABLE TRIGGER ALL", &sre),
        ("ALTER TABLE q DISABLE TRIGGER s", table),
        ("ALTER TABLE ONLY q DISABLE TRIGGER r", table),
        ("ALTER TABLE st DISABLE TRIGGER ALL", ""),
        // ALL reaches the triggers constraints have, USER does not.
        ("ALTER TABLE pk DISABLE TRIGGER ALL", "pk1:ShareRowExclusive"),
        ("ALTER TABLE pk DISABLE TRIGGER USER", ""),
        ("ALTER TABLE fk ENABLE TRIGGER ALL", "fk1:ShareRowExclusive"),
        ("ALTER TABLE fk ENABLE TRIGGER USER", ""),
        ("ALTER TABLE du DISABLE TRIGGER ALL", "du1:ShareRowExclusive"),
        ("ALTER TABLE du DISABLE TRIGGER USER", ""),
        // A foreign key to the table above.
        ("ALTER TABLE na DISABLE TRIGGER ALL", "na1:ShareRowExclusive"),
        ("ALTER TABLE na DISABLE TRIGGER USER", ""),
        // Inheritance children have no clones.
        ("CREATE TRIGGER n AFTER INSERT ON p FOR EACH ROW EXECUTE FUNCTION f()", "p:ShareRowExclusive"),
        ("ALTER TRIGGER r ON p RENAME TO r2", "p:AccessExclusive"),
        ("ALTER TABLE p DISABLE TRIGGER ALL", "p:ShareRowExclusive"),
    ] {
        assert_eq!(locks_on(&tables, setup, ddl), locks, "{ddl}");
    }
}

fn with_triggers(c: &mut Client) {
    partitioned(c);
    c.batch_execute(
        "CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$; \
         CREATE TRIGGER r AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f(); \
         CREATE TRIGGER s AFTER INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION f()",
    )
    .expect("setup");
}

/// A writer that names the partition holds at most ACCESS SHARE on the partitioned table (PostgreSQL
/// reads the partition's constraint from it).
#[test]
fn row_trigger_ddl_waits_for_a_writer_of_a_partition() {
    let writer = "INSERT INTO t1 VALUES (1, 11)";
    for ddl in [
        "CREATE TRIGGER n AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        "DROP TRIGGER r ON t",
        "ALTER TRIGGER s ON t RENAME TO s2",
        "ALTER TABLE t DISABLE TRIGGER r",
    ] {
        run_pair_waits(with_triggers, writer, ddl);
    }
    run_pair_free(with_triggers, writer, "CREATE TRIGGER n AFTER INSERT ON t FOR EACH STATEMENT EXECUTE FUNCTION f()");
    run_pair_free(with_triggers, "INSERT INTO t VALUES (1, 11)", "DROP TRIGGER IF EXISTS nope ON t");
}

fn by_expression(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE e (s text, u uuid, v int) PARTITION BY LIST (lower(s)); \
         CREATE TABLE ea PARTITION OF e FOR VALUES IN ('a'); \
         CREATE TABLE eb PARTITION OF e FOR VALUES IN ('b') PARTITION BY LIST (u); \
         CREATE TABLE eb1 PARTITION OF eb FOR VALUES IN ('a0eebc99-9c0b-4ef8-bb6d-6bb9bd380a11'); \
         CREATE TABLE eb2 PARTITION OF eb DEFAULT",
    )
    .expect("setup");
}

#[test]
fn pruning_works_for_expression_and_uuid_keys() {
    for query in [
        "SELECT v FROM e WHERE lower(s) = 'a'",
        "UPDATE e SET v = 1 WHERE lower(s) = 'a'",
        "SELECT v FROM e WHERE lower(s) = 'b' AND u = 'A0EEBC99-9C0B-4EF8-BB6D-6BB9BD380A11'",
    ] {
        run_pair_free(by_expression, "TRUNCATE eb2", query);
    }
    for query in ["SELECT v FROM e WHERE lower(s) = 'b'", "SELECT v FROM e WHERE upper(s) = 'A'", "SELECT v FROM e WHERE s = 'a'"] {
        run_pair_waits(by_expression, "TRUNCATE eb2", query);
    }
}

/// Tables by keys of three more types, each with a row in both partitions, and one by int.
fn by_other_types(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE fl (k bool, v int) PARTITION BY LIST (k); \
         CREATE TABLE fl1 PARTITION OF fl FOR VALUES IN (true); CREATE TABLE fl2 PARTITION OF fl DEFAULT; \
         INSERT INTO fl VALUES (true, 1), (false, 2); \
         CREATE TABLE dp (k float8, v int) PARTITION BY RANGE (k); \
         CREATE TABLE dp1 PARTITION OF dp FOR VALUES FROM (0) TO (1.5); CREATE TABLE dp2 PARTITION OF dp DEFAULT; \
         INSERT INTO dp VALUES (1, 1), (9, 2); \
         CREATE TABLE ch (k char(3), v int) PARTITION BY LIST (k); \
         CREATE TABLE ch1 PARTITION OF ch FOR VALUES IN ('a'); CREATE TABLE ch2 PARTITION OF ch DEFAULT; \
         INSERT INTO ch VALUES ('a', 1), ('b', 2); \
         CREATE TABLE n (k int, v int) PARTITION BY LIST (k); \
         CREATE TABLE n1 PARTITION OF n FOR VALUES IN (1); CREATE TABLE n2 PARTITION OF n DEFAULT; \
         INSERT INTO n VALUES (1, 1), (2, 2)",
    )
    .expect("setup");
}

/// What the planner knows of a key of type boolean, double precision or character, and of the value
/// of an immutable function, keeps a statement off the partitions it cannot reach (#414).
#[test]
fn pruning_works_for_more_key_types_and_functions_of_constants() {
    for (ddl, query) in [
        ("TRUNCATE fl2", "SELECT v FROM fl WHERE k"),
        ("TRUNCATE fl1", "DELETE FROM fl WHERE k IS NOT TRUE"),
        ("TRUNCATE dp2", "SELECT v FROM dp WHERE k BETWEEN 0 AND 1"),
        ("TRUNCATE ch2", "UPDATE ch SET v = 1 WHERE k = 'a'"),
        ("TRUNCATE n2", "SELECT v FROM n WHERE k = abs(-1)"),
        ("TRUNCATE n2", "UPDATE n SET v = 1 WHERE k = length('x')"),
    ] {
        run_pair_free(by_other_types, ddl, query);
    }
    for (ddl, query) in [
        ("TRUNCATE fl2", "SELECT v FROM fl WHERE NOT k"),
        ("TRUNCATE ch2", "SELECT v FROM ch WHERE k = 'a'::text"),
        ("TRUNCATE n2", "SELECT v FROM n WHERE k = abs(-2)"),
        // Known only when the statement runs.
        ("TRUNCATE n2", "SELECT v FROM n WHERE k = floor(random())::int + 1"),
    ] {
        run_pair_waits(by_other_types, ddl, query);
    }
    // The type a parameter has decides, too.
    bound_waiter(by_other_types, "", "TRUNCATE ch2", "SELECT v FROM ch WHERE k = $1", one("a"), false);
    bound_waiter(by_other_types, "", "TRUNCATE ch2", "SELECT v FROM ch WHERE k = $1::text", one("a"), true);
}

fn by_expressions(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE x (a int, b int, v int) PARTITION BY LIST ((a + b)); CREATE TABLE x1 PARTITION OF x FOR VALUES IN (1); \
         CREATE TABLE x2 PARTITION OF x DEFAULT; INSERT INTO x VALUES (1, 0, 1), (1, 1, 2); \
         CREATE TABLE u (k int PRIMARY KEY, v int) PARTITION BY LIST (k); CREATE TABLE u1 PARTITION OF u FOR VALUES IN (1); \
         CREATE TABLE u2 PARTITION OF u DEFAULT; INSERT INTO u VALUES (1, 1), (2, 2); \
         CREATE TABLE r (k real, v int) PARTITION BY LIST (k); CREATE TABLE r1 PARTITION OF r FOR VALUES IN (0.1); \
         CREATE TABLE r2 PARTITION OF r DEFAULT; INSERT INTO r VALUES (0.1, 1), (7, 2); \
         CREATE TABLE p (k int, v int); INSERT INTO p VALUES (1, 1), (2, 2)",
    )
    .expect("setup");
}

/// A constant reaches a key through an equality with an expression of another table, and a table
/// whose outer join changes nothing is not read (#414).
#[test]
fn pruning_carries_constants_through_expressions_and_drops_useless_joins() {
    for (ddl, query) in [
        ("TRUNCATE x2", "SELECT x.v FROM p JOIN x ON x.a + x.b = p.k WHERE p.k = 1"),
        ("TRUNCATE u2", "SELECT u.v FROM x JOIN u ON x.a + x.b = u.k WHERE x.a + x.b = 1"),
        ("TRUNCATE r2", "SELECT v FROM r WHERE k = 0.1::real"),
        ("TRUNCATE u", "SELECT p.v FROM p JOIN x ON x.v = p.v"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN u ON u.k = p.k"),
        ("TRUNCATE u1", "INSERT INTO p SELECT p.k, p.v FROM p LEFT JOIN u USING (k)"),
    ] {
        run_pair_free(by_expressions, ddl, query);
    }
    for (ddl, query) in [
        ("TRUNCATE x2", "SELECT x.v FROM p JOIN x ON x.a + x.b = p.k WHERE p.k = 2"),
        // `0.1` is a numeric here, which no `real` equals.
        ("TRUNCATE r2", "SELECT v FROM r WHERE k = 0.1"),
        // The table itself is locked when the statement is parsed.
        ("TRUNCATE u", "SELECT p.v FROM p LEFT JOIN u ON u.k = p.k"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE u.v IS NULL"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN u ON u.v = p.k"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN u ON u.k = p.k FOR SHARE OF p"),
        ("TRUNCATE u1", "UPDATE p SET v = 0 FROM (SELECT x.v FROM x LEFT JOIN u ON u.k = x.v) y WHERE y.v = p.k"),
    ] {
        run_pair_waits(by_expressions, ddl, query);
    }
}

/// The functions of a key are those it was created with, whatever they are called on the path of the
/// statement that reads the table.
#[test]
fn a_search_path_does_not_change_what_an_expression_key_means() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; SET search_path = app; \
         CREATE FUNCTION norm(text) RETURNS text IMMUTABLE LANGUAGE sql AS 'SELECT lower($1)'; \
         CREATE TABLE u (k text, v int) PARTITION BY LIST (norm(k)); \
         CREATE TABLE ua PARTITION OF u FOR VALUES IN ('a'); CREATE TABLE ud PARTITION OF u DEFAULT; \
         INSERT INTO u VALUES ('a', 1), ('xa', 2), ('b', 3); \
         SET search_path = public",
    )
    .expect("setup");
    // The key's function is not on the path.
    assert_eq!(ints(&mut c, "SELECT v FROM app.u WHERE v = 1"), [1]);
    assert_eq!(ints(&mut c, "DELETE FROM app.u WHERE v = 3 RETURNING v"), [3]);
    assert_eq!(ints(&mut c, "DELETE FROM app.u WHERE app.norm(k) = 'xa' RETURNING v"), [2]);
    c.batch_execute("SET search_path = app; INSERT INTO u VALUES ('xa', 2); SET search_path = public").expect("insert");
    // Another function of the same name is.
    c.batch_execute("CREATE FUNCTION norm(text) RETURNS text IMMUTABLE LANGUAGE sql AS 'SELECT right($1, 1)'").expect("function");
    assert_eq!(ints(&mut c, "SELECT v FROM app.u WHERE norm(k) = 'a' ORDER BY v"), [1, 2]);
    for dml in ["UPDATE app.u SET v = v WHERE norm(k) = 'a' RETURNING v", "DELETE FROM app.u WHERE norm(k) = 'a' RETURNING v"] {
        assert_eq!(ints(&mut c, &format!("WITH d AS ({dml}) SELECT v FROM d ORDER BY v")), [1, 2], "{dml}");
    }
}

fn by_functions(c: &mut Client) {
    by_expressions(c);
    c.batch_execute(
        "CREATE FUNCTION next(a int) RETURNS int IMMUTABLE LANGUAGE plpgsql AS 'BEGIN RETURN a + 1; END'; \
         CREATE FUNCTION is_one(int) RETURNS bool IMMUTABLE LANGUAGE sql AS 'SELECT $1 = 1'; \
         CREATE FUNCTION first_v() RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT min(v) FROM p'; \
         CREATE FUNCTION one_or_so() RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1 + floor(random())::int'; \
         CREATE TABLE f (k int, v int) PARTITION BY LIST (next(k)); CREATE TABLE f1 PARTITION OF f FOR VALUES IN (1); \
         CREATE TABLE f2 PARTITION OF f DEFAULT; INSERT INTO f VALUES (0, 1), (1, 2); \
         CREATE VIEW uv AS SELECT * FROM u WHERE v > 0",
    )
    .expect("setup");
}

/// The planner runs a user's immutable function on constants, takes a SQL function for its body, and
/// finds a partition key that calls one (#414).
#[test]
fn pruning_works_for_user_functions() {
    for (ddl, query) in [
        ("TRUNCATE u2", "SELECT v FROM u WHERE k = next(0)"),
        ("TRUNCATE u2", "SELECT v FROM u WHERE is_one(k)"),
        ("TRUNCATE u2", "UPDATE u SET v = 1 WHERE k = next(0)"),
        ("TRUNCATE f2", "SELECT v FROM f WHERE next(k) = 1"),
        ("TRUNCATE f2", "DELETE FROM f WHERE next(k) = next(0)"),
    ] {
        run_pair_free(by_functions, ddl, query);
    }
    for (ddl, query) in [
        ("TRUNCATE u1", "SELECT v FROM u WHERE k = next(0)"),
        ("TRUNCATE f2", "SELECT v FROM f WHERE next(k) = 2"),
        ("TRUNCATE f2", "SELECT v FROM f WHERE k = 0"),
    ] {
        run_pair_waits(by_functions, ddl, query);
    }
}

/// A function that is not what it says it is, immutable, is not trusted: the rows it finds are the
/// ones it asks for when the statement runs.
#[test]
fn functions_that_read_more_than_their_arguments_prune_nothing() {
    let db = TestDb::pgmem();
    let mut c = db.connect();
    by_functions(&mut c);
    for (query, locks) in [
        ("SELECT v FROM u WHERE k = first_v()", "u1 u2"),
        ("SELECT v FROM u WHERE k = one_or_so()", "u1 u2"),
        ("SELECT v FROM u WHERE k = next(0)", "u1"),
    ] {
        c.batch_execute("BEGIN").expect("BEGIN");
        assert_eq!(ints(&mut c, query), [1], "{query}");
        let held = "SELECT DISTINCT c.relname::text FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
            WHERE l.pid = pg_backend_pid() AND c.relname IN ('u1', 'u2') ORDER BY 1";
        let held: Vec<String> = c.query(held, &[]).expect("pg_locks").iter().map(|r| r.get(0)).collect();
        assert_eq!(held.join(" "), locks, "{query}");
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
    assert_eq!(ints(&mut c, "DELETE FROM u WHERE k = one_or_so() RETURNING v"), [1]);
}

/// A view calls the functions its own `search_path` had, and the statement around it those of its
/// path: the value of one is not the other's.
#[test]
fn functions_of_one_name_in_a_view_and_around_it_keep_their_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; \
         CREATE FUNCTION app.g() RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'; \
         CREATE FUNCTION public.g() RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 2'; \
         CREATE FUNCTION app.calls_g() RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT g()'; \
         CREATE TABLE i (k int, v int) PARTITION BY LIST (k); CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
         CREATE TABLE i2 PARTITION OF i FOR VALUES IN (2); INSERT INTO i VALUES (1, 1), (2, 2); \
         SET search_path = app, public; CREATE VIEW public.w AS SELECT * FROM public.i WHERE k = g(); \
         CREATE VIEW public.x AS SELECT * FROM public.i WHERE k = calls_g(); SET search_path = public",
    )
    .expect("setup");
    let locked = "SELECT string_agg(DISTINCT c.relname, ' ') FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
        WHERE l.pid = pg_backend_pid() AND c.relname IN ('i1', 'i2')";
    // The function a view calls is fixed, not what is called in its body. (PostgreSQL does not plan a WITH
    // query nothing reads, pgmem does: the locks of that statement are not compared.)
    for (query, row, locks) in [
        ("SELECT v FROM w", 1, "i1"),
        ("SELECT v FROM x", 2, "i2"),
        ("WITH x AS (SELECT * FROM w) DELETE FROM i WHERE k = g() RETURNING k", 2, ""),
        ("WITH x AS (SELECT * FROM w) UPDATE i SET v = 9 WHERE k = g() AND v IN (SELECT 2 FROM x) RETURNING k", 2, "i1 i2"),
        ("SELECT i.k FROM i, w WHERE i.k = g()", 2, "i1 i2"),
    ] {
        c.batch_execute("BEGIN").expect("BEGIN");
        assert_eq!(ints(&mut c, query), [row], "{query}");
        let held: String = c.query_one(locked, &[]).expect("pg_locks").get(0);
        assert!(locks.is_empty() || held == locks, "{query}: {held}");
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
}

/// The error of a function in a subquery that a `CASE`, `coalesce` or parameter leaves out is not raised:
/// PostgreSQL drops the subquery before it plans it.
#[test]
fn errors_of_functions_in_subqueries_that_are_left_out_are_not_raised() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION pos(a int) RETURNS int IMMUTABLE LANGUAGE plpgsql \
             AS $$begin if a <= 0 then raise exception 'bad key %', a; end if; return a; end$$; \
         CREATE TABLE i (k int, v int) PARTITION BY LIST (k); CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
         CREATE TABLE i2 PARTITION OF i FOR VALUES IN (2); INSERT INTO i VALUES (1, 1), (2, 2); \
         CREATE TABLE p (k int, v int); INSERT INTO p VALUES (1, 1), (2, 2); \
         CREATE FUNCTION guarded(a int) RETURNS int LANGUAGE plpgsql \
             AS $$begin return case when a > 0 then (select v from i where k = pos(a)) else -1 end; end$$; \
         PREPARE d(int) AS SELECT CASE WHEN $1 > 0 THEN (SELECT v FROM i WHERE k = pos($1)) ELSE -1 END",
    )
    .expect("setup");
    for (query, rows) in [
        ("EXECUTE d(0)", &[-1][..]),
        ("EXECUTE d(2)", &[2]),
        ("SELECT coalesce(5, (SELECT v FROM i WHERE k = pos(0)))", &[5]),
        ("SELECT guarded(0)", &[-1]),
        ("SELECT guarded(2)", &[2]),
    ] {
        assert_eq!(ints(&mut c, query), rows, "{query}");
    }
    for (query, rows) in [
        ("SELECT CASE WHEN $1 > 0 THEN (SELECT v FROM i WHERE k = pos($1)) ELSE -1 END", &[-1][..]),
        ("SELECT v FROM p WHERE $1 = 0 OR EXISTS (SELECT v FROM i WHERE k = pos($1)) ORDER BY v", &[1, 2]),
        ("UPDATE p SET v = CASE WHEN $1 > 0 THEN (SELECT v FROM i WHERE k = pos($1)) ELSE v END RETURNING v", &[1, 2]),
    ] {
        let got: Vec<i32> = c.query(query, &[&0i32]).unwrap_or_else(|e| panic!("{query}: {e:?}")).iter().map(|r| r.get(0)).collect();
        assert_eq!(got, rows, "{query}");
    }
    c.batch_execute("CREATE TABLE t AS SELECT v FROM i WHERE k = pos(0) WITH NO DATA").expect("CREATE TABLE AS");
    c.batch_execute("CREATE MATERIALIZED VIEW m AS SELECT v FROM i WHERE k = pos(0) WITH NO DATA").expect("CREATE MATERIALIZED VIEW");
    // One that the statement reaches is.
    let e = c.query("SELECT v FROM i WHERE k = pos($1)", &[&0i32]).expect_err("the function fails");
    assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some("bad key 0"));
}

/// Views keep the columns they were stored with when those are renamed, so a useless join in one is found by
/// what its columns are, not by what they are called now.
#[test]
fn useless_joins_in_views_are_told_by_the_columns_they_were_stored_with() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (k int, v int); INSERT INTO p VALUES (1, 1); \
         CREATE TABLE u (k int PRIMARY KEY, v int) PARTITION BY LIST (k); CREATE TABLE u1 PARTITION OF u FOR VALUES IN (1); \
         CREATE TABLE u2 PARTITION OF u FOR VALUES IN (2); INSERT INTO u VALUES (1, 1), (2, 1); \
         CREATE VIEW uv AS SELECT k, v FROM u; \
         CREATE VIEW by_key AS SELECT p.v FROM p LEFT JOIN u ON u.k = p.k; \
         CREATE VIEW by_value AS SELECT p.v FROM p LEFT JOIN u ON u.v = p.k; \
         CREATE VIEW by_view_key AS SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k; \
         CREATE VIEW by_view_value AS SELECT p.v FROM p LEFT JOIN uv ON uv.v = p.k",
    )
    .expect("setup");
    let swap =
        |r: &str| [("k", "x"), ("v", "k"), ("x", "v")].map(|(old, new)| format!("ALTER {r} RENAME COLUMN {old} TO {new}")).join("; ");
    let locked = "SELECT coalesce(string_agg(DISTINCT c.relname, ' '), '') FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
        WHERE l.pid = pg_backend_pid() AND c.relname IN ('u1', 'u2')";
    for renamed in ["", "TABLE u"] {
        if !renamed.is_empty() {
            c.batch_execute(&swap(renamed)).expect("rename");
        }
        for (view, rows, locks) in [("by_key", 1, ""), ("by_value", 2, "u1 u2"), ("by_view_key", 1, ""), ("by_view_value", 2, "u1 u2")] {
            c.batch_execute("BEGIN").expect("BEGIN");
            assert_eq!(ints(&mut c, &format!("SELECT v FROM {view}")), vec![1; rows], "{view} after renaming {renamed}");
            let held: String = c.query_one(locked, &[]).expect("pg_locks").get(0);
            assert_eq!(held, locks, "{view} after renaming {renamed}");
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
        }
    }
}

/// `-0` equals `0`, but a function can tell them apart: the value of one call is not the other's.
#[test]
fn functions_of_negative_zero_and_zero_keep_their_values() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION sign_of(a float8) RETURNS int IMMUTABLE LANGUAGE plpgsql \
             AS $$begin return case when a::text = '-0' then 1 else 2 end; end$$; \
         CREATE FUNCTION sign_of4(a float4) RETURNS int IMMUTABLE LANGUAGE plpgsql \
             AS $$begin return case when a::text = '-0' then 1 else 2 end; end$$; \
         CREATE FUNCTION sign_in(a float8[]) RETURNS int IMMUTABLE LANGUAGE plpgsql \
             AS $$begin return case when a::text = '{-0}' then 1 else 2 end; end$$; \
         CREATE TABLE i (k int) PARTITION BY LIST (k); CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
         CREATE TABLE i2 PARTITION OF i FOR VALUES IN (2); INSERT INTO i VALUES (1), (2)",
    )
    .expect("setup");
    for (call, zero, negative) in [
        ("sign_of", "'0'::float8", "'-0'::float8"),
        ("sign_of4", "'0'::float4", "'-0'::float4"),
        ("sign_in", "'{0}'::float8[]", "'{-0}'::float8[]"),
    ] {
        for (a, b) in [(zero, negative), (negative, zero)] {
            for statement in ["DELETE FROM i", "UPDATE i SET k = k"] {
                let query = format!("{statement} WHERE k = {call}({a}) OR k = {call}({b}) RETURNING k");
                c.batch_execute("BEGIN").expect("BEGIN");
                let mut rows = ints(&mut c, &query);
                rows.sort_unstable();
                assert_eq!(rows, [1, 2], "{query}");
                c.batch_execute("ROLLBACK").expect("ROLLBACK");
            }
        }
    }
}

/// A partition key keeps its functions when they are renamed or moved: another one that takes the name
/// decides neither where rows go nor which partitions a statement runs on.
#[test]
fn partition_keys_follow_renamed_functions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s2; \
         CREATE FUNCTION up(text) RETURNS text IMMUTABLE LANGUAGE sql AS 'select upper($1)'; \
         CREATE FUNCTION lo(text) RETURNS text IMMUTABLE LANGUAGE sql AS 'select lower($1)'; \
         CREATE FUNCTION lo(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'select $1'; \
         CREATE TABLE t (k text) PARTITION BY LIST (lo(k)); CREATE TABLE t1 PARTITION OF t FOR VALUES IN ('a'); \
         CREATE TABLE td PARTITION OF t DEFAULT; INSERT INTO t VALUES ('a'), ('b'); \
         CREATE TABLE r (k text, n int) PARTITION BY RANGE (lo(k), (lo(n) + 1)); CREATE TABLE r1 PARTITION OF r DEFAULT; \
         ALTER FUNCTION lo(text) RENAME TO lo_old",
    )
    .expect("setup");
    let texts = |c: &mut Client, sql: &str| -> Vec<String> {
        let mut rows: Vec<String> = c.query(sql, &[]).expect(sql).iter().map(|r| r.get(0)).collect();
        rows.sort_unstable();
        rows
    };
    let keys = "SELECT pg_get_partkeydef(o::regclass) FROM unnest(ARRAY['public.r', 'public.t']) o";
    assert_eq!(texts(&mut c, keys), ["LIST (lo_old(k))", "RANGE (lo_old(k), ((lo(n) + 1)))"]);
    c.batch_execute("INSERT INTO t VALUES ('A')").expect("a row after the rename");
    assert_eq!(texts(&mut c, "SELECT k FROM t1"), ["A", "a"]);

    c.batch_execute("ALTER FUNCTION up(text) RENAME TO lo").expect("the name again");
    for statement in ["DELETE FROM t", "UPDATE t SET k = k"] {
        c.batch_execute("BEGIN").expect("BEGIN");
        assert_eq!(texts(&mut c, &format!("{statement} WHERE lo(k) = 'A' RETURNING k")), ["A", "a"], "{statement}");
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
    assert_eq!(texts(&mut c, "SELECT k FROM t WHERE lo_old(k) = 'a'"), ["A", "a"]);

    c.batch_execute("ALTER FUNCTION lo_old(text) SET SCHEMA s2; INSERT INTO t VALUES ('a')").expect("move");
    assert_eq!(texts(&mut c, keys), ["LIST (s2.lo_old(k))", "RANGE (s2.lo_old(k), ((lo(n) + 1)))"]);
    c.batch_execute("ALTER SCHEMA s2 RENAME TO s3; INSERT INTO t VALUES ('a'); SET search_path = s3").expect("rename the schema");
    assert_eq!(texts(&mut c, keys), ["LIST (lo_old(k))", "RANGE (lo_old(k), ((public.lo(n) + 1)))"]);
    c.batch_execute("INSERT INTO public.t VALUES ('A'); RESET search_path").expect("on another search_path");
    assert_eq!(texts(&mut c, "SELECT k FROM t1"), ["A", "A", "a", "a", "a"]);

    // So no other function gets its name and place.
    let e = c.batch_execute("DROP FUNCTION s3.lo_old(text)").expect_err("the keys use it");
    assert_eq!(e.code().map(postgres::error::SqlState::code), Some("2BP01"), "{e}");
}

/// A SQL function is not replaced by its body inside that body: planning a condition that calls a
/// recursive one ends.
#[test]
fn recursive_functions_are_not_inlined_without_end() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE i (k int, v int) PARTITION BY LIST (k); CREATE TABLE i1 PARTITION OF i FOR VALUES IN (1); \
         CREATE TABLE i2 PARTITION OF i DEFAULT; INSERT INTO i VALUES (1, 1), (0, 2); \
         CREATE FUNCTION inf(a int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT inf(a) + 1'; \
         CREATE FUNCTION pong(a int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT a'; \
         CREATE FUNCTION ping(a int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT pong(a) + 1'; \
         CREATE OR REPLACE FUNCTION pong(a int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT ping(a) + 1'; \
         CREATE FUNCTION same(a int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT a'; \
         CREATE FUNCTION or_zero(a int) RETURNS int IMMUTABLE LANGUAGE sql \
             AS 'SELECT CASE WHEN a IS NULL THEN or_zero(0) ELSE a END'",
    )
    .expect("setup");
    for query in [
        "SELECT v FROM i WHERE k = inf(1)",
        "SELECT v FROM i WHERE k = ping(1)",
        "DELETE FROM i WHERE k = inf(1) RETURNING v",
        // `or_zero(0)` is inlined with its constant.
        "SELECT v FROM i WHERE or_zero(k) = 0",
        "SELECT v FROM i WHERE k = or_zero(NULL)",
    ] {
        let err = c.query(query, &[]).expect_err(query);
        assert_eq!(err.code().map(|c| c.code()), Some("54001"), "{query}: {err}");
    }
    // Its own argument is not its body.
    assert_eq!(ints(&mut c, "SELECT v FROM i WHERE same(same(k)) = same(same(1))"), [1]);
}

/// An outer join is also useless when the query has subqueries, when it joins a view or subquery, and
/// when it is read through an alias with column names (#414).
#[test]
fn useless_joins_are_dropped_around_subqueries() {
    for (ddl, query) in [
        ("TRUNCATE u1", "SELECT p.v, (SELECT max(r.v) FROM r WHERE r.v = p.k) FROM p LEFT JOIN u ON u.k = p.k"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN u ON u.k = p.k WHERE EXISTS (SELECT 1 FROM r WHERE r.v = p.k)"),
        ("TRUNCATE u1", "SELECT x.k FROM p LEFT JOIN u ON u.k = p.k, LATERAL (SELECT p.k) x"),
        ("TRUNCATE u1", "SELECT j.b FROM (p LEFT JOIN u ON u.k = p.k) AS j (a, b, c, d)"),
        ("TRUNCATE u1", "SELECT p.v FROM p LEFT JOIN uv ON uv.k = p.k"),
        ("TRUNCATE x1", "SELECT p.v FROM p LEFT JOIN (SELECT v, count(*) FROM x GROUP BY v) s ON s.v = p.k"),
        ("TRUNCATE u1", "UPDATE p SET v = (SELECT max(x.v) FROM x LEFT JOIN u ON u.k = x.v)"),
    ] {
        run_pair_free(by_functions, ddl, query);
    }
    for (ddl, query) in [
        ("TRUNCATE u1", "SELECT p.v, (SELECT max(r.v) FROM r WHERE r.v = u.v) FROM p LEFT JOIN u ON u.k = p.k"),
        ("TRUNCATE u1", "SELECT j.d FROM (p LEFT JOIN u ON u.k = p.k) AS j (a, b, c, d)"),
        ("TRUNCATE x1", "SELECT p.v FROM p LEFT JOIN (SELECT a, v, count(*) FROM x GROUP BY a, v) s ON s.v = p.k"),
    ] {
        run_pair_waits(by_functions, ddl, query);
    }
}

/// Which joins are useless is asked once for each view or subquery, not once more for each one around it:
/// the time to plan doubled with every level, also with no partitioned table.
#[test]
fn nested_views_with_outer_joins_are_planned_in_time() {
    const LEVELS: usize = 20;
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, x int); INSERT INTO t VALUES (1, 7), (2, 8)").expect("setup");
    let level = |below: &str| format!("SELECT a.id, b.x FROM {below} a LEFT JOIN t b ON b.id = a.id");
    let mut subqueries = level("t");
    c.batch_execute(&format!("CREATE VIEW v1 AS {subqueries}")).expect("v1");
    for n in 2..=LEVELS {
        c.batch_execute(&format!("CREATE VIEW v{n} AS {}", level(&format!("v{}", n - 1)))).expect("view");
        subqueries = level(&format!("({subqueries})"));
    }
    let start = std::time::Instant::now();
    for query in [format!("SELECT x FROM v{LEVELS} ORDER BY id"), format!("{subqueries} ORDER BY id")] {
        let rows: Vec<i32> = c.query(&query, &[]).expect("query").iter().map(|r| r.get("x")).collect();
        assert_eq!(rows, [7, 8], "{query}");
    }
    // Milliseconds; minutes when it doubles.
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(10), "planned in {took:?}");
}

/// The same for subqueries in the `ON` conditions of each other.
#[test]
fn subqueries_nested_in_join_conditions_are_planned_in_time() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1), (2)").expect("setup");
    let mut query = "SELECT a.id FROM t a LEFT JOIN t b ON b.id = a.id".to_owned();
    // Near the deepest a debug build has the stack for.
    for _ in 0..15 {
        query = format!("SELECT a.id FROM t a LEFT JOIN t b ON b.id = a.id AND EXISTS ({query})");
    }
    let start = std::time::Instant::now();
    for _ in 0..20 {
        assert_eq!(ints(&mut c, &format!("{query} ORDER BY 1")), [1, 2]);
    }
    // Milliseconds each; half a second and more when it doubles.
    let took = start.elapsed();
    assert!(took < std::time::Duration::from_secs(5), "planned in {took:?}");
}

/// Tables a statement does not name, whose rows it changes or checks.
#[test]
fn ddl_locks_the_other_tables_it_works_on() {
    let setup = "CREATE TABLE r (k int PRIMARY KEY) PARTITION BY LIST (k); CREATE TABLE r1 PARTITION OF r DEFAULT; \
        CREATE TABLE q (k int REFERENCES r) PARTITION BY LIST (k); CREATE TABLE x (k int); \
        CREATE TABLE p (k int PRIMARY KEY); CREATE TABLE f (k int PRIMARY KEY REFERENCES p); CREATE TABLE g (k int REFERENCES f)";
    let tables = ["r", "r1", "f", "g"];
    for (ddl, locks) in [
        ("ALTER TABLE q ATTACH PARTITION x FOR VALUES IN (1)", "r:ShareRowExclusive r1:ShareRowExclusive"),
        ("CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1)", "r:ShareRowExclusive r1:ShareRowExclusive"),
        ("TRUNCATE p CASCADE", "f:AccessExclusive g:AccessExclusive"),
        ("CREATE SCHEMA s CREATE TABLE n (k int REFERENCES r)", "r:ShareRowExclusive r1:ShareRowExclusive"),
        ("CREATE SCHEMA s CREATE TABLE q1 PARTITION OF public.q FOR VALUES IN (1)", "r:ShareRowExclusive r1:ShareRowExclusive"),
        // The new schema's `q`, not the other one.
        ("CREATE SCHEMA s CREATE TABLE q (k int) PARTITION BY LIST (k) CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1)", ""),
    ] {
        assert_eq!(locks_on(&tables, setup, ddl), locks, "{ddl}");
    }
}

/// `CREATE RULE` locks the relations its condition and actions use as their own statements would, a
/// view without the tables below it.
#[test]
fn create_rule_locks_the_relations_it_uses() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int); CREATE TABLE log (m int); CREATE TABLE src (m int); CREATE TABLE below (m int); CREATE VIEW v AS SELECT m FROM below; \
         CREATE TABLE par (m int) PARTITION BY LIST (m); CREATE TABLE par1 PARTITION OF par DEFAULT; CREATE INDEX log_m ON log (m)",
    )
    .expect("setup");
    for (rule, locks) in [
        ("ON INSERT TO t DO NOTHING", "t:AccessExclusive"),
        ("ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a)", "log:RowExclusive t:AccessExclusive"),
        ("ON INSERT TO t DO ALSO INSERT INTO log SELECT m FROM src", "log:RowExclusive src:AccessShare t:AccessExclusive"),
        ("ON UPDATE TO t DO ALSO UPDATE log SET m = 1 FROM v WHERE v.m = old.a", "log:RowExclusive t:AccessExclusive v:AccessShare"),
        ("ON DELETE TO t DO ALSO DELETE FROM par WHERE m = old.a", "par:RowExclusive t:AccessExclusive"),
        ("ON INSERT TO t WHERE EXISTS (SELECT FROM src) DO INSTEAD NOTHING", "src:AccessShare t:AccessExclusive"),
        (
            "ON INSERT TO t DO ALSO (DELETE FROM log; WITH w AS (SELECT m FROM src) INSERT INTO par SELECT m FROM w)",
            "log:RowExclusive par:RowExclusive src:AccessShare t:AccessExclusive",
        ),
    ] {
        c.batch_execute(&format!("BEGIN; CREATE RULE r AS {rule}")).unwrap_or_else(|e| panic!("{rule}: {e}"));
        let held = c
            .query(
                "SELECT c.relname || ':' || replace(l.mode, 'Lock', '') FROM pg_locks l JOIN pg_class c ON c.oid = l.relation \
                 WHERE l.pid = pg_backend_pid() AND c.relnamespace = 'public'::regnamespace ORDER BY 1",
                &[],
            )
            .expect("pg_locks");
        let held: Vec<String> = held.iter().map(|r| r.get(0)).collect();
        assert_eq!(held.join(" "), locks, "{rule}");
        c.batch_execute("ROLLBACK").expect("rollback");
    }
}
