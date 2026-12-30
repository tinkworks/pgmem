//! `pg_stat_activity` lists every session of the database with its state, latest query and,
//! for one waiting for a lock, the wait event (#208): a test that waits until another session
//! shows `wait_event_type = 'Lock'` before it releases the holder relies on this.

use crate::row_lock_waits::{item_table, spawn};
use crate::support::{TestDb, setup};
use postgres::Client;
use std::time::{Duration, Instant};

/// A generous cap on how long a session takes to show up in, or leave, the view.
const CAP: Duration = Duration::from_secs(10);

/// What `pid` shows in `pg_stat_activity`: (state, wait_event_type, wait_event, query).
type Row = (String, Option<String>, Option<String>, String);

fn activity(c: &mut Client, pid: i32) -> Option<Row> {
    c.query_opt("SELECT state, wait_event_type, wait_event, query FROM pg_stat_activity WHERE pid = $1", &[&pid])
        .expect("pg_stat_activity")
        .map(|r| (r.get(0), r.get(1), r.get(2), r.get(3)))
}

fn pid_of(c: &mut Client) -> i32 {
    c.query_one("SELECT pg_backend_pid()", &[]).expect("pid").get(0)
}

/// Polls until `pid` waits for a lock in the view and returns its wait event.
fn wait_event_of_waiter(db: &TestDb, pid: i32) -> String {
    let mut observer = db.connect();
    let start = Instant::now();
    loop {
        if let Some((_, Some(kind), Some(event), _)) = activity(&mut observer, pid)
            && kind == "Lock"
        {
            return event;
        }
        assert!(start.elapsed() < CAP, "backend {pid} never showed a lock wait in pg_stat_activity");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn every_session_is_listed_with_its_state_and_query() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    let mut c = db.connect();
    b.batch_execute("SET application_name = 'worker-b'").expect("b");
    c.batch_execute("SET application_name = 'worker-c'").expect("c");
    let (pa, pb, pc) = (pid_of(&mut a), pid_of(&mut b), pid_of(&mut c));
    b.batch_execute("BEGIN; SELECT 1 AS in_b").expect("b");
    c.batch_execute("BEGIN; SELECT 1 / 0 AS in_c").expect_err("c fails and its transaction block is aborted");
    let rows = a
        .query(
            "SELECT pid, application_name, state, query, xact_start IS NOT NULL, backend_type, usename, datname = current_database() \
             FROM pg_stat_activity WHERE datname = current_database() ORDER BY pid",
            &[],
        )
        .expect("view");
    let mine = rows.iter().find(|r| r.get::<_, i32>(0) == pa).expect("the asking session");
    assert_eq!(mine.get::<_, String>(2), "active");
    assert!(mine.get::<_, String>(3).contains("FROM pg_stat_activity"), "its own query text");
    assert!(mine.get::<_, bool>(4), "a running statement has an xact_start");
    assert_eq!(mine.get::<_, String>(5), "client backend");
    let theirs = rows.iter().find(|r| r.get::<_, i32>(0) == pb).expect("session b");
    assert_eq!(theirs.get::<_, String>(1), "worker-b");
    assert_eq!(theirs.get::<_, String>(2), "idle in transaction");
    assert_eq!(theirs.get::<_, String>(3), "BEGIN; SELECT 1 AS in_b", "the text of the last query message");
    assert!(theirs.get::<_, bool>(4));
    let aborted = rows.iter().find(|r| r.get::<_, i32>(0) == pc).expect("session c");
    assert_eq!(aborted.get::<_, String>(2), "idle in transaction (aborted)");
    assert_eq!(aborted.get::<_, String>(1), "worker-c");
    b.batch_execute("COMMIT").expect("COMMIT");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    let (state, kind, event, _) = activity(&mut a, pb).expect("b is still connected");
    assert_eq!(state, "idle");
    assert_eq!((kind.as_deref(), event.as_deref()), (Some("Client"), Some("ClientRead")));
    // A session that disconnects leaves the view.
    drop(c);
    let start = Instant::now();
    while activity(&mut a, pc).is_some() {
        assert!(start.elapsed() < CAP, "session c never left pg_stat_activity");
        std::thread::sleep(Duration::from_millis(5));
    }
}

#[test]
fn a_session_waiting_for_a_lock_shows_the_wait_event() {
    let (db, mut a) = setup();
    item_table(&mut a);
    // A row lock: the waiter waits for the holder's transaction.
    a.batch_execute("BEGIN; UPDATE item SET n = 0 WHERE id = 1").expect("holder");
    let w = spawn(db.connect(), "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    assert_eq!(wait_event_of_waiter(&db, w.pid), "transactionid");
    let (state, kind, _, query) = activity(&mut a, w.pid).expect("waiter");
    assert_eq!((state.as_str(), kind.as_deref()), ("active", Some("Lock")));
    assert_eq!(query, "UPDATE item SET n = n + 1 WHERE id = 1 RETURNING n");
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1]));
    let pid = w.pid;
    let _connected = w.join();
    let (state, kind, _, _) = activity(&mut a, pid).expect("session");
    assert_eq!((state.as_str(), kind.as_deref()), ("idle", Some("Client")), "no longer waiting for a lock");

    // A relation lock.
    a.batch_execute("BEGIN; LOCK TABLE item IN ACCESS EXCLUSIVE MODE").expect("holder");
    let w = spawn(db.connect(), "SELECT id FROM item ORDER BY id");
    assert_eq!(wait_event_of_waiter(&db, w.pid), "relation");
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![1, 2]));
    w.join();

    // An advisory lock.
    a.batch_execute("SELECT pg_advisory_lock(77)").expect("holder");
    let w = spawn(db.connect(), "SELECT 1 FROM pg_advisory_lock(77)");
    assert_eq!(wait_event_of_waiter(&db, w.pid), "advisory");
    a.batch_execute("SELECT pg_advisory_unlock(77)").expect("release");
    assert_eq!(w.outcome(), Ok(vec![1]));
    w.join();
}

#[test]
fn pg_stat_ssl_lists_the_sessions_without_tls() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    let pb = pid_of(&mut b);
    let sql = "SELECT ssl, version, cipher, bits, client_dn, client_serial::text, issuer_dn FROM pg_stat_ssl WHERE pid = ";
    let row = a.query_one(&format!("{sql} pg_backend_pid()"), &[]).expect("its own row");
    assert!(!row.get::<_, bool>(0));
    assert_eq!((row.get::<_, Option<String>>(1), row.get::<_, Option<String>>(2), row.get::<_, Option<i32>>(3)), (None, None, None));
    assert_eq!([4, 5, 6].map(|i| row.get::<_, Option<String>>(i)), [None, None, None]);
    a.query_one(&format!("{sql} {pb}"), &[]).expect("a superuser sees the others");
    // A role sees the connections of the roles it is a member of.
    let count = "SELECT count(*) FROM pg_stat_ssl WHERE pid = pg_backend_pid()";
    a.batch_execute("BEGIN; CREATE ROLE ssl_reader; SET LOCAL ROLE ssl_reader").expect("role");
    assert_eq!(a.query_one(count, &[]).expect("count").get::<_, i64>(0), 0);
    a.batch_execute("RESET ROLE; GRANT pg_read_all_stats TO ssl_reader; SET LOCAL ROLE ssl_reader").expect("grant");
    assert_eq!(a.query_one(count, &[]).expect("count").get::<_, i64>(0), 1);
    a.batch_execute("ROLLBACK").expect("ROLLBACK");
}
