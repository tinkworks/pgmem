//! Writers that meet a row (or unique key) a concurrent transaction holds (#318, #208).
//!
//! An UPDATE, DELETE or `SELECT ... FOR UPDATE` waits for the holder's transaction to end.
//! At READ COMMITTED it then works on the newest row version and re-checks its WHERE;
//! REPEATABLE READ and SERIALIZABLE fail with 40001 instead. NOWAIT fails with 55P03, SKIP
//! LOCKED skips, and a deadlock fails one of its sessions with 40P01.
//!
//! "Waits" is observed as: the waiting statement has not returned 300 ms after it was sent.

use crate::support::{TestDb, expect_code, message, setup, sqlstate};
use postgres::Client;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::Duration;

/// How long a statement must stay blocked to count as waiting.
const BLOCKED: Duration = Duration::from_millis(300);
/// A generous cap on how long a released waiter takes to finish.
const RELEASED: Duration = Duration::from_secs(10);

fn ints(c: &mut Client, sql: &str) -> Vec<i32> {
    c.query(sql, &[]).expect(sql).iter().map(|r| r.get(0)).collect()
}

/// Runs `sql` on `c` in a thread; the receiver gets its outcome (rows of an int column, or
/// the SQLSTATE) and the handle gives the client back.
fn spawn(mut c: Client, sql: &'static str) -> (Receiver<Result<Vec<i32>, String>>, JoinHandle<Client>) {
    let (tx, rx) = channel();
    let h = std::thread::spawn(move || {
        let r = c.query(sql, &[]).map(|rows| rows.iter().map(|r| r.get(0)).collect()).map_err(|e| sqlstate(&e));
        tx.send(r).expect("send");
        c
    });
    (rx, h)
}

#[track_caller]
fn assert_waiting(rx: &Receiver<Result<Vec<i32>, String>>) {
    assert!(rx.recv_timeout(BLOCKED).is_err(), "the statement must wait for the lock holder");
}

fn item_table(c: &mut Client) {
    c.batch_execute("CREATE TABLE item (id int PRIMARY KEY, n int NOT NULL, state text NOT NULL DEFAULT 'free'); INSERT INTO item (id, n) VALUES (1, 1), (2, 2)")
        .expect("setup");
}

#[test]
fn an_update_waits_for_the_holder_then_updates_the_new_version() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET n = n + 10 WHERE id = 1").expect("A");
    let (rx, h) = spawn(db.connect(), "UPDATE item SET n = n * 2 WHERE id = 1 RETURNING n");
    assert_waiting(&rx);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![22]));
    h.join().expect("waiter");
    assert_eq!(ints(&mut a, "SELECT n FROM item ORDER BY id"), [22, 2]);
}

#[test]
fn a_waiting_update_rechecks_its_where_against_the_new_version() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET state = 'taken' WHERE id = 1").expect("A");
    let (rx, h) = spawn(db.connect(), "UPDATE item SET n = 100 WHERE state = 'free' RETURNING id");
    assert_waiting(&rx);
    a.batch_execute("COMMIT").expect("COMMIT");
    // Row 1 no longer matches; row 2 was never locked.
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![2]));
    h.join().expect("waiter");
    assert_eq!(ints(&mut a, "SELECT n FROM item ORDER BY id"), [1, 100]);
}

#[test]
fn a_waiting_delete_proceeds_when_the_holder_rolls_back() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let (rx, h) = spawn(db.connect(), "DELETE FROM item WHERE id = 1 RETURNING id");
    assert_waiting(&rx);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![1]));
    h.join().expect("waiter");
}

/// #208: `FOR UPDATE` blocks a second `FOR UPDATE` of the row; `FOR SHARE` blocks an UPDATE
/// but not another `FOR SHARE`.
#[test]
fn for_update_and_for_share_block_as_in_the_lock_matrix() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let (rx, h) = spawn(db.connect(), "SELECT n FROM item WHERE id = 1 FOR UPDATE");
    assert_waiting(&rx);
    a.batch_execute("UPDATE item SET n = 5 WHERE id = 1; COMMIT").expect("A writes");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![5]), "the waiter reads the committed version");
    h.join().expect("waiter");

    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 2 FOR SHARE").expect("A shares");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut b, "SELECT id FROM item WHERE id = 2 FOR SHARE"), [2], "FOR SHARE does not block FOR SHARE");
    b.batch_execute("COMMIT").expect("COMMIT");
    let (rx, h) = spawn(b, "UPDATE item SET n = 6 WHERE id = 2 RETURNING n");
    assert_waiting(&rx);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![6]));
    h.join().expect("waiter");
}

#[test]
fn skip_locked_skips_and_nowait_fails_with_55p03() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET n = 0 WHERE id = 1").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut b, "SELECT id FROM item ORDER BY id FOR UPDATE SKIP LOCKED"), [2]);
    let e = expect_code(b.batch_execute("SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT"), "55P03");
    assert_eq!(message(&e), "could not obtain lock on row in relation \"item\"");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");
    a.batch_execute("COMMIT").expect("COMMIT");
}

#[test]
fn lock_timeout_bounds_a_row_lock_wait() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '100ms'").expect("SET");
    let e = expect_code(b.batch_execute("UPDATE item SET n = 0 WHERE id = 1"), "55P03");
    assert_eq!(message(&e), "canceling statement due to lock timeout");
    a.batch_execute("COMMIT").expect("COMMIT");
}

/// An error aborts the transaction block and releases its row locks at once, before the
/// client's ROLLBACK; under a savepoint, only the locks taken since the savepoint.
#[test]
fn an_aborted_transaction_releases_its_row_locks_before_rollback() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '2s'").expect("SET");
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    expect_code(a.batch_execute("SELECT 1 / 0"), "22012");
    b.batch_execute("UPDATE item SET n = 0 WHERE id = 1").expect("not blocked by the aborted transaction");
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE; SAVEPOINT s; SELECT id FROM item WHERE id = 2 FOR UPDATE")
        .expect("A");
    expect_code(a.batch_execute("SELECT 1 / 0"), "22012");
    b.batch_execute("UPDATE item SET n = 0 WHERE id = 2").expect("the lock taken after the savepoint is gone");
    b.batch_execute("SET lock_timeout = '100ms'").expect("SET");
    expect_code(b.batch_execute("UPDATE item SET n = 0 WHERE id = 1"), "55P03");
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// Two sessions each lock a row the other then asks for: one gets 40P01, the other goes on.
fn deadlock(db: &TestDb, first: [&'static str; 2], second: [&'static str; 2]) {
    let start = Arc::new(Barrier::new(2));
    let run = |steps: [&'static str; 2]| {
        let mut c = db.connect();
        let start = Arc::clone(&start);
        std::thread::spawn(move || {
            c.batch_execute("SET deadlock_timeout = '50ms'; BEGIN").expect("BEGIN");
            c.batch_execute(steps[0]).expect("first lock");
            start.wait();
            let r = c.batch_execute(steps[1]).map_err(|e| (sqlstate(&e), message(&e)));
            c.batch_execute("ROLLBACK").expect("ROLLBACK");
            r
        })
    };
    let (a, b) = (run(first), run(second));
    let outcomes = [a.join().expect("A"), b.join().expect("B")];
    let failed: Vec<_> = outcomes.iter().filter_map(|o| o.as_ref().err()).collect();
    assert_eq!(failed, [&("40P01".to_owned(), "deadlock detected".to_owned())], "{outcomes:?}");
}

#[test]
fn a_row_lock_deadlock_fails_one_session_with_40p01() {
    let (db, mut c) = setup();
    item_table(&mut c);
    deadlock(
        &db,
        ["UPDATE item SET n = 0 WHERE id = 1", "UPDATE item SET n = 0 WHERE id = 2"],
        ["UPDATE item SET n = 0 WHERE id = 2", "UPDATE item SET n = 0 WHERE id = 1"],
    );
}

#[test]
fn a_deadlock_across_an_advisory_lock_and_a_row_lock_is_detected() {
    let (db, mut c) = setup();
    item_table(&mut c);
    deadlock(
        &db,
        ["SELECT pg_advisory_xact_lock(7)", "UPDATE item SET n = 0 WHERE id = 1"],
        ["UPDATE item SET n = 0 WHERE id = 1", "SELECT pg_advisory_xact_lock(7)"],
    );
}

/// REPEATABLE READ waits too, then fails with 40001 because the holder committed a change.
#[test]
fn repeatable_read_waits_then_fails_with_40001() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ").expect("BEGIN");
    assert_eq!(ints(&mut b, "SELECT n FROM item WHERE id = 1"), [1]);
    a.batch_execute("BEGIN; UPDATE item SET n = 7 WHERE id = 1").expect("A");
    let (rx, h) = spawn(b, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    assert_waiting(&rx);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Err("40001".to_owned()));
    h.join().expect("waiter").batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// A plain INSERT of a key another transaction inserted waits, then fails at the INSERT.
#[test]
fn a_second_inserter_of_a_key_waits_then_fails_with_23505() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE u (k int PRIMARY KEY)").expect("setup");
    a.batch_execute("BEGIN; INSERT INTO u VALUES (1)").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let (rx, h) = spawn(b, "INSERT INTO u VALUES (1) RETURNING k");
    assert_waiting(&rx);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Err("23505".to_owned()));
    h.join().expect("waiter").batch_execute("ROLLBACK").expect("ROLLBACK");
    // When the first inserter rolls back, the waiter inserts.
    a.batch_execute("BEGIN; INSERT INTO u VALUES (2)").expect("A");
    let (rx, h) = spawn(db.connect(), "INSERT INTO u VALUES (2) RETURNING k");
    assert_waiting(&rx);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(rx.recv_timeout(RELEASED).expect("released"), Ok(vec![2]));
    h.join().expect("waiter");
}

const JOBS: i32 = 30;
const CLAIMERS: usize = 8;

/// rust-build's job claim under contention: every job is claimed once, no claimer fails.
fn claim_race(claim: &'static str) {
    let (db, mut c) = setup();
    c.batch_execute(&format!(
        "CREATE TABLE job (id int PRIMARY KEY, priority int NOT NULL, state text NOT NULL DEFAULT 'available');
         INSERT INTO job (id, priority) SELECT g, g % 4 FROM generate_series(1, {JOBS}) g"
    ))
    .expect("setup");
    let start = Barrier::new(CLAIMERS);
    let claimed: Vec<Vec<i32>> = std::thread::scope(|s| {
        let handles: Vec<_> = (0..CLAIMERS)
            .map(|_| {
                let (db, start) = (&db, &start);
                s.spawn(move || {
                    let mut c = db.connect();
                    start.wait();
                    let mut mine = Vec::new();
                    loop {
                        let got = ints(&mut c, claim);
                        if got.is_empty() {
                            return mine;
                        }
                        mine.extend(got);
                    }
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("claimer")).collect()
    });
    let mut all: Vec<i32> = claimed.concat();
    all.sort_unstable();
    assert_eq!(all, (1..=JOBS).collect::<Vec<_>>(), "each job claimed exactly once");
    assert_eq!(ints(&mut c, "SELECT count(*)::int4 FROM job WHERE state = 'running'"), [JOBS]);
}

#[test]
fn concurrent_job_claims_with_a_skip_locked_subquery_are_exclusive() {
    claim_race(
        "UPDATE job SET state = 'running' WHERE id = (SELECT id FROM job WHERE state = 'available' ORDER BY priority, id LIMIT 1 FOR UPDATE SKIP LOCKED) RETURNING id",
    );
}

#[test]
fn concurrent_job_claims_with_a_skip_locked_cte_are_exclusive() {
    claim_race(
        "WITH next AS (SELECT id FROM job WHERE state = 'available' ORDER BY priority, id LIMIT 3 FOR UPDATE SKIP LOCKED)
         UPDATE job SET state = 'running' FROM next WHERE job.id = next.id RETURNING job.id",
    );
}

/// Pin of a known difference (DESIGN.md): after the wait, pgmem reruns the whole statement on
/// a fresh snapshot, so it also sees a row committed meanwhile. Postgres re-checks only the
/// row it waited for and keeps the rest of its snapshot.
#[test]
fn a_restarted_statement_sees_rows_committed_while_it_waited() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET n = n + 1 WHERE id = 1").expect("A");
    let (rx, h) = spawn(db.connect(), "UPDATE item SET state = 'seen' RETURNING id");
    assert_waiting(&rx);
    db.connect().batch_execute("INSERT INTO item (id, n) VALUES (3, 3)").expect("concurrent INSERT");
    a.batch_execute("COMMIT").expect("COMMIT");
    let mut updated = rx.recv_timeout(RELEASED).expect("released").expect("UPDATE");
    updated.sort_unstable();
    h.join().expect("waiter");
    if db.is_real_postgres() {
        assert_eq!(updated, [1, 2]);
    } else {
        assert_eq!(updated, [1, 2, 3]);
    }
}

/// Pin: one session never waits for its own locks or keys, and its errors are unchanged.
#[test]
fn single_session_locking_is_unchanged() {
    let (_db, mut c) = setup();
    item_table(&mut c);
    c.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut c, "SELECT id FROM item WHERE id = 1 FOR UPDATE"), [1]);
    assert_eq!(ints(&mut c, "SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT"), [1]);
    assert_eq!(ints(&mut c, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n"), [2]);
    assert_eq!(ints(&mut c, "DELETE FROM item WHERE id = 1 RETURNING id"), [1]);
    assert_eq!(ints(&mut c, "INSERT INTO item (id, n) VALUES (1, 9) RETURNING n"), [9]);
    expect_code(c.batch_execute("INSERT INTO item (id, n) VALUES (1, 9)"), "23505");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(ints(&mut c, "INSERT INTO item (id, n) VALUES (2, 0) ON CONFLICT (id) DO UPDATE SET n = item.n + 40 RETURNING n"), [42]);
    assert_eq!(ints(&mut c, "SELECT n FROM item ORDER BY id"), [1, 42]);
}

/// pgmem only: on a current-thread runtime a lock wait could never end (the holder's
/// connection runs on the same thread), so it fails at once with a clear error.
#[test]
fn a_current_thread_runtime_fails_a_lock_wait_at_once() {
    if TestDb::new().is_real_postgres() {
        return;
    }
    let db = Arc::new(pgmem_storage::Database::new());
    let shared = Arc::new(pgmem_wire::Shared::new(db, Arc::new(pgmem_exec::ServerClock::default())));
    let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
    listener.set_nonblocking(true).expect("nonblocking");
    let port = listener.local_addr().expect("addr").port();
    let (stop, rx) = tokio::sync::watch::channel(false);
    let server = std::thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread().enable_io().build().expect("runtime");
        rt.block_on(async move {
            let l = tokio::net::TcpListener::from_std(listener).expect("listener");
            pgmem_wire::serve(l, shared, rx).await;
        });
    });
    let conninfo = format!("host=127.0.0.1 port={port} user=pgmem");
    let mut a = Client::connect(&conninfo, postgres::NoTls).expect("connect A");
    let mut b = Client::connect(&conninfo, postgres::NoTls).expect("connect B");
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let e = expect_code(b.batch_execute("UPDATE item SET n = 0 WHERE id = 1"), "0A000");
    assert_eq!(message(&e), "pgmem cannot wait for a lock held by another session on a current-thread tokio runtime");
    assert_eq!(ints(&mut b, "SELECT id FROM item FOR UPDATE SKIP LOCKED"), [2], "SKIP LOCKED never waits");
    a.batch_execute("COMMIT").expect("COMMIT");
    b.batch_execute("UPDATE item SET n = 0 WHERE id = 1").expect("free once released");
    drop((a, b));
    stop.send(true).expect("stop");
    server.join().expect("server");
}
