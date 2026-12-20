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

// ---------------------------------------------------------------------------------------------
// Cancelling a wait

/// A statement waiting for a lock ends with 57014 ("canceling statement due to user request")
/// when a cancel request arrives on its connection, and its session goes on.
#[test]
fn a_cancel_request_ends_a_relation_lock_wait() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    let b = db.connect();
    let token = b.cancel_token();
    let w = spawn(b, "SELECT id FROM t");
    w.assert_waiting(&db);
    token.cancel_query(postgres::NoTls).expect("cancel request");
    assert_eq!(w.outcome(), Err("57014".to_owned()));
    let mut b = w.join();
    // The cancelled request left the queue: the holder's end lets the session read.
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(ints(&mut b, "SELECT id FROM t ORDER BY id"), [1, 2]);
}

/// `pg_cancel_backend` ends the wait the same way; on a backend that waits for nothing it
/// does nothing, and the next statement is not cancelled.
#[test]
fn pg_cancel_backend_ends_a_relation_lock_wait() {
    let (db, mut a) = setup();
    table(&mut a);
    let mut idle = db.connect();
    let idle_pid: i32 = idle.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
    assert!(a.query_one("SELECT pg_cancel_backend($1)", &[&idle_pid]).expect("cancel idle").get::<_, bool>(0));
    assert_eq!(ints(&mut idle, "SELECT id FROM t ORDER BY id"), [1, 2], "nothing was running to cancel");
    a.batch_execute("BEGIN; LOCK TABLE t IN ACCESS EXCLUSIVE MODE").expect("holder");
    let w = spawn(db.connect(), "SELECT id FROM t");
    w.assert_waiting(&db);
    let mut c = db.connect();
    assert!(c.query_one("SELECT pg_cancel_backend($1)", &[&w.pid]).expect("cancel").get::<_, bool>(0));
    assert_eq!(w.outcome(), Err("57014".to_owned()));
    let mut b = w.join();
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(ints(&mut b, "SELECT id FROM t ORDER BY id"), [1, 2]);
}

/// Row-lock and advisory-lock waits end on cancel as well.
#[test]
fn a_cancel_ends_row_lock_and_advisory_lock_waits() {
    let (db, mut a) = setup();
    table(&mut a);
    a.batch_execute("BEGIN; UPDATE t SET v = 'x' WHERE id = 1; SELECT pg_advisory_lock(42)").expect("holder");
    for sql in ["UPDATE t SET v = 'y' WHERE id = 1", "SELECT pg_advisory_lock(42)::text::int"] {
        let b = db.connect();
        let token = b.cancel_token();
        let w = spawn(b, sql);
        w.assert_waiting(&db);
        token.cancel_query(postgres::NoTls).expect("cancel request");
        assert_eq!(w.outcome(), Err("57014".to_owned()), "{sql}");
        w.join();
    }
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
}

// ---------------------------------------------------------------------------------------------
// Deadlocks through the wait queue

fn two_tables(c: &mut Client) {
    c.batch_execute("CREATE TABLE t (id int); CREATE TABLE u (id int)").expect("setup");
}

fn quick_deadlock_check(c: &mut Client) {
    c.batch_execute("SET deadlock_timeout = '100ms'").expect("SET");
}

/// Session 1 reads `t`; session 2 locks `u`; an ALTER TABLE on `t` waits for session 1; session
/// 2 reads `t` and queues behind the ALTER; session 1 reads `u` and waits for session 2. The
/// cycle (1, 2, ALTER) runs through session 2's place in the queue. PostgreSQL moves session
/// 2's read ahead of the ALTER, which does not conflict with what session 1 holds, so nobody
/// fails; the statements finish as the sessions end their transactions.
#[test]
fn a_cycle_that_runs_through_the_wait_queue_fails_nobody() {
    let (db, mut c) = setup();
    two_tables(&mut c);
    let (mut s1, mut s2, mut s3) = (db.connect(), db.connect(), db.connect());
    for s in [&mut s1, &mut s2, &mut s3] {
        quick_deadlock_check(s);
    }
    s1.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    s2.batch_execute("BEGIN; LOCK TABLE u IN ACCESS EXCLUSIVE MODE").expect("locker");
    let alter = spawn(s3, "ALTER TABLE t ADD COLUMN z int");
    alter.assert_waiting(&db);
    let read2 = spawn(s2, "SELECT * FROM t");
    read2.assert_waiting(&db);
    let read1 = spawn(s1, "SELECT * FROM u");
    read1.assert_waiting(&db);
    // The deadlock check moves the read ahead of the ALTER: it returns, session 1 still waits.
    assert_eq!(read2.outcome(), Ok(vec![]));
    assert!(read1.outcome_within(std::time::Duration::from_millis(300)).is_none(), "session 1 still waits for session 2");
    read2.join().batch_execute("ROLLBACK").expect("ROLLBACK 2");
    assert_eq!(read1.outcome(), Ok(vec![]));
    alter.assert_waiting(&db);
    read1.join().batch_execute("ROLLBACK").expect("ROLLBACK 1");
    assert_eq!(alter.outcome(), Ok(vec![]));
    alter.join();
}

/// The same setup where session 2 asks for a lock that conflicts with the one session 1
/// holds: sessions 1 and 2 wait for each other whatever the order of the queue. Postgres
/// also fails the ALTER, whose check finds that moving session 2 ahead of it leaves a
/// cycle; what must hold on both is that the deadlock is reported (one of sessions 1 and 2
/// fails with 40P01 at the latest), nothing hangs and the ALTER ends once they have.
#[test]
fn a_cycle_of_holders_next_to_a_queue_is_still_reported() {
    let (db, mut c) = setup();
    two_tables(&mut c);
    let (mut s1, mut s2, mut s3) = (db.connect(), db.connect(), db.connect());
    for s in [&mut s1, &mut s2, &mut s3] {
        quick_deadlock_check(s);
    }
    s1.batch_execute("BEGIN; SELECT * FROM t").expect("reader");
    s2.batch_execute("BEGIN; LOCK TABLE u IN ACCESS EXCLUSIVE MODE").expect("locker");
    let alter = spawn(s3, "ALTER TABLE t ADD COLUMN z int");
    alter.assert_waiting(&db);
    let read1 = spawn(s1, "SELECT * FROM u");
    read1.assert_waiting(&db);
    let lock2 = spawn(s2, "LOCK TABLE t IN ACCESS EXCLUSIVE MODE");
    let (o1, o2) = (read1.outcome(), lock2.outcome());
    let deadlock = || Err("40P01".to_owned());
    assert!(o1 == deadlock() || o2 == deadlock(), "{o1:?} {o2:?}");
    assert!([&o1, &o2].into_iter().all(|o| o.is_ok() || *o == deadlock()), "{o1:?} {o2:?}");
    read1.join().batch_execute("ROLLBACK").expect("ROLLBACK 1");
    lock2.join().batch_execute("ROLLBACK").expect("ROLLBACK 2");
    let altered = alter.outcome();
    assert!(altered == Ok(vec![]) || altered == deadlock(), "{altered:?}");
    alter.join();
}
