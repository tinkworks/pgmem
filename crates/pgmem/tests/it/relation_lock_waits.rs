//! Relation locks wait for a conflicting holder (#208): `LOCK TABLE` and the locks queries,
//! DML and DDL take implicitly.
//!
//! A request waits until the holder's transaction ends, in Postgres' queue order: behind
//! an earlier waiter whose request it conflicts with too. A wait is observed, not assumed:
//! the waiter shows in `pg_locks` with `granted = false` while its statement has not
//! returned, and only then does the holder end its transaction. At READ COMMITTED the
//! statement that waited then reads what the holder committed.

use crate::row_lock_waits::{deadlock, ints, spawn, spawn_simple};
use crate::support::{expect_code, message, setup};
use postgres::Client;

const MODES: [&str; 8] = [
    "ACCESS SHARE",
    "ROW SHARE",
    "ROW EXCLUSIVE",
    "SHARE UPDATE EXCLUSIVE",
    "SHARE",
    "SHARE ROW EXCLUSIVE",
    "EXCLUSIVE",
    "ACCESS EXCLUSIVE",
];

/// The table-level lock conflict table of the Postgres manual: for each mode, the modes
/// (indexes into [`MODES`]) it conflicts with.
const CONFLICTS: [&[usize]; 8] = [
    &[7],
    &[6, 7],
    &[4, 5, 6, 7],
    &[3, 4, 5, 6, 7],
    &[2, 3, 5, 6, 7],
    &[2, 3, 4, 5, 6, 7],
    &[1, 2, 3, 4, 5, 6, 7],
    &[0, 1, 2, 3, 4, 5, 6, 7],
];

fn table(c: &mut Client) {
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v text); INSERT INTO t VALUES (1, 'a'), (2, 'b')").expect("setup");
}

/// The modes of the relation lock requests of backend `pid` on `t` that are not granted.
fn waiting_modes(c: &mut Client, pid: i32) -> Vec<String> {
    c.query(
        "SELECT mode FROM pg_locks WHERE pid = $1 AND locktype = 'relation' AND NOT granted AND relation = 't'::regclass ORDER BY mode",
        &[&pid],
    )
    .expect("pg_locks")
    .iter()
    .map(|r| r.get(0))
    .collect()
}

/// Every pair of modes conflicts exactly as the manual's table says (NOWAIT sees the same
/// conflicts as a wait does).
#[test]
fn lock_table_modes_conflict_as_in_the_postgres_matrix() {
    let (db, mut a) = setup();
    table(&mut a);
    let mut b = db.connect();
    for (held, held_mode) in MODES.iter().enumerate() {
        a.batch_execute(&format!("BEGIN; LOCK TABLE t IN {held_mode} MODE")).expect("holder");
        for (wanted, wanted_mode) in MODES.iter().enumerate() {
            b.batch_execute("BEGIN").expect("BEGIN");
            let r = b.batch_execute(&format!("LOCK TABLE t IN {wanted_mode} MODE NOWAIT"));
            if CONFLICTS[wanted].contains(&held) {
                let e = expect_code(r, "55P03");
                assert_eq!(message(&e), "could not obtain lock on relation \"t\"", "{held_mode} held, {wanted_mode} wanted");
            } else {
                r.unwrap_or_else(|e| panic!("{held_mode} held, {wanted_mode} wanted: {e}"));
            }
            b.batch_execute("ROLLBACK").expect("ROLLBACK");
        }
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
}

/// LOCK TABLE without NOWAIT waits for the holder, and gets the lock when it ends.
#[test]
fn lock_table_waits_until_the_holder_ends() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN SHARE MODE").expect("holder");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let w = spawn(b, "LOCK TABLE t IN ROW EXCLUSIVE MODE");
    w.assert_waiting(&db);
    let pid = w.pid;
    assert_eq!(waiting_modes(&mut db.connect(), pid), ["RowExclusiveLock"]);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![]));
    let mut b = w.join();
    let granted: Vec<String> = b
        .query("SELECT mode FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'relation' AND relation = 't'::regclass", &[])
        .expect("pg_locks")
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(granted, ["RowExclusiveLock"]);
    b.batch_execute("COMMIT").expect("COMMIT");
    assert!(waiting_modes(&mut a, pid).is_empty());
}

/// A query waits for ACCESS EXCLUSIVE, then reads the catalog and the rows the holder
/// committed: Postgres takes the lock while it analyzes the query, before its snapshot.
#[test]
fn a_query_waits_for_access_exclusive_and_sees_what_the_holder_committed() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute(
        "BEGIN; ALTER TABLE t ADD COLUMN extra int DEFAULT 7; UPDATE t SET extra = 8 WHERE id = 1; INSERT INTO t VALUES (3, 'c', 9)",
    )
    .expect("holder");
    let w = spawn_simple(db.connect(), "SELECT extra FROM t ORDER BY id");
    w.assert_waiting(&db);
    assert_eq!(waiting_modes(&mut db.connect(), w.pid), ["AccessShareLock"]);
    a.batch_execute("COMMIT").expect("COMMIT");
    let pid = w.pid;
    assert_eq!(w.outcome(), Ok(vec![8, 7, 9]));
    w.join();
    assert!(waiting_modes(&mut a, pid).is_empty());
}

/// DML's ROW EXCLUSIVE waits for a SHARE lock; a read does not.
#[test]
fn dml_waits_for_share_and_reads_do_not() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN SHARE MODE").expect("holder");
    let mut b = db.connect();
    assert_eq!(ints(&mut b, "SELECT id FROM t ORDER BY id"), [1, 2], "ACCESS SHARE does not conflict with SHARE");
    let w = spawn(b, "INSERT INTO t VALUES (3, 'c') RETURNING id");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(w.outcome(), Ok(vec![3]));
    w.join();
    assert_eq!(ints(&mut a, "SELECT id FROM t ORDER BY id"), [1, 2, 3]);
}

/// DDL waits for a transaction that has read the table, until it ends.
#[test]
fn ddl_waits_for_a_reader() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    let w = spawn(db.connect(), "ALTER TABLE t ADD COLUMN z int");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![]));
    w.join();
    assert_eq!(ints(&mut a, "SELECT count(z)::int FROM t"), [0]);
}

/// A request that conflicts with a queued earlier request waits behind it, though no lock
/// held conflicts with it: a waiting ACCESS EXCLUSIVE holds up later readers.
#[test]
fn a_request_queues_behind_an_earlier_conflicting_waiter() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let exclusive = spawn(b, "LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    exclusive.assert_waiting(&db);
    let reader = spawn(db.connect(), "SELECT id FROM t ORDER BY id");
    reader.assert_waiting(&db);
    // NOWAIT fails behind a waiter, too.
    let mut d = db.connect();
    d.batch_execute("BEGIN").expect("BEGIN");
    expect_code(d.batch_execute("LOCK TABLE t IN ACCESS SHARE MODE NOWAIT"), "55P03");
    d.batch_execute("ROLLBACK").expect("ROLLBACK");
    // The holder that has ACCESS SHARE, which the waiter's request conflicts with, is not
    // held up by it: it goes ahead with a lock compatible with what is held.
    a.batch_execute("INSERT INTO t VALUES (9, 'z')").expect("the holder's own further lock");
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(exclusive.outcome(), Ok(vec![]));
    let mut b = exclusive.join();
    reader.assert_waiting(&db);
    b.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(reader.outcome(), Ok(vec![1, 2, 9]));
    reader.join();
}

/// ROLLBACK TO releases the relation locks taken after the savepoint, so a waiter goes on.
#[test]
fn rollback_to_a_savepoint_releases_relation_locks_to_waiters() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; SAVEPOINT s; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    let w = spawn(db.connect(), "SELECT id FROM t ORDER BY id");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK TO s").expect("ROLLBACK TO");
    assert_eq!(w.outcome(), Ok(vec![1, 2]));
    w.join();
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// An error aborts the transaction, which releases its relation locks at once.
#[test]
fn an_aborted_transaction_releases_its_relation_locks_before_rollback() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    let w = spawn(db.connect(), "SELECT id FROM t ORDER BY id");
    w.assert_waiting(&db);
    expect_code(a.batch_execute("SELECT 1 / 0"), "22012");
    assert_eq!(w.outcome(), Ok(vec![1, 2]));
    w.join();
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// `lock_timeout` ends a relation lock wait with 55P03, for LOCK TABLE and for statements.
#[test]
fn lock_timeout_bounds_a_relation_lock_wait() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '100ms'").expect("SET");
    b.batch_execute("BEGIN").expect("BEGIN");
    let e = expect_code(b.batch_execute("LOCK TABLE t IN SHARE MODE"), "55P03");
    assert_eq!(message(&e), "canceling statement due to lock timeout");
    expect_code(b.batch_execute("SELECT 1"), "25P02");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");
    let e = expect_code(b.batch_execute("SELECT id FROM t"), "55P03");
    assert_eq!(message(&e), "canceling statement due to lock timeout");
    let e = expect_code(b.batch_execute("DELETE FROM t"), "55P03");
    assert_eq!(message(&e), "canceling statement due to lock timeout");
    a.batch_execute("COMMIT").expect("COMMIT");
    b.batch_execute("SELECT id FROM t").expect("free once released");
}

/// A timed-out request leaves the queue: requests behind it go on.
#[test]
fn a_timed_out_waiter_leaves_the_queue() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '300ms'; BEGIN").expect("BEGIN");
    let exclusive = spawn(b, "LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    exclusive.assert_waiting(&db);
    let reader = spawn(db.connect(), "SELECT id FROM t ORDER BY id");
    reader.assert_waiting(&db);
    assert_eq!(exclusive.outcome(), Err("55P03".to_owned()));
    exclusive.join().batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(reader.outcome(), Ok(vec![1, 2]), "the reader no longer waits behind the timed-out request");
    reader.join();
    a.batch_execute("COMMIT").expect("COMMIT");
}

/// Two sessions each lock a table the other then asks for: one gets 40P01.
#[test]
fn a_relation_lock_deadlock_fails_one_session_with_40p01() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t1 (id int); CREATE TABLE t2 (id int)").expect("setup");
    deadlock(
        &db,
        ["LOCK TABLE t1 IN ACCESS EXCLUSIVE MODE", "LOCK TABLE t2 IN ACCESS EXCLUSIVE MODE"],
        ["LOCK TABLE t2 IN ACCESS EXCLUSIVE MODE", "LOCK TABLE t1 IN ACCESS EXCLUSIVE MODE"],
    );
}

/// The wait-for graph covers relation and row locks together.
#[test]
fn a_deadlock_across_a_relation_lock_and_a_row_lock_is_detected() {
    let (db, mut c) = setup();
    table(&mut c);
    c.batch_execute("CREATE TABLE other (id int)").expect("setup");
    deadlock(
        &db,
        ["UPDATE t SET v = 'x' WHERE id = 1", "LOCK TABLE other IN SHARE MODE"],
        ["LOCK TABLE other IN ROW EXCLUSIVE MODE", "UPDATE t SET v = 'y' WHERE id = 1"],
    );
}

/// `LOCK TABLE` takes no snapshot, so at REPEATABLE READ a transaction that waited for the
/// lock reads what the holder committed meanwhile.
#[test]
fn lock_table_before_the_first_query_waits_before_the_snapshot() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    // Not even `SELECT pg_backend_pid()` may run in the transaction first: it takes the snapshot.
    let w = spawn_simple(db.connect(), "BEGIN ISOLATION LEVEL REPEATABLE READ; LOCK TABLE t IN ACCESS SHARE MODE");
    w.assert_waiting(&db);
    a.batch_execute("INSERT INTO t VALUES (3, 'c'); COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![]));
    let mut b = w.join();
    assert_eq!(ints(&mut b, "SELECT id FROM t ORDER BY id"), [1, 2, 3]);
    b.batch_execute("COMMIT").expect("COMMIT");
}
