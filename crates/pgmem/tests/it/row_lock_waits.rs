//! Writers that meet a row (or unique key) a concurrent transaction holds (#318, #208).
//!
//! An UPDATE, DELETE or `SELECT ... FOR UPDATE` waits for the holder's transaction to end.
//! At READ COMMITTED it then works on the newest row version and re-checks its WHERE;
//! REPEATABLE READ and SERIALIZABLE fail with 40001 instead. NOWAIT fails with 55P03, SKIP
//! LOCKED skips, and a deadlock fails one of its sessions with 40P01.
//!
//! A wait is observed, not assumed: the waiter shows in `pg_locks` with `granted = false`
//! while its statement has not returned, and only then does the holder end its transaction.

use crate::support::{TestDb, expect_code, message, setup, sqlstate};
use postgres::Client;
use std::sync::mpsc::{Receiver, channel};
use std::sync::{Arc, Barrier};
use std::thread::JoinHandle;
use std::time::Duration;

/// A generous cap on how long a session takes to start waiting, or to finish once released.
pub(crate) const RELEASED: Duration = Duration::from_secs(10);

pub(crate) fn ints(c: &mut Client, sql: &str) -> Vec<i32> {
    c.query(sql, &[]).expect(sql).iter().map(|r| r.get(0)).collect()
}

/// A statement running on its own connection in a thread.
pub(crate) struct Waiter {
    /// Its outcome: rows of an int column, or the SQLSTATE.
    rx: Receiver<Result<Vec<i32>, String>>,
    handle: JoinHandle<Client>,
    pub(crate) pid: i32,
}

/// Runs `sql` on `c` in a thread.
pub(crate) fn spawn(c: Client, sql: &'static str) -> Waiter {
    spawn_with(c, sql, |c, sql| c.query(sql, &[]).map(|rows| rows.iter().map(|r| r.get(0)).collect()))
}

/// Runs `sql` through the simple query protocol, which analyzes and runs it in one go (the
/// extended protocol describes the statement first, before it waits for anything).
pub(crate) fn spawn_simple(c: Client, sql: &'static str) -> Waiter {
    spawn_with(c, sql, |c, sql| {
        let rows = c.simple_query(sql)?;
        Ok(rows
            .iter()
            .filter_map(|m| match m {
                postgres::SimpleQueryMessage::Row(r) => r.get(0).and_then(|v| v.parse().ok()),
                _ => None,
            })
            .collect())
    })
}

pub(crate) fn spawn_with(
    mut c: Client,
    sql: &'static str,
    run: impl FnOnce(&mut Client, &'static str) -> Result<Vec<i32>, postgres::Error> + Send + 'static,
) -> Waiter {
    let pid: i32 = c.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0);
    let (tx, rx) = channel();
    let handle = std::thread::spawn(move || {
        tx.send(run(&mut c, sql).map_err(|e| sqlstate(&e))).expect("send");
        c
    });
    Waiter { rx, handle, pid }
}

/// Polls `pg_locks` from a separate connection until backend `pid` waits for a lock.
pub(crate) fn wait_until_blocked(db: &TestDb, pid: i32) {
    let mut observer = db.connect();
    let start = std::time::Instant::now();
    loop {
        let waiting: i64 =
            observer.query_one("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted", &[&pid]).expect("pg_locks").get(0);
        if waiting > 0 {
            return;
        }
        assert!(start.elapsed() < RELEASED, "backend {pid} never waited for a lock");
        std::thread::sleep(Duration::from_millis(5));
    }
}

impl Waiter {
    /// Asserts the statement is blocked on a lock: listed as waiting, and not returned.
    #[track_caller]
    pub(crate) fn assert_waiting(&self, db: &TestDb) {
        wait_until_blocked(db, self.pid);
        assert!(self.rx.try_recv().is_err(), "the statement must still be waiting");
    }

    pub(crate) fn outcome(&self) -> Result<Vec<i32>, String> {
        self.rx.recv_timeout(RELEASED).expect("the waiter finishes once released")
    }

    /// The outcome if the statement returns within `wait`; None while it is still running.
    pub(crate) fn outcome_within(&self, wait: Duration) -> Option<Result<Vec<i32>, String>> {
        self.rx.recv_timeout(wait).ok()
    }

    pub(crate) fn join(self) -> Client {
        self.handle.join().expect("waiter")
    }
}

pub(crate) fn item_table(c: &mut Client) {
    c.batch_execute("CREATE TABLE item (id int PRIMARY KEY, n int NOT NULL, state text NOT NULL DEFAULT 'free'); INSERT INTO item (id, n) VALUES (1, 1), (2, 2)")
        .expect("setup");
}

#[test]
fn an_update_waits_for_the_holder_then_updates_the_new_version() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET n = n + 10 WHERE id = 1").expect("A");
    let w = spawn(db.connect(), "UPDATE item SET n = n * 2 WHERE id = 1 RETURNING n");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![22]));
    w.join();
    assert_eq!(ints(&mut a, "SELECT n FROM item ORDER BY id"), [22, 2]);
}

#[test]
fn pg_locks_identifies_row_and_transactionid_waits() {
    let (db, mut holder) = setup();
    item_table(&mut holder);
    holder.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("holder");
    let waiter = spawn(db.connect(), "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    let pid = waiter.pid;
    waiter.assert_waiting(&db);

    let mut observer = db.connect();
    let tuple = observer
        .query_one("SELECT relation::regclass::text, granted, mode FROM pg_locks WHERE pid = $1 AND locktype = 'tuple'", &[&pid])
        .expect("tuple waiter row");
    assert_eq!(tuple.get::<_, String>(0), "item");
    // PostgreSQL reports this tuple lock granted for an UPDATE waiter behind FOR UPDATE;
    // the wait is on the transactionid row. pgmem reports it ungranted, so don't assert the flag.
    // This is a non-key UPDATE, hence NoKeyUpdate.
    assert_eq!(tuple.get::<_, String>(2), "ExclusiveLock");
    let xid = observer
        .query_one(
            "SELECT (transactionid::text <> '0'), (database IS NULL) FROM pg_locks WHERE pid = $1 AND locktype = 'transactionid' AND NOT granted",
            &[&pid],
        )
        .expect("transaction waiter row");
    assert!(xid.get::<_, bool>(0));
    assert!(xid.get::<_, bool>(1));

    holder.batch_execute("COMMIT").expect("release");
    assert_eq!(waiter.outcome(), Ok(vec![2]));
    waiter.join();
    let remaining: i64 = observer.query_one("SELECT count(*) FROM pg_locks WHERE pid = $1 AND NOT granted", &[&pid]).expect("count").get(0);
    assert_eq!(remaining, 0);
}

#[test]
fn a_waiting_update_rechecks_its_where_against_the_new_version() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET state = 'taken' WHERE id = 1").expect("A");
    let w = spawn(db.connect(), "UPDATE item SET n = 100 WHERE state = 'free' RETURNING id");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    // Row 1 no longer matches; row 2 was never locked.
    assert_eq!(w.outcome(), Ok(vec![2]));
    w.join();
    assert_eq!(ints(&mut a, "SELECT n FROM item ORDER BY id"), [1, 100]);
}

#[test]
fn a_waiting_delete_proceeds_when_the_holder_rolls_back() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let w = spawn(db.connect(), "DELETE FROM item WHERE id = 1 RETURNING id");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
}

/// #224: MERGE locks the rows it changes, works on their new versions and leaves the rest alone.
#[test]
fn a_waiting_merge_works_on_the_new_version() {
    const MERGE: &str = "MERGE INTO item USING (VALUES (1), (2)) s (i) ON id = i
         WHEN MATCHED AND state = 'free' THEN UPDATE SET n = item.n * 2 WHEN MATCHED THEN DELETE
         WHEN NOT MATCHED THEN INSERT VALUES (i, -1) RETURNING n";
    // Changed, changed so that another clause applies, deleted.
    for (change, left) in [
        ("UPDATE item SET n = 50 WHERE id = 1", vec![100, 4]),
        ("UPDATE item SET state = 'taken' WHERE id = 1", vec![4]),
        ("DELETE FROM item WHERE id = 1", vec![-1, 4]),
    ] {
        let (db, mut a) = setup();
        item_table(&mut a);
        a.batch_execute(&format!("BEGIN; {change}")).expect(change);
        let w = spawn(db.connect(), MERGE);
        w.assert_waiting(&db);
        a.batch_execute("COMMIT").expect("COMMIT");
        assert_eq!(w.outcome().map(|rows| rows.len()), Ok(2), "{change}");
        w.join();
        assert_eq!(ints(&mut a, "SELECT n FROM item ORDER BY id"), left, "{change}");
    }
}

#[test]
fn a_merge_locks_only_the_rows_it_changes() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute(
        "BEGIN; MERGE INTO item USING (VALUES (1), (2)) s (i) ON id = i
         WHEN MATCHED AND i = 1 THEN UPDATE SET n = 5 WHEN MATCHED THEN DO NOTHING",
    )
    .expect("MERGE");
    let mut b = db.connect();
    assert_eq!(ints(&mut b, "SELECT id FROM item ORDER BY id FOR UPDATE SKIP LOCKED"), [2]);
    assert_eq!(ints(&mut b, "SELECT id FROM item ORDER BY id FOR KEY SHARE SKIP LOCKED"), [1, 2]);
    expect_code(b.query("SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT", &[]), "55P03");
}

/// #478: sessions that wait for one row get it in the order they came.
#[test]
fn a_freed_row_goes_to_its_waiters_in_order() {
    let (db, mut holder) = setup();
    item_table(&mut holder);
    holder.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("holder");
    let mut line: std::collections::VecDeque<Waiter> = (0..5)
        .map(|_| {
            let mut c = db.connect();
            c.batch_execute("BEGIN").expect("BEGIN");
            let w = spawn(c, "SELECT id FROM item WHERE id = 1 FOR UPDATE");
            w.assert_waiting(&db);
            w
        })
        .collect();
    while let Some(next) = line.pop_front() {
        holder.batch_execute("COMMIT").expect("COMMIT");
        assert_eq!(next.outcome(), Ok(vec![1]));
        line.iter().for_each(|w| w.assert_waiting(&db));
        holder = next.join();
    }
    holder.batch_execute("COMMIT").expect("COMMIT");
}

/// Row 1 of `item`, which `change` changes in an open transaction while `b` and then `c` wait to
/// update it, each in a transaction (`c` at `isolation`) that stays open. Then the change is committed.
fn two_waiters_after(change: &str, isolation: &str) -> (TestDb, Waiter, Waiter) {
    let (db, mut a) = setup();
    item_table(&mut a);
    let (mut b, mut c) = (db.connect(), db.connect());
    b.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute(&format!("BEGIN ISOLATION LEVEL {isolation}")).expect("BEGIN");
    assert_eq!(ints(&mut c, "SELECT id FROM item WHERE id = 1"), [1]);
    a.batch_execute("BEGIN").expect("BEGIN");
    a.batch_execute(change).expect(change);
    let b = spawn(b, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    b.assert_waiting(&db);
    let c = spawn(c, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    c.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    (db, b, c)
}

/// #484 review: a waiter behind another one doesn't wait for that one when the holder replaced the
/// row: at REPEATABLE READ it fails at once.
#[test]
fn a_replaced_row_fails_a_later_repeatable_read_waiter_at_once() {
    let (_db, b, c) = two_waiters_after("UPDATE item SET n = 7 WHERE id = 1", "REPEATABLE READ");
    assert_eq!(b.outcome(), Ok(vec![8]));
    assert_eq!(c.outcome(), Err("40001".to_owned()));
    b.join().batch_execute("COMMIT").expect("COMMIT");
    c.join().batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// ... at READ COMMITTED both go on to the new version. The first one is ahead, but nothing keeps
/// the other from being faster, in Postgres either. Who comes second waits for the first there.
#[test]
fn a_replaced_row_moves_every_read_committed_waiter_to_the_new_version() {
    let (db, b, c) = two_waiters_after("UPDATE item SET n = 7 WHERE id = 1", "READ COMMITTED");
    let start = std::time::Instant::now();
    let (outcome, first, second) = loop {
        if let Some(r) = b.outcome_within(Duration::from_millis(5)) {
            break (r, b, c);
        }
        if let Some(r) = c.outcome_within(Duration::from_millis(5)) {
            break (r, c, b);
        }
        assert!(start.elapsed() < RELEASED, "neither got the row");
    };
    assert_eq!(outcome, Ok(vec![8]));
    second.assert_waiting(&db);
    first.join().batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(second.outcome(), Ok(vec![8]), "from the version the first left as it was");
    second.join().batch_execute("COMMIT").expect("COMMIT");
}

/// ... and nobody waits for a deleted row.
#[test]
fn a_deleted_row_ends_the_wait_of_a_later_waiter_at_once() {
    for (isolation, outcome) in [("READ COMMITTED", Ok(vec![])), ("REPEATABLE READ", Err("40001".to_owned()))] {
        let (_db, b, c) = two_waiters_after("DELETE FROM item WHERE id = 1", isolation);
        assert_eq!(b.outcome(), Ok(vec![]), "{isolation}");
        assert_eq!(c.outcome(), outcome, "{isolation}");
        b.join().batch_execute("COMMIT").expect("COMMIT");
        c.join().batch_execute("ROLLBACK").expect("ROLLBACK");
    }
}

/// #484 review: the same when the row is replaced first and deleted then. Three sessions delete a
/// row whose update they waited for: one gets it, and the others end when that one commits.
#[test]
fn a_deleted_row_ends_the_waits_that_followed_it() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET n = 7 WHERE id = 1").expect("A");
    let mut waiters: Vec<Waiter> = (0..3)
        .map(|_| {
            let mut c = db.connect();
            c.batch_execute("BEGIN").expect("BEGIN");
            let w = spawn(c, "DELETE FROM item WHERE id = 1 RETURNING n");
            w.assert_waiting(&db);
            w
        })
        .collect();
    a.batch_execute("COMMIT").expect("COMMIT");
    let start = std::time::Instant::now();
    let (first, outcome) = loop {
        if let Some(found) = waiters.iter().enumerate().find_map(|(i, w)| Some((i, w.outcome_within(Duration::from_millis(5))?))) {
            break found;
        }
        assert!(start.elapsed() < RELEASED, "nobody got the row");
    };
    assert_eq!(outcome, Ok(vec![7]));
    let mut first = waiters.remove(first).join();
    waiters.iter().for_each(|w| w.assert_waiting(&db));
    first.batch_execute("COMMIT").expect("COMMIT");
    // Both, while neither transaction ends.
    waiters.iter().for_each(|w| assert_eq!(w.outcome(), Ok(vec![])));
    for w in waiters {
        w.join().batch_execute("COMMIT").expect("COMMIT");
    }
}

/// NOWAIT and SKIP LOCKED at REPEATABLE READ fail with 40001 on a version that was replaced, even
/// when a session that had waited for it goes on in its transaction.
#[test]
fn nowait_and_skip_locked_fail_with_40001_on_a_replaced_version() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut readers = ["NOWAIT", "SKIP LOCKED"].map(|option| {
        let mut c = db.connect();
        c.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ").expect("BEGIN");
        assert_eq!(ints(&mut c, "SELECT n FROM item WHERE id = 1"), [1]);
        (c, option)
    });
    a.batch_execute("BEGIN; UPDATE item SET n = 7 WHERE id = 1").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let b = spawn(b, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    b.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(b.outcome(), Ok(vec![8]));
    for (c, option) in &mut readers {
        expect_code(c.batch_execute(&format!("SELECT id FROM item WHERE id = 1 FOR UPDATE {option}")), "40001");
    }
    // The new version is b's.
    expect_code(a.batch_execute("SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT"), "55P03");
    assert_eq!(ints(&mut a, "SELECT id FROM item FOR UPDATE SKIP LOCKED"), [2]);
    b.join().batch_execute("COMMIT").expect("COMMIT");
}

/// An UPDATE that waited locks the new version before it checks its WHERE again, and keeps the
/// lock when the row no longer matches.
#[test]
fn a_waiter_locks_the_new_version_even_if_its_where_no_longer_matches() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET state = 'taken' WHERE id = 1").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let b = spawn(b, "UPDATE item SET n = 0 WHERE id = 1 AND state = 'free' RETURNING n");
    b.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(b.outcome(), Ok(vec![]));
    expect_code(a.batch_execute("SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT"), "55P03");
    b.join().batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(ints(&mut a, "SELECT id FROM item WHERE id = 1 FOR UPDATE NOWAIT"), [1]);
}

/// #208: `FOR UPDATE` blocks a second `FOR UPDATE` of the row; `FOR SHARE` blocks an UPDATE
/// but not another `FOR SHARE`.
#[test]
fn for_update_and_for_share_block_as_in_the_lock_matrix() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let w = spawn(db.connect(), "SELECT n FROM item WHERE id = 1 FOR UPDATE");
    w.assert_waiting(&db);
    a.batch_execute("UPDATE item SET n = 5 WHERE id = 1; COMMIT").expect("A writes");
    assert_eq!(w.outcome(), Ok(vec![5]), "the waiter reads the committed version");
    w.join();

    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 2 FOR SHARE").expect("A shares");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut b, "SELECT id FROM item WHERE id = 2 FOR SHARE"), [2], "FOR SHARE does not block FOR SHARE");
    b.batch_execute("COMMIT").expect("COMMIT");
    let w = spawn(b, "UPDATE item SET n = 6 WHERE id = 2 RETURNING n");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![6]));
    w.join();
}

/// The four row lock strengths, weakest first, and for each the strengths it conflicts with
/// (indexes into the list): the row-level conflict table of the Postgres manual.
const ROW_MODES: [&str; 4] = ["KEY SHARE", "SHARE", "NO KEY UPDATE", "UPDATE"];
const ROW_CONFLICTS: [&[usize]; 4] = [&[3], &[2, 3], &[1, 2, 3], &[0, 1, 2, 3]];

/// #208: every pair of `SELECT ... FOR <mode>` locks conflicts as the manual says; NOWAIT
/// sees the same conflicts a wait does.
#[test]
fn the_four_row_lock_modes_conflict_as_in_the_postgres_matrix() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    for (held, held_mode) in ROW_MODES.iter().enumerate() {
        a.batch_execute(&format!("BEGIN; SELECT id FROM item WHERE id = 1 FOR {held_mode}")).expect("holder");
        for (wanted, wanted_mode) in ROW_MODES.iter().enumerate() {
            b.batch_execute("BEGIN").expect("BEGIN");
            let r = b.batch_execute(&format!("SELECT id FROM item WHERE id = 1 FOR {wanted_mode} NOWAIT"));
            if ROW_CONFLICTS[wanted].contains(&held) {
                let e = expect_code(r, "55P03");
                assert_eq!(message(&e), "could not obtain lock on row in relation \"item\"", "{held_mode} held, {wanted_mode} wanted");
            } else {
                r.unwrap_or_else(|e| panic!("{held_mode} held, {wanted_mode} wanted: {e}"));
            }
            b.batch_execute("ROLLBACK").expect("ROLLBACK");
        }
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
}

/// The implicit row locks: an UPDATE that leaves the key alone takes FOR NO KEY UPDATE, an
/// UPDATE of a key column and a DELETE take FOR UPDATE.
#[test]
fn update_and_delete_take_the_row_lock_postgres_gives_them() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    let conflicts_with_key_share = |a: &mut Client, b: &mut Client, sql: &str| {
        a.batch_execute(&format!("BEGIN; {sql}")).expect("holder");
        b.batch_execute("BEGIN").expect("BEGIN");
        let r = b.batch_execute("SELECT id FROM item WHERE id = 1 FOR KEY SHARE NOWAIT");
        b.batch_execute("ROLLBACK").expect("ROLLBACK");
        a.batch_execute("ROLLBACK").expect("ROLLBACK");
        r.is_err()
    };
    assert!(!conflicts_with_key_share(&mut a, &mut b, "UPDATE item SET n = 5 WHERE id = 1"), "FOR NO KEY UPDATE lets FOR KEY SHARE in");
    assert!(conflicts_with_key_share(&mut a, &mut b, "UPDATE item SET id = 10 WHERE id = 1"), "a key update locks like FOR UPDATE");
    assert!(conflicts_with_key_share(&mut a, &mut b, "DELETE FROM item WHERE id = 1"), "DELETE locks like FOR UPDATE");
}

/// Waiting follows the same matrix: FOR NO KEY UPDATE waits for FOR SHARE but not for FOR
/// KEY SHARE, and FOR UPDATE waits for FOR KEY SHARE.
#[test]
fn for_no_key_update_and_for_key_share_wait_as_in_the_matrix() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR KEY SHARE").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut b, "SELECT id FROM item WHERE id = 1 FOR NO KEY UPDATE"), [1], "no wait for FOR KEY SHARE");
    b.batch_execute("COMMIT").expect("COMMIT");
    let w = spawn(b, "SELECT id FROM item WHERE id = 1 FOR UPDATE");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1]));
    let b = w.join();
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR SHARE").expect("A shares");
    let w = spawn(b, "SELECT id FROM item WHERE id = 1 FOR NO KEY UPDATE");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
}

/// `FOR <mode> OF alias` locks only the rows of the named table of a join.
#[test]
fn of_alias_locks_only_the_named_table() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("CREATE TABLE note (id int PRIMARY KEY, item_id int NOT NULL, body text); INSERT INTO note VALUES (1, 1, 'x')")
        .expect("setup");
    a.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(ints(&mut a, "SELECT n.id FROM item i JOIN note n ON n.item_id = i.id FOR SHARE OF n"), [1]);
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    assert_eq!(
        ints(&mut b, "SELECT i.id FROM item i JOIN note n ON n.item_id = i.id FOR UPDATE OF i NOWAIT"),
        [1],
        "the item row is not locked"
    );
    expect_code(b.batch_execute("SELECT n.id FROM item i JOIN note n ON n.item_id = i.id FOR UPDATE OF n NOWAIT"), "55P03");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");
    // An UPDATE of the locked note waits for FOR SHARE; an UPDATE of the item does not.
    let mut c = db.connect();
    c.batch_execute("UPDATE item SET n = 9 WHERE id = 1").expect("not locked");
    let w = spawn(c, "UPDATE note SET body = 'y' WHERE id = 1 RETURNING id");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
}

/// #208: an UPDATE of a parent row, taken as a lock, serializes the sessions that do it.
#[test]
fn updating_a_parent_row_serializes_writers() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; UPDATE item SET state = 'locked' WHERE id = 1").expect("A");
    let w = spawn(db.connect(), "UPDATE item SET state = 'second' WHERE id = 1 AND state = 'free' RETURNING id");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![]), "the waiter re-checks its WHERE against the committed row and skips it");
    w.join();
    assert_eq!(ints(&mut a, "SELECT count(*)::int FROM item WHERE state = 'locked'"), [1]);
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
pub(crate) fn deadlock(db: &TestDb, first: [&'static str; 2], second: [&'static str; 2]) {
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

/// #208: advisory locks wait as Postgres' do: shared locks share, an exclusive one waits for
/// every holder, a transaction-level lock goes at COMMIT and a session-level one at unlock,
/// and the `try_` variants answer false instead of waiting.
#[test]
fn advisory_locks_wait_and_try_variants_return_false() {
    let (db, mut a) = setup();
    let one = |c: &mut Client, sql: &str| -> bool { c.query_one(sql, &[]).expect(sql).get(0) };
    // Transaction-level: exclusive blocks shared and exclusive; released at COMMIT.
    a.batch_execute("BEGIN; SELECT pg_advisory_xact_lock(5)").expect("A");
    let mut b = db.connect();
    assert!(!one(&mut b, "SELECT pg_try_advisory_xact_lock_shared(5)"));
    assert!(!one(&mut b, "SELECT pg_try_advisory_lock(5)"));
    let shared = spawn(b, "SELECT 1 FROM pg_advisory_xact_lock_shared(5)");
    shared.assert_waiting(&db);
    let exclusive = spawn(db.connect(), "SELECT 1 FROM pg_advisory_xact_lock(5)");
    exclusive.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    // The shared requester ends its statement; its autocommit transaction ends at once and
    // releases the lock, which lets the exclusive one in.
    assert_eq!(shared.outcome(), Ok(vec![1]));
    assert_eq!(exclusive.outcome(), Ok(vec![1]));
    let mut b = shared.join();
    exclusive.join();
    // Shared locks share; an exclusive request waits for all of them.
    a.batch_execute("BEGIN; SELECT pg_advisory_xact_lock_shared(6)").expect("A shares");
    b.batch_execute("BEGIN; SELECT pg_advisory_xact_lock_shared(6)").expect("B shares");
    let mut c = db.connect();
    assert!(!one(&mut c, "SELECT pg_try_advisory_xact_lock(6)"));
    assert!(one(&mut c, "SELECT pg_try_advisory_xact_lock_shared(6)"));
    c.batch_execute("SELECT pg_advisory_unlock_all()").expect("unlock");
    let w = spawn(c, "SELECT 1 FROM pg_advisory_xact_lock(6)");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    w.assert_waiting(&db);
    b.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
    // Session-level: held across transactions until unlocked.
    a.batch_execute("SELECT pg_advisory_lock(7)").expect("session lock");
    a.batch_execute("BEGIN; ROLLBACK").expect("transactions end");
    let mut b = db.connect();
    assert!(!one(&mut b, "SELECT pg_try_advisory_lock(7)"));
    let w = spawn(b, "SELECT 1 FROM pg_advisory_lock(7)");
    w.assert_waiting(&db);
    assert!(one(&mut a, "SELECT pg_advisory_unlock(7)"));
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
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
    let w = spawn(b, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Err("40001".to_owned()));
    w.join().batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// A plain INSERT of a key another transaction inserted waits, then fails at the INSERT.
#[test]
fn a_second_inserter_of_a_key_waits_then_fails_with_23505() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE u (k int PRIMARY KEY)").expect("setup");
    a.batch_execute("BEGIN; INSERT INTO u VALUES (1)").expect("A");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let w = spawn(b, "INSERT INTO u VALUES (1) RETURNING k");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Err("23505".to_owned()));
    w.join().batch_execute("ROLLBACK").expect("ROLLBACK");
    // When the first inserter rolls back, the waiter inserts.
    a.batch_execute("BEGIN; INSERT INTO u VALUES (2)").expect("A");
    let w = spawn(db.connect(), "INSERT INTO u VALUES (2) RETURNING k");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(w.outcome(), Ok(vec![2]));
    w.join();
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
    let w = spawn(db.connect(), "UPDATE item SET state = 'seen' RETURNING id");
    w.assert_waiting(&db);
    db.connect().batch_execute("INSERT INTO item (id, n) VALUES (3, 3)").expect("concurrent INSERT");
    a.batch_execute("COMMIT").expect("COMMIT");
    let mut updated = w.outcome().expect("UPDATE");
    updated.sort_unstable();
    w.join();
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

/// Runs `sql` on `c` in a thread and returns its outcome, failing the test if it does not
/// finish (a statement that restarts forever).
fn finishes(c: Client, sql: &'static str) -> (Result<Vec<i32>, String>, Client) {
    let w = spawn(c, sql);
    let r = w.outcome();
    (r, w.join())
}

/// #318 review, finding 1, as Postgres 18 behaves (CI `postgres-fidelity` on 34c1233): a
/// data-modifying WITH that nothing reads runs after the main statement, so the main
/// statement changes the row and the WITH then finds it self-modified and skips it. pgmem
/// used to run the WITH first and then restart forever on the row it had changed.
#[test]
fn a_with_query_nothing_reads_runs_after_the_main_statement() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (10, 0)").expect("setup");
    c.batch_execute("BEGIN; INSERT INTO t VALUES (1, 0), (2, 0)").expect("own rows");
    let (r, c) = finishes(c, "WITH d AS (DELETE FROM t WHERE id = 1 RETURNING id) UPDATE t SET v = 1 WHERE id = 1 RETURNING id");
    assert_eq!(r, Ok(vec![1]), "the UPDATE runs first; the WITH's DELETE skips the replaced row");
    let (r, c) = finishes(c, "WITH d AS (UPDATE t SET v = 5 WHERE id = 2 RETURNING id) SELECT id FROM t WHERE id = 2 FOR UPDATE");
    assert_eq!(r, Ok(vec![2]), "the SELECT locks the row; the WITH then updates it");
    let (r, mut c) = finishes(c, "WITH d AS (DELETE FROM t WHERE id = 10 RETURNING id) DELETE FROM t WHERE id = 10 RETURNING id");
    assert_eq!(r, Ok(vec![10]), "the main DELETE wins; the WITH skips the deleted row");
    assert_eq!(ints(&mut c, "SELECT v FROM t ORDER BY id"), [1, 5]);
    c.batch_execute("COMMIT").expect("COMMIT");
    drop(db);
}

/// #318 delta review 327c, finding 1 (measured on Postgres 18): a WITH query that runs after
/// the main statement keeps its own scope, the WITH names before it. A later WITH name, or
/// its own, still means the table.
#[test]
fn a_deferred_with_query_sees_only_the_names_before_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE b (id int); INSERT INTO b VALUES (42); CREATE TABLE d (id int); INSERT INTO d VALUES (5); CREATE TABLE log (id int)",
    )
    .expect("setup");
    c.batch_execute("WITH a AS (INSERT INTO log SELECT id FROM b), b AS (SELECT 99 AS id) SELECT 1").expect("later name");
    assert_eq!(ints(&mut c, "SELECT id FROM log"), [42], "reads the table b, not the WITH query b");
    c.batch_execute("WITH d AS (INSERT INTO log SELECT id FROM d) SELECT 1").expect("own name");
    assert_eq!(ints(&mut c, "SELECT id FROM log ORDER BY id"), [5, 42], "reads the table d");
}

/// #318 delta review 327c, finding 2: an unread WITH query still checks its column list.
#[test]
fn a_deferred_with_query_checks_its_column_list() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("setup");
    let e = expect_code(c.batch_execute("WITH d(x, y, z) AS (DELETE FROM t WHERE false RETURNING id) SELECT 1"), "42P10");
    assert_eq!(message(&e), "WITH query \"d\" has 1 columns available but 3 columns specified");
}

/// #318 delta review 327c, finding 3 (measured on Postgres 18): unread WITH queries run last
/// to first, so of two UPDATEs of one row the first written is the one that skips it.
#[test]
fn unread_with_queries_run_last_to_first() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0)").expect("setup");
    c.batch_execute("WITH a AS (UPDATE t SET v = 1 WHERE id = 1), b AS (UPDATE t SET v = 2 WHERE id = 1) SELECT 1").expect("WITH");
    assert_eq!(ints(&mut c, "SELECT v FROM t"), [2]);
}

/// #318 delta review 327c, finding 5 (measured on Postgres 18): a FOR UPDATE cursor runs at
/// the first FETCH but reads the snapshot DECLARE took: rows inserted after DECLARE, by this
/// transaction or committed by another, do not appear.
#[test]
fn a_locking_cursor_reads_the_snapshot_of_its_declare() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0)").expect("setup");
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id FROM t ORDER BY id FOR UPDATE; INSERT INTO t VALUES (3, 0)").expect("DECLARE");
    let mut other = db.connect();
    other.batch_execute("INSERT INTO t VALUES (4, 0)").expect("committed after DECLARE");
    assert_eq!(ints(&mut c, "FETCH ALL FROM c"), [1, 2]);
    assert_eq!(ints(&mut c, "SELECT id FROM t ORDER BY id"), [1, 2, 3, 4], "later statements read a fresh snapshot");
    c.batch_execute("COMMIT").expect("COMMIT");
}

/// The same with DDL committed since DECLARE.
#[test]
fn a_locking_cursor_keeps_its_snapshot_after_ddl() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0)").expect("setup");
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id FROM t ORDER BY id FOR UPDATE").expect("DECLARE");
    let mut other = db.connect();
    other.batch_execute("INSERT INTO t VALUES (4, 0); CREATE TABLE unrelated (i int)").expect("committed after DECLARE");
    assert_eq!(ints(&mut c, "FETCH ALL FROM c"), [1, 2]);
    c.batch_execute("COMMIT").expect("COMMIT");
}

/// Tables `p` and `ch` (a deferred foreign key to `p`) and `t` (rows 1 and 2), for the
/// statements that follow a FETCH from a FOR UPDATE cursor.
fn fk_tables(c: &mut Client) {
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0);
         CREATE TABLE p (id int PRIMARY KEY);
         CREATE TABLE ch (pid int REFERENCES p DEFERRABLE INITIALLY DEFERRED)",
    )
    .expect("setup");
}

/// #318 review 327d, finding A (measured on Postgres 18): once FETCH returns, the
/// transaction reads its own state again, so COMMIT checks a deferred foreign key against
/// it, not against the cursor's DECLARE snapshot.
#[test]
fn commit_after_a_cursor_fetch_checks_deferred_keys_on_the_latest_state() {
    let (_db, mut c) = setup();
    fk_tables(&mut c);
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id FROM t FOR UPDATE; INSERT INTO ch VALUES (99)").expect("orphan");
    assert_eq!(ints(&mut c, "FETCH 1 FROM c"), [1]);
    expect_code(c.batch_execute("COMMIT"), "23503");
    assert_eq!(ints(&mut c, "SELECT count(*)::int4 FROM ch"), [0], "the orphan was not committed");

    c.batch_execute("BEGIN; INSERT INTO ch VALUES (5); DECLARE c CURSOR FOR SELECT id FROM t FOR UPDATE; INSERT INTO p VALUES (5)")
        .expect("parent after DECLARE");
    assert_eq!(ints(&mut c, "FETCH 1 FROM c"), [1]);
    c.batch_execute("COMMIT").expect("the parent inserted after DECLARE counts");
    assert_eq!(ints(&mut c, "SELECT pid FROM ch"), [5]);

    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id FROM t FOR UPDATE; INSERT INTO ch VALUES (98)").expect("orphan");
    assert_eq!(ints(&mut c, "FETCH 1 FROM c"), [1]);
    expect_code(c.batch_execute("SET CONSTRAINTS ALL IMMEDIATE"), "23503");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// #318 review 327d: a volatile function the cursor's query calls may write; its writes
/// stay, the cursor's rows are still those of DECLARE, and later statements see both.
#[test]
fn a_locking_cursor_may_call_a_function_that_writes() {
    let (_db, mut c) = setup();
    fk_tables(&mut c);
    c.batch_execute(
        "CREATE TABLE log (id int);
         CREATE FUNCTION note(i int) RETURNS int LANGUAGE plpgsql VOLATILE AS $$ BEGIN INSERT INTO log VALUES (i); RETURN i; END $$",
    )
    .expect("function");
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT note(id) FROM t ORDER BY id FOR UPDATE; INSERT INTO t VALUES (3, 0); INSERT INTO ch VALUES (97)")
        .expect("DECLARE");
    assert_eq!(ints(&mut c, "FETCH ALL FROM c"), [1, 2]);
    assert_eq!(ints(&mut c, "SELECT id FROM log ORDER BY id"), [1, 2], "the function's writes stay");
    assert_eq!(ints(&mut c, "SELECT id FROM t ORDER BY id"), [1, 2, 3]);
    expect_code(c.batch_execute("COMMIT"), "23503");
}

/// #318 review 327d: as in Postgres, a cursor's query may not hold a data-modifying WITH,
/// so a deferred cursor never runs one.
#[test]
fn a_locking_cursor_rejects_a_data_modifying_with() {
    let (_db, mut c) = setup();
    fk_tables(&mut c);
    c.batch_execute("BEGIN").expect("BEGIN");
    let e = expect_code(
        c.batch_execute(
            "DECLARE c CURSOR FOR WITH d AS (UPDATE t SET v = 1 WHERE id = 1 RETURNING id) SELECT id FROM t ORDER BY id FOR UPDATE",
        ),
        "0A000",
    );
    assert_eq!(message(&e), "DECLARE CURSOR must not contain data-modifying statements in WITH");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// #318 review 327d, R4 (known difference, DESIGN.md): a FOR UPDATE cursor that meets a row
/// another transaction changed after DECLARE reruns on the newest committed state, so it
/// also returns rows committed since DECLARE. Its own later changes stay out.
#[test]
fn a_cursor_rerun_sees_rows_committed_since_declare() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0)").expect("setup");
    let mut other = db.connect();
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id * 100 + v FROM t ORDER BY id FOR UPDATE").expect("DECLARE");
    other.batch_execute("UPDATE t SET v = 1 WHERE id = 1; INSERT INTO t VALUES (4, 0)").expect("committed after DECLARE");
    c.batch_execute("INSERT INTO t VALUES (3, 0)").expect("own row after DECLARE");
    let rows = ints(&mut c, "FETCH ALL FROM c");
    if db.is_real_postgres() {
        assert_eq!(rows, [101, 200]);
    } else {
        assert_eq!(rows, [101, 200, 400], "known difference: the rerun sees row 4");
    }
    c.batch_execute("COMMIT").expect("COMMIT");
}

/// #318 review 327d, R6 (known difference): after a wait the rerun reads the newest
/// committed state with the changes made at DECLARE, so the row this transaction updated
/// after DECLARE is skipped as self-modified, as in Postgres, but the row another session
/// committed meanwhile appears.
#[test]
fn a_cursor_rerun_after_a_wait_skips_rows_changed_since_declare() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0)").expect("setup");
    let mut holder = db.connect();
    let mut other = db.connect();
    c.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id * 100 + v FROM t ORDER BY id FOR UPDATE").expect("DECLARE");
    holder.batch_execute("BEGIN; UPDATE t SET v = 1 WHERE id = 1").expect("holder");
    other.batch_execute("INSERT INTO t VALUES (4, 0)").expect("committed after DECLARE");
    c.batch_execute("UPDATE t SET v = 50 WHERE id = 2").expect("own update after DECLARE");
    let w = spawn(c, "FETCH ALL FROM c");
    w.assert_waiting(&db);
    holder.batch_execute("COMMIT").expect("COMMIT");
    if db.is_real_postgres() {
        assert_eq!(w.outcome(), Ok(vec![101]));
    } else {
        assert_eq!(w.outcome(), Ok(vec![101, 400]), "known difference: the rerun sees row 4");
    }
    w.join().batch_execute("COMMIT").expect("COMMIT");
}

/// #318 delta review, finding A: the WITH meets a row the main statement already changed;
/// as in Postgres, the row is skipped before its BEFORE ROW triggers fire and before its
/// new key is checked against the unique index.
#[test]
fn a_self_modified_row_fires_no_trigger_and_no_unique_check() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, v int NOT NULL); INSERT INTO t VALUES (1, 0), (2, 0);
         CREATE TABLE log (id int);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (OLD.id); RETURN NEW; END $$;
         CREATE TRIGGER t_note BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note()",
    )
    .expect("setup");
    assert_eq!(ints(&mut c, "WITH d AS (UPDATE t SET id = 2 WHERE id = 1 RETURNING id) DELETE FROM t WHERE id = 1 RETURNING id"), [1]);
    assert_eq!(ints(&mut c, "SELECT id FROM t ORDER BY id"), [2], "no 23505 for the skipped row's key");
    assert_eq!(ints(&mut c, "SELECT count(*)::int4 FROM log"), [0], "the BEFORE UPDATE trigger did not fire");
}

#[test]
fn update_function_modifying_its_target_raises_27000() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, v int);
         INSERT INTO t VALUES (1, 0), (2, 0);
         CREATE FUNCTION bump() RETURNS int LANGUAGE plpgsql AS $$ BEGIN UPDATE t SET v = 99 WHERE id = 1; RETURN 1; END $$;
         CREATE FUNCTION bump_other() RETURNS int LANGUAGE plpgsql AS $$ BEGIN UPDATE t SET v = 99 WHERE id = 2; RETURN 1; END $$",
    )
    .expect("setup");
    assert_eq!(ints(&mut c, "SELECT bump()"), [1]);
    c.batch_execute("UPDATE t SET v = 0").expect("reset");
    let error = c.execute("UPDATE t SET v = bump() WHERE id = 1", &[]).expect_err("target was updated by function");
    assert_eq!(sqlstate(&error), "27000");
    assert_eq!(message(&error), "tuple to be updated was already modified by an operation triggered by the current command");

    c.execute("UPDATE t SET v = bump_other() WHERE id = 1", &[]).expect("different row update");
    assert_eq!(ints(&mut c, "SELECT v FROM t ORDER BY id"), [1, 99]);
}

/// #318 review, finding 1: the restart loop is capped. With the cap at 0
/// (`pgmem.max_statement_restarts`, a no-op placeholder on Postgres) the first restart fails
/// with 40001.
#[test]
fn the_restart_cap_fails_the_statement_with_40001() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    b.batch_execute("SET pgmem.max_statement_restarts = '0'").expect("SET");
    a.batch_execute("BEGIN; UPDATE item SET n = 5 WHERE id = 1").expect("A");
    let w = spawn(b, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    if db.is_real_postgres() {
        assert_eq!(w.outcome(), Ok(vec![6]));
    } else {
        assert_eq!(w.outcome(), Err("40001".to_owned()));
    }
    w.join();
}

/// #318 review, finding 2: at REPEATABLE READ a plain INSERT of a key another transaction
/// committed after the snapshot, or committed while it waited, fails with 23505; ON CONFLICT
/// fails with 40001 (its arbiter cannot see the row).
#[test]
fn repeatable_read_insert_of_a_concurrent_key_fails_with_23505() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE u (k int PRIMARY KEY)").expect("setup");
    let mut b = db.connect();
    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM u").expect("snapshot");
    a.batch_execute("INSERT INTO u VALUES (1)").expect("committed after the snapshot");
    expect_code(b.batch_execute("INSERT INTO u VALUES (1)"), "23505");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");

    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM u").expect("snapshot");
    a.batch_execute("INSERT INTO u VALUES (3)").expect("committed after the snapshot");
    expect_code(b.batch_execute("INSERT INTO u VALUES (3) ON CONFLICT DO NOTHING"), "40001");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");

    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM u").expect("snapshot");
    a.batch_execute("BEGIN; INSERT INTO u VALUES (2)").expect("in flight");
    let w = spawn(b, "INSERT INTO u VALUES (2) RETURNING k");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Err("23505".to_owned()));
    w.join().batch_execute("ROLLBACK").expect("ROLLBACK");
}

/// #318 review, finding 4, as Postgres 18 behaves (CI `postgres-fidelity` on 34c1233):
/// `DECLARE ... FOR UPDATE` returns at once and the first FETCH takes the row locks, so the
/// lock wait and its timeout come at FETCH, once.
#[test]
fn a_locking_cursor_waits_at_fetch_and_reports_a_timeout_once() {
    let (db, mut a) = setup();
    item_table(&mut a);
    a.batch_execute("BEGIN; SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("A");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '2s'; BEGIN").expect("BEGIN");
    b.batch_execute("DECLARE c CURSOR FOR SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("DECLARE does not lock");
    let start = std::time::Instant::now();
    let e = expect_code(b.batch_execute("FETCH 1 FROM c"), "55P03");
    assert_eq!(message(&e), "canceling statement due to lock timeout");
    assert!(start.elapsed() < Duration::from_millis(3500), "waited {:?}: the wait ran twice", start.elapsed());
    b.batch_execute("ROLLBACK").expect("ROLLBACK");
    // Once the holder is gone, the cursor's FETCH locks and returns the row.
    a.batch_execute("COMMIT").expect("COMMIT");
    b.batch_execute("BEGIN; DECLARE c CURSOR FOR SELECT id FROM item WHERE id = 1 FOR UPDATE").expect("DECLARE");
    assert_eq!(ints(&mut b, "FETCH 1 FROM c"), [1]);
    b.batch_execute("COMMIT").expect("COMMIT");
}

#[test]
fn key_share_locks_a_row_whose_committed_update_kept_the_key() {
    let (db, mut a) = setup();
    item_table(&mut a);
    let mut b = db.connect();
    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM item").expect("snapshot");
    a.batch_execute("UPDATE item SET n = 10 WHERE id = 1").expect("update");
    a.batch_execute("BEGIN; UPDATE item SET n = 11 WHERE id = 1; UPDATE item SET n = 12 WHERE id = 1; COMMIT").expect("updates");
    // The version the snapshot shows; the lock is on the latest one too.
    assert_eq!(ints(&mut b, "SELECT n FROM item WHERE id = 1 FOR KEY SHARE"), [1]);
    assert_eq!(ints(&mut b, "SELECT n FROM item WHERE id = 1 FOR KEY SHARE NOWAIT"), [1]);
    a.batch_execute("UPDATE item SET n = 13 WHERE id = 1").expect("an update that keeps the key doesn't wait");
    let w = spawn(db.connect(), "DELETE FROM item WHERE id = 1 RETURNING n");
    w.assert_waiting(&db);
    // The stronger modes need the latest version.
    expect_code(b.query("SELECT n FROM item WHERE id = 1 FOR SHARE", &[]), "40001");
    b.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(w.outcome(), Ok(vec![13]));
    w.join();
}

#[test]
fn key_share_fails_at_repeatable_read_when_the_key_did_not_stay() {
    for change in [
        "UPDATE item SET id = 3 WHERE id = 1",
        "UPDATE item SET n = 10 WHERE id = 1; UPDATE item SET id = 3 WHERE id = 1",
        "BEGIN; UPDATE item SET n = 10 WHERE id = 1; UPDATE item SET id = 3 WHERE id = 1; UPDATE item SET n = 11 WHERE id = 3; COMMIT",
        "UPDATE item SET n = 10 WHERE id = 1; DELETE FROM item WHERE id = 1; INSERT INTO item (id, n) VALUES (1, 1)",
        "BEGIN; SAVEPOINT s; UPDATE item SET n = 10 WHERE id = 1; ROLLBACK TO s; DELETE FROM item WHERE id = 1; COMMIT",
        // An update after the transaction's own FOR UPDATE counts as one of the key.
        "BEGIN; SELECT 1 FROM item WHERE id = 1 FOR UPDATE; UPDATE item SET n = 10 WHERE id = 1; COMMIT",
    ] {
        let (db, mut a) = setup();
        item_table(&mut a);
        let mut b = db.connect();
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM item").expect("snapshot");
        a.batch_execute(change).expect(change);
        expect_code(b.query("SELECT n FROM item WHERE id = 1 FOR KEY SHARE", &[]), "40001");
    }
}

/// NOWAIT and SKIP LOCKED are for the version the statement read; at a later one they wait too.
#[test]
fn key_share_waits_for_a_key_change_after_a_committed_update() {
    for sql in [
        "SELECT n FROM item WHERE id = 1 FOR KEY SHARE",
        "SELECT n FROM item WHERE id = 1 FOR KEY SHARE NOWAIT",
        "SELECT n FROM item WHERE id = 1 FOR KEY SHARE SKIP LOCKED",
    ] {
        let (db, mut a) = setup();
        item_table(&mut a);
        for (end, want) in [("ROLLBACK", Ok(vec![1])), ("COMMIT", Err("40001".to_owned()))] {
            let mut b = db.connect();
            a.batch_execute("UPDATE item SET n = 1 WHERE id = 1").expect("reset");
            b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM item").expect("snapshot");
            a.batch_execute("UPDATE item SET n = 10 WHERE id = 1").expect("update");
            a.batch_execute("BEGIN; UPDATE item SET id = 3 WHERE id = 1").expect("key change");
            let w = spawn(b, sql);
            w.assert_waiting(&db);
            a.batch_execute(end).expect(end);
            assert_eq!(w.outcome(), want, "{sql}: {end}");
            w.join().batch_execute("ROLLBACK").expect("ROLLBACK");
        }
    }
}

/// The latest version is reached through a committed update, and an open one replaces it in turn:
/// neither changes the key, so nothing is in the way (`heap_lock_updated_tuple`).
#[test]
fn key_share_does_not_wait_for_a_second_open_update_that_keeps_the_key() {
    for lock in ["FOR KEY SHARE", "FOR KEY SHARE NOWAIT", "FOR KEY SHARE SKIP LOCKED"] {
        let (db, mut a) = setup();
        item_table(&mut a);
        let mut b = db.connect();
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SET LOCAL lock_timeout = '5s'; SELECT count(*) FROM item")
            .expect("snapshot");
        a.batch_execute("UPDATE item SET n = 10 WHERE id = 1").expect("update");
        a.batch_execute("BEGIN; UPDATE item SET n = 11 WHERE id = 1").expect("open update");
        assert_eq!(ints(&mut b, &format!("SELECT n FROM item WHERE id = 1 {lock}")), [1], "{lock}");
        a.batch_execute("COMMIT").expect("COMMIT");
        // The lock is on the version that was not committed yet, too.
        let w = spawn(db.connect(), "DELETE FROM item WHERE id = 1 RETURNING n");
        w.assert_waiting(&db);
        b.batch_execute("COMMIT").expect("COMMIT");
        assert_eq!(w.outcome(), Ok(vec![11]), "{lock}");
        w.join();
    }
}

/// The same at READ COMMITTED: the statement's snapshot is from before both updates, because it
/// waited at another row.
#[test]
fn a_key_share_scan_that_waited_does_not_wait_for_an_open_update_that_keeps_the_key() {
    let (db, mut x) = setup();
    item_table(&mut x);
    x.batch_execute("BEGIN; SELECT 1 FROM item WHERE id = 1 FOR UPDATE").expect("X");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '5s'").expect("SET");
    let w = spawn(b, "SELECT n FROM item FOR KEY SHARE");
    w.assert_waiting(&db);
    let mut c = db.connect();
    c.batch_execute("UPDATE item SET n = 21 WHERE id = 2").expect("update");
    c.batch_execute("BEGIN; UPDATE item SET n = 22 WHERE id = 2").expect("open update");
    x.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1, 2]));
    w.join();
    c.batch_execute("COMMIT").expect("COMMIT");
}

/// ROLLBACK TO undoes an update of a version the transaction made: the one before it is the
/// latest, whether or not the undone one changed the key.
#[test]
fn key_share_locks_a_row_whose_later_update_was_rolled_back_to_a_savepoint() {
    for undone in ["UPDATE item SET n = 11 WHERE id = 1", "UPDATE item SET id = 3 WHERE id = 1", "DELETE FROM item WHERE id = 1"] {
        let (db, mut a) = setup();
        item_table(&mut a);
        let mut b = db.connect();
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT count(*) FROM item").expect("snapshot");
        a.batch_execute(&format!("BEGIN; UPDATE item SET n = 10 WHERE id = 1; SAVEPOINT s; {undone}; ROLLBACK TO s; COMMIT"))
            .expect(undone);
        assert_eq!(ints(&mut b, "SELECT n FROM item WHERE id = 1 FOR KEY SHARE"), [1], "{undone}");
        let w = spawn(db.connect(), "DELETE FROM item WHERE id = 1 RETURNING n");
        w.assert_waiting(&db);
        b.batch_execute("COMMIT").expect("COMMIT");
        assert_eq!(w.outcome(), Ok(vec![10]), "{undone}");
        w.join();
    }
}
