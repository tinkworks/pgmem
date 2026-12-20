//! DDL in two open transactions that touch unrelated objects does not interact (#403).
//!
//! Every object gets an OID no other open transaction can also hand out, so relation locks
//! (#208) keyed by OID never make one session wait for another's unrelated table, and both
//! transactions commit. Each statement that could wait runs in a thread with a bound, so a
//! regression fails the test instead of hanging it.

use crate::row_lock_waits::spawn_simple as spawn;
use crate::support::{expect_code, setup};
use postgres::Client;

/// Runs `sql` on `c` in a thread and fails the test if it has not returned in time (it is
/// waiting for a lock held by another session).
fn at_once(c: Client, sql: &'static str) -> Client {
    let w = spawn(c, sql);
    assert_eq!(w.outcome(), Ok(vec![]), "{sql}");
    w.join()
}

fn oids(c: &mut Client, names: &[&str]) -> Vec<u32> {
    names
        .iter()
        .map(|n| c.query_one("SELECT oid FROM pg_class WHERE relname = $1", &[n]).unwrap_or_else(|e| panic!("{n}: {e}")).get(0))
        .collect()
}

fn names(c: &mut Client, like: &str) -> Vec<String> {
    c.query("SELECT relname::text FROM pg_class WHERE relname LIKE $1 AND relkind IN ('r', 'v', 'S') ORDER BY 1", &[&like])
        .expect("pg_class")
        .iter()
        .map(|r| r.get(0))
        .collect()
}

/// The report of #403: B's CREATE TABLE returns at once, A's COMMIT succeeds (0.2.1 failed it
/// with 40001), and a third session creates a table after both.
#[test]
fn unrelated_create_tables_in_two_sessions_both_commit() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TABLE a (i int)").expect("A");
    let mut b = at_once(b, "CREATE TABLE b (i int)");
    a.batch_execute("COMMIT").expect("A commits");
    b.batch_execute("CREATE TABLE c (i int)").expect("C");
    assert_eq!(names(&mut a, "_"), ["a", "b", "c"]);
    let mut o = oids(&mut a, &["a", "b", "c"]);
    o.sort();
    o.dedup();
    assert_eq!(o.len(), 3, "OIDs are unique");
}

/// A table's indexes, constraints, sequences (serial) and row type take OIDs too.
#[test]
fn tables_with_indexes_and_serials_do_not_share_oids() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TABLE a (id serial PRIMARY KEY, u int UNIQUE, c int CHECK (c > 0))").expect("A");
    let mut b = at_once(b, "CREATE TABLE b (id serial PRIMARY KEY, u int UNIQUE, c int CHECK (c > 0))");
    a.batch_execute("COMMIT").expect("A commits");
    let all: Vec<u32> = b.query("SELECT oid FROM pg_class ORDER BY oid", &[]).expect("pg_class").iter().map(|r| r.get(0)).collect();
    let mut dedup = all.clone();
    dedup.dedup();
    assert_eq!(all, dedup, "pg_class OIDs are unique");
    let cons: Vec<u32> =
        b.query("SELECT oid FROM pg_constraint ORDER BY oid", &[]).expect("pg_constraint").iter().map(|r| r.get(0)).collect();
    let mut dedup = cons.clone();
    dedup.dedup();
    assert!(cons.len() >= 6);
    assert_eq!(cons, dedup, "pg_constraint OIDs are unique");
    let types: Vec<u32> = b
        .query("SELECT oid FROM pg_type WHERE typname IN ('a', 'b', '_a', '_b')", &[])
        .expect("pg_type")
        .iter()
        .map(|r| r.get(0))
        .collect();
    assert_eq!(types.len(), 4);
    let mut dedup = types.clone();
    dedup.sort();
    dedup.dedup();
    assert_eq!(dedup.len(), 4);
    b.batch_execute("INSERT INTO a (u, c) VALUES (1, 1); INSERT INTO b (u, c) VALUES (1, 1)").expect("both usable");
}

/// A rolls back: B's table stays, A's is gone, and the next table gets another OID.
#[test]
fn a_rollback_of_the_first_session_leaves_the_second_table() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TABLE a (i int)").expect("A");
    let mut b = at_once(b, "CREATE TABLE b (i int)");
    a.batch_execute("ROLLBACK").expect("rollback");
    b.batch_execute("CREATE TABLE c (i int)").expect("C");
    assert_eq!(names(&mut a, "_"), ["b", "c"]);
    let o = oids(&mut a, &["b", "c"]);
    assert_ne!(o[0], o[1]);
}

/// Both sessions are in transactions and both commit, in either order.
#[test]
fn two_open_transactions_creating_tables_both_commit() {
    for a_first in [true, false] {
        let (db, mut a) = setup();
        let mut b = db.connect();
        a.batch_execute("BEGIN; CREATE TABLE a (i int)").expect("A");
        b.batch_execute("BEGIN").expect("B");
        let mut b = at_once(b, "CREATE TABLE b (i int)");
        if a_first {
            a.batch_execute("COMMIT").expect("A commits");
            b.batch_execute("COMMIT").expect("B commits");
        } else {
            b.batch_execute("COMMIT").expect("B commits");
            a.batch_execute("COMMIT").expect("A commits");
        }
        assert_eq!(names(&mut a, "_"), ["a", "b"]);
    }
}

/// Temporary tables are private to a session and never wait for anything.
#[test]
fn temporary_tables_of_two_sessions_do_not_wait() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TEMP TABLE ta (i int)").expect("A");
    let mut b = at_once(b, "CREATE TEMP TABLE tb (i int)");
    b = at_once(b, "CREATE TABLE b (i int)");
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(names(&mut a, "ta"), ["ta"]);
    assert_eq!(names(&mut b, "tb"), ["tb"]);
    assert_eq!(names(&mut a, "b"), ["b"]);
}

/// A new sequence in each session, used with `nextval`, in open transactions.
#[test]
fn new_sequences_used_with_nextval_do_not_wait() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute("BEGIN; CREATE SEQUENCE sa").expect("A");
    b.batch_execute("BEGIN").expect("B");
    let b = at_once(b, "CREATE SEQUENCE sb");
    let w = spawn(b, "SELECT nextval('sb')");
    assert_eq!(w.outcome(), Ok(vec![1]));
    let mut b = w.join();
    let w = spawn(a, "SELECT nextval('sa')");
    assert_eq!(w.outcome(), Ok(vec![1]));
    let mut a = w.join();
    a.batch_execute("COMMIT").expect("A commits");
    b.batch_execute("COMMIT").expect("B commits");
    assert_eq!(a.query_one("SELECT nextval('sa') + nextval('sb')", &[]).expect("both").get::<_, i64>(0), 4);
}

/// Views, functions, types, schemas and indexes created concurrently.
#[test]
fn every_kind_of_object_can_be_created_concurrently() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute("CREATE TABLE base (i int); CREATE TABLE base2 (i int)").expect("setup");
    a.batch_execute("BEGIN").expect("A");
    a.batch_execute(
        "CREATE VIEW va AS SELECT i FROM base; CREATE FUNCTION fa() RETURNS int LANGUAGE sql AS 'SELECT 1'; \
         CREATE TYPE ta AS ENUM ('x'); CREATE SCHEMA sa; CREATE TABLE sa.t (i int); CREATE INDEX ia ON base (i)",
    )
    .expect("A objects");
    for sql in [
        "CREATE VIEW vb AS SELECT i FROM base",
        "CREATE FUNCTION fb() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "CREATE TYPE tb AS ENUM ('y')",
        "CREATE SCHEMA sb",
        "CREATE TABLE sb.t (i int)",
        "CREATE INDEX ib ON base2 (i)",
    ] {
        b = at_once(b, sql);
    }
    a.batch_execute("COMMIT").expect("A commits");
    let mut all: Vec<u32> = a
        .query(
            "SELECT oid FROM pg_class UNION ALL SELECT oid FROM pg_proc WHERE proname IN ('fa', 'fb') \
             UNION ALL SELECT oid FROM pg_type WHERE typname IN ('ta', 'tb') UNION ALL SELECT oid FROM pg_namespace",
            &[],
        )
        .expect("oids")
        .iter()
        .map(|r| r.get(0))
        .collect();
    let n = all.len();
    all.sort();
    all.dedup();
    assert_eq!(all.len(), n, "no object shares an OID with another");
}

/// A savepoint rollback in A does not give its OIDs back for B's table to clash with.
#[test]
fn savepoints_do_not_reuse_oids_of_other_sessions() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; SAVEPOINT s; CREATE TABLE a1 (i int); ROLLBACK TO s; CREATE TABLE a2 (i int)").expect("A");
    let mut b = at_once(b, "CREATE TABLE b (i int)");
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(names(&mut b, "a2"), ["a2"]);
    assert_eq!(names(&mut b, "b"), ["b"]);
    let o = oids(&mut a, &["a2", "b"]);
    assert_ne!(o[0], o[1]);
}

/// Unrelated ALTERs of two existing tables in open transactions both commit.
#[test]
fn alter_table_on_different_tables_both_commit() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("CREATE TABLE t1 (i int); CREATE TABLE t2 (i int)").expect("setup");
    a.batch_execute("BEGIN; ALTER TABLE t1 ADD COLUMN x int").expect("A");
    let mut b = at_once(b, "ALTER TABLE t2 ADD COLUMN y int");
    a.batch_execute("COMMIT").expect("A commits");
    b.batch_execute("INSERT INTO t1 (i, x) VALUES (1, 2); INSERT INTO t2 (i, y) VALUES (3, 4)").expect("both altered");
}

/// Real conflicts still conflict: the same name waits for the first creator, then fails.
#[test]
fn creating_the_same_name_waits_and_then_fails() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TABLE same (i int)").expect("A");
    let w = spawn(b, "CREATE TABLE same (i int)");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(w.outcome().expect_err("duplicate"), "23505");
    w.join();
    // and after A rolls back instead, B's table is created
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("BEGIN; CREATE TABLE same (i int)").expect("A");
    let w = spawn(b, "CREATE TABLE same (i int)");
    w.assert_waiting(&db);
    a.batch_execute("ROLLBACK").expect("rollback");
    assert_eq!(w.outcome(), Ok(vec![]));
    w.join();
}

/// DDL on a table another transaction holds locked still waits.
#[test]
fn ddl_on_a_locked_table_still_waits() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("CREATE TABLE t (i int)").expect("setup");
    a.batch_execute("BEGIN; ALTER TABLE t ADD COLUMN x int").expect("A");
    let w = spawn(b, "DROP TABLE t");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(w.outcome(), Ok(vec![]));
    let r = w.join().batch_execute("SELECT * FROM t");
    expect_code(r, "42P01");
}

/// pgmem only: on a current-thread runtime nothing here may wait (a wait fails with 0A000), so
/// unrelated DDL in two open transactions goes through.
#[test]
fn unrelated_ddl_on_a_current_thread_runtime_does_not_need_to_wait() {
    if crate::support::TestDb::new().is_real_postgres() {
        return;
    }
    let db = std::sync::Arc::new(pgmem_storage::Database::new());
    let shared = std::sync::Arc::new(pgmem_wire::Shared::new(db, std::sync::Arc::new(pgmem_exec::ServerClock::default())));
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
    a.batch_execute("BEGIN; CREATE TABLE a (i int); CREATE TEMP TABLE ta (i int); CREATE SEQUENCE sa").expect("A");
    b.batch_execute("CREATE TABLE b (i int); CREATE TEMP TABLE tb (i int); CREATE SEQUENCE sb").expect("B, no 0A000");
    a.batch_execute("COMMIT").expect("A commits");
    let e = {
        a.batch_execute("BEGIN; CREATE TABLE same (i int)").expect("A");
        expect_code(b.batch_execute("CREATE TABLE same (i int)"), "0A000")
    };
    drop(e);
    a.batch_execute("ROLLBACK").expect("rollback");
    drop((a, b));
    stop.send(true).expect("stop");
    server.join().expect("server");
}
