//! Sessions that others end or interrupt (#467): `pg_terminate_backend`, `pg_cancel_backend` and
//! `idle_in_transaction_session_timeout`.

use crate::support::{RawConn, TestDb, expect_code, message, setup, text_value, texts};
use postgres::Client;
use std::time::{Duration, Instant};

/// A generous cap on what another session takes to notice something.
const CAP: Duration = Duration::from_secs(20);
const TERMINATED: &str = "terminating connection due to administrator command";
const FATAL_TERMINATED: &str = "FATAL 57P01 terminating connection due to administrator command";
const FATAL_IDLE: &str = "FATAL 25P03 terminating connection due to idle-in-transaction timeout";

fn pid_of(c: &mut Client) -> i32 {
    // Not a prepared statement: the client would close it later, and take the FATAL error for the answer.
    text_value(c, "SELECT pg_backend_pid()").expect("pid").parse().expect("a number")
}

fn raw_pid(r: &mut RawConn) -> i32 {
    r.send(Some(b'Q'), b"SELECT pg_backend_pid()\0");
    r.reply().values[0].as_deref().expect("pid").parse().expect("a number")
}

#[track_caller]
fn until(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < CAP, "{what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn is(c: &mut Client, sql: &str) -> bool {
    text_value(c, sql).as_deref() == Some("t")
}

fn wait_until_active(c: &mut Client, pid: i32, query: &str) {
    let sql = format!("SELECT count(*) = 1 FROM pg_stat_activity WHERE pid = {pid} AND state = 'active' AND query = '{query}'");
    until("the statement starts", || is(c, &sql));
}

/// The issue's first case: a test ends the session that holds an advisory lock.
#[test]
fn terminating_an_idle_session_releases_what_it_holds() {
    let (db, mut b) = setup();
    b.batch_execute("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1)").expect("setup");
    let mut a = db.connect();
    a.batch_execute("SELECT pg_advisory_lock(5); BEGIN; INSERT INTO t VALUES (2); UPDATE t SET id = 3 WHERE id = 1").expect("holder");
    let others = "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid <> pg_backend_pid() AND datname = current_database()";
    assert_eq!(text_value(&mut b, others).as_deref(), Some("t"));
    if !db.is_real_postgres() {
        // Gone when the function returns; Postgres only sent it a signal.
        assert!(is(&mut b, "SELECT pg_try_advisory_lock(5)"));
        b.batch_execute("SELECT pg_advisory_unlock(5)").expect("unlock");
    }
    until("the lock is free", || is(&mut b, "SELECT pg_try_advisory_lock(5)"));
    b.batch_execute("SET lock_timeout = '10s'; INSERT INTO t VALUES (2); DELETE FROM t WHERE id = 1").expect("the locks are free");
    assert_eq!(texts(&mut b, "SELECT id FROM t"), [[Some("2".to_owned())]], "rolled back");
    assert_eq!(message(&expect_code(a.batch_execute("SELECT 1"), "57P01")), TERMINATED);
    assert!(a.is_closed());
}

#[test]
fn an_idle_client_is_told_at_once_and_disconnected() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let pid = raw_pid(&mut raw);
    assert!(is(&mut c, &format!("SELECT pg_terminate_backend({pid}, 20000)")), "gone within the timeout");
    assert_eq!(texts(&mut c, &format!("SELECT pid FROM pg_stat_activity WHERE pid = {pid}")).len(), 0);
    assert_eq!(raw.until_closed(), [FATAL_TERMINATED]);
}

#[test]
fn a_running_statement_ends_with_its_session() {
    let (db, mut c) = setup();
    c.batch_execute("SELECT pg_advisory_lock(1)").expect("holder");
    // It sleeps, waits for a lock, and computes in PL/pgSQL and in a query.
    for sql in [
        "SELECT pg_sleep(60)",
        "SELECT pg_advisory_lock(1)",
        "DO $$ BEGIN LOOP END LOOP; END $$",
        "SELECT count(*) FROM generate_series(1, 20000) a, generate_series(1, 20000) b WHERE a = -b",
    ] {
        let mut raw = RawConn::connect(&db, &mut c);
        let pid = raw_pid(&mut raw);
        raw.send(Some(b'Q'), format!("{sql}\0").as_bytes());
        wait_until_active(&mut c, pid, sql);
        assert!(is(&mut c, &format!("SELECT pg_terminate_backend({pid}, 20000)")), "{sql}");
        // Postgres has described the rows by then.
        let told = raw.until_closed();
        assert_eq!(told.last().map(String::as_str), Some(FATAL_TERMINATED), "{sql}");
        assert!(!told.iter().any(|m| m == "C" || m == "Z"), "{sql}: {told:?}");
    }
}

#[test]
fn a_running_statement_is_cancelled_and_its_session_goes_on() {
    let (db, mut c) = setup();
    for sql in [
        "SELECT pg_sleep(60)",
        "DO $$ BEGIN LOOP END LOOP; END $$",
        "SELECT count(*) FROM generate_series(1, 20000) a, generate_series(1, 20000) b WHERE a = -b",
    ] {
        let mut raw = RawConn::connect(&db, &mut c);
        let pid = raw_pid(&mut raw);
        raw.send(Some(b'Q'), format!("{sql}\0").as_bytes());
        wait_until_active(&mut c, pid, sql);
        assert!(is(&mut c, &format!("SELECT pg_cancel_backend({pid})")));
        assert_eq!(raw.reply().errors, ["57014"], "{sql}");
        assert_eq!(raw.simple_query("SELECT 1"), (vec!["SELECT 1".to_owned()], vec![]));
    }
}

#[test]
fn a_session_can_cancel_and_end_itself() {
    let (db, mut c) = setup();
    let cancel = "SELECT pg_cancel_backend(pg_backend_pid())";
    assert_eq!(message(&expect_code(c.batch_execute(cancel), "57014")), "canceling statement due to user request");
    c.batch_execute("BEGIN").expect("begin");
    expect_code(c.batch_execute(cancel), "57014");
    expect_code(c.batch_execute("SELECT 1"), "25P02");
    c.batch_execute("ROLLBACK").expect("the session goes on");
    let mut raw = RawConn::connect(&db, &mut c);
    // The rest of the query does not run, and no ReadyForQuery follows.
    raw.send(Some(b'Q'), b"SELECT pg_terminate_backend(pg_backend_pid()); SELECT 2\0");
    let told = raw.until_closed();
    assert_eq!(told.last().map(String::as_str), Some(FATAL_TERMINATED));
    assert!(!told.iter().any(|m| m == "C" || m == "Z"), "{told:?}");
}

/// `EXCEPTION` catches a cancelled statement by name, but nothing catches the end of the session.
#[test]
fn an_exception_block_catches_a_cancel_and_not_a_termination() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE seen (what text);
         DO $$ BEGIN
           PERFORM pg_cancel_backend(pg_backend_pid());
         EXCEPTION WHEN query_canceled THEN
           PERFORM pg_sleep(0.01);
           INSERT INTO seen VALUES (sqlerrm);
         END $$",
    )
    .expect("caught");
    assert_eq!(text_value(&mut c, "SELECT what FROM seen").as_deref(), Some("canceling statement due to user request"));
    let not_by_others = "DO $$ BEGIN PERFORM pg_cancel_backend(pg_backend_pid()); EXCEPTION WHEN others THEN NULL; END $$";
    expect_code(c.batch_execute(not_by_others), "57014");
    let mut raw = RawConn::connect(&db, &mut c);
    raw.send(
        Some(b'Q'),
        b"DO $$ BEGIN PERFORM pg_terminate_backend(pg_backend_pid()); EXCEPTION WHEN admin_shutdown OR others THEN NULL; END $$\0",
    );
    assert_eq!(raw.until_closed(), [FATAL_TERMINATED]);
}

/// The code alone doesn't end a session.
#[test]
fn a_raised_57p01_is_an_ordinary_error() {
    let (_db, mut c) = setup();
    let e = expect_code(c.batch_execute("DO $$ BEGIN RAISE EXCEPTION 'mine' USING ERRCODE = '57P01'; END $$"), "57P01");
    assert_eq!(e.as_db_error().map(postgres::error::DbError::severity), Some("ERROR"));
    assert_eq!(text_value(&mut c, "SELECT 1").as_deref(), Some("1"));
}

#[test]
fn a_pid_that_is_no_session_is_a_warning() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    raw.send(
        Some(b'Q'),
        b"SELECT pg_terminate_backend(1); SELECT pg_cancel_backend(1); SELECT pg_terminate_backend(pid => 1, timeout => 5)\0",
    );
    let r = raw.reply();
    assert_eq!(r.values, vec![Some("f".to_owned()); 3]);
    assert_eq!(r.notices, ["PID 1 is not a PostgreSQL backend process"; 3]);
    assert_eq!(r.notice_codes, ["01000"; 3]);
    let e = expect_code(c.batch_execute("SELECT pg_terminate_backend(1, -1)"), "22003");
    assert_eq!(message(&e), "\"timeout\" must not be negative");
}

#[test]
fn only_some_roles_may_end_or_cancel_a_session() {
    let (db, mut c) = setup();
    let role = |n: &str| format!("end_{n}_{}", text_value(&mut db.connect(), "SELECT current_database()").expect("name"));
    let (me, other) = (role("me"), role("other"));
    c.batch_execute(&format!("CREATE ROLE {me} LOGIN; CREATE ROLE {other} LOGIN")).expect("roles");
    let admin = pid_of(&mut c);
    let connect = |user: &str| {
        let mut config: postgres::Config = db.conninfo().parse().expect("conninfo");
        config.user(user).connect(postgres::NoTls).expect("connect")
    };
    let (mut a, mut b) = (connect(&me), connect(&other));
    let theirs = pid_of(&mut b);
    for (function, what, detail) in [
        (
            "pg_cancel_backend",
            "permission denied to cancel query",
            [
                "Only roles with the SUPERUSER attribute may cancel queries of roles with the SUPERUSER attribute.",
                "Only roles with privileges of the role whose query is being canceled or with privileges of the \"pg_signal_backend\" role may cancel this query.",
            ],
        ),
        (
            "pg_terminate_backend",
            "permission denied to terminate process",
            [
                "Only roles with the SUPERUSER attribute may terminate processes of roles with the SUPERUSER attribute.",
                "Only roles with privileges of the role whose process is being terminated or with privileges of the \"pg_signal_backend\" role may terminate this process.",
            ],
        ),
    ] {
        for (pid, detail) in [admin, theirs].into_iter().zip(detail) {
            let e = expect_code(a.batch_execute(&format!("SELECT {function}({pid})")), "42501");
            assert_eq!(message(&e), what);
            assert_eq!(e.as_db_error().and_then(|e| e.detail()), Some(detail));
        }
    }
    c.batch_execute(&format!("GRANT pg_signal_backend TO {me}")).expect("grant");
    assert!(is(&mut a, &format!("SELECT pg_cancel_backend({theirs})")));
    assert!(is(&mut a, &format!("SELECT pg_terminate_backend({theirs})")));
    drop((a, b));
    until("the roles are free", || c.batch_execute(&format!("DROP ROLE IF EXISTS {me}, {other}")).is_ok());
}

/// The issue's last case. The locks go with the session, though its client says nothing.
#[test]
fn a_session_idle_in_a_transaction_ends_at_its_timeout() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1)").expect("setup");
    for (failed, sql) in [(false, "BEGIN; DELETE FROM t; SELECT pg_advisory_lock(9)"), (true, "BEGIN; SELECT 1 / 0")] {
        let mut raw = RawConn::connect(&db, &mut c);
        raw.simple_query("SET idle_in_transaction_session_timeout = '100ms'");
        std::thread::sleep(Duration::from_millis(300));
        // It only counts in a transaction, and only while the client is silent.
        assert_eq!(raw.simple_query("SELECT pg_sleep(0.3)").1, [""; 0]);
        assert_eq!(raw.simple_query(sql).1.is_empty(), !failed);
        assert_eq!(raw.until_closed(), [FATAL_IDLE], "{sql}");
        until("the lock is free", || is(&mut c, "SELECT pg_try_advisory_xact_lock(9)"));
    }
    c.batch_execute("SET lock_timeout = '10s'; UPDATE t SET id = 2").expect("the row is free");
    assert_eq!(text_value(&mut c, "SELECT id FROM t").as_deref(), Some("2"));
}

#[test]
fn a_statement_longer_than_the_idle_timeout_goes_on() {
    let (_db, mut c) = setup();
    c.batch_execute("SET idle_in_transaction_session_timeout = '2s'; BEGIN; SELECT pg_sleep(2.3)").expect("not idle");
    c.batch_execute("SET LOCAL idle_in_transaction_session_timeout = 0").expect("off");
    std::thread::sleep(Duration::from_millis(2300));
    c.batch_execute("COMMIT").expect("not ended");
}

/// A client that has sent COPY and no data yet runs a statement: it ends, or is cancelled, too.
#[test]
fn a_copy_from_stdin_ends_with_its_session() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("setup");
    let copy = "COPY t FROM STDIN";
    let mut raw = RawConn::connect(&db, &mut c);
    let pid = raw_pid(&mut raw);
    raw.send(Some(b'Q'), format!("{copy}\0").as_bytes());
    wait_until_active(&mut c, pid, copy);
    raw.send(Some(b'd'), b"1\n");
    assert!(is(&mut c, &format!("SELECT pg_cancel_backend({pid})")));
    std::thread::sleep(Duration::from_millis(50));
    raw.send(Some(b'd'), b"2\n");
    raw.send(Some(b'c'), b"");
    assert_eq!(raw.reply().errors, ["57014"]);
    raw.send(Some(b'Q'), format!("{copy}\0").as_bytes());
    wait_until_active(&mut c, pid, copy);
    assert!(is(&mut c, &format!("SELECT pg_terminate_backend({pid}, 20000)")));
    assert_eq!(raw.until_closed(), ["G", FATAL_TERMINATED]);
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM t").as_deref(), Some("0"));
}

/// An administrator ends the sessions of another database, to drop it.
#[test]
fn a_session_of_another_database_can_be_ended() {
    let (db, mut c) = setup();
    let name = format!("end_{}", text_value(&mut c, "SELECT current_database()").expect("name"));
    c.batch_execute(&format!("CREATE DATABASE {name}")).expect("create");
    let mut config: postgres::Config = db.conninfo().parse().expect("conninfo");
    let mut other = config.dbname(&name).connect(postgres::NoTls).expect("connect");
    let pid = pid_of(&mut other);
    expect_code(c.batch_execute(&format!("DROP DATABASE {name}")), "55006");
    assert!(is(&mut c, &format!("SELECT pg_terminate_backend({pid}, 20000)")));
    c.batch_execute(&format!("DROP DATABASE {name}")).expect("nobody is connected");
    expect_code(other.batch_execute("SELECT 1"), "57P01");
}

/// The in-process API: no connection tells the session, so its next call does.
#[test]
fn an_embedded_session_ends_too() {
    let e = pgmem::Embedded::new();
    let one = |s: &mut pgmem::EmbeddedSession, sql: &str| s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows[0][0].clone();
    let mut b = e.session();
    b.query("create table t (id int)").expect("setup");
    for (start, code, end) in [
        ("begin", "57P01", "select pg_terminate_backend(pid) from pg_stat_activity where pid <> pg_backend_pid()"),
        ("set idle_in_transaction_session_timeout = 50; begin", "25P03", "select pg_sleep(0)"),
    ] {
        let mut a = e.session();
        a.query(&format!("{start}; insert into t values (1); lock table t; select pg_advisory_lock(5)")).expect("holder");
        one(&mut b, end);
        until("the lock is free", || one(&mut b, "select pg_try_advisory_lock(5)").as_deref() == Some("t"));
        assert_eq!(one(&mut b, "select count(*) from t").as_deref(), Some("0"));
        assert_eq!(one(&mut b, "select count(*) from pg_stat_activity").as_deref(), Some("1"));
        for _ in 0..2 {
            assert_eq!(a.query("commit").map_err(|e| e.code().to_owned()), Err(code.to_owned()));
        }
        assert_eq!(a.transaction_status(), 'I');
        b.query("select pg_advisory_unlock_all()").expect("unlock");
    }
    // One that runs a statement lets go when it ends, not when it is dropped.
    let mut a = e.session();
    a.query("select pg_advisory_lock(5)").expect("lock");
    let ended = a.query("select pg_terminate_backend(pg_backend_pid())").map_err(|e| e.message().to_owned());
    assert_eq!(ended.map(|_| ()), Err(TERMINATED.to_owned()));
    assert_eq!(one(&mut b, "select pg_try_advisory_lock(5)").as_deref(), Some("t"));
    drop(a);
}

/// Sessions that come and go while others end them: nobody hangs and no lock is left.
#[test]
fn sessions_ended_at_random_leave_no_lock() {
    let db = TestDb::pgmem();
    let mut admin = db.connect();
    admin
        .batch_execute("CREATE TABLE t (id int PRIMARY KEY, n int); INSERT INTO t SELECT i, 0 FROM generate_series(1, 3) i")
        .expect("setup");
    let stop = std::sync::atomic::AtomicBool::new(false);
    std::thread::scope(|s| {
        for w in 0..4 {
            let (db, stop) = (&db, &stop);
            s.spawn(move || {
                let mut c = db.connect();
                for i in 0.. {
                    if stop.load(std::sync::atomic::Ordering::Relaxed) {
                        return;
                    }
                    let id = (w + i) % 3 + 1;
                    let sql = format!("BEGIN; UPDATE t SET n = n + 1 WHERE id = {id}; SELECT pg_advisory_xact_lock({id}); COMMIT");
                    if c.batch_execute(&sql).is_err() {
                        c = db.connect();
                    }
                }
            });
        }
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(1) {
            admin
                .batch_execute(
                    "SELECT pg_terminate_backend(pid) FROM pg_stat_activity WHERE pid <> pg_backend_pid() ORDER BY random() LIMIT 1",
                )
                .expect("terminate");
            std::thread::sleep(Duration::from_millis(2));
        }
        stop.store(true, std::sync::atomic::Ordering::Relaxed);
    });
    until("all have left", || is(&mut admin, "SELECT count(*) = 1 FROM pg_stat_activity"));
    admin.batch_execute("SET lock_timeout = '1s'; UPDATE t SET n = 0; SELECT pg_advisory_lock(id) FROM t").expect("no lock is left");
    assert_eq!(text_value(&mut admin, "SELECT count(*) FROM pg_locks WHERE pid <> pg_backend_pid()").as_deref(), Some("0"));
}
