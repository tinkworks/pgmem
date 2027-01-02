//! DDL in two open transactions that touch unrelated objects does not interact (#403).
//!
//! Every object gets an OID no other open transaction can also hand out, so relation locks
//! (#208) keyed by OID never make one session wait for another's unrelated table, and both
//! transactions commit. Each statement that could wait runs in a thread with a bound, so a
//! regression fails the test instead of hanging it.

use crate::row_lock_waits::spawn_simple as spawn;
use crate::support::{RawConn, TestDb, expect_code, setup, text_value};
use postgres::Client;
use std::time::Duration;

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
    c.query("SELECT relname::text FROM pg_class WHERE relname LIKE $1 AND relkind IN ('r', 'v', 'S', 'i') ORDER BY 1", &[&like])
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
         CREATE TYPE ta AS ENUM ('x'); CREATE SCHEMA sa; CREATE TABLE sa.ta2 (i int); CREATE INDEX ia ON base (i)",
    )
    .expect("A objects");
    for sql in [
        "CREATE VIEW vb AS SELECT i FROM base2",
        "CREATE FUNCTION fb() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "CREATE TYPE tb AS ENUM ('y')",
        "CREATE SCHEMA sb",
        "CREATE TABLE sb.tb2 (i int)",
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

/// An ALTER of an existing table in one open transaction and another session's new table both
/// commit, whichever commits first.
#[test]
fn alter_table_and_an_unrelated_create_table_both_commit() {
    for a_first in [true, false] {
        let (db, mut a) = setup();
        let b = db.connect();
        a.batch_execute("CREATE TABLE t1 (i int)").expect("setup");
        a.batch_execute("BEGIN; ALTER TABLE t1 ADD COLUMN x int").expect("A");
        let mut b = at_once(b, "BEGIN; CREATE TABLE t2 (i int)");
        if a_first {
            a.batch_execute("COMMIT").expect("A commits");
            b.batch_execute("COMMIT").expect("B commits");
            b.batch_execute("INSERT INTO t1 (i, x) VALUES (1, 2); INSERT INTO t2 (i) VALUES (3)").expect("both exist");
        } else {
            b.batch_execute("COMMIT").expect("B commits");
            a.batch_execute("COMMIT").expect("A commits");
            b.batch_execute("INSERT INTO t1 (i, x) VALUES (1, 2); INSERT INTO t2 (i) VALUES (3)").expect("both exist");
        }
    }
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

/// Runs `b_sql` in B's open transaction while A's, with `a_sql` run, is still open. B's statement
/// may wait for A (it does on PostgreSQL when the two collide); A commits, then B's statement
/// and its COMMIT are given their turn. Returns whether B's statement succeeded, B's COMMIT
/// outcome, and a fresh connection. Everything that could wait is bounded.
fn race(setup_sql: &str, a_sql: &str, b_sql: &'static str, b_warm: &str) -> (Result<(), String>, Result<(), String>, TestDb, Client) {
    race_at("READ COMMITTED", setup_sql, a_sql, b_sql, b_warm)
}

/// [`race`] with B at isolation level `level`.
fn race_at(
    level: &str,
    setup_sql: &str,
    a_sql: &str,
    b_sql: &'static str,
    b_warm: &str,
) -> (Result<(), String>, Result<(), String>, TestDb, Client) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).expect("setup");
    a.batch_execute("BEGIN").expect("A begins");
    a.batch_execute(a_sql).expect("A");
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; {b_warm}")).expect("B begins");
    let w = spawn(b, b_sql);
    let early = w.outcome_within(Duration::from_millis(150));
    a.batch_execute("COMMIT").expect("A commits");
    let stmt = early.unwrap_or_else(|| w.outcome()).map(|_| ());
    let mut b = w.join();
    let commit = if stmt.is_ok() {
        b.batch_execute("COMMIT").map_err(|e| crate::support::sqlstate(&e))
    } else {
        // the aborted transaction (or the rolled-back one) ends here
        b.batch_execute("ROLLBACK").map(|_| ()).map_err(|e| crate::support::sqlstate(&e))
    };
    (stmt, commit, db, a)
}

/// `SELECT (...)::int`: 1 when the catalog is consistent.
fn holds(c: &mut Client, sql: &str) {
    let ok: i32 = c.query_one(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).get(0);
    assert_eq!(ok, 1, "{sql}");
}

/// Two open transactions that create a same-named object: B's statement waits for A and then fails
/// with `code`.
fn duplicates_never_commit(setup_sql: &str, a_sql: &str, b_sql: &'static str, code: &str, check: &str) {
    let (stmt, _, _db, mut c) = race(setup_sql, a_sql, b_sql, "CREATE TABLE zz_b (i int)");
    assert_eq!(stmt, Err(code.to_owned()), "A `{a_sql}`, B `{b_sql}`");
    holds(&mut c, check);
}

#[test]
fn same_function_in_two_transactions_does_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_proc WHERE proname = 'f'",
    );
}

#[test]
fn same_index_name_on_two_tables_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE t1 (i int); CREATE TABLE t2 (i int)",
        "CREATE INDEX ix ON t1 (i)",
        "CREATE INDEX ix ON t2 (i)",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'ix'",
    );
}

#[test]
fn table_and_sequence_of_one_name_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (i int)",
        "CREATE SEQUENCE x",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'x'",
    );
}

#[test]
fn table_and_type_of_one_name_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (i int)",
        "CREATE TYPE x AS ENUM ('a')",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_type WHERE typname = 'x'",
    );
}

#[test]
fn serial_sequence_name_taken_by_another_table_does_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (id serial)",
        "CREATE TABLE x_id_seq (i int)",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'x_id_seq'",
    );
}

#[test]
fn two_partitions_with_one_bound_do_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE par (i int) PARTITION BY RANGE (i)",
        "CREATE TABLE p1 PARTITION OF par FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE p2 PARTITION OF par FOR VALUES FROM (0) TO (10)",
        "42P17",
        "SELECT (count(*) <= 1)::int FROM pg_inherits WHERE inhparent = 'par'::regclass",
    );
}

#[test]
fn same_statistics_name_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE t1 (a int, b int); CREATE TABLE t2 (a int, b int)",
        "CREATE STATISTICS st ON a, b FROM t1",
        "CREATE STATISTICS st ON a, b FROM t2",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_statistic_ext WHERE stxname = 'st'",
    );
}

#[test]
fn same_cast_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TYPE ct AS (a int); CREATE FUNCTION cf(ct) RETURNS text LANGUAGE sql AS 'SELECT 1::text'",
        "CREATE CAST (ct AS text) WITH FUNCTION cf(ct)",
        "CREATE CAST (ct AS text) WITH FUNCTION cf(ct)",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_cast WHERE castsource = 'ct'::regtype",
    );
}

/// B writes to a table after A committed a change to its definition, in a transaction whose
/// catalog copy is older. What B wrote must fit the new definition: on PostgreSQL the statement
/// fails (or converts the value). The table
/// holds nothing that breaks its definition, and `check` (1 = fine) says so.
fn stale_write(setup_sql: &str, a_ddl: &str, b_write: &'static str, check: &str) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).expect("setup");
    b.batch_execute("BEGIN; CREATE TABLE zz_b (i int)").expect("B begins with DDL of its own");
    a.batch_execute(a_ddl).expect("A alters and commits");
    let w = spawn(b, b_write);
    let stmt = w.outcome();
    let mut b = w.join();
    let _ = if stmt.is_ok() { b.batch_execute("COMMIT") } else { b.batch_execute("ROLLBACK") };
    holds(&mut a, check);
}

#[test]
fn a_row_breaking_a_check_added_meanwhile_is_not_committed() {
    stale_write(
        "CREATE TABLE t (i int)",
        "ALTER TABLE t ADD CHECK (i > 0)",
        "INSERT INTO t VALUES (-1)",
        "SELECT (count(*) = 0)::int FROM t WHERE i <= 0",
    );
}

#[test]
fn a_value_for_a_column_retyped_meanwhile_is_not_committed_as_the_old_type() {
    stale_write(
        "CREATE TABLE t (i int)",
        "ALTER TABLE t ALTER COLUMN i TYPE text",
        "INSERT INTO t VALUES (7)",
        "SELECT (count(*) <= 1 AND coalesce(bool_and(i = '7'), true))::int FROM t",
    );
}

#[test]
fn a_row_for_a_column_dropped_meanwhile_is_not_committed() {
    stale_write(
        "CREATE TABLE t (i int, j int)",
        "ALTER TABLE t DROP COLUMN i",
        "INSERT INTO t (i, j) VALUES (1, 2)",
        "SELECT (count(*) = 0)::int FROM t",
    );
}

#[test]
fn a_view_on_a_column_dropped_meanwhile_is_not_committed() {
    stale_write(
        "CREATE TABLE t (i int, j int)",
        "ALTER TABLE t DROP COLUMN i",
        "CREATE VIEW vz AS SELECT i FROM t",
        "SELECT (count(*) = 0)::int FROM pg_class WHERE relname = 'vz'",
    );
}

#[test]
fn a_foreign_key_to_a_primary_key_dropped_meanwhile_is_not_committed() {
    stale_write(
        "CREATE TABLE p (id int PRIMARY KEY)",
        "ALTER TABLE p DROP CONSTRAINT p_pkey",
        "CREATE TABLE c (p int REFERENCES p (id))",
        "SELECT (count(*) = 0)::int FROM pg_class WHERE relname = 'c'",
    );
}

/// `CREATE TABLE IF NOT EXISTS` / `CREATE SEQUENCE IF NOT EXISTS` of an existing name in two open
/// transactions (what migration runners do) skip at once; nothing waits.
#[test]
fn if_not_exists_of_an_existing_name_does_not_wait() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("CREATE TABLE m (i int); CREATE SEQUENCE sq").expect("setup");
    a.batch_execute("BEGIN; CREATE TABLE IF NOT EXISTS m (i int); CREATE SEQUENCE IF NOT EXISTS sq").expect("A");
    let b = at_once(b, "CREATE TABLE IF NOT EXISTS m (i int)");
    at_once(b, "CREATE SEQUENCE IF NOT EXISTS sq");
    a.batch_execute("COMMIT").expect("A commits");
}

/// `CREATE OR REPLACE VIEW` of an existing view in two open transactions: B waits for A's lock
/// on the view, then replaces it.
#[test]
fn or_replace_view_of_an_existing_view_waits_for_the_lock_and_replaces() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("CREATE VIEW v AS SELECT 1 AS x").expect("setup");
    a.batch_execute("BEGIN; CREATE OR REPLACE VIEW v AS SELECT 2 AS x").expect("A");
    let w = spawn(b, "CREATE OR REPLACE VIEW v AS SELECT 3 AS x");
    let early = w.outcome_within(Duration::from_millis(500));
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(early.unwrap_or_else(|| w.outcome()), Ok(vec![]));
    w.join();
    assert_eq!(a.query_one("SELECT x FROM v", &[]).expect("v").get::<_, i32>(0), 3);
}

/// Grants on tables created in two open transactions merge by object (migrations GRANT on every
/// table they create).
#[test]
fn grants_on_new_tables_in_two_transactions_both_commit() {
    let (db, mut a) = setup();
    let b = db.connect();
    a.batch_execute("DROP ROLE IF EXISTS cd_reader; CREATE ROLE cd_reader").expect("role");
    a.batch_execute("BEGIN; CREATE TABLE ga (i int); GRANT SELECT ON ga TO cd_reader").expect("A");
    let mut b = at_once(b, "BEGIN; CREATE TABLE gb (i int); GRANT SELECT ON gb TO cd_reader; GRANT INSERT ON gb TO PUBLIC");
    a.batch_execute("COMMIT").expect("A commits");
    b.batch_execute("COMMIT").expect("B commits");
    holds(
        &mut a,
        "SELECT (has_table_privilege('cd_reader', 'ga', 'SELECT') AND has_table_privilege('cd_reader', 'gb', 'SELECT') \
         AND has_table_privilege('cd_reader', 'gb', 'INSERT') AND NOT has_table_privilege('cd_reader', 'ga', 'INSERT'))::int",
    );
}

/// A foreign key A committed meanwhile, and B deletes or truncates the parent row it never saw
/// referenced: no orphan is committed (on PostgreSQL B's statement fails with 23503 / 0A000).
const ORPHANS: &str = "SELECT (count(*) = 0)::int FROM c WHERE p NOT IN (SELECT id FROM p)";
const PARENT_CHILD: &str =
    "CREATE TABLE p (id int PRIMARY KEY); CREATE TABLE c (p int); INSERT INTO p VALUES (1); INSERT INTO c VALUES (1)";

#[test]
fn a_parent_row_deleted_after_a_foreign_key_was_added_meanwhile() {
    stale_write(PARENT_CHILD, "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)", "DELETE FROM p", ORPHANS);
}

#[test]
fn a_parent_truncated_after_a_foreign_key_was_added_meanwhile() {
    stale_write(PARENT_CHILD, "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)", "TRUNCATE p", ORPHANS);
}

#[test]
fn a_parent_row_deleted_after_a_child_with_a_row_was_created_meanwhile() {
    stale_write(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1)",
        "CREATE TABLE c (p int REFERENCES p (id)); INSERT INTO c VALUES (1)",
        "DELETE FROM p",
        ORPHANS,
    );
}

/// What a child inherits from its parent: every column of the parent is in the child.
const CHILD_HAS_COLUMN: &str = "SELECT (to_regclass('c') IS NULL OR (SELECT count(*) FROM pg_attribute WHERE attrelid = to_regclass('c') AND attname = 'x' AND NOT attisdropped) \
     = (SELECT count(*) FROM pg_attribute WHERE attrelid = 'p'::regclass AND attname = 'x' AND NOT attisdropped))::int";
const CHILD_HAS_CHECK: &str = "SELECT (to_regclass('c') IS NULL OR (SELECT count(*) FROM pg_constraint WHERE conrelid = to_regclass('c') AND contype = 'c') \
     = (SELECT count(*) FROM pg_constraint WHERE conrelid = 'p'::regclass AND contype = 'c'))::int";

#[test]
fn a_column_added_to_a_parent_after_a_child_was_created_meanwhile() {
    stale_write("CREATE TABLE p (i int)", "CREATE TABLE c () INHERITS (p)", "ALTER TABLE p ADD COLUMN x int", CHILD_HAS_COLUMN);
}

#[test]
fn a_check_added_to_a_parent_after_a_child_was_attached_meanwhile() {
    stale_write(
        "CREATE TABLE p (i int); CREATE TABLE c (i int)",
        "ALTER TABLE c INHERIT p",
        "ALTER TABLE p ADD CONSTRAINT pc CHECK (i > 0)",
        CHILD_HAS_CHECK,
    );
}

#[test]
fn a_child_created_after_a_column_was_added_to_the_parent_meanwhile() {
    stale_write("CREATE TABLE p (i int)", "ALTER TABLE p ADD COLUMN x int", "CREATE TABLE c () INHERITS (p)", CHILD_HAS_COLUMN);
}

#[test]
fn a_child_created_after_a_check_was_added_to_the_parent_meanwhile() {
    stale_write(
        "CREATE TABLE p (i int)",
        "ALTER TABLE p ADD CONSTRAINT pc CHECK (i > 0)",
        "CREATE TABLE c () INHERITS (p)",
        CHILD_HAS_CHECK,
    );
}

#[test]
fn an_insert_after_the_privilege_was_revoked_meanwhile() {
    stale_write(
        "DROP ROLE IF EXISTS cd_rev; CREATE ROLE cd_rev; CREATE TABLE t (i int); GRANT INSERT ON t TO cd_rev",
        "REVOKE INSERT ON t FROM cd_rev",
        "SET ROLE cd_rev; INSERT INTO t VALUES (1)",
        "SELECT (count(*) = 0)::int FROM t",
    );
}

#[test]
fn an_insert_into_a_partitioned_parent_after_row_security_was_enabled_meanwhile() {
    stale_write(
        "DROP ROLE IF EXISTS cd_rls; CREATE ROLE cd_rls; CREATE TABLE pt (i int) PARTITION BY RANGE (i); \
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10); GRANT INSERT ON pt, pt1 TO cd_rls",
        "ALTER TABLE pt ENABLE ROW LEVEL SECURITY",
        "SET ROLE cd_rls; INSERT INTO pt VALUES (1)",
        "SELECT (count(*) = 0)::int FROM pt",
    );
}

#[test]
fn an_insert_after_the_trigger_function_was_replaced_meanwhile() {
    stale_write(
        "CREATE TABLE t (i int); CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.i := 1; RETURN NEW; END'; \
         CREATE TRIGGER tr BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trg()",
        "CREATE OR REPLACE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.i := 2; RETURN NEW; END'",
        "INSERT INTO t VALUES (0)",
        "SELECT (count(*) = 0 OR bool_and(i = 2))::int FROM t",
    );
}

#[test]
fn an_insert_into_a_view_after_an_instead_of_trigger_was_added_meanwhile() {
    stale_write(
        "CREATE TABLE t (i int); CREATE VIEW vv AS SELECT i FROM t",
        "CREATE FUNCTION vtrg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN INSERT INTO t VALUES (NEW.i + 100); RETURN NEW; END'; \
         CREATE TRIGGER vt INSTEAD OF INSERT ON vv FOR EACH ROW EXECUTE FUNCTION vtrg()",
        "INSERT INTO vv VALUES (1)",
        "SELECT (count(*) = 0 OR bool_and(i = 101))::int FROM t",
    );
}

#[test]
fn a_table_created_after_default_privileges_changed_meanwhile() {
    stale_write(
        "DROP ROLE IF EXISTS cd_dp; CREATE ROLE cd_dp",
        "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO cd_dp",
        "CREATE TABLE nt (i int)",
        "SELECT (CASE WHEN EXISTS (SELECT 1 FROM pg_class WHERE relname = 'nt') THEN has_table_privilege('cd_dp', 'nt', 'SELECT') ELSE true END)::int",
    );
}

#[test]
fn a_view_created_on_a_function_renamed_meanwhile() {
    stale_write(
        "CREATE FUNCTION f1() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "ALTER FUNCTION f1() RENAME TO f2",
        "CREATE VIEW vf AS SELECT f1() AS x",
        "SELECT (count(*) = 0)::int FROM pg_class WHERE relname = 'vf'",
    );
}

/// B has an open transaction with DDL of its own (an unrelated table); A changes something B's
/// statement then reads, and B commits. B's statement sees A's change: `outcome` is what it gives,
/// and `check` (1 = fine) holds afterwards.
fn sees(setup_sql: &str, a_ddl: &str, b_stmt: &'static str, outcome: Result<(), &str>, check: &str) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).expect("setup");
    b.batch_execute("BEGIN; CREATE TABLE zz_b (i int)").expect("B begins with DDL of its own");
    a.batch_execute(a_ddl).expect("A commits");
    let w = spawn(b, b_stmt);
    let stmt = w.outcome().map(|_| ());
    let mut b = w.join();
    b.batch_execute(if stmt.is_ok() { "COMMIT" } else { "ROLLBACK" }).expect("B ends");
    assert_eq!(stmt, outcome.map_err(str::to_owned), "A `{a_ddl}`, B `{b_stmt}`");
    holds(&mut a, check);
}

#[test]
fn create_table_as_after_a_column_was_retyped_meanwhile() {
    sees(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1)",
        "ALTER TABLE t ALTER a TYPE text USING 'abc'",
        "CREATE TABLE n AS SELECT a FROM t",
        Ok(()),
        "SELECT (to_regclass('n') IS NULL OR (SELECT data_type FROM information_schema.columns WHERE table_name = 'n' AND column_name = 'a') = 'text')::int",
    );
}

#[test]
fn insert_select_after_a_column_was_retyped_meanwhile() {
    sees(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int)",
        "ALTER TABLE t ALTER a TYPE text USING 'abc'",
        "INSERT INTO n SELECT a FROM t",
        Err("42804"),
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_after_select_was_revoked_meanwhile() {
    sees(
        "DROP ROLE IF EXISTS cd_rd; CREATE ROLE cd_rd; CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int); \
         GRANT SELECT ON t TO cd_rd; GRANT INSERT ON n TO cd_rd",
        "REVOKE SELECT ON t FROM cd_rd",
        "SET ROLE cd_rd; INSERT INTO n SELECT a FROM t",
        Err("42501"),
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_after_row_security_was_enabled_meanwhile() {
    sees(
        "DROP ROLE IF EXISTS cd_rd2; CREATE ROLE cd_rd2; CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int); \
         GRANT SELECT ON t TO cd_rd2; GRANT INSERT ON n TO cd_rd2",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "SET ROLE cd_rd2; INSERT INTO n SELECT a FROM t",
        Ok(()),
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_from_a_view_replaced_meanwhile() {
    sees(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE VIEW vw AS SELECT a FROM t; CREATE TABLE n (a int)",
        "CREATE OR REPLACE VIEW vw AS SELECT a + 100 AS a FROM t",
        "INSERT INTO n SELECT a FROM vw",
        Ok(()),
        "SELECT (SELECT count(*) = 0 OR bool_and(a > 100) FROM n)::int",
    );
}

#[test]
fn insert_select_calling_a_function_replaced_meanwhile() {
    sees(
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE TABLE n (a int)",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "INSERT INTO n SELECT f()",
        Ok(()),
        "SELECT (SELECT count(*) = 0 OR bool_and(a = 2) FROM n)::int",
    );
}

#[test]
fn create_table_like_after_a_column_was_added_meanwhile() {
    sees(
        "CREATE TABLE t (a int)",
        "ALTER TABLE t ADD COLUMN b int",
        "CREATE TABLE n (LIKE t)",
        Ok(()),
        "SELECT (to_regclass('n') IS NULL OR (SELECT count(*) FROM information_schema.columns WHERE table_name = 'n') \
         = (SELECT count(*) FROM information_schema.columns WHERE table_name = 't'))::int",
    );
}

#[test]
fn select_star_view_after_a_column_was_added_meanwhile() {
    sees(
        "CREATE TABLE t (a int)",
        "ALTER TABLE t ADD COLUMN b int",
        "CREATE VIEW sv AS SELECT * FROM t",
        Ok(()),
        "SELECT (to_regclass('sv') IS NULL OR (SELECT count(*) FROM information_schema.columns WHERE table_name = 'sv') \
         = (SELECT count(*) FROM information_schema.columns WHERE table_name = 't'))::int",
    );
}

#[test]
fn a_foreign_key_to_a_quoted_key_dropped_meanwhile() {
    sees(
        "CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY)",
        "ALTER TABLE \"a\"\"b\" DROP CONSTRAINT \"a\"\"b_pkey\"",
        "CREATE TABLE c (p int REFERENCES \"a\"\"b\" (id))",
        Err("42830"),
        "SELECT (to_regclass('c') IS NULL)::int",
    );
}

#[test]
fn a_quoted_parent_row_deleted_after_a_foreign_key_was_added_meanwhile() {
    sees(
        "CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY); CREATE TABLE c (p int); INSERT INTO \"a\"\"b\" VALUES (1); INSERT INTO c VALUES (1)",
        "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES \"a\"\"b\" (id)",
        "DELETE FROM \"a\"\"b\"",
        Err("23503"),
        "SELECT (count(*) = 0)::int FROM c WHERE p NOT IN (SELECT id FROM \"a\"\"b\")",
    );
}

#[test]
fn a_column_of_a_row_type_after_the_table_changed_meanwhile() {
    sees("CREATE TABLE t (a int)", "ALTER TABLE t ADD COLUMN b int", "CREATE TABLE n (r t)", Ok(()), "SELECT 1");
}

const SETUP: &str = "CREATE TABLE t1 (i int PRIMARY KEY); CREATE TABLE t2 (i int); INSERT INTO t1 VALUES (1); \
    CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY); INSERT INTO \"a\"\"b\" VALUES (1); \
    CREATE VIEW v AS SELECT i FROM t1; GRANT SELECT ON t2 TO PUBLIC; \
    CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'";

/// Statements two transactions run against [`SETUP`]: new tables (one name twice), ALTERs, writes,
/// deletes and TRUNCATE, indexes, drops, functions (replaced and renamed), foreign keys,
/// inheritance, GRANT and REVOKE, triggers, policies and default privileges.
const STATEMENTS: [&str; 29] = [
    "CREATE TABLE n1 (i int)",
    "ALTER TABLE t1 ADD COLUMN x int",
    "ALTER TABLE t1 ADD CHECK (i > 0)",
    "INSERT INTO t1 VALUES (-1)",
    "DELETE FROM t1",
    "TRUNCATE t1",
    "DROP TABLE t2",
    "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
    "ALTER TABLE t2 ADD FOREIGN KEY (i) REFERENCES t1 (i)",
    "CREATE TABLE c1 () INHERITS (t2)",
    "ALTER TABLE t2 ADD COLUMN y int",
    "GRANT SELECT ON t1 TO PUBLIC",
    "REVOKE SELECT ON t2 FROM PUBLIC",
    "CREATE TRIGGER tr1 BEFORE INSERT ON t1 FOR EACH ROW EXECUTE FUNCTION trg()",
    "CREATE POLICY p1 ON t1 USING (true)",
    "CREATE OR REPLACE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN NEW.i := 5; RETURN NEW; END'",
    "ALTER FUNCTION trg() RENAME TO trg2",
    "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC",
    "CREATE TABLE n2 AS SELECT i FROM t1",
    "CREATE TABLE n4 (LIKE t1)",
    "INSERT INTO t2 SELECT i FROM t1",
    "CREATE TABLE n5 (r t1)",
    "CREATE TABLE \"q\"\"t\" (i int)",
    "CREATE TABLE n6 (p int REFERENCES \"a\"\"b\" (id))",
    "DROP TABLE \"a\"\"b\" CASCADE",
    "CREATE TABLE n1 (i int, j int)",
    "CREATE INDEX ix ON t1 (i)",
    "CREATE INDEX ON t1 (i)",
    "DROP FUNCTION trg()",
];

/// The first column of every row of `q`, as text.
fn texts(c: &mut Client, q: &str) -> Vec<String> {
    c.simple_query(q)
        .unwrap_or_else(|e| {
            panic!("{q}: {}", e.as_db_error().map_or_else(|| e.to_string(), |d| format!("{}: {}", d.code().code(), d.message())))
        })
        .iter()
        .filter_map(|m| match m {
            postgres::SimpleQueryMessage::Row(r) => r.get(0).map(str::to_owned),
            _ => None,
        })
        .collect()
}

/// Everything observable about the schema and rows of [`SETUP`]'s database, without OIDs.
fn state(c: &mut Client) -> Vec<String> {
    let mut out = Vec::new();
    for q in [
        "SELECT relname::text || ' ' || relkind::text FROM pg_class WHERE relnamespace = 'public'::regnamespace ORDER BY 1",
        "SELECT table_name::text || '.' || column_name::text || ' ' || data_type::text FROM information_schema.columns WHERE table_schema = 'public' ORDER BY 1",
        "SELECT conname::text || ' ' || contype::text FROM pg_constraint WHERE connamespace = 'public'::regnamespace ORDER BY 1",
        "SELECT proname::text || ' ' || prosrc::text FROM pg_proc WHERE pronamespace = 'public'::regnamespace ORDER BY 1",
        "SELECT relname::text || ' ' || coalesce(relacl::text, '-') FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind = 'r' ORDER BY 1",
        "SELECT tgname::text FROM pg_trigger WHERE NOT tgisinternal ORDER BY 1",
        "SELECT polname::text FROM pg_policy ORDER BY 1",
        "SELECT defaclobjtype::text || coalesce(defaclacl::text, '') FROM pg_default_acl ORDER BY 1",
        "SELECT c.relname::text || ' < ' || p.relname::text FROM pg_inherits i JOIN pg_class c ON c.oid = i.inhrelid JOIN pg_class p ON p.oid = i.inhparent ORDER BY 1",
        "SELECT typname::text FROM pg_type WHERE typnamespace = 'public'::regnamespace AND typname !~ '^_' ORDER BY 1",
    ] {
        out.extend(texts(c, q));
    }
    let tables = texts(c, "SELECT relname::text FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind = 'r' ORDER BY 1");
    for t in tables {
        let (label, ident) = (t.replace('\'', "''"), t.replace('"', "\"\""));
        out.extend(texts(c, &format!("SELECT '{label}: ' || x::text FROM \"{ident}\" x ORDER BY 1")));
    }
    out
}

/// A database after `stmts` ran in order (a statement that fails is skipped, as a transaction
/// that fails leaves nothing behind).
fn after(stmts: &[&str]) -> Vec<String> {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    for s in stmts {
        let _ = c.batch_execute(s);
    }
    state(&mut c)
}

/// Any two transactions, each with one statement of [`STATEMENTS`], A committing first (B's
/// statement may wait for A): the database ends in the state of one serial order, or B failed and
/// only A's change is there. Failing with 40001 is allowed; a catalog or rows no serial
/// order could produce is not. One test per statement of A, so each stays short.
fn serial_outcomes(a: usize) {
    serial_outcomes_at("READ COMMITTED", a);
}

/// [`serial_outcomes`] with B at REPEATABLE READ. pgmem only: PostgreSQL's DDL reads the newest catalog
/// next to the rows of its snapshot, which is not always a serial order.
fn serial_outcomes_of_snapshots(a: usize) {
    if !self::setup().0.is_real_postgres() {
        serial_outcomes_at("REPEATABLE READ", a);
    }
}

fn serial_outcomes_at(level: &str, a: usize) {
    let a_sql = STATEMENTS[a];
    for b_sql in STATEMENTS {
        let (stmt, commit, _db, mut c) = race_at(level, SETUP, a_sql, b_sql, "CREATE TABLE zz_b (i int)");
        let got = state(&mut c);
        if stmt.is_err() || commit.is_err() {
            assert_eq!(got, after(&[a_sql]), "{level}, B failed: A `{a_sql}`, B `{b_sql}`");
        } else {
            let a_then_b = after(&[a_sql, "CREATE TABLE zz_b (i int)", b_sql]);
            let b_then_a = after(&["CREATE TABLE zz_b (i int)", b_sql, a_sql]);
            assert!(
                got == a_then_b || got == b_then_a,
                "{level}, A `{a_sql}`, B `{b_sql}`: {got:?}\nA then B: {a_then_b:?}\nB then A: {b_then_a:?}"
            );
        }
    }
}

macro_rules! serial_outcome_tests {
    ($run:ident: $($name:ident => $a:expr),* $(,)?) => { $(#[test] fn $name() { $run($a); })* };
}

serial_outcome_tests!(
    serial_outcomes:
    two_transactions_serial_outcome_a00 => 0,
    two_transactions_serial_outcome_a01 => 1,
    two_transactions_serial_outcome_a02 => 2,
    two_transactions_serial_outcome_a03 => 3,
    two_transactions_serial_outcome_a04 => 4,
    two_transactions_serial_outcome_a05 => 5,
    two_transactions_serial_outcome_a06 => 6,
    two_transactions_serial_outcome_a07 => 7,
    two_transactions_serial_outcome_a08 => 8,
    two_transactions_serial_outcome_a09 => 9,
    two_transactions_serial_outcome_a10 => 10,
    two_transactions_serial_outcome_a11 => 11,
    two_transactions_serial_outcome_a12 => 12,
    two_transactions_serial_outcome_a13 => 13,
    two_transactions_serial_outcome_a14 => 14,
    two_transactions_serial_outcome_a15 => 15,
    two_transactions_serial_outcome_a16 => 16,
    two_transactions_serial_outcome_a17 => 17,
    two_transactions_serial_outcome_a18 => 18,
    two_transactions_serial_outcome_a19 => 19,
    two_transactions_serial_outcome_a20 => 20,
    two_transactions_serial_outcome_a21 => 21,
    two_transactions_serial_outcome_a22 => 22,
    two_transactions_serial_outcome_a23 => 23,
    two_transactions_serial_outcome_a24 => 24,
    two_transactions_serial_outcome_a25 => 25,
    two_transactions_serial_outcome_a26 => 26,
    two_transactions_serial_outcome_a27 => 27,
    two_transactions_serial_outcome_a28 => 28,
);

serial_outcome_tests!(
    serial_outcomes_of_snapshots:
    repeatable_read_serial_outcome_a00 => 0,
    repeatable_read_serial_outcome_a01 => 1,
    repeatable_read_serial_outcome_a02 => 2,
    repeatable_read_serial_outcome_a03 => 3,
    repeatable_read_serial_outcome_a04 => 4,
    repeatable_read_serial_outcome_a05 => 5,
    repeatable_read_serial_outcome_a06 => 6,
    repeatable_read_serial_outcome_a07 => 7,
    repeatable_read_serial_outcome_a08 => 8,
    repeatable_read_serial_outcome_a09 => 9,
    repeatable_read_serial_outcome_a10 => 10,
    repeatable_read_serial_outcome_a11 => 11,
    repeatable_read_serial_outcome_a12 => 12,
    repeatable_read_serial_outcome_a13 => 13,
    repeatable_read_serial_outcome_a14 => 14,
    repeatable_read_serial_outcome_a15 => 15,
    repeatable_read_serial_outcome_a16 => 16,
    repeatable_read_serial_outcome_a17 => 17,
    repeatable_read_serial_outcome_a18 => 18,
    repeatable_read_serial_outcome_a19 => 19,
    repeatable_read_serial_outcome_a20 => 20,
    repeatable_read_serial_outcome_a21 => 21,
    repeatable_read_serial_outcome_a22 => 22,
    repeatable_read_serial_outcome_a23 => 23,
    repeatable_read_serial_outcome_a24 => 24,
    repeatable_read_serial_outcome_a25 => 25,
    repeatable_read_serial_outcome_a26 => 26,
    repeatable_read_serial_outcome_a27 => 27,
    repeatable_read_serial_outcome_a28 => 28,
);

/// How B's statement ends when it runs while A's transaction is open, and A then commits.
fn outcome(setup_sql: &str, a_sql: &str, b_sql: &'static str) -> Result<(), String> {
    outcome_at("READ COMMITTED", setup_sql, a_sql, b_sql)
}

fn outcome_at(level: &str, setup_sql: &str, a_sql: &str, b_sql: &'static str) -> Result<(), String> {
    let (stmt, commit, _db, _c) = race_at(level, setup_sql, a_sql, b_sql, "CREATE TABLE zz_b (i int)");
    stmt.and(commit)
}

/// DDL on different objects, and on one object where PostgreSQL's locks allow it: both commit.
#[test]
fn independent_changes_both_commit() {
    let setup = "CREATE TABLE t (i int); CREATE TABLE u (i int); CREATE TABLE d1 (i int); CREATE TABLE d2 (i int); \
        CREATE SCHEMA s1; CREATE SCHEMA s2; CREATE TABLE s1.w (i int); CREATE TABLE s1.t (i int); CREATE TYPE en AS ENUM ('a'); CREATE TABLE te (e en); \
        CREATE TABLE k1 () INHERITS (u); CREATE TABLE k2 () INHERITS (u); \
        CREATE TABLE pt (k int) PARTITION BY RANGE (k); CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10); \
        CREATE FUNCTION f1() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE FUNCTION f2() RETURNS int LANGUAGE sql AS 'SELECT 2'";
    for (a, b) in [
        ("CREATE INDEX ix1 ON t (i)", "CREATE INDEX ix2 ON t (i)"),
        ("CREATE INDEX ix1 ON t (i)", "INSERT INTO u VALUES (1)"),
        ("ALTER TABLE t ADD COLUMN x int", "INSERT INTO u VALUES (1)"),
        ("INSERT INTO t VALUES (1)", "ALTER TABLE u ADD CHECK (i > 0)"),
        ("DROP TABLE d1", "DROP TABLE d2"),
        ("DROP TABLE d1", "CREATE TABLE n (i int)"),
        ("CREATE TABLE n (i int)", "DROP TABLE d1"),
        ("DROP TABLE s1.w", "CREATE TABLE s2.w (i int)"),
        ("DROP FUNCTION f1()", "CREATE VIEW v AS SELECT f2()"),
        ("DROP FUNCTION f1()", "ALTER TABLE t ADD COLUMN x int"),
        ("CREATE OR REPLACE FUNCTION f1() RETURNS int LANGUAGE sql AS 'SELECT 3'", "CREATE VIEW v AS SELECT f1()"),
        ("GRANT SELECT ON t TO PUBLIC", "GRANT SELECT ON u TO PUBLIC"),
        ("GRANT SELECT ON t TO PUBLIC", "CREATE INDEX ix ON t (i)"),
        ("CREATE VIEW v AS SELECT i FROM t", "CREATE INDEX ix ON t (i)"),
        ("ALTER TYPE en ADD VALUE 'b'", "CREATE TABLE n (e en)"),
        ("ALTER TYPE en ADD VALUE 'b'", "CREATE VIEW v AS SELECT 1 AS one FROM te"),
        ("ALTER TYPE en ADD VALUE 'b'", "ALTER TYPE en ADD VALUE 'c'"),
        ("COMMENT ON SCHEMA s1 IS 'a'", "COMMENT ON SCHEMA s1 IS 'b'"),
        (
            "ALTER DEFAULT PRIVILEGES IN SCHEMA s1 GRANT SELECT ON TABLES TO PUBLIC",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA s2 GRANT SELECT ON TABLES TO PUBLIC",
        ),
        ("ALTER DEFAULT PRIVILEGES IN SCHEMA s1 GRANT SELECT ON TABLES TO PUBLIC", "CREATE TABLE n (i int)"),
        ("CREATE TABLE n (i int)", "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC"),
        ("ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC", "CREATE TABLE n (i int)"),
        ("CREATE VIEW v AS SELECT 1 AS one", "ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO PUBLIC"),
        ("CREATE TABLE c1 () INHERITS (t)", "CREATE TABLE c2 () INHERITS (t)"),
        ("CREATE TABLE c1 () INHERITS (t)", "CREATE TABLE c2 () INHERITS (u)"),
        ("ALTER TABLE k1 NO INHERIT u", "ALTER TABLE k2 NO INHERIT u"),
        ("ALTER TABLE k1 NO INHERIT u", "ALTER TABLE t ADD COLUMN x int"),
        ("ALTER TABLE pt DETACH PARTITION pt1", "ALTER TABLE t ADD COLUMN x int"),
        ("CREATE EXTENSION hstore", "CREATE TABLE n (i int)"),
        // Another table of that name.
        ("DROP TABLE s1.t", "CREATE VIEW v AS SELECT i FROM t"),
        ("CREATE VIEW v AS SELECT i FROM t", "DROP TABLE s1.t"),
        ("DROP TABLE s1.t", "CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT i FROM t; END"),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT i FROM t; END", "DROP TABLE s1.t"),
        ("DROP TABLE s1.t", "CREATE POLICY p ON t USING (i > 0)"),
        ("CREATE POLICY p ON t USING (i > 0)", "DROP TABLE s1.t"),
        ("ALTER TABLE s1.t RENAME TO t2", "CREATE TABLE n (r t)"),
    ] {
        assert_eq!(outcome(setup, a, b), Ok(()), "A `{a}`, B `{b}`");
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            assert_eq!(outcome_at(level, setup, a, b), Ok(()), "{level}, A `{a}`, B `{b}`");
        }
    }
}

/// What the pairs of [`uses_of_a_changed_type_both_commit`] and the tests after it are about.
const TYPES: &str = "CREATE DOMAIN dom AS int; CREATE TYPE en AS ENUM ('a', 'b'); CREATE TYPE comp AS (a int, b int); CREATE SCHEMA sc; \
    CREATE COLLATION co FROM \"C\"; CREATE TABLE t (i int, j text); CREATE TABLE tc (x comp, e en, d dom); \
    CREATE VIEW vw AS SELECT e AS y FROM tc; CREATE TYPE old AS ENUM ('o'); CREATE TYPE cv AS (a varchar(10)); \
    CREATE TABLE tv (v varchar(10)); CREATE TYPE outr AS (i comp); \
    CREATE TABLE u (i int); CREATE SCHEMA s9; CREATE TABLE s9.t (i int); CREATE TYPE s9.comp AS (a int, b int); \
    CREATE FUNCTION fc() RETURNS comp LANGUAGE sql AS 'SELECT NULL::comp'; CREATE TYPE o2 AS (p int)";

/// Gives the label of one value to another.
const REUSE: &str = "ALTER TYPE en RENAME VALUE 'a' TO 'z'; ALTER TYPE en RENAME VALUE 'b' TO 'a'";

/// Gives the name of one attribute to another.
const SWAP: &str = "ALTER TYPE comp RENAME ATTRIBUTE a TO z; ALTER TYPE comp RENAME ATTRIBUTE b TO a";

/// Runs the pair with A's transaction still open when B's statement runs, and returns what `check` then
/// says. Both must commit.
fn after_both(a: &str, b: &'static str, check: &str) -> Vec<String> {
    let (stmt, commit, _db, mut c) = race(TYPES, a, b, "CREATE TABLE zz_b (i int)");
    assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
    texts(&mut c, check)
}

/// PostgreSQL does not lock a domain or enum that is renamed, moved or redefined against new objects
/// that use it: they hold its OID, and follow.
#[test]
fn uses_of_a_changed_type_both_commit() {
    for (alter, create, check, expected) in [
        (
            "ALTER DOMAIN dom RENAME TO dom2",
            "CREATE TABLE n (x dom DEFAULT 1::dom)",
            "INSERT INTO n DEFAULT VALUES RETURNING pg_typeof(x)::text || x",
            "dom21",
        ),
        ("ALTER DOMAIN dom RENAME TO dom2", "CREATE VIEW n AS SELECT 1::dom AS x", "SELECT pg_get_viewdef('n')", " SELECT (1)::dom2 AS x;"),
        ("ALTER DOMAIN dom RENAME TO dom2", "ALTER TABLE t ADD CHECK (i::dom > 0)", "INSERT INTO t VALUES (1) RETURNING i::dom2", "1"),
        ("ALTER DOMAIN dom RENAME TO dom2", "CREATE DOMAIN n AS dom CHECK (value <> 0::dom)", "SELECT 1::n", "1"),
        (
            "ALTER DOMAIN dom RENAME TO dom2",
            "CREATE FUNCTION n(x dom DEFAULT 4::dom) RETURNS dom LANGUAGE sql AS 'SELECT x'",
            "SELECT pg_typeof(n())::text || n()",
            "dom24",
        ),
        (
            "ALTER DOMAIN dom SET SCHEMA sc",
            "CREATE TABLE n (x dom DEFAULT 1::dom)",
            "INSERT INTO n DEFAULT VALUES RETURNING pg_typeof(x)",
            "sc.dom",
        ),
        ("ALTER TYPE en RENAME TO en2", "CREATE VIEW n AS SELECT 'a'::en AS x", "SELECT pg_get_viewdef('n')", " SELECT 'a'::en2 AS x;"),
        ("ALTER TYPE en RENAME TO en2", "CREATE VIEW n AS SELECT '{a}'::en[] AS x", "SELECT x::text || pg_typeof(x) FROM n", "{a}en2[]"),
        ("ALTER DOMAIN dom SET SCHEMA sc", "CREATE INDEX n ON t ((i::dom))", "INSERT INTO t VALUES (1, 'a') RETURNING i", "1"),
        // The old name is another type's by the time both have committed.
        (
            "ALTER TYPE en RENAME TO en2; ALTER DOMAIN dom RENAME TO en; ALTER TYPE en2 RENAME TO dom",
            "CREATE TABLE n (x en DEFAULT 'a'::en, y dom DEFAULT 1::dom)",
            "INSERT INTO n DEFAULT VALUES RETURNING pg_typeof(x)::text || x || pg_typeof(y) || y",
            "domaen1",
        ),
        // The new name was a dropped type's.
        ("DROP TYPE old; ALTER TYPE en RENAME TO old", "CREATE TABLE n (i int)", "SELECT 'a'::old", "a"),
        ("DROP TYPE old; ALTER TYPE en RENAME TO old", "ALTER TABLE t ADD COLUMN k int", "SELECT 'a'::old", "a"),
        ("DROP TYPE old; ALTER TYPE en RENAME TO old", "CREATE TABLE n (x en)", "INSERT INTO n VALUES ('a') RETURNING pg_typeof(x)", "old"),
        (
            "CREATE SCHEMA s2; ALTER DOMAIN dom SET SCHEMA s2",
            "CREATE TABLE n (x dom)",
            "INSERT INTO n VALUES (1) RETURNING pg_typeof(x)",
            "s2.dom",
        ),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n (x dom)", "INSERT INTO n VALUES (2) RETURNING x", "2"),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE VIEW n AS SELECT 1::dom AS x", "SELECT x FROM n", "1"),
        (
            "ALTER DOMAIN dom ADD CHECK (value > 0)",
            "ALTER TABLE t ADD COLUMN x dom DEFAULT 3",
            "INSERT INTO t DEFAULT VALUES RETURNING x",
            "3",
        ),
        ("ALTER DOMAIN dom SET DEFAULT 7", "CREATE TABLE n (x dom)", "INSERT INTO n DEFAULT VALUES RETURNING x", "7"),
        ("ALTER DOMAIN dom SET DEFAULT 7", "CREATE TABLE n (x dom); INSERT INTO n VALUES (1)", "SELECT x FROM n", "1"),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE TABLE n (x en)", "INSERT INTO n VALUES ('z') RETURNING x", "z"),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE TABLE n (x en); INSERT INTO n VALUES ('a')", "SELECT x FROM n", "z"),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE VIEW n AS SELECT 1 AS x FROM tc WHERE e = 'b'", "SELECT count(*) FROM n", "0"),
    ] {
        assert_eq!(after_both(alter, create, check), [expected], "A `{alter}`, B `{create}`");
        // In the other order, a constraint that is added while the new table is not committed yet is
        // refused in pgmem: rows may be added to the table before the constraint is committed.
        if !alter.contains("CHECK") || create.contains("VIEW") || self::setup().0.is_real_postgres() {
            assert_eq!(after_both(create, alter, check), [expected], "A `{create}`, B `{alter}`");
        }
    }
}

/// A `regtype` constant is the type's OID, as in PostgreSQL.
#[test]
fn a_new_regtype_constant_follows_a_type_renamed_or_moved_meanwhile() {
    const DEFAULT: &str = "INSERT INTO n DEFAULT VALUES RETURNING x";
    for (create, check) in [
        ("CREATE TABLE n (x regtype DEFAULT 'dom'::regtype)", DEFAULT),
        ("CREATE TABLE n (x regtype DEFAULT 'dom')", DEFAULT),
        ("CREATE TABLE n (x text DEFAULT 'dom'::regtype::text)", DEFAULT),
        ("CREATE TABLE n (x regtype[] DEFAULT '{dom}')", "INSERT INTO n DEFAULT VALUES RETURNING x[1]"),
        ("CREATE DOMAIN n AS regtype DEFAULT 'dom'; CREATE TABLE d (x n)", "INSERT INTO d DEFAULT VALUES RETURNING x"),
        ("CREATE FUNCTION n(x regtype DEFAULT 'dom') RETURNS regtype LANGUAGE sql RETURN x", "SELECT n()"),
        ("CREATE FUNCTION n() RETURNS regtype LANGUAGE sql RETURN 'dom'::regtype", "SELECT n()"),
        ("CREATE VIEW n AS SELECT 'dom'::regtype AS x", "SELECT x FROM n"),
    ] {
        for (alter, name) in [
            ("ALTER DOMAIN dom RENAME TO dom2", "dom2"),
            ("ALTER DOMAIN dom SET SCHEMA sc", "sc.dom"),
            // The old name is another type's by then.
            ("ALTER DOMAIN dom RENAME TO dom2; CREATE DOMAIN dom AS text", "dom2"),
        ] {
            assert_eq!(after_both(alter, create, check), [name], "A `{alter}`, B `{create}`");
            assert_eq!(after_both(create, alter, check), [name], "A `{create}`, B `{alter}`");
        }
    }
    // A string that is no constant of the type is only a string.
    let (alter, create) = ("ALTER DOMAIN dom RENAME TO dom2", "CREATE TABLE n (x text DEFAULT 'dom')");
    assert_eq!(after_both(create, alter, DEFAULT), ["dom"], "A `{create}`, B `{alter}`");
}

/// A composite type or collation that changes next to a new object that uses it. In PostgreSQL the second
/// statement may wait for the other transaction.
#[test]
fn a_changed_composite_type_or_collation_and_its_new_user_both_commit() {
    for (a, b, check, expected) in [
        ("CREATE TABLE n (x comp)", "ALTER TYPE comp RENAME TO comp2", "INSERT INTO n VALUES ((1, 2)) RETURNING pg_typeof(x)", "comp2"),
        (
            "CREATE VIEW n AS SELECT (row(1, 2)::comp).b AS x",
            "ALTER TYPE comp RENAME TO comp2",
            "SELECT x::text || (pg_get_viewdef('n') LIKE '%::comp2)%')::text FROM n",
            "2true",
        ),
        ("ALTER TYPE comp RENAME ATTRIBUTE a TO z", "CREATE TABLE n (x comp)", "INSERT INTO n VALUES ((1, 2)) RETURNING (x).z", "1"),
        ("CREATE TABLE n (x comp)", "ALTER TYPE comp RENAME ATTRIBUTE a TO z", "INSERT INTO n VALUES ((1, 2)) RETURNING (x).z", "1"),
        ("CREATE TABLE n (x comp); INSERT INTO n VALUES ((1, 2))", "ALTER TYPE comp RENAME ATTRIBUTE a TO z", "SELECT (x).z FROM n", "1"),
        ("CREATE VIEW n AS SELECT (x).a AS y FROM tc", "ALTER TYPE comp RENAME ATTRIBUTE b TO z", "SELECT count(y) FROM n", "0"),
        (
            "CREATE VIEW n AS SELECT j COLLATE co AS x FROM t",
            "ALTER COLLATION co RENAME TO co2",
            "SELECT pg_get_viewdef('n')",
            " SELECT (j COLLATE co2) AS x\n   FROM t;",
        ),
        (
            "CREATE INDEX n ON t ((j COLLATE co || 'x'))",
            "ALTER COLLATION co SET SCHEMA sc",
            "INSERT INTO t VALUES (1, 'a') RETURNING i",
            "1",
        ),
    ] {
        assert_eq!(after_both(a, b, check), [expected], "A `{a}`, B `{b}`");
    }
}

/// A statement that waited for an `ALTER TYPE` is analyzed with the attributes the type has now.
#[test]
fn a_statement_that_waited_for_a_changed_type_sees_its_attributes() {
    let alter = "ALTER TYPE comp DROP ATTRIBUTE a";
    for b in ["CREATE INDEX n ON tc (((x).a))", "CREATE POLICY n ON tc USING ((x).a > 0)", "ALTER TABLE tc ADD CHECK ((x).a > 0)"] {
        let (stmt, _, _db, _c) = race(TYPES, alter, b, "SELECT 1");
        assert_eq!(stmt, Err("42703".to_owned()), "A `{alter}`, B `{b}`");
    }
    let add = "ALTER TYPE comp ADD ATTRIBUTE c int";
    assert_eq!(after_both(add, "CREATE INDEX n ON tc (((x).c))", "SELECT count(*) FROM pg_class WHERE relname = 'n'"), ["1"]);
}

/// Something else that has the name of a changed table or type is no use of it.
#[test]
fn an_unrelated_object_with_the_name_of_a_changed_one_commits() {
    for (alter, create) in [
        ("ALTER TABLE t ADD COLUMN k int", "CREATE VIEW n AS SELECT t.i FROM u AS t"),
        ("ALTER TABLE t ADD COLUMN k int", "CREATE MATERIALIZED VIEW n AS SELECT t.i FROM u AS t"),
        ("ALTER TABLE t DROP COLUMN j", "CREATE VIEW n AS WITH t AS (SELECT 1 AS i) SELECT i FROM t"),
        ("ALTER TABLE t ADD COLUMN k int", "CREATE DOMAIN n AS int CONSTRAINT t CHECK (value > 0)"),
        ("ALTER TABLE t ADD COLUMN k int", "CREATE VIEW n AS SELECT NULL::s9.t AS x"),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT ROW(1, 2)::s9.comp AS x"),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT comp.i FROM u AS comp"),
        ("ALTER TYPE s9.comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT (x).a FROM tc"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT tc.i AS a FROM u AS tc"),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE VIEW n AS SELECT en.i FROM u AS en WHERE 'a' <> 'b'"),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT (x).a FROM tc WHERE e = 'a'"),
    ] {
        for (a, b) in [(alter, create), (create, alter)] {
            assert_eq!(after_both(a, b, "SELECT 1"), ["1"]);
        }
    }
}

/// A new object that uses a changed type, but neither names what is gone nor writes a value with the old
/// attributes: a NULL has none, `(x).*` has those there are, and strings beside it are no values of it.
#[test]
fn uses_a_changed_type_does_not_break_both_commit() {
    let setup = format!(
        "{TYPES}; CREATE TABLE tr (r t, s text); INSERT INTO tr VALUES (ROW(1, 'a'), 'a'); \
        CREATE FUNCTION ft(k text) RETURNS t LANGUAGE sql AS 'SELECT i, $1 FROM (VALUES (1)) v(i)'; \
        CREATE VIEW lab AS SELECT 'a'::en AS l, 'a'::en <> 'b' AS is_l; CREATE DOMAIN not_l AS en CHECK (value <> 'a'); \
        CREATE VIEW reads_a AS SELECT (x).a AS y FROM tc"
    );
    let (add_column, add_attribute) = ("ALTER TABLE t ADD COLUMN k int", "ALTER TYPE comp ADD ATTRIBUTE c int");
    let (drop_column, rename_value) = ("ALTER TABLE t DROP COLUMN j", "ALTER TYPE en RENAME VALUE 'a' TO 'z'");
    for (alter, create, check, expected) in [
        (add_column, "CREATE VIEW n AS SELECT r.i FROM jsonb_populate_record(NULL::t, '{\"i\":1}') r", "SELECT i FROM n", "1"),
        (add_column, "CREATE VIEW n AS SELECT r.i FROM jsonb_populate_recordset(NULL::t, '[{\"i\":1}]') r", "SELECT i FROM n", "1"),
        (add_column, "CREATE VIEW n AS SELECT NULL::t AS x", "SELECT count(*) FROM n WHERE x IS NULL", "1"),
        (add_column, "CREATE VIEW n AS SELECT (NULL::t).i AS x", "SELECT count(*) FROM n WHERE x IS NULL", "1"),
        (add_attribute, "CREATE VIEW n AS SELECT (NULL::comp).a AS x", "SELECT count(*) FROM n WHERE x IS NULL", "1"),
        (add_attribute, "CREATE VIEW n AS SELECT 1 AS one FROM tc WHERE x = NULL::comp", "SELECT count(*) FROM n", "0"),
        (add_attribute, "CREATE VIEW n AS SELECT (x).* FROM tc", "SELECT count(a) FROM n", "0"),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE VIEW n AS SELECT (x).* FROM tc", "SELECT count(a) FROM n", "0"),
        ("ALTER TYPE comp RENAME ATTRIBUTE a TO w", "CREATE VIEW n AS SELECT (x).* FROM tc", "SELECT count(b) FROM n", "0"),
        ("ALTER TABLE t RENAME COLUMN i TO w", "CREATE VIEW n AS SELECT (r).* FROM tr", "SELECT j FROM n", "a"),
        (add_column, "CREATE VIEW n AS SELECT (r).* FROM tr", "SELECT i FROM n", "1"),
        (add_column, "CREATE VIEW n AS SELECT r FROM tr WHERE s = 'a'", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE VIEW n AS SELECT r, 'a' AS y FROM tr", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE VIEW n AS SELECT 'b' AS z, tr.*, 'a' AS y FROM tr", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE VIEW n AS SELECT q.* FROM (SELECT r, 'a' AS y FROM tr) q", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE VIEW n AS WITH q AS (SELECT r, 'a' AS y FROM tr) SELECT r FROM q", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE VIEW n AS SELECT r, v FROM tr, string_to_table('a', ',') v", "SELECT r FROM n", "(1,a,)"),
        (add_column, "CREATE FUNCTION n(r t DEFAULT NULL) RETURNS int LANGUAGE sql AS 'SELECT 1'", "SELECT n()", "1"),
        (add_attribute, "CREATE DOMAIN n AS comp DEFAULT NULL", "SELECT count(*) FROM pg_type WHERE typname = 'n'", "1"),
        // A string argument has the type the function declares, not that of its result.
        (add_attribute, "CREATE VIEW n AS SELECT x, ft('a') IS NULL AS r FROM tc", "SELECT count(*) FROM n", "0"),
        (drop_column, "CREATE VIEW n AS SELECT ft('a') IS NULL AS r", "SELECT count(*) FROM pg_class WHERE relname = 'n'", "1"),
        // Constants beside `*`, where the columns merge or the rows of two queries do.
        (
            add_column,
            "CREATE VIEW n AS SELECT * FROM tr LEFT JOIN (SELECT s, 'q' AS z FROM tr) v USING (s)",
            "SELECT r::text || s || z FROM n",
            "(1,a,)aq",
        ),
        (
            add_column,
            "CREATE VIEW n AS SELECT tr.*, 'x' AS y FROM tr UNION ALL SELECT tr.*, 'z' FROM tr",
            "SELECT string_agg(r::text || y, ' ' ORDER BY y) FROM n",
            "(1,a,)x (1,a,)z",
        ),
        // Something else has the name of the lost label, attribute or column.
        (rename_value, "CREATE VIEW n AS SELECT (x).a FROM tc", "SELECT count(a) FROM n", "0"),
        (rename_value, "CREATE VIEW n AS SELECT e, 'a' AS a FROM tc WHERE 'a' <> 'b'", "SELECT count(a) FROM n", "0"),
        ("ALTER TYPE comp DROP ATTRIBUTE b", "CREATE VIEW n AS SELECT (x).a AS b FROM tc", "SELECT count(b) FROM n", "0"),
        ("ALTER TYPE comp DROP ATTRIBUTE b", "CREATE VIEW n AS SELECT (x).a FROM tc WHERE e = 'b'", "SELECT count(a) FROM n", "0"),
        (drop_column, "CREATE VIEW n AS SELECT (r).i FROM tr WHERE s = 'a' OR s = 'j'", "SELECT i FROM n", "1"),
        // The constant is one of a type that did not change.
        (add_attribute, "CREATE VIEW n AS SELECT x, COALESCE(e, 'a') AS y FROM tc", "SELECT count(*) FROM n", "0"),
        (add_attribute, "CREATE FUNCTION n() RETURNS text LANGUAGE sql RETURN '(1,2)'", "SELECT n()", "(1,2)"),
        // A parameter that is no use of what changed.
        (add_attribute, "CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN (c).a", "SELECT (n(NULL) IS NULL)::text", "true"),
        // The label that is another value's now is in a string, or in what the new object only reads.
        (REUSE, "CREATE VIEW n AS SELECT e, 'a' AS y FROM tc WHERE 'a'::text <> 'b'", "SELECT count(*) FROM n", "0"),
        (REUSE, "CREATE VIEW n AS SELECT * FROM lab", "SELECT l::text || is_l FROM n", "ztrue"),
        (REUSE, "CREATE TABLE n (x not_l DEFAULT NULL)", "INSERT INTO n VALUES ('a') RETURNING x", "a"),
        // The name that is another attribute's now is a column's or another type's, or in what the new object only reads.
        (SWAP, "CREATE VIEW n AS SELECT q.a FROM (SELECT 1 AS a FROM tc) q", "SELECT count(a) FROM n", "0"),
        (SWAP, "CREATE DOMAIN n AS s9.comp CHECK ((value).a = 1)", "SELECT ('(1,2)'::n)::text", "(1,2)"),
        (SWAP, "CREATE VIEW n AS SELECT y FROM reads_a", "SELECT count(y) FROM n", "0"),
        // An attribute that only moved is the same one.
        ("ALTER TYPE s9.comp DROP ATTRIBUTE a", "CREATE DOMAIN n AS s9.comp CHECK ((value).b = 1)", "SELECT ('(1)'::n)::text", "(1)"),
        ("ALTER TYPE comp RENAME ATTRIBUTE a TO z", "CREATE DOMAIN n AS comp CHECK ((value).b = 2)", "SELECT ('(1,2)'::n)::text", "(1,2)"),
        // Neither type contains the other.
        (add_attribute, "ALTER TYPE outr ADD ATTRIBUTE q comp", "SELECT count((NULL::outr).q)", "0"),
        (add_attribute, "ALTER TYPE o2 ADD ATTRIBUTE q comp", "SELECT count((NULL::o2).q)", "0"),
    ] {
        for (a, b) in [(alter, create), (create, alter)] {
            let (stmt, commit, _db, mut c) = race(&setup, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            assert_eq!(texts(&mut c, check), [expected], "A `{a}`, B `{b}`");
        }
    }
    // Nor does the string break a function's own row, wherever that goes.
    for create in [
        "CREATE VIEW n AS SELECT fn('a') AS r",
        "CREATE VIEW n AS SELECT f AS r FROM fn('a') f",
        "CREATE FUNCTION n() RETURNS t LANGUAGE sql RETURN fn('a')",
    ] {
        let setup = format!("{setup}; CREATE FUNCTION fn(k text) RETURNS t LANGUAGE sql AS 'SELECT r FROM tr WHERE s = $1'");
        for (a, b) in [(add_column, create), (create, add_column)] {
            let (stmt, commit, _db, mut c) = race(&setup, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            let read = if create.contains("VIEW") { "SELECT r FROM n" } else { "SELECT n()" };
            assert_eq!(texts(&mut c, read), ["(1,a,)"], "A `{a}`, B `{b}`");
        }
    }
    // The other way round pgmem refuses it: the new table may get rows before the ALTER commits.
    let (stmt, commit, _db, mut c) = race(&setup, add_column, "CREATE TABLE n (r t DEFAULT NULL)", "SELECT 1");
    assert_eq!(stmt.and(commit), Ok(()));
    assert_eq!(texts(&mut c, "INSERT INTO n DEFAULT VALUES RETURNING (r IS NULL)::text"), ["true"]);
}

/// A new view or rule reads an attribute or column that is renamed meanwhile under its new name, and a
/// view keeps its column names.
#[test]
fn a_query_that_reads_a_renamed_attribute_follows_it() {
    let setup = format!("{TYPES}; CREATE TABLE tr (r t, s text); INSERT INTO tr VALUES (ROW(1, 'a'), 'a')");
    let rename = "ALTER TYPE comp RENAME ATTRIBUTE a TO w";
    let both = "ALTER TYPE comp RENAME ATTRIBUTE a TO w; ALTER TYPE comp RENAME ATTRIBUTE b TO v";
    let view = " SELECT (x).w AS a,\n    (x).v AS b\n   FROM tc;";
    let rule = "SELECT (definition ~ 'new.x\\).w')::text FROM pg_rules WHERE rulename = 'n'";
    for (alter, create, check, expected) in [
        (rename, "CREATE VIEW n AS SELECT (x).a FROM tc", "SELECT count(a) FROM n", "0"),
        (both, "CREATE VIEW n AS SELECT (x).a, (x).b FROM tc", "SELECT pg_get_viewdef('n')", view),
        (both, "CREATE VIEW n AS SELECT (x).* FROM tc", "SELECT pg_get_viewdef('n')", view),
        (rename, "CREATE MATERIALIZED VIEW n AS SELECT (x).a FROM tc", "SELECT count(a) FROM n", "0"),
        (rename, "CREATE RULE n AS ON INSERT TO tc WHERE (new.x).a > 0 DO ALSO NOTHING", rule, "true"),
        ("ALTER TABLE t RENAME COLUMN i TO w", "CREATE VIEW n AS SELECT (r).i, s FROM tr", "SELECT i::text || s FROM n", "1a"),
    ] {
        let (stmt, commit, _db, mut c) = race(&setup, create, alter, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{create}`, B `{alter}`");
        assert_eq!(texts(&mut c, check), [expected], "A `{create}`, B `{alter}`");
        // The other way round the new object waits for the ALTER, and the old name is gone.
        let (stmt, commit, _db, _c) = race(&setup, alter, create, "CREATE TABLE zz_b (i int)");
        let outcome = if create.contains("(x).*") { Ok(()) } else { Err("42703".to_owned()) };
        assert_eq!(stmt.and(commit), outcome, "A `{alter}`, B `{create}`");
    }
}

/// A type of its own that is called like the array type of a renamed one keeps its name in new objects.
#[test]
fn a_type_named_like_an_array_type_is_not_renamed_with_the_element() {
    let setup = "CREATE DOMAIN q AS int; CREATE TYPE _q AS (z int); CREATE SCHEMA sc";
    for alter in ["ALTER DOMAIN q RENAME TO q2", "ALTER DOMAIN q SET SCHEMA sc"] {
        let create = "CREATE VIEW n AS SELECT NULL::_q AS x, NULL::q[] AS y";
        for (a, b) in [(alter, create), (create, alter)] {
            let (stmt, commit, _db, mut c) = race(setup, a, b, "SELECT 1");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            let array = if alter.contains("sc") { "sc.q[]" } else { "q2[]" };
            assert_eq!(texts(&mut c, "SELECT pg_typeof(x)::text || ' ' || pg_typeof(y) FROM n"), [format!("_q {array}")]);
        }
    }
}

/// What was made for a type as it was, and would be wrong for what it is now, is refused or follows. Each pair has
/// the SQLSTATE of the second transaction when the change commits first, and when the new object does.
#[test]
fn uses_a_changed_type_breaks() {
    let real = self::setup().0.is_real_postgres();
    for (alter, create, after_change, after_create) in [
        // Rows of the new table are not among those the change looked at.
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n (x dom); INSERT INTO n VALUES (-1)", "", ""),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n AS SELECT (-1)::dom AS x", "", ""),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n (x tc); INSERT INTO n VALUES (ROW(NULL, 'a', -1))", "23514", "0A000"),
        (
            "ALTER DOMAIN dom ADD CHECK (value > 0)",
            "CREATE TYPE o AS (x dom); CREATE TABLE n (x o[]); INSERT INTO n VALUES ('{(-1)}')",
            "",
            "",
        ),
        ("ALTER DOMAIN dom SET NOT NULL", "CREATE TABLE n (x dom); INSERT INTO n VALUES (NULL)", "", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE TABLE n (x comp); INSERT INTO n VALUES ((1, 2))", "42846", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE b", "CREATE TABLE n (x comp); INSERT INTO n VALUES ((1, 2))", "42846", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE a, ADD ATTRIBUTE c int", "CREATE TABLE n (x comp); INSERT INTO n VALUES ((1, 2))", "", ""),
        (
            "ALTER TYPE o2 DROP ATTRIBUTE p; ALTER TYPE o2 ADD ATTRIBUTE p int",
            "CREATE TABLE n (x o2); INSERT INTO n VALUES (ROW(1))",
            "",
            "",
        ),
        ("ALTER TABLE t ADD COLUMN k int", "CREATE TABLE n (r t); INSERT INTO n VALUES (ROW(1, 'a'))", "42846", ""),
        ("ALTER TABLE t DROP COLUMN j", "CREATE TABLE n (r t); INSERT INTO n VALUES (ROW(1, 'a'))", "42846", ""),
        (
            "ALTER TABLE t DROP COLUMN j; ALTER TABLE t ADD COLUMN k text",
            "CREATE TABLE n (r t); INSERT INTO n VALUES (ROW(1, 'a'))",
            "",
            "",
        ),
        // An expression has the name of what is gone.
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT (x).a FROM tc", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT ((1, 2)::comp).a", "42846", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE TABLE n (x comp CHECK ((x).a > 0))", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT (fc()).a", "42703", "2BP01"),
        // So has a column of a function in FROM.
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT a FROM fc()", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a CASCADE", "CREATE VIEW n AS SELECT a FROM fc()", "42703", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT b FROM fc()", "", ""),
        ("ALTER TYPE comp RENAME ATTRIBUTE a TO z", "CREATE VIEW n AS SELECT a FROM fc()", "42703", ""),
        ("ALTER TYPE cv ALTER ATTRIBUTE a TYPE text", "CREATE VIEW n AS SELECT a FROM json_populate_record(NULL::cv, '{}')", "", "0A000"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE POLICY n ON u USING (EXISTS (SELECT FROM fc() WHERE a = i))", "42703", "2BP01"),
        (
            "ALTER TYPE comp DROP ATTRIBUTE a CASCADE",
            "CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT a FROM fc(); END",
            "42703",
            "",
        ),
        ("ALTER TABLE t DROP COLUMN i", "CREATE VIEW n AS SELECT i FROM unnest(ARRAY[]::t[])", "42703", "2BP01"),
        (
            "ALTER TYPE comp DROP ATTRIBUTE a",
            "CREATE FUNCTION n() RETURNS bigint LANGUAGE sql RETURN (SELECT sum((x).a) FROM tc)",
            "42703",
            "2BP01",
        ),
        // A value that is not one of the new type.
        (
            "ALTER TYPE cv ALTER ATTRIBUTE a TYPE varchar(3)",
            "CREATE TABLE n (x cv); INSERT INTO n VALUES (ROW('abcdefgh'))",
            "22001",
            "0A000",
        ),
        ("ALTER TABLE tv ALTER v TYPE varchar(3)", "CREATE TABLE n (x tv); INSERT INTO n VALUES (ROW('abcdefgh'))", "22001", "0A000"),
        // A value written with the old number of attributes.
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT ROW(1, 2)::comp AS x", "42846", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT '{\"(1,2)\"}'::comp[] AS x", "22P02", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE b", "CREATE VIEW n AS SELECT '(1,2)'::comp AS x", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT ROW(ROW(1, 2))::outr AS x", "42846", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE TABLE n (x comp DEFAULT '(1,2)')", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT COALESCE(x, '(1,2)') AS y FROM tc", "22P02", ""),
        (
            "ALTER TYPE comp DROP ATTRIBUTE b",
            "CREATE MATERIALIZED VIEW n AS SELECT COALESCE(x, ROW(1, 2)::comp) AS y FROM tc WITH NO DATA",
            "42846",
            "",
        ),
        ("ALTER TABLE t ADD COLUMN k int", "CREATE VIEW n AS SELECT ROW(1, 'a')::t AS x", "42846", ""),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE VIEW n AS SELECT CASE WHEN d = 3 THEN x ELSE '(1,2)' END AS y FROM tc",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE VIEW n AS SELECT q.y FROM (SELECT COALESCE(x, '(1,2)') AS y FROM tc) q",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE VIEW n AS WITH q(z) AS (SELECT COALESCE(x, '(1,2)') FROM tc) SELECT * FROM q",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE VIEW n AS SELECT q.* FROM tc, (SELECT COALESCE(x, '(1,2)') AS y FROM tc) q",
            "22P02",
            "",
        ),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x FROM tc UNION ALL SELECT '(1,2)'", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT g FROM tc, unnest(ARRAY[x, '(1,2)']) g", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT ARRAY[x] || '{\"(1,2)\"}' AS y FROM tc", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT lag(x, 1, '(1,2)') OVER () AS y FROM tc", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE TABLE n (x comp DEFAULT ROW(1, 2))", "42846", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x FROM tc UNION ALL SELECT ROW(1, 2)::comp", "42846", ""),
        // Not only the query of a view has such constants.
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE FUNCTION n() RETURNS SETOF comp LANGUAGE sql BEGIN ATOMIC SELECT x FROM tc UNION ALL SELECT '(1,2)'; END",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE RULE n AS ON INSERT TO u DO ALSO SELECT x FROM tc UNION ALL SELECT '(1,2)'",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE SCHEMA n CREATE VIEW v AS SELECT x FROM public.tc UNION ALL SELECT '(1,2)'",
            "22P02",
            "",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE POLICY n ON u USING (EXISTS (SELECT x FROM tc UNION ALL SELECT '(1,2)'))",
            "22P02",
            "",
        ),
        // It need not be what the query returns.
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x, COALESCE(x, '(1,2)')::text AS a FROM tc", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x, (COALESCE(x, '(1,2)')).a AS a FROM tc", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x FROM tc WHERE COALESCE(x, '(1,2)') IS NOT NULL", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT x FROM tc ORDER BY COALESCE(x, '(1,2)')", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT DISTINCT ON (COALESCE(x, '(1,2)')) x FROM tc", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE TABLE n (i int CHECK ('(1,2)'::comp IS NOT NULL))", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE INDEX n ON u ((('(1,2)'::comp).a + i))", "22P02", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE POLICY n ON u USING (i > ('(1,2)'::comp).a)", "22P02", ""),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE FUNCTION n(x comp DEFAULT '(1,2)') RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "22P02",
            "",
        ),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE FUNCTION n() RETURNS comp LANGUAGE sql RETURN ROW(1, 2)", "42846", ""),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE DOMAIN n AS comp DEFAULT '(1,2)'", "22P02", ""),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE RULE n AS ON INSERT TO u WHERE NEW.i > ('(1,2)'::comp).a DO ALSO NOTHING",
            "22P02",
            "",
        ),
        // A function's body names its parameter.
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN (c).a", "42703", "2BP01"),
        (
            "ALTER TYPE comp DROP ATTRIBUTE a",
            "CREATE FUNCTION n(c comp) RETURNS int BEGIN ATOMIC SELECT 1; SELECT (c).a; END",
            "42703",
            "2BP01",
        ),
        (
            "ALTER TYPE comp ADD ATTRIBUTE c int",
            "CREATE FUNCTION n(c comp) RETURNS comp LANGUAGE sql RETURN COALESCE(c, '(1,2)')",
            "22P02",
            "",
        ),
        ("ALTER TYPE comp ADD ATTRIBUTE c int", "CREATE FUNCTION n(k int) RETURNS comp LANGUAGE sql RETURN ROW(k, 2)::comp", "42846", ""),
        // The attribute's name is another one's now, also when it comes from `(x).*`.
        (
            "ALTER TYPE o2 DROP ATTRIBUTE p; ALTER TYPE o2 ADD ATTRIBUTE p int",
            "CREATE FUNCTION n(c o2) RETURNS int LANGUAGE sql RETURN (SELECT s.p FROM (SELECT (c).*) s)",
            "",
            "2BP01",
        ),
        ("ALTER TYPE o2 DROP ATTRIBUTE p; ALTER TYPE o2 ADD ATTRIBUTE p int", "CREATE DOMAIN n AS o2 CHECK ((value).p = 1)", "", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE b; ALTER TYPE comp ADD ATTRIBUTE b int", "CREATE TABLE n (x comp CHECK ((x).b = 1))", "", "2BP01"),
        // Each type would contain the other.
        ("ALTER TYPE comp ADD ATTRIBUTE c o2", "ALTER TYPE o2 ADD ATTRIBUTE q comp", "42P16", "42P16"),
        ("ALTER TYPE comp ADD ATTRIBUTE c o2[]", "CREATE DOMAIN n AS comp; ALTER TYPE o2 ADD ATTRIBUTE q n", "42P16", "42P16"),
        ("ALTER TYPE comp ADD ATTRIBUTE c u", "ALTER TABLE u ADD COLUMN q comp", "42P16", "42P16"),
        // A NULL has no attributes, but this one is named; `(x).*` is all of them.
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT (NULL::comp).a AS y", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW n AS SELECT (x).* FROM tc", "", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a, ADD ATTRIBUTE c int", "CREATE VIEW n AS SELECT (x).* FROM tc", "", "2BP01"),
        // The new name is taken.
        ("ALTER DOMAIN dom RENAME TO dom2", "CREATE DOMAIN dom2 AS dom", "23505", "23505"),
        (
            "ALTER COLLATION co RENAME TO co2",
            "CREATE COLLATION co2 FROM \"C\"; CREATE VIEW n AS SELECT j COLLATE co2 AS x FROM t",
            "23505",
            "23505",
        ),
    ] {
        for (a, b, code) in [(alter, create, after_change), (create, alter, after_create)] {
            let (stmt, commit, _db, mut c) = race(TYPES, a, b, "CREATE TABLE zz_b (i int)");
            let got = stmt.and(commit).err().unwrap_or_default();
            // PostgreSQL looks for the name of a collation again after the wait.
            let taken = real && got == "42710" && b.starts_with("ALTER COLLATION");
            assert!(got == code || taken, "A `{a}`, B `{b}`: {got:?}, not {code:?}");
            holds(
                &mut c,
                if code.is_empty() { "SELECT count(to_regclass('zz_b'))::int" } else { "SELECT (to_regclass('zz_b') IS NULL)::int" },
            );
        }
    }
}

/// A SQL-standard body that writes to a table waits for a change of the type of a column, and is then checked
/// against the new type; the change waits for the body.
#[test]
fn a_body_that_writes_a_value_of_a_type_changed_meanwhile() {
    const ADD: &str = "ALTER TYPE comp ADD ATTRIBUTE c int";
    for create in [
        "CREATE FUNCTION n() RETURNS void BEGIN ATOMIC INSERT INTO tc (x) VALUES ('(1,2)'); END",
        "CREATE FUNCTION n() RETURNS void BEGIN ATOMIC UPDATE tc SET x = '(1,2)'; END",
    ] {
        let (stmt, ..) = race(TYPES, ADD, create, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt, Err("22P02".to_owned()), "{create}");
        let (stmt, commit, ..) = race(TYPES, create, ADD, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "{create}");
    }
}

/// A table, with a materialized view and a body that read it.
const READ: &str = "CREATE TABLE t (a int, b int); CREATE MATERIALIZED VIEW m AS SELECT a FROM t; \
     CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t); CREATE VIEW v AS SELECT f()";

/// Those of `m`, `f`, `v` and `t` that are left, under any name with that first letter.
const LEFT: &str = "SELECT relname::text FROM pg_class WHERE relkind IN ('r', 'v', 'm') AND relname ~ '^[mvt]' AND relnamespace = 'public'::regnamespace \
     UNION ALL SELECT proname::text FROM pg_proc WHERE proname ~ '^[fg]n?$' AND pronamespace = 'public'::regnamespace ORDER BY 1";

/// `DROP TABLE` and a change or new use of what reads the table wait for each other.
#[test]
fn a_table_drop_and_a_change_of_its_readers_wait_for_each_other() {
    const DROP: &str = "DROP TABLE t";
    const CASCADE: &str = "DROP TABLE t CASCADE";
    let cases: [(&str, &'static str, &str, &[&str]); 22] = [
        ("ALTER FUNCTION f() RENAME TO fn", CASCADE, "", &[]),
        ("ALTER MATERIALIZED VIEW m RENAME TO mn", CASCADE, "", &[]),
        ("DROP FUNCTION f() CASCADE", CASCADE, "", &[]),
        ("DROP MATERIALIZED VIEW m", CASCADE, "", &[]),
        ("CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t)", DROP, "2BP01", &["f", "g", "m", "t", "v"]),
        ("CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t)", CASCADE, "", &[]),
        ("CREATE MATERIALIZED VIEW mn AS SELECT b FROM t", CASCADE, "", &[]),
        ("CREATE VIEW vn AS SELECT 1 x FROM m", CASCADE, "", &[]),
        ("CREATE VIEW vn AS SELECT f()", CASCADE, "", &[]),
        ("CREATE INDEX ON m (a)", CASCADE, "", &[]),
        ("REFRESH MATERIALIZED VIEW m", CASCADE, "", &[]),
        (CASCADE, "ALTER FUNCTION f() RENAME TO fn", "42883", &[]),
        (CASCADE, "ALTER MATERIALIZED VIEW m RENAME TO mn", "42P01", &[]),
        (CASCADE, "DROP FUNCTION f() CASCADE", "42883", &[]),
        (CASCADE, "CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t)", "42P01", &[]),
        (CASCADE, "CREATE MATERIALIZED VIEW mn AS SELECT b FROM t", "42P01", &[]),
        (CASCADE, "CREATE VIEW vn AS SELECT 1 x FROM m", "42P01", &[]),
        (CASCADE, "CREATE VIEW vn AS SELECT f()", "42704", &[]),
        (CASCADE, "CREATE TABLE n (i bigint DEFAULT f())", "42704", &[]),
        (CASCADE, "SELECT * FROM m", "42P01", &[]),
        ("CREATE OR REPLACE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN 1", CASCADE, "", &["f", "v"]),
        (CASCADE, "CREATE OR REPLACE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN 1", "XX000", &[]),
    ];
    for (a, b, result, left) in cases {
        let (stmt, commit, _db, mut c) = race(READ, a, b, "CREATE TABLE zz_b (i int)");
        let outcome = stmt.and(commit).err().unwrap_or_default();
        assert_eq!(outcome, result, "A `{a}`, B `{b}`");
        assert_eq!(texts(&mut c, LEFT), left, "left after A `{a}`, B `{b}`");
    }
}

/// The rename of an attribute keeps SQL-standard bodies that read it, also next to a change of the function.
#[test]
fn a_renamed_attribute_and_a_change_of_a_body_that_reads_it_both_commit() {
    const READER: &str = "CREATE TYPE c AS (k int, y text); CREATE TABLE t (r c); INSERT INTO t VALUES ('(1,x)'); \
        CREATE FUNCTION f() RETURNS text LANGUAGE sql RETURN (SELECT max((r).y) FROM t)";
    const RENAME: &str = "ALTER TYPE c RENAME ATTRIBUTE y TO z";
    for (alter, call) in [
        ("ALTER FUNCTION f() COST 5", "SELECT f()"),
        ("ALTER FUNCTION f() RENAME TO fn", "SELECT fn()"),
        ("GRANT EXECUTE ON FUNCTION f() TO PUBLIC", "SELECT f()"),
        ("CREATE VIEW v AS SELECT f() AS r", "SELECT r FROM v"),
    ] {
        for (a, b) in [(RENAME, alter), (alter, RENAME)] {
            let (stmt, commit, _db, mut c) = race(READER, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            assert_eq!(texts(&mut c, call), ["x"], "A `{a}`, B `{b}`");
        }
    }
    // Two changes of the function are refused, as before.
    let replace = "CREATE OR REPLACE FUNCTION f() RETURNS text LANGUAGE sql RETURN 'n'";
    assert_eq!(outcome(READER, replace, "ALTER FUNCTION f() COST 5"), Err("XX000".into()));
}

/// The merge at COMMIT looks for names in the definitions the other transaction made. What is dropped can be called like
/// something that every definition has (`ty` was the case that failed).
#[test]
fn a_drop_and_unrelated_ddl_both_commit_whatever_the_name() {
    for (object, drop) in [
        ("CREATE TYPE ty AS ENUM ('a')", "DROP TYPE ty"),
        ("CREATE DOMAIN ty AS text; CREATE TABLE t (a int, b ty)", "DROP TYPE ty CASCADE"),
        ("CREATE TABLE columns (i int)", "DROP TABLE columns"),
        ("CREATE VIEW indexes AS SELECT 1 AS one", "DROP VIEW indexes"),
        ("CREATE FUNCTION name() RETURNS int LANGUAGE sql AS 'SELECT 1'", "DROP FUNCTION name()"),
        ("CREATE SCHEMA oid", "DROP SCHEMA oid"),
        ("CREATE TABLE constraints (i int)", "ALTER TABLE constraints RENAME TO schema"),
    ] {
        const CREATE: &str = "CREATE TABLE n (i int DEFAULT 1 CHECK (i > 0)); CREATE VIEW vn AS SELECT i FROM n";
        for (a, b) in [(drop, CREATE), (CREATE, drop)] {
            assert_eq!(outcome(object, a, b), Ok(()), "`{object}`, A `{a}`, B `{b}`");
        }
    }
}

/// A type `ty`, a table with a column of it, and one of composite type `c`, which has an attribute of it. `f` and `m` read the
/// column, `g` the attribute.
const TYPED: &str = "CREATE DOMAIN ty AS text; CREATE TYPE c AS (k int, y ty); CREATE TABLE t (a int, b ty, r c); \
     CREATE MATERIALIZED VIEW m AS SELECT b FROM t; CREATE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN (SELECT count(b) FROM t); \
     CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN (SELECT count((r).y) FROM t); CREATE VIEW v AS SELECT f() + g() AS n";

/// So do the drop of a type, column or attribute and a change or new use of what reads a column or attribute that goes.
#[test]
fn a_type_or_column_drop_and_a_change_of_its_readers_wait_for_each_other() {
    const TYPE: &str = "DROP TYPE ty CASCADE";
    const COLUMN: &str = "ALTER TABLE t DROP COLUMN b CASCADE";
    const ATTRIBUTE: &str = "ALTER TYPE c DROP ATTRIBUTE y CASCADE";
    let mut wrong = Vec::new();
    for (a, b, result, left) in [
        ("ALTER FUNCTION f() RENAME TO fn", TYPE, "", "t"),
        ("ALTER FUNCTION g() RENAME TO gn", TYPE, "", "t"),
        ("ALTER MATERIALIZED VIEW m RENAME TO mn", TYPE, "", "t"),
        ("CREATE OR REPLACE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN 1", TYPE, "", "f t"),
        ("CREATE VIEW vn AS SELECT f()", TYPE, "", "t"),
        ("CREATE VIEW vn AS SELECT b FROM m", TYPE, "", "t"),
        ("SELECT * FROM m", TYPE, "", "t"),
        ("SELECT * FROM v", TYPE, "", "t"),
        (TYPE, "ALTER FUNCTION f() RENAME TO fn", "42883", "t"),
        (TYPE, "ALTER FUNCTION g() RENAME TO gn", "42883", "t"),
        (TYPE, "ALTER MATERIALIZED VIEW m RENAME TO mn", "42P01", "t"),
        (TYPE, "CREATE OR REPLACE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN 1", "XX000", "t"),
        (TYPE, "CREATE VIEW vn AS SELECT f()", "42704", "t"),
        (TYPE, "CREATE TABLE n (i bigint DEFAULT g())", "42704", "t"),
        (TYPE, "SELECT * FROM m", "42P01", "t"),
        ("ALTER FUNCTION f() RENAME TO fn", COLUMN, "", "g t"),
        ("ALTER MATERIALIZED VIEW m RENAME TO mn", COLUMN, "", "g t"),
        ("CREATE OR REPLACE FUNCTION f() RETURNS bigint LANGUAGE sql RETURN 1", COLUMN, "", "f g t v"),
        ("CREATE VIEW vn AS SELECT f()", COLUMN, "", "g t"),
        ("SELECT * FROM v", COLUMN, "", "g t"),
        (COLUMN, "ALTER FUNCTION f() RENAME TO fn", "42883", "g t"),
        (COLUMN, "ALTER MATERIALIZED VIEW m RENAME TO mn", "42P01", "g t"),
        (COLUMN, "CREATE VIEW vn AS SELECT f()", "42704", "g t"),
        (COLUMN, "SELECT * FROM m", "42P01", "g t"),
        ("ALTER FUNCTION g() RENAME TO gn", ATTRIBUTE, "", "f m t"),
        ("CREATE OR REPLACE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN 1", ATTRIBUTE, "", "f g m t v"),
        ("CREATE VIEW vn AS SELECT g()", ATTRIBUTE, "", "f m t"),
        (ATTRIBUTE, "ALTER FUNCTION g() RENAME TO gn", "42883", "f m t"),
        (ATTRIBUTE, "CREATE VIEW vn AS SELECT g()", "42704", "f m t"),
    ] {
        let (stmt, commit, _db, mut c) = race(TYPED, a, b, "CREATE TABLE zz_b (i int)");
        let found = (stmt.and(commit).err().unwrap_or_default(), texts(&mut c, LEFT).join(" "));
        if found != (result.to_owned(), left.to_owned()) {
            wrong.push(format!("A `{a}`, B `{b}`: {found:?}, not {:?}", (result, left)));
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// Members of different roles are granted at the same time.
#[test]
fn role_members_and_other_ddl_both_commit() {
    let setup = "DROP ROLE IF EXISTS cd_g1, cd_g2, cd_m; CREATE ROLE cd_g1; CREATE ROLE cd_g2; CREATE ROLE cd_m; CREATE TABLE t (i int)";
    for (a, b) in [("GRANT cd_g1 TO cd_m", "GRANT cd_g2 TO cd_m"), ("GRANT cd_g1 TO cd_m", "ALTER TABLE t ADD COLUMN x int")] {
        assert_eq!(outcome(setup, a, b), Ok(()), "A `{a}`, B `{b}`");
    }
    let (_db, mut c) = self::setup();
    c.batch_execute("DROP ROLE IF EXISTS cd_g1, cd_g2, cd_m").expect("clean up");
}

/// Two transactions that write the same row of a system catalog: B waits for A, then fails as
/// PostgreSQL does.
#[test]
fn changes_of_one_catalog_row_wait_and_fail() {
    let setup = "CREATE TABLE t (i int); CREATE SCHEMA s1; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 0'";
    for (a, b, code) in [
        ("GRANT SELECT ON t TO PUBLIC", "GRANT INSERT ON t TO PUBLIC", "XX000"),
        ("GRANT SELECT ON t TO PUBLIC", "GRANT INSERT ON t TO pg_monitor", "XX000"),
        ("GRANT USAGE ON SCHEMA s1 TO PUBLIC", "GRANT CREATE ON SCHEMA s1 TO PUBLIC", "XX000"),
        (
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
            "XX000",
        ),
        ("ALTER FUNCTION f() RENAME TO g", "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'", "XX000"),
        ("DROP FUNCTION f()", "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'", "XX000"),
        ("DROP FUNCTION f()", "DROP FUNCTION f()", "42883"),
        ("CREATE SCHEMA s9", "CREATE SCHEMA s9", "23505"),
        ("CREATE TYPE ty AS ENUM ('a')", "CREATE TYPE ty AS (a int)", "23505"),
        (
            "ALTER DEFAULT PRIVILEGES IN SCHEMA s1 GRANT SELECT ON TABLES TO PUBLIC",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA s1 GRANT INSERT ON TABLES TO PUBLIC",
            "23505",
        ),
    ] {
        assert_eq!(outcome(setup, a, b), Err(code.to_owned()), "A `{a}`, B `{b}`");
    }
}

/// The message and detail of a name another transaction took meanwhile.
#[test]
fn a_function_created_twice_reports_the_key() {
    let (db, mut a) = setup();
    let b = db.connect();
    let sql = "CREATE FUNCTION f(int, text) RETURNS int LANGUAGE sql AS 'SELECT 1'";
    a.batch_execute(&format!("BEGIN; {sql}")).expect("A");
    let t = std::thread::spawn(move || {
        let mut b = b;
        b.batch_execute(sql).expect_err("B fails")
    });
    std::thread::sleep(Duration::from_millis(150));
    a.batch_execute("COMMIT").expect("A commits");
    let e = t.join().expect("B");
    let e = e.as_db_error().expect("a server error");
    assert_eq!(e.message(), "duplicate key value violates unique constraint \"pg_proc_proname_args_nsp_index\"");
    let detail = e.detail().unwrap_or_default();
    assert!(
        detail.starts_with("Key (proname, proargtypes, pronamespace)=(f, 23 25, ") && detail.ends_with(") already exists."),
        "{detail}"
    );
}

/// B waits for the transaction that has the name or the row; when it rolls back, B goes on.
#[test]
fn a_rollback_lets_the_waiting_statement_go_on() {
    for (a_sql, b_sql) in [
        ("CREATE TYPE ty AS ENUM ('a')", "CREATE TYPE ty AS (a int)"),
        ("CREATE INDEX ix ON t (i)", "CREATE INDEX ix ON u (i)"),
        ("GRANT SELECT ON t TO PUBLIC", "GRANT INSERT ON t TO PUBLIC"),
        ("DROP FUNCTION f()", "DROP FUNCTION f()"),
    ] {
        let (db, mut a) = setup();
        let b = db.connect();
        a.batch_execute("CREATE TABLE t (i int); CREATE TABLE u (i int); CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 0'")
            .expect("setup");
        a.batch_execute(&format!("BEGIN; {a_sql}")).expect("A");
        let w = spawn(b, b_sql);
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{b_sql}` waits for `{a_sql}`");
        a.batch_execute("ROLLBACK").expect("A rolls back");
        assert_eq!(w.outcome().map(|_| ()), Ok(()), "`{b_sql}` after `{a_sql}` was rolled back");
    }
}

/// What a transaction with DDL of its own looks up includes what others committed since: a table
/// it is to drop, grants of all tables, and an object it conflicts with only before a savepoint.
#[test]
fn a_transaction_with_ddl_sees_new_objects() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    b.batch_execute("BEGIN; CREATE TABLE zz_b (i int); SAVEPOINT sp; CREATE TABLE gone (i int)").expect("B");
    a.batch_execute("CREATE TABLE q (i int); CREATE TABLE q2 (i int); GRANT SELECT ON q2 TO PUBLIC; CREATE TYPE en AS ENUM ('x')")
        .expect("A");
    b.batch_execute("DROP TABLE IF EXISTS q; REVOKE ALL ON ALL TABLES IN SCHEMA public FROM PUBLIC").expect("B sees both");
    assert_eq!(b.query_one("SELECT 'x'::en::text", &[]).expect("the new type").get::<_, String>(0), "x");
    b.batch_execute("ROLLBACK TO sp").expect("back");
    a.batch_execute("ALTER TABLE q2 ADD COLUMN x int").expect("A again");
    b.batch_execute("DROP TABLE IF EXISTS q; REVOKE ALL ON ALL TABLES IN SCHEMA public FROM PUBLIC; INSERT INTO q2 (x) VALUES (1); COMMIT")
        .expect("B commits");
    holds(
        &mut a,
        "SELECT (to_regclass('q') IS NULL AND to_regclass('gone') IS NULL AND to_regclass('zz_b') IS NOT NULL \
         AND NOT EXISTS (SELECT FROM information_schema.role_table_grants WHERE table_name = 'q2' AND grantee = 'PUBLIC') \
         AND (SELECT x = 1 FROM q2))::int",
    );
}

/// A privilege revoked while there is something to hide, and granted again before B commits: B's
/// statement was refused.
#[test]
fn a_privilege_revoked_and_granted_again_hides_what_was_there() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(
        "DROP ROLE IF EXISTS cd_back; CREATE ROLE cd_back; CREATE TABLE t (a int); GRANT SELECT ON t TO cd_back; \
         GRANT CREATE ON SCHEMA public TO cd_back",
    )
    .expect("setup");
    b.batch_execute("BEGIN; SET ROLE cd_back; CREATE TABLE zz_b (i int)").expect("B");
    a.batch_execute("BEGIN; REVOKE SELECT ON t FROM cd_back; INSERT INTO t VALUES (42); COMMIT").expect("A hides a row");
    expect_code(b.batch_execute("INSERT INTO zz_b SELECT a FROM t"), "42501");
    a.batch_execute("DELETE FROM t; GRANT SELECT ON t TO cd_back").expect("A takes it back");
    b.batch_execute("ROLLBACK").expect("B ends");
    a.batch_execute("DROP OWNED BY cd_back; DROP ROLE cd_back").expect("clean up");
}

/// A REPEATABLE READ transaction commits its DDL after unrelated changes, also when they were undone.
#[test]
fn repeatable_read_ddl_commits_after_a_change_that_was_undone() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE t (a int); GRANT SELECT ON t TO PUBLIC").expect("setup");
    for theirs in ["CREATE TABLE unrelated (i int)", "REVOKE SELECT ON t FROM PUBLIC; GRANT SELECT ON t TO PUBLIC"] {
        let mut b = db.connect();
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TABLE zz_b AS SELECT a FROM t").expect("B");
        for sql in theirs.split("; ") {
            a.batch_execute(sql).expect("A");
        }
        b.batch_execute("COMMIT").unwrap_or_else(|e| panic!("A `{theirs}`: {e}"));
        a.batch_execute("DROP TABLE zz_b").expect("clean up");
    }
}

/// How a transaction ends: with the error `code`, or by its COMMIT when that is empty.
fn ends(code: &str) -> Result<(), String> {
    if code.is_empty() { Ok(()) } else { Err(code.to_owned()) }
}

/// The DDL of a REPEATABLE READ transaction reads the newest catalog, not that of its snapshot: after a change of
/// what it uses it commits, or fails as if it ran after that change. Each pair in both orders, with
/// the error of the second.
#[test]
fn repeatable_read_ddl_reads_the_newest_catalog() {
    let setup_sql = "CREATE TABLE t (i int, j int); CREATE UNIQUE INDEX ti ON t (i); CREATE TYPE comp AS (a int, b int); \
        CREATE DOMAIN dom AS int; CREATE SEQUENCE s; CREATE TABLE p (k int) PARTITION BY RANGE (k); CREATE SCHEMA sc; \
        CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE CAST (comp AS dom) WITH INOUT; \
        CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
        CREATE TRIGGER old BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION trg(); CREATE TABLE att (k int); \
        CREATE VIEW vi AS SELECT 1 AS one; \
        CREATE TABLE q (k int NOT NULL) PARTITION BY RANGE (k); CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10); \
        CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (k); \
        CREATE TABLE q21 PARTITION OF q2 FOR VALUES FROM (10) TO (20); \
        CREATE INDEX qi ON ONLY q (k); CREATE INDEX qi1 ON q1 (k); CREATE INDEX qi1b ON q1 (k); \
        CREATE INDEX qi2 ON ONLY q2 (k); CREATE INDEX qi21 ON q21 (k); \
        CREATE TRIGGER qold BEFORE INSERT ON q FOR EACH ROW EXECUTE FUNCTION trg(); \
        CREATE TABLE c () INHERITS (t); CREATE TABLE t0 (z int); CREATE TABLE c2 () INHERITS (t0, t); \
        DROP ROLE IF EXISTS cd_r1, cd_r2; CREATE ROLE cd_r1; CREATE ROLE cd_r2; \
        ALTER DEFAULT PRIVILEGES GRANT SELECT ON TABLES TO cd_r1; ALTER DEFAULT PRIVILEGES GRANT USAGE ON SEQUENCES TO cd_r1; \
        ALTER DEFAULT PRIVILEGES GRANT EXECUTE ON FUNCTIONS TO cd_r1; ALTER DEFAULT PRIVILEGES GRANT USAGE ON TYPES TO cd_r1; \
        ALTER DEFAULT PRIVILEGES GRANT USAGE ON SCHEMAS TO cd_r1; ALTER DEFAULT PRIVILEGES IN SCHEMA sc GRANT INSERT ON TABLES TO cd_r2; \
        CREATE TYPE outr AS (i comp); CREATE DOMAIN dom2 AS dom; CREATE TYPE en AS ENUM ('a'); \
        CREATE TABLE tc (x comp, e en); CREATE TABLE tr (r tc); CREATE VIEW vc AS SELECT x AS y FROM tc; \
        CREATE FUNCTION fc() RETURNS comp LANGUAGE sql AS 'SELECT NULL::comp'";
    for (one, other, one_first, other_first) in [
        ("ALTER TABLE t DROP COLUMN j", "CREATE VIEW v AS SELECT j FROM t", "42703", "2BP01"),
        ("ALTER TABLE t DROP COLUMN j", "GRANT SELECT (j) ON t TO PUBLIC", "42703", ""),
        ("ALTER TABLE t ADD COLUMN x int", "CREATE TABLE n (r t)", "", ""),
        ("ALTER TABLE t ADD COLUMN x int", "ALTER TABLE t ADD COLUMN y int", "", ""),
        ("DROP INDEX ti", "CREATE TABLE n (i int REFERENCES t (i))", "42830", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW v AS SELECT ((1, 2)::comp).a", "42846", "2BP01"),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n AS SELECT (-1)::dom AS d", "23514", "23514"),
        // The changed type is under what the other side names.
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE TABLE n (c outr); INSERT INTO n VALUES (ROW(ROW(1, 2)))", "42846", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE TABLE n (c outr[])", "", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE TABLE n (c tc)", "", ""),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE TABLE n (c tr)", "", ""),
        ("ALTER DOMAIN dom ADD CHECK (value > 0)", "CREATE TABLE n (x dom2); INSERT INTO n VALUES (-1)", "23514", "23514"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW v AS SELECT (x).a FROM tc", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW v AS SELECT ((r).x).a FROM tr", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW v AS SELECT (y).a FROM vc", "42703", "2BP01"),
        ("ALTER TYPE comp DROP ATTRIBUTE a", "CREATE VIEW v AS SELECT (fc()).a", "42703", "2BP01"),
        ("ALTER TYPE comp RENAME ATTRIBUTE a TO z", "CREATE VIEW v AS SELECT (x).a FROM tc", "42703", ""),
        ("ALTER TYPE en RENAME VALUE 'a' TO 'z'", "CREATE VIEW v AS SELECT 1 AS one FROM tc WHERE e = 'a'", "22P02", ""),
        ("ALTER TABLE tc RENAME COLUMN e TO z", "CREATE VIEW v AS SELECT (r).e FROM tr", "42703", ""),
        ("ALTER TABLE t SET SCHEMA sc", "CREATE FUNCTION n() RETURNS bigint LANGUAGE sql RETURN (SELECT count(*) FROM t)", "42P01", ""),
        ("DROP SEQUENCE s", "ALTER SEQUENCE s INCREMENT 2", "42P01", ""),
        ("DROP FUNCTION f()", "CREATE VIEW v AS SELECT f()", "42883", "2BP01"),
        ("DROP SCHEMA sc", "CREATE TABLE sc.n (i int)", "3F000", "2BP01"),
        ("DROP CAST (comp AS dom)", "CREATE VIEW v AS SELECT 1 AS one", "", ""),
        (
            "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
            "CREATE TABLE p2 PARTITION OF p FOR VALUES FROM (5) TO (15)",
            "42P17",
            "42P17",
        ),
        ("GRANT cd_r1 TO cd_r2", "GRANT cd_r2 TO cd_r1", "0LP01", "0LP01"),
        (
            "CREATE TRIGGER tr BEFORE INSERT ON p FOR EACH ROW EXECUTE FUNCTION trg()",
            "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)",
            "",
            "",
        ),
        ("DROP TRIGGER old ON p", "CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10)", "", ""),
        ("ALTER TABLE p DISABLE TRIGGER old", "ALTER TABLE p ATTACH PARTITION att FOR VALUES FROM (0) TO (10)", "", ""),
        ("ALTER TABLE t OWNER TO cd_r1", "GRANT SELECT ON t TO PUBLIC", "", ""),
        ("ALTER TABLE t OWNER TO cd_r1", "GRANT SELECT (i) ON t TO PUBLIC", "", ""),
        ("ALTER TABLE t OWNER TO cd_r1", "ALTER TABLE t ADD COLUMN x serial", "", ""),
        ("ALTER VIEW vi OWNER TO cd_r1", "GRANT SELECT ON vi TO PUBLIC", "", ""),
        ("ALTER SEQUENCE s OWNER TO cd_r1", "GRANT USAGE ON SEQUENCE s TO PUBLIC", "", ""),
        ("ALTER FUNCTION f() OWNER TO cd_r1", "GRANT EXECUTE ON FUNCTION f() TO cd_r2", "", ""),
        ("ALTER TYPE comp OWNER TO cd_r1", "GRANT USAGE ON TYPE comp TO cd_r2", "", ""),
        ("ALTER SCHEMA sc OWNER TO cd_r1", "GRANT USAGE ON SCHEMA sc TO PUBLIC", "", ""),
        ("REVOKE ALL ON t FROM CURRENT_USER", "GRANT SELECT ON t TO PUBLIC", "", ""),
        ("REVOKE ALL ON t FROM PUBLIC", "GRANT SELECT (i) ON t TO PUBLIC", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE TABLE n (i int)", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE VIEW v AS SELECT 1 AS one", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE SEQUENCE n", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE FUNCTION n() RETURNS int LANGUAGE sql AS 'SELECT 1'", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE TYPE n AS ENUM ('a')", "", ""),
        ("DROP OWNED BY cd_r1", "CREATE SCHEMA n", "", ""),
        ("DROP OWNED BY cd_r2", "CREATE TABLE sc.n (i int)", "", ""),
        (
            "ALTER DEFAULT PRIVILEGES REVOKE SELECT ON TABLES FROM cd_r1; REVOKE SELECT ON ALL TABLES IN SCHEMA public FROM cd_r1",
            "CREATE TABLE n (i int)",
            "",
            "",
        ),
        ("ALTER INDEX qi ATTACH PARTITION qi1", "ALTER INDEX qi ATTACH PARTITION qi2", "", ""),
        ("ALTER INDEX qi ATTACH PARTITION qi1", "ALTER INDEX qi ATTACH PARTITION qi1b", "55000", "55000"),
        ("ALTER INDEX qi ATTACH PARTITION qi1", "DROP INDEX qi", "", "42P01"),
        ("ALTER INDEX qi ATTACH PARTITION qi1", "DROP INDEX qi1", "2BP01", "42P01"),
        ("ALTER INDEX qi ATTACH PARTITION qi1", "ALTER TABLE q DETACH PARTITION q1", "", "55000"),
        // The index above becomes valid with the second.
        ("ALTER INDEX qi ATTACH PARTITION qi2", "ALTER INDEX qi2 ATTACH PARTITION qi21", "", ""),
        // What went to the child stays there without its parent.
        ("ALTER TABLE q DETACH PARTITION q1", "CREATE TRIGGER tr BEFORE INSERT ON q FOR EACH ROW EXECUTE FUNCTION trg()", "", ""),
        ("ALTER TABLE q DETACH PARTITION q1", "DROP TRIGGER qold ON q", "", ""),
        ("ALTER TABLE q2 DETACH PARTITION q21", "CREATE TRIGGER tr BEFORE INSERT ON q FOR EACH ROW EXECUTE FUNCTION trg()", "", ""),
        ("ALTER TABLE q DETACH PARTITION q1", "ALTER TABLE q ADD FOREIGN KEY (k) REFERENCES t (i)", "", ""),
        ("ALTER TABLE q DETACH PARTITION q1", "ALTER TABLE q ALTER k ADD GENERATED ALWAYS AS IDENTITY", "", ""),
        ("ALTER TABLE q DETACH PARTITION q1", "ALTER TABLE q ADD COLUMN x int", "", ""),
        ("ALTER TABLE q DETACH PARTITION q1", "CREATE INDEX ON q (k)", "", ""),
        ("ALTER TABLE c NO INHERIT t", "ALTER TABLE t ADD COLUMN x int", "", ""),
        ("ALTER TABLE c NO INHERIT t", "ALTER TABLE t ADD CHECK (i > 0)", "", ""),
        ("ALTER TABLE c NO INHERIT t", "ALTER TABLE t DROP COLUMN j", "", ""),
        // One of two parents.
        ("ALTER TABLE c2 NO INHERIT t", "ALTER TABLE t ADD COLUMN x int", "", ""),
        // The new table lacks what the other side grants on all tables, now and later.
        (
            "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO cd_r1; GRANT INSERT ON ALL TABLES IN SCHEMA public TO cd_r1",
            "CREATE TABLE n (i int)",
            "",
            "",
        ),
        // Each side's new table lacks what the other side grants by default.
        (
            "ALTER DEFAULT PRIVILEGES GRANT INSERT ON TABLES TO cd_r1; CREATE TABLE n1 (i int)",
            "ALTER DEFAULT PRIVILEGES IN SCHEMA public GRANT INSERT ON TABLES TO cd_r2; CREATE TABLE n2 (i int)",
            "",
            "",
        ),
    ] {
        for (a_sql, b_sql, code) in [(one, other, one_first), (other, one, other_first)] {
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute(setup_sql).expect("setup");
            b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TABLE zz_b (i int)").expect("B's snapshot");
            a.batch_execute(a_sql).unwrap_or_else(|e| panic!("A `{a_sql}`: {e}"));
            let got = b.batch_execute(b_sql).and_then(|()| b.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(got, ends(code), "A `{a_sql}`, B `{b_sql}`");
            holds(&mut a, &format!("SELECT ((to_regclass('zz_b') IS NOT NULL) = {})::int", code.is_empty()));
        }
    }
}

/// A new foreign key does not lose the partition with the row it refers to.
#[test]
fn repeatable_read_foreign_key_does_not_merge_with_a_partition_taken_away() {
    let setup_sql = "CREATE TABLE q (k int PRIMARY KEY) PARTITION BY RANGE (k); \
        CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k); \
        CREATE TABLE q11 PARTITION OF q1 FOR VALUES FROM (0) TO (10); INSERT INTO q VALUES (5)";
    let key = "CREATE TABLE r (k int REFERENCES q); INSERT INTO r VALUES (5)";
    for away in ["ALTER TABLE q DETACH PARTITION q1", "ALTER TABLE q1 DETACH PARTITION q11", "DROP TABLE q1"] {
        // The key first: DETACH is refused with 23503 on PostgreSQL. pgmem does not check that, in one session either.
        for (a_sql, b_sql, code) in [(key, away, "2BP01"), (away, key, "23503")] {
            if a_sql == key && !away.starts_with("DROP") {
                continue;
            }
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute(setup_sql).expect("setup");
            b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").expect("B's snapshot");
            a.batch_execute(a_sql).unwrap_or_else(|e| panic!("A `{a_sql}`: {e}"));
            let got = b.batch_execute(b_sql).and_then(|()| b.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(got, ends(code), "A `{a_sql}`, B `{b_sql}`");
        }
    }
}

/// Rows taken from a partition do not leave a new foreign key to a partitioned
/// table above it without its row.
#[test]
fn repeatable_read_rows_taken_from_a_partition_do_not_merge_with_a_foreign_key_above() {
    let setup_sql = "CREATE TABLE q (k int PRIMARY KEY) PARTITION BY RANGE (k); \
        CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10) PARTITION BY RANGE (k); \
        CREATE TABLE q11 PARTITION OF q1 FOR VALUES FROM (0) TO (10); INSERT INTO q VALUES (5)";
    for key in
        ["CREATE TABLE r (k int REFERENCES q); INSERT INTO r VALUES (5)", "CREATE TABLE r (k int REFERENCES q1); INSERT INTO r VALUES (5)"]
    {
        for write in ["DELETE FROM q WHERE k = 5", "DELETE FROM q11", "UPDATE q SET k = 6", "TRUNCATE q1", "TRUNCATE q11"] {
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute(setup_sql).expect("setup");
            b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TABLE zz_b (i int)").expect("B's snapshot");
            a.batch_execute(key).unwrap_or_else(|e| panic!("A `{key}`: {e}"));
            let got = b.batch_execute(write).and_then(|()| b.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            let code = if write.starts_with("TRUNCATE") { "0A000" } else { "23503" };
            assert_eq!(got, ends(code), "A `{key}`, B `{write}`");
            holds(&mut a, "SELECT (count(*) = 0)::int FROM r WHERE k NOT IN (SELECT k FROM q)");
            // The other way around: the key must not miss that the row is gone. (PostgreSQL: 23503. pgmem fails
            // with 40001 where the snapshot has the row.)
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute(setup_sql).expect("setup");
            b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TABLE zz_b (i int)").expect("B's snapshot");
            a.batch_execute(write).unwrap_or_else(|e| panic!("A `{write}`: {e}"));
            let got = b.batch_execute(key).and_then(|()| b.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert!(got.as_ref().is_err_and(|e| e == "40001" || e == "23503"), "A `{write}`, B `{key}`: {got:?}");
        }
    }
}

/// A foreign key to one partition says nothing about the rows of another.
#[test]
fn repeatable_read_rows_of_a_partition_merge_with_a_foreign_key_beside_it() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(
        "CREATE TABLE q (k int PRIMARY KEY) PARTITION BY RANGE (k); CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10); \
         CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20); INSERT INTO q VALUES (5), (15)",
    )
    .expect("setup");
    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; CREATE TABLE zz_b (i int)").expect("B's snapshot");
    a.batch_execute("CREATE TABLE r (k int REFERENCES q1); INSERT INTO r VALUES (5)").expect("A");
    b.batch_execute("DELETE FROM q WHERE k = 15; COMMIT").expect("B");
    holds(&mut a, "SELECT (count(*) = 1 AND min(k) = 5)::int FROM q");
}

/// Rows a REPEATABLE READ transaction updates or deletes may have been rewritten since its snapshot:
/// B sees an empty table then, so it changes nothing and A's new values stay.
#[test]
fn a_row_rewritten_since_the_snapshot_is_not_updated() {
    for warm in ["SELECT 1", "CREATE TABLE zz_b (i int)"] {
        for write in ["UPDATE t SET i = i + 1", "DELETE FROM t"] {
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute("CREATE TABLE t (i int); INSERT INTO t VALUES (1)").expect("setup");
            b.batch_execute(&format!("BEGIN ISOLATION LEVEL REPEATABLE READ; {warm}")).expect("B's snapshot");
            a.batch_execute("ALTER TABLE t ALTER i TYPE int USING i * 10").expect("A");
            let got = b.batch_execute(write).and_then(|()| b.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(got, Ok(()), "{warm}, {write}");
            holds(&mut a, "SELECT (count(*) = 1 AND min(i) = 10)::int FROM t");
        }
    }
}

/// A type change for which PostgreSQL keeps the rows does not stand in the way of a REPEATABLE READ
/// UPDATE. If the same transaction also rewrote them, it finds none.
#[test]
fn a_row_whose_column_got_longer_since_the_snapshot_is_updated() {
    let longer = "ALTER TABLE t ALTER c TYPE varchar(20)";
    let rewrite = "ALTER TABLE t ALTER i TYPE int USING i * 10";
    for (alter, kept) in [
        (longer.to_owned(), true),
        ("ALTER TABLE t ALTER c TYPE text".to_owned(), true),
        (format!("BEGIN; {longer}; {rewrite}; COMMIT"), false),
        (format!("BEGIN; {rewrite}; {longer}; COMMIT"), false),
    ] {
        let (db, mut a) = setup();
        let mut b = db.connect();
        a.batch_execute("CREATE TABLE t (i int, c varchar(10)); INSERT INTO t VALUES (1, 'a')").expect("setup");
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").expect("B's snapshot");
        a.batch_execute(&alter).expect("A");
        let write = b.batch_execute("UPDATE t SET c = 'x'").and_then(|()| b.batch_execute("COMMIT"));
        let got = write.map_err(|e| crate::support::sqlstate(&e));
        assert_eq!(got, Ok(()), "{alter}");
        let row = if kept { "i = 1 AND c = 'x'" } else { "i = 10 AND c = 'a'" };
        holds(&mut a, &format!("SELECT (count(*) = 1 AND bool_and({row}))::int FROM t"));
    }
}

const CHECKED: &str = "CREATE TABLE t (i int, j int); INSERT INTO t VALUES (1, 1); CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1), (2); \
    CREATE TABLE c (p int); INSERT INTO c VALUES (1); CREATE DOMAIN dom AS int; CREATE DOMAIN dom2 AS dom; CREATE TABLE d (x dom2); \
    CREATE TYPE comp AS (a int, b int); CREATE TABLE e (x comp); \
    CREATE TABLE pt (k int) PARTITION BY RANGE (k); CREATE TABLE pt_rest PARTITION OF pt DEFAULT; CREATE TABLE att (k int); \
    CREATE TABLE pp (k int) PARTITION BY RANGE (k); CREATE TABLE pp1 PARTITION OF pp FOR VALUES FROM (0) TO (10); \
    CREATE TYPE mood AS ENUM ('a', 'b', 'c'); CREATE DOMAIN dmood AS mood; CREATE TABLE m (x mood); CREATE TABLE md (x dmood[]); \
    CREATE TABLE q (id int PRIMARY KEY) PARTITION BY RANGE (id); CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10); \
    INSERT INTO q VALUES (1); CREATE TABLE cq (p int); INSERT INTO cq VALUES (1)";

/// How `b_sql` ends in B's transaction at `level`, whose snapshot is older than the commit of `a_sql`. A
/// commits before B's statement, or while that waits for it (`waits`).
fn after_snapshot(level: &str, a_sql: &str, b_sql: &'static str, waits: bool) -> (Result<(), String>, TestDb, Client) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(CHECKED).expect("setup");
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT 1")).expect("B's snapshot");
    a.batch_execute(&format!("BEGIN; {a_sql}")).expect("A");
    if !waits {
        a.batch_execute("COMMIT").expect("A commits");
    }
    let w = spawn(b, b_sql);
    if waits {
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "{level}, B `{b_sql}` did not wait for A `{a_sql}`");
        a.batch_execute("COMMIT").expect("A commits");
    }
    let stmt = w.outcome().map(|_| ());
    let mut b = w.join();
    let end = b.batch_execute(if stmt.is_ok() { "COMMIT" } else { "ROLLBACK" });
    (stmt.and(end.map_err(|e| crate::support::sqlstate(&e))), db, a)
}

/// A new constraint, index or partition bound is checked against the newest rows, also in a transaction
/// whose snapshot does not have them.
#[test]
fn ddl_of_an_older_snapshot_checks_the_newest_rows() {
    for level in ["REPEATABLE READ", "SERIALIZABLE"] {
        for (a, b, code) in [
            ("INSERT INTO t VALUES (-1, 2)", "ALTER TABLE t ADD CHECK (i > 0)", "23514"),
            ("UPDATE t SET i = -1", "ALTER TABLE t ADD CHECK (i > 0)", "23514"),
            ("INSERT INTO t VALUES (NULL, 2)", "ALTER TABLE t ALTER i SET NOT NULL", "23502"),
            ("INSERT INTO t VALUES (1, 2)", "CREATE UNIQUE INDEX ix ON t (i)", "23505"),
            ("INSERT INTO t VALUES (-1, 2)", "CREATE UNIQUE INDEX ix ON t (abs(i))", "23505"),
            ("INSERT INTO t VALUES (0, 2)", "CREATE INDEX ix ON t ((1 / i))", "22012"),
            ("INSERT INTO t VALUES (1, 2)", "ALTER TABLE t ADD UNIQUE (i)", "23505"),
            ("INSERT INTO t VALUES (NULL, 2)", "ALTER TABLE t ADD PRIMARY KEY (i)", "23502"),
            ("INSERT INTO t VALUES (1, 2)", "ALTER TABLE t ADD EXCLUDE USING btree (i WITH =)", "23P01"),
            ("INSERT INTO c VALUES (3)", "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)", "23503"),
            ("DELETE FROM p WHERE id = 1", "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)", "23503"),
            ("INSERT INTO d VALUES (-1)", "ALTER DOMAIN dom ADD CHECK (value > 0)", "23514"),
            ("INSERT INTO d VALUES (NULL)", "ALTER DOMAIN dom SET NOT NULL", "23502"),
            ("INSERT INTO att VALUES (50)", "ALTER TABLE pt ATTACH PARTITION att FOR VALUES FROM (0) TO (10)", "23514"),
            ("INSERT INTO pt VALUES (5)", "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)", "23514"),
            ("INSERT INTO pp VALUES (5)", "ALTER TABLE pt ATTACH PARTITION pp FOR VALUES FROM (0) TO (3)", "23514"),
        ] {
            for waits in [false, true] {
                let (got, _db, _c) = after_snapshot(level, a, b, waits);
                assert_eq!(got, Err(code.to_owned()), "{level}, waits: {waits}, A `{a}`, B `{b}`");
            }
        }
    }
}

/// Nor do rows that are gone by then stand in the way.
#[test]
fn ddl_of_an_older_snapshot_ignores_rows_that_are_gone() {
    for (a, b, check) in [
        ("DELETE FROM t", "ALTER TABLE t ADD CHECK (i > 1)", "SELECT (count(*) = 0)::int FROM t"),
        ("UPDATE t SET i = 2", "ALTER TABLE t ADD CHECK (i > 1)", "SELECT (min(i) = 2)::int FROM t"),
        ("DELETE FROM c", "DELETE FROM p; ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)", "SELECT (count(*) = 0)::int FROM p"),
        // B's own rows count, next to those of A.
        (
            "INSERT INTO t VALUES (2, 2)",
            "INSERT INTO t VALUES (3, 3); CREATE UNIQUE INDEX ix ON t (i)",
            "SELECT (count(*) = 3)::int FROM t",
        ),
    ] {
        let (got, _db, mut c) = after_snapshot("REPEATABLE READ", a, b, false);
        assert_eq!(got, Ok(()), "A `{a}`, B `{b}`");
        holds(&mut c, check);
    }
}

/// When A also changed the table or a type of its columns, B checks the newest rows by the new definition.
#[test]
fn ddl_of_an_older_snapshot_reads_rows_of_another_layout() {
    let on_t = ["ALTER TABLE t ADD CHECK (i > 0)", "CREATE UNIQUE INDEX ix ON t (i)"];
    let on_d = ["ALTER TABLE d ADD CHECK (x > 0)", "CREATE UNIQUE INDEX ix ON d (x)"];
    let on_e = ["ALTER TABLE e ADD CHECK ((x).b > 0)", "CREATE UNIQUE INDEX ix ON e (((x).b))"];
    for (a, on, codes) in [
        ("ALTER TABLE t ADD COLUMN k int; INSERT INTO t VALUES (2, 2, 2)", on_t, ["", ""]),
        ("ALTER TABLE t DROP COLUMN i; INSERT INTO t VALUES (2)", on_t, ["42703", "42703"]),
        ("ALTER TABLE t ALTER i TYPE text USING 'abc'", on_t, ["42883", ""]),
        ("DROP TABLE t", on_t, ["42P01", "42P01"]),
        // The columns are the same, their type is not.
        ("ALTER DOMAIN dom ADD CHECK (value < 9); INSERT INTO d VALUES (-1), (-1)", on_d, ["23514", "23505"]),
        ("ALTER TYPE comp DROP ATTRIBUTE a; INSERT INTO e VALUES (ROW(-1)), (ROW(-1))", on_e, ["23514", "23505"]),
        ("ALTER TYPE comp ADD ATTRIBUTE c int; INSERT INTO e VALUES ((1, -1, 1)), ((1, -1, 1))", on_e, ["23514", "23505"]),
    ] {
        for (b, code) in on.into_iter().zip(codes) {
            let (got, _db, _c) = after_snapshot("REPEATABLE READ", a, b, false);
            assert_eq!(got, ends(code), "A `{a}`, B `{b}`");
        }
    }
}

/// Rows of several tables are read from one state, so a new foreign key finds no orphan that neither the
/// snapshot nor the newest state has.
#[test]
fn a_foreign_key_of_an_older_snapshot_does_not_mix_states() {
    let to_p = "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)";
    let to_q = "ALTER TABLE cq ADD FOREIGN KEY (p) REFERENCES q (id)";
    for (a, b, code) in [
        // Only the parent's layout changed, then only the child's.
        ("ALTER TABLE p ADD COLUMN k int; INSERT INTO p VALUES (3, 0); INSERT INTO c VALUES (3)", to_p, ""),
        ("ALTER TABLE c ADD COLUMN k int; DELETE FROM c; DELETE FROM p WHERE id = 1", to_p, ""),
        ("ALTER TABLE q ADD COLUMN k int; INSERT INTO q VALUES (3, 0); INSERT INTO cq VALUES (3)", to_q, ""),
        ("ALTER TABLE cq ADD COLUMN k int; DELETE FROM cq; DELETE FROM q", to_q, ""),
        // The parent's rows are in a partition the snapshot does not have.
        ("CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20); INSERT INTO q VALUES (15); INSERT INTO cq VALUES (15)", to_q, ""),
        // Nor is a row of a table that is no partition any more in the way of a new bound.
        (
            "ALTER TABLE pp DETACH PARTITION pp1; INSERT INTO pp1 VALUES (5)",
            "ALTER TABLE pt ATTACH PARTITION pp FOR VALUES FROM (0) TO (3)",
            "",
        ),
        // A real orphan does not get through either.
        ("ALTER TABLE p ADD COLUMN k int; INSERT INTO c VALUES (9)", to_p, "23503"),
        ("CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20); INSERT INTO cq VALUES (15)", to_q, "23503"),
    ] {
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            let (got, _db, _c) = after_snapshot(level, a, b, false);
            assert_eq!(got, ends(code), "{level}, A `{a}`, B `{b}`");
        }
    }
}

/// B knows a label that A added, so it can compare and show the newest rows.
#[test]
fn ddl_of_an_older_snapshot_knows_new_enum_labels() {
    let add = "ALTER TYPE mood ADD VALUE 'new' BEFORE 'a'";
    for (a, b, code) in [
        ("INSERT INTO m VALUES ('new')", "ALTER TABLE m ADD CHECK (x < 'c')", ""),
        ("INSERT INTO m VALUES ('new')", "ALTER TABLE m ADD CHECK (x::text <> 'z')", ""),
        ("INSERT INTO m VALUES ('new')", "CREATE UNIQUE INDEX ix ON m (x)", ""),
        ("INSERT INTO md VALUES ('{new}')", "ALTER TABLE md ADD CHECK (x[1]::mood < 'c')", ""),
        // Rows that do break the constraint do not get through either.
        ("INSERT INTO m VALUES ('new')", "ALTER TABLE m ADD CHECK (x >= 'a')", "23514"),
        ("INSERT INTO m VALUES ('new'), ('new')", "CREATE UNIQUE INDEX ix ON m (x)", "23505"),
        ("DROP TABLE md; CREATE TABLE dm (x dmood); INSERT INTO dm VALUES ('new')", "ALTER DOMAIN dmood ADD CHECK (value >= 'a')", "23514"),
    ] {
        let (db, mut one) = setup();
        let mut two = db.connect();
        one.batch_execute(CHECKED).expect("setup");
        two.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").expect("B's snapshot");
        one.batch_execute(add).expect("A's label");
        one.batch_execute(a).expect("A's rows");
        let got = two.batch_execute(b).and_then(|()| two.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
        assert_eq!(got, ends(code), "A `{a}`, B `{b}`");
    }
}

/// A check of rows with a new label commits, whether it is undone, in a savepoint or on its own.
#[test]
fn a_check_of_new_enum_labels_commits_in_a_savepoint_too() {
    let check = "ALTER TABLE md ADD CHECK (x[1]::mood < 'c')";
    for (rows, b) in [
        ("INSERT INTO md VALUES ('{new}')", format!("SAVEPOINT s; {check}; ROLLBACK TO s; CREATE TABLE zz_b (i int)")),
        ("INSERT INTO md VALUES ('{new}')", format!("SAVEPOINT s; {check}; RELEASE s")),
        ("SELECT 1", check.to_owned()),
    ] {
        let (db, mut one) = setup();
        let mut two = db.connect();
        one.batch_execute(CHECKED).expect("setup");
        two.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1").expect("B's snapshot");
        one.batch_execute("ALTER TYPE mood ADD VALUE 'new' BEFORE 'a'").expect("A's label");
        one.batch_execute(rows).expect("A's rows");
        let got = two.batch_execute(&b).and_then(|()| two.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
        assert_eq!(got, Ok(()), "A `{rows}`, B `{b}`");
    }
}

/// So does a new way to compute a virtual column, and rows in a partition added below a table the check reads
/// count.
#[test]
fn ddl_of_an_older_snapshot_minds_virtual_columns_and_partitions_further_down() {
    let setup_sql = "CREATE TABLE v (i int, g int GENERATED ALWAYS AS (i) VIRTUAL); INSERT INTO v VALUES (1); \
        CREATE TABLE pt (k int) PARTITION BY RANGE (k); CREATE TABLE rest PARTITION OF pt DEFAULT PARTITION BY RANGE (k); \
        CREATE TABLE whole (k int) PARTITION BY RANGE (k); CREATE TABLE half (k int) PARTITION BY RANGE (k); \
        ALTER TABLE whole ATTACH PARTITION half FOR VALUES FROM (0) TO (50); CREATE TABLE full_already (k int); \
        INSERT INTO full_already VALUES (5); \
        CREATE TABLE q (id int PRIMARY KEY) PARTITION BY RANGE (id); CREATE TABLE q1 PARTITION OF q FOR VALUES FROM (0) TO (10); \
        INSERT INTO q VALUES (1); CREATE TABLE cq (p int); INSERT INTO cq VALUES (1); CREATE TABLE log (i int); \
        CREATE FUNCTION logged(i int) RETURNS boolean LANGUAGE plpgsql AS $$ BEGIN INSERT INTO log VALUES (i); RETURN true; END $$";
    let new_part = "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)";
    let attach = "ALTER TABLE pt ATTACH PARTITION whole FOR VALUES FROM (0) TO (3)";
    for (a, b, code) in [
        ("ALTER TABLE v ALTER g SET EXPRESSION AS (abs(i)); INSERT INTO v VALUES (-1)", "ALTER TABLE v ADD CHECK (g >= 0)", ""),
        ("ALTER TABLE v ALTER g SET EXPRESSION AS (coalesce(i, 0)); INSERT INTO v VALUES (NULL)", "ALTER TABLE v ALTER g SET NOT NULL", ""),
        ("CREATE TABLE rest1 PARTITION OF rest FOR VALUES FROM (0) TO (10); INSERT INTO pt VALUES (5)", new_part, "23514"),
        (
            "CREATE TABLE rest1 PARTITION OF rest FOR VALUES FROM (0) TO (10); INSERT INTO pt VALUES (5)",
            "ALTER TABLE pt ADD CHECK (k > 5)",
            "23514",
        ),
        // The rows are older than the snapshot, but were in no partition then.
        ("ALTER TABLE rest ATTACH PARTITION full_already FOR VALUES FROM (0) TO (10)", new_part, "23514"),
        ("CREATE TABLE half1 PARTITION OF half FOR VALUES FROM (0) TO (10); INSERT INTO whole VALUES (5)", attach, "23514"),
        // Without rows there is nothing that was not checked.
        ("CREATE TABLE rest1 PARTITION OF rest FOR VALUES FROM (0) TO (10)", new_part, ""),
        // The function's writes are kept in a copy of the transaction when the foreign key is checked.
        (
            "CREATE TABLE q2 PARTITION OF q FOR VALUES FROM (10) TO (20); INSERT INTO cq VALUES (15)",
            "ALTER TABLE cq ADD CHECK (logged(p)), ADD FOREIGN KEY (p) REFERENCES q (id)",
            "23503",
        ),
    ] {
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            let (db, mut one) = setup();
            let mut two = db.connect();
            one.batch_execute(setup_sql).expect("setup");
            two.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT 1")).expect("B's snapshot");
            one.batch_execute(&format!("BEGIN; {a}; COMMIT")).expect("A");
            let got = two.batch_execute(b).and_then(|()| two.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(got, ends(code), "{level}, A `{a}`, B `{b}`");
        }
    }
}

/// Another definition of a table the check reads, of one above it or of anything an expression can use is the
/// one that counts, so B finds no violation that only its snapshot's catalog has.
#[test]
fn ddl_of_an_older_snapshot_checks_by_the_newest_definitions() {
    let setup_sql = "CREATE TABLE s (x text COLLATE \"C\"); CREATE TYPE named AS (a text COLLATE \"C\"); CREATE TABLE sc (x named); \
        CREATE TABLE sub (k int) PARTITION BY RANGE (k); CREATE TABLE sub_rest PARTITION OF sub DEFAULT PARTITION BY RANGE (k); \
        CREATE TABLE sub_rest1 PARTITION OF sub_rest DEFAULT; \
        CREATE DOMAIN pos AS int CONSTRAINT pos_check CHECK (value > 0); CREATE TABLE lab (x text); \
        CREATE TABLE par (i int); CREATE TABLE mid () INHERITS (par); CREATE TABLE ch () INHERITS (mid); \
        CREATE FUNCTION f(i int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT i > 0'; \
        CREATE FUNCTION g(i numeric) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT i > 0'";
    let new_part = "CREATE TABLE pt1 PARTITION OF pt FOR VALUES FROM (0) TO (10)";
    let new_sub = "CREATE TABLE sub1 PARTITION OF sub FOR VALUES FROM (0) TO (10)";
    let attach = "ALTER TABLE pt ATTACH PARTITION att FOR VALUES FROM (0) TO (10)";
    let check = "ALTER TABLE t ADD CHECK (i > 0)";
    let to_p = "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES p (id)";
    let swap_t = "ALTER TABLE t RENAME TO t_old; INSERT INTO t_old VALUES (-1, 2), (-1, 2); CREATE TABLE t (i int, j int)";
    for (a, b, code) in [
        // The default partition is none any more.
        ("ALTER TABLE pt DETACH PARTITION pt_rest; INSERT INTO pt_rest VALUES (5)", new_part, ""),
        ("ALTER TABLE pt DETACH PARTITION pt_rest; INSERT INTO pt_rest VALUES (5)", attach, ""),
        ("ALTER TABLE sub DETACH PARTITION sub_rest; INSERT INTO sub_rest VALUES (5)", new_sub, ""),
        // The child is none any more, or is one of a table that has another name now.
        ("ALTER TABLE mid NO INHERIT par; INSERT INTO mid VALUES (-1)", "ALTER TABLE par ADD CHECK (i > 0)", ""),
        ("ALTER TABLE mid NO INHERIT par; INSERT INTO mid VALUES (NULL)", "ALTER TABLE par ALTER i SET NOT NULL", ""),
        ("ALTER TABLE mid NO INHERIT par; INSERT INTO mid VALUES (NULL)", "ALTER TABLE par ADD PRIMARY KEY (i)", ""),
        ("ALTER TABLE mid NO INHERIT par; INSERT INTO ch VALUES (-1)", "ALTER TABLE par ADD CHECK (i > 0)", ""),
        (
            "ALTER TABLE par RENAME TO par_old; INSERT INTO ch VALUES (-1); CREATE TABLE par (i int)",
            "ALTER TABLE par ADD CHECK (i > 0)",
            "",
        ),
        // Another collation, of a column or of an attribute of its type.
        ("ALTER TABLE s ALTER x TYPE text COLLATE \"en-x-icu\"; INSERT INTO s VALUES ('a')", "ALTER TABLE s ADD CHECK (x < 'B')", ""),
        (
            "ALTER TYPE named DROP ATTRIBUTE a, ADD ATTRIBUTE a text COLLATE \"en-x-icu\"; INSERT INTO sc VALUES (ROW('a'))",
            "ALTER TABLE sc ADD CHECK ((x).a < 'B')",
            "",
        ),
        // The name stands for another table or domain.
        (swap_t, check, ""),
        (swap_t, "CREATE UNIQUE INDEX ix ON t (i)", ""),
        (
            "ALTER TABLE p RENAME TO p_old; CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p VALUES (1), (3); INSERT INTO c VALUES (3)",
            to_p,
            "",
        ),
        ("ALTER TABLE pt RENAME TO pt_old; INSERT INTO pt_old VALUES (5); CREATE TABLE pt (k int) PARTITION BY RANGE (k)", new_part, ""),
        (
            "ALTER DOMAIN dom RENAME TO dom_old; INSERT INTO d VALUES (-1); CREATE DOMAIN dom AS int",
            "ALTER DOMAIN dom ADD CHECK (value > 0)",
            "",
        ),
        // Only the new expression uses the type or function.
        ("ALTER DOMAIN pos DROP CONSTRAINT pos_check; INSERT INTO t VALUES (-1, 2)", "ALTER TABLE t ADD CHECK (i::pos IS NOT NULL)", ""),
        ("ALTER DOMAIN pos DROP CONSTRAINT pos_check; INSERT INTO t VALUES (-1, 2)", "CREATE INDEX ix ON t ((i::pos))", ""),
        (
            "ALTER DOMAIN pos DROP CONSTRAINT pos_check; INSERT INTO d VALUES (-1)",
            "ALTER DOMAIN dom ADD CHECK (value::pos IS NOT NULL)",
            "",
        ),
        (
            "ALTER TYPE mood RENAME VALUE 'a' TO 'new'; INSERT INTO lab VALUES ('new')",
            "ALTER TABLE lab ADD CHECK (x::mood IS NOT NULL)",
            "",
        ),
        (
            "CREATE OR REPLACE FUNCTION f(i int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT i < 5'; INSERT INTO t VALUES (-1, 2)",
            "ALTER TABLE t ADD CHECK (f(i))",
            "",
        ),
        // A new function is the better match.
        (
            "CREATE FUNCTION g(i int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT i < 5'; INSERT INTO t VALUES (-1, 2)",
            "ALTER TABLE t ADD CHECK (g(i))",
            "",
        ),
        // Nor does B get through where PostgreSQL refuses it (`23514`, `23514`, `42P01`).
        (
            "CREATE OR REPLACE FUNCTION f(i int) RETURNS boolean IMMUTABLE LANGUAGE sql AS 'SELECT i < 5'; INSERT INTO t VALUES (7, 2)",
            "ALTER TABLE t ADD CHECK (f(i))",
            "23514",
        ),
        ("ALTER TABLE t RENAME COLUMN j TO k; INSERT INTO t VALUES (-1, 2)", check, "23514"),
        ("ALTER TABLE p RENAME TO p2; INSERT INTO c VALUES (3)", to_p, "42P01"),
    ] {
        for level in ["REPEATABLE READ", "SERIALIZABLE"] {
            let (db, mut one) = setup();
            let mut two = db.connect();
            one.batch_execute(&format!("{CHECKED}; {setup_sql}")).expect("setup");
            two.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT 1")).expect("B's snapshot");
            one.batch_execute(&format!("BEGIN; {a}; COMMIT")).unwrap_or_else(|e| panic!("A `{a}`: {e}"));
            let got = two.batch_execute(b).and_then(|()| two.batch_execute("COMMIT")).map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(got, ends(code), "{level}, A `{a}`, B `{b}`");
        }
    }
}

/// A generated name avoids one another open transaction is creating.
#[test]
fn generated_names_avoid_names_in_flight() {
    let (db, mut a) = setup();
    // Older PostgreSQL releases do not look at uncommitted names: B waits there and fails.
    if db.is_real_postgres() {
        return;
    }
    let b = db.connect();
    a.batch_execute("CREATE TABLE t (i int)").expect("setup");
    a.batch_execute("BEGIN; CREATE INDEX ON t (i); CREATE SEQUENCE s_id_seq").expect("A");
    let _b = at_once(b, "BEGIN; CREATE INDEX ON t (i); CREATE TABLE s (id serial); COMMIT");
    a.batch_execute("COMMIT").expect("A commits");
    assert_eq!(names(&mut a, "t_i_idx%"), ["t_i_idx", "t_i_idx1"]);
    assert_eq!(names(&mut a, "s_id_seq%"), ["s_id_seq", "s_id_seq1"]);
}

/// A row on its way to the default partition and a new partition that covers it: whichever comes
/// second waits. An INSERT that waits for `CREATE TABLE ... PARTITION OF` waits for the parent and is
/// routed to the new partition; one that waits for `ATTACH PARTITION` was routed before, and fails.
/// With and without DDL in the writer's transaction.
#[test]
fn a_new_partition_waits_for_rows_of_the_default_one() {
    let setup = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE pd PARTITION OF par DEFAULT; CREATE TABLE p1 (i int)";
    for ddl in
        ["CREATE TABLE p2 PARTITION OF par FOR VALUES FROM (0) TO (10)", "ALTER TABLE par ATTACH PARTITION p1 FOR VALUES FROM (0) TO (10)"]
    {
        for write in [
            "INSERT INTO par VALUES (5)",
            "CREATE TABLE za (i int); INSERT INTO par VALUES (5)",
            "CREATE TABLE za (i int); MERGE INTO par USING (SELECT 5 AS x) s ON i = x WHEN NOT MATCHED THEN INSERT VALUES (x)",
        ] {
            assert_eq!(outcome(setup, write, ddl), Err("23514".to_owned()), "A `{write}`, B `{ddl}`");
        }
        let routed = if ddl.starts_with("CREATE") { Ok(()) } else { Err("23514".to_owned()) };
        assert_eq!(outcome(setup, ddl, "INSERT INTO par VALUES (5)"), routed, "A `{ddl}`");
        assert_eq!(outcome(setup, ddl, "INSERT INTO par VALUES (50)"), Ok(()), "A `{ddl}`");
    }
}

/// A value of a domain and a constraint added to the domain: whichever comes second waits, and
/// fails.
#[test]
fn a_domain_constraint_waits_for_rows_of_the_domain() {
    let setup = "CREATE DOMAIN d AS int; CREATE TABLE t (x d)";
    for (ddl, value, code) in [("ALTER DOMAIN d ADD CHECK (VALUE > 0)", "-1", "23514"), ("ALTER DOMAIN d SET NOT NULL", "NULL", "23502")] {
        for warm in ["", "CREATE TABLE za (i int); "] {
            let write = format!("{warm}INSERT INTO t VALUES ({value})");
            assert_eq!(outcome(setup, &write, ddl), Err(code.to_owned()), "A `{write}`, B `{ddl}`");
        }
        let write = if value == "NULL" { "INSERT INTO t VALUES (NULL)" } else { "INSERT INTO t VALUES (-1)" };
        assert_eq!(outcome(setup, ddl, write), Err(code.to_owned()), "A `{ddl}`, B `{write}`");
    }
}

/// The statements of a function lock the tables they write to: a row it wrote and a constraint added
/// to the domain wait for each other.
#[test]
fn rows_of_a_function_do_not_break_a_new_domain_constraint() {
    let setup = "CREATE DOMAIN d AS int; CREATE DOMAIN d2 AS d; CREATE TABLE t (x d2); \
        CREATE FUNCTION w() RETURNS void LANGUAGE plpgsql AS 'BEGIN INSERT INTO t VALUES (-1); END'";
    let ddl = "ALTER DOMAIN d ADD CHECK (VALUE > 0)";
    assert_eq!(outcome(setup, "SELECT w()", ddl), Err("23514".to_owned()), "A writes");
    assert_eq!(outcome(setup, ddl, "SELECT w()"), Err("23514".to_owned()), "B writes");
}

/// B, with DDL of its own or without, writes a row that A's DDL then forbids, itself or through a
/// function. A waits for B and fails with 23514. `check` holds in the end.
fn forbidden_row(setup_sql: &str, b_write: &str, a_ddl: &'static str, check: &str) {
    let function = format!("CREATE FUNCTION w() RETURNS void LANGUAGE plpgsql AS $$ BEGIN {b_write}; END $$");
    for write in [b_write, "SELECT w()"] {
        for warm in ["", "CREATE TABLE zz_b (i int); "] {
            let (db, mut b) = setup();
            b.batch_execute(setup_sql).expect("setup");
            b.batch_execute(&function).expect("function");
            let a = db.connect();
            b.batch_execute(&format!("BEGIN; {warm}{write}")).expect("B writes");
            let w = spawn(a, a_ddl);
            assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{a_ddl}` waits for `{warm}{write}` ({b_write})");
            b.batch_execute("COMMIT").expect("B commits");
            assert_eq!(w.outcome().map(|_| ()), Err("23514".to_owned()), "`{a_ddl}` after `{warm}{write}` ({b_write})");
            holds(&mut b, check);
        }
    }
}

/// A new partition takes no rows the default partition got meanwhile, at any level.
#[test]
fn a_partition_added_for_a_row_in_the_default_partition() {
    let flat = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE pd PARTITION OF par DEFAULT; CREATE TABLE p1 (i int)";
    let nested = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE pd PARTITION OF par DEFAULT PARTITION BY RANGE (i); \
        CREATE TABLE leaf PARTITION OF pd DEFAULT; CREATE TABLE p1 (i int)";
    for (setup_sql, target) in [(flat, "par"), (flat, "pd"), (nested, "par"), (nested, "leaf")] {
        for ddl in [
            "CREATE TABLE p2 PARTITION OF par FOR VALUES FROM (0) TO (10)",
            "ALTER TABLE par ATTACH PARTITION p1 FOR VALUES FROM (0) TO (10)",
        ] {
            forbidden_row(
                setup_sql,
                &format!("INSERT INTO {target} VALUES (5)"),
                ddl,
                "SELECT ((SELECT count(*) FROM par) = (SELECT count(*) FROM par WHERE i = 5))::int",
            );
        }
    }
}

const DEFAULT_PARTITION: &str = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE pd PARTITION OF par DEFAULT; \
    CREATE TABLE other (i int)";
/// A row for the default partition, without and with DDL.
const DEFAULT_ROWS: [&str; 2] = ["INSERT INTO par VALUES (5)", "INSERT INTO par VALUES (5); CREATE INDEX ON other (i)"];

/// The elements of a CREATE SCHEMA lock what they name, as the same statements on their own do.
#[test]
fn a_schema_element_waits_for_rows_of_the_default_partition() {
    for a in DEFAULT_ROWS {
        let b = "CREATE SCHEMA s CREATE TABLE p1 PARTITION OF public.par FOR VALUES FROM (0) TO (10)";
        assert_eq!(outcome(DEFAULT_PARTITION, a, b), Err("23514".to_owned()), "A `{a}`");
        let b = "CREATE SCHEMA s CREATE TABLE p1 PARTITION OF public.par FOR VALUES FROM (10) TO (20)";
        assert_eq!(outcome(DEFAULT_PARTITION, a, b), Ok(()), "A `{a}`");
    }
}

/// `CREATE TABLE ... PARTITION OF` locks the parent before it waits for its name, so a row written
/// through the parent meanwhile goes to the new partition. For one written to the default partition,
/// the row or the new partition fails (PostgreSQL may find a deadlock); they never both commit.
#[test]
fn a_partition_that_waits_for_its_name_and_a_row_of_the_default_one() {
    for (table, warm) in [("par", ""), ("par", "CREATE INDEX ON other (i); "), ("pd", ""), ("pd", "CREATE INDEX ON other (i); ")] {
        let (db, mut c) = setup();
        c.batch_execute(DEFAULT_PARTITION).expect("setup");
        c.batch_execute("BEGIN; CREATE TABLE p1 (i int)").expect("C");
        let b = spawn(db.connect(), "CREATE TABLE p1 PARTITION OF par FOR VALUES FROM (0) TO (10)");
        assert!(b.outcome_within(Duration::from_millis(150)).is_none(), "B waits for the name");
        let sql: &'static str = format!("BEGIN; {warm}INSERT INTO {table} VALUES (5); COMMIT").leak();
        let a = spawn(db.connect(), sql);
        let early = a.outcome_within(Duration::from_millis(150));
        assert!(table == "pd" || early.is_none(), "`{sql}` waits for B");
        c.batch_execute("ROLLBACK").expect("C rolls back");
        let b = b.outcome().map(|_| ());
        let a = early.unwrap_or_else(|| a.outcome()).map(|_| ());
        if table == "par" {
            assert_eq!((&a, &b), (&Ok(()), &Ok(())), "`{sql}`");
        } else {
            assert!(a.is_ok() != b.is_ok(), "`{sql}` {a:?}, B {b:?}");
        }
        holds(&mut c, "SELECT ((SELECT count(*) FROM par) = (SELECT count(*) FROM par WHERE i = 5))::int");
    }
}

/// A row written to a partition of the table that is attached.
#[test]
fn a_table_attached_with_a_row_outside_of_its_bound() {
    forbidden_row(
        "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE sub (i int) PARTITION BY RANGE (i); \
         CREATE TABLE leaf PARTITION OF sub DEFAULT",
        "INSERT INTO leaf VALUES (50)",
        "ALTER TABLE par ATTACH PARTITION sub FOR VALUES FROM (0) TO (10)",
        "SELECT (count(*) = 0)::int FROM par WHERE i >= 10",
    );
}

/// Changes of a partitioned table or a domain that the rows written meanwhile cannot break.
#[test]
fn partition_and_domain_changes_that_allow_the_rows_commit() {
    let setup = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE p1 PARTITION OF par FOR VALUES FROM (0) TO (10); \
        CREATE DOMAIN d AS int CONSTRAINT pos CHECK (VALUE > 0); CREATE TABLE t (x d); CREATE TABLE u (i int)";
    for (a, b) in [
        ("CREATE TABLE p2 PARTITION OF par FOR VALUES FROM (10) TO (20)", "INSERT INTO p1 VALUES (5)"),
        ("ALTER DOMAIN d ADD CONSTRAINT small CHECK (VALUE < 100) NOT VALID", "INSERT INTO t VALUES (5)"),
        ("ALTER DOMAIN d DROP CONSTRAINT pos", "INSERT INTO t VALUES (5)"),
        ("ALTER DOMAIN d SET DEFAULT 7", "INSERT INTO t VALUES (5)"),
        ("ALTER DOMAIN d SET NOT NULL", "INSERT INTO u VALUES (1)"),
    ] {
        assert_eq!(outcome(setup, a, b), Ok(()), "A `{a}`, B `{b}`");
    }
}

/// A row written to a child, by a transaction with DDL of its own, and a constraint added through the
/// parent: the constraint waits for the row, and fails.
#[test]
fn a_constraint_added_through_a_parent_waits_for_rows_of_the_children() {
    let setup = "CREATE TABLE other (i int); \
        CREATE TABLE p (i int); CREATE TABLE c () INHERITS (p); CREATE TABLE gc () INHERITS (c); \
        CREATE TABLE q (i int, k int) PARTITION BY LIST (k); CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1) PARTITION BY LIST (k); \
        CREATE TABLE q2 PARTITION OF q1 DEFAULT; \
        CREATE TABLE r (k int PRIMARY KEY) PARTITION BY LIST (k); CREATE TABLE r1 PARTITION OF r DEFAULT; INSERT INTO r VALUES (1); \
        CREATE TABLE f (k int); INSERT INTO f VALUES (1)";
    for (write, ddl, code) in [
        ("INSERT INTO c VALUES (-1)", "ALTER TABLE p ADD CONSTRAINT pos CHECK (i > 0)", "23514"),
        ("INSERT INTO gc VALUES (-1)", "ALTER TABLE p ADD CONSTRAINT pos CHECK (i > 0)", "23514"),
        ("INSERT INTO c VALUES (NULL)", "ALTER TABLE p ALTER i SET NOT NULL", "23502"),
        ("INSERT INTO q2 VALUES (-1, 1)", "ALTER TABLE q ADD CONSTRAINT pos CHECK (i > 0)", "23514"),
        ("INSERT INTO q2 VALUES (NULL, 1)", "ALTER TABLE q ALTER i SET NOT NULL", "23502"),
        ("INSERT INTO q2 VALUES (1, 1), (1, 1)", "CREATE UNIQUE INDEX ON q (i, k)", "23505"),
        ("INSERT INTO q2 VALUES (1, 1), (1, 1)", "ALTER TABLE q ADD UNIQUE (i, k)", "23505"),
        ("DELETE FROM r1", "ALTER TABLE f ADD FOREIGN KEY (k) REFERENCES r", "23503"),
    ] {
        for own in ["", "; CREATE INDEX ON other (i)"] {
            let a = format!("{write}{own}");
            assert_eq!(outcome(setup, &a, ddl), Err(code.to_owned()), "A `{a}`, B `{ddl}`");
        }
    }
}

/// With and without DDL of its own in the writer's transaction.
const OWN_DDL: [&str; 2] = ["", "; CREATE INDEX ON other (i)"];

/// Foreign key actions write to the referencing table: DDL on it waits for them, and they for it.
#[test]
fn foreign_key_actions_and_ddl_on_the_referencing_table_wait() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE p (k int PRIMARY KEY); INSERT INTO p VALUES (1), (-1); \
        CREATE TABLE n (k int REFERENCES p ON DELETE SET NULL ON UPDATE CASCADE); INSERT INTO n VALUES (1); \
        CREATE TABLE d (k int DEFAULT -1 REFERENCES p ON DELETE SET DEFAULT ON UPDATE CASCADE); INSERT INTO d VALUES (1); \
        CREATE TABLE q (k int REFERENCES p ON DELETE SET NULL ON UPDATE CASCADE) PARTITION BY LIST (k); \
        CREATE TABLE q1 PARTITION OF q DEFAULT; INSERT INTO q VALUES (1)";
    for (write, ddl, code) in [
        ("DELETE FROM p WHERE k = 1", "ALTER TABLE n ALTER k SET NOT NULL", "23502"),
        ("DELETE FROM p WHERE k = 1", "ALTER TABLE q1 ALTER k SET NOT NULL", "23502"),
        ("DELETE FROM p WHERE k = 1", "ALTER TABLE d ADD CHECK (k > 0)", "23514"),
        ("UPDATE p SET k = -2 WHERE k = 1", "ALTER TABLE n ADD CHECK (k > 0)", "23514"),
    ] {
        for own in OWN_DDL {
            let a = format!("{write}{own}");
            assert_eq!(outcome(setup, &a, ddl), Err(code.to_owned()), "A `{a}`, B `{ddl}`");
        }
    }
    for (ddl, own) in [("ALTER TABLE n ALTER k SET NOT NULL", ""), ("ALTER TABLE n ALTER k SET NOT NULL", OWN_DDL[1])] {
        let a = format!("{ddl}{own}");
        assert_eq!(outcome(setup, &a, "DELETE FROM p WHERE k = 1"), Err("23502".to_owned()), "A `{a}`");
    }
    // A foreign key without an action leaves the table alone.
    let plain = "CREATE TABLE p (k int PRIMARY KEY); INSERT INTO p VALUES (1); CREATE TABLE c (k int REFERENCES p)";
    assert_eq!(outcome(plain, "DELETE FROM p", "CREATE INDEX ON c (k)"), Ok(()));
}

/// A partition gets its parent's foreign keys: attaching a table waits for rows its rows refer to.
#[test]
fn attaching_a_partition_waits_for_the_tables_its_foreign_keys_refer_to() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE r (k int PRIMARY KEY) PARTITION BY LIST (k); \
        CREATE TABLE r1 PARTITION OF r DEFAULT; INSERT INTO r VALUES (1); \
        CREATE TABLE q (k int REFERENCES r) PARTITION BY LIST (k); CREATE TABLE x (k int); INSERT INTO x VALUES (1)";
    for write in ["DELETE FROM r", "DELETE FROM r1"] {
        for own in OWN_DDL {
            let a = format!("{write}{own}");
            assert_eq!(outcome(setup, &a, "ALTER TABLE q ATTACH PARTITION x FOR VALUES IN (1)"), Err("23503".to_owned()), "A `{a}`");
        }
    }
}

/// `TRUNCATE ... CASCADE` waits for rows of the tables it does not name, and removes them.
#[test]
fn truncate_cascade_waits_for_rows_of_the_referencing_tables() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE p (k int PRIMARY KEY); INSERT INTO p VALUES (1); \
        CREATE TABLE c (k int PRIMARY KEY REFERENCES p); CREATE TABLE g (k int REFERENCES c)";
    for own in OWN_DDL {
        let a = format!("INSERT INTO c VALUES (1){own}");
        let (stmt, commit, _db, mut c) = race(setup, &a, "TRUNCATE p CASCADE", "CREATE TABLE zz_b (i int)");
        assert_eq!((stmt, commit), (Ok(()), Ok(())), "A `{a}`");
        holds(&mut c, "SELECT (NOT EXISTS (SELECT FROM p) AND NOT EXISTS (SELECT FROM c))::int");
    }
}

/// Values of a composite type, a table's or a view's row type.
const STORED_ROWS: &str = "CREATE TABLE other (i int); CREATE TYPE comp AS (a int, b int); CREATE TYPE outr AS (c comp, o int); \
    CREATE TABLE base (a int, b int); CREATE VIEW v AS SELECT 1 AS a, 2 AS b; \
    CREATE TABLE src (x comp, n outr, r base, w v, l comp[]); \
    INSERT INTO src VALUES (ROW(1, 2), ROW(ROW(1, 2), 3), ROW(1, 2), ROW(1, 2), ARRAY[ROW(1, 2)::comp]); \
    CREATE TABLE t (LIKE src); \
    CREATE FUNCTION w() RETURNS void LANGUAGE plpgsql AS 'BEGIN INSERT INTO t SELECT * FROM src; END'";

/// A row stored while its composite type gains or loses a field is kept, and reads by the new
/// definition, whichever commits first. (pgmem waits here, PostgreSQL need not.)
#[test]
fn a_changed_composite_type_keeps_the_rows_written_meanwhile() {
    let good = "SELECT (count(*) = 1 AND bool_and((x).b = 2 AND ((n).c).b = 2 AND (r).b = 2 AND (w).b = 2 AND (l[1]).b = 2))::int FROM t";
    for ddl in [
        "ALTER TYPE comp DROP ATTRIBUTE a",
        "ALTER TYPE comp ADD ATTRIBUTE z int",
        "ALTER TABLE base DROP COLUMN a",
        "ALTER TABLE base ADD COLUMN z int",
        "CREATE OR REPLACE VIEW v AS SELECT 1 AS a, 2 AS b, 3 AS z",
    ] {
        for write in ["INSERT INTO t SELECT * FROM src", "SELECT w()"] {
            for own in OWN_DDL {
                let a = format!("{write}{own}");
                let (stmt, commit, _db, mut c) = race(STORED_ROWS, &a, ddl, "CREATE TABLE zz_b (i int)");
                assert_eq!((stmt, commit), (Ok(()), Ok(())), "A `{a}`, B `{ddl}`");
                holds(&mut c, good);
            }
            for warm in ["", "CREATE TABLE zz_b (i int)"] {
                let (stmt, commit, _db, mut c) = race(STORED_ROWS, ddl, write, warm);
                assert_eq!((stmt, commit), (Ok(()), Ok(())), "A `{ddl}`, B `{write}`");
                holds(&mut c, good);
            }
        }
    }
}

/// `DROP ... CASCADE` that takes an attribute or a column along keeps the rows written meanwhile.
#[test]
fn a_type_changed_by_cascade_keeps_the_rows_written_meanwhile() {
    let setup = "CREATE TABLE other (i int); CREATE TYPE en AS ENUM ('e'); CREATE DOMAIN den AS en; \
        CREATE COLLATION co FROM \"C\"; CREATE DOMAIN dco AS text COLLATE co; \
        CREATE TYPE comp AS (a den, b int, c text COLLATE co, d dco); CREATE TABLE base (e en, b int, c text COLLATE co); \
        CREATE TABLE t (x comp, y comp[], r base); \
        CREATE FUNCTION w() RETURNS void LANGUAGE plpgsql AS \
        'BEGIN INSERT INTO t VALUES (ROW(''e'', 2, ''c'', ''d''), ARRAY[ROW(''e'', 2, ''c'', ''d'')::comp], ROW(''e'', 2, ''c'')); END'";
    let kept = "SELECT (count(*) = 1 AND bool_and((x).b = 2 AND (y[1]).b = 2 AND (r).b = 2))::int FROM t";
    for write in ["INSERT INTO t VALUES (ROW('e', 2, 'c', 'd'), ARRAY[ROW('e', 2, 'c', 'd')::comp], ROW('e', 2, 'c'))", "SELECT w()"] {
        for ddl in ["DROP TYPE en CASCADE", "DROP DOMAIN den CASCADE", "DROP COLLATION co CASCADE"] {
            for own in OWN_DDL {
                let a = format!("{write}{own}");
                let (stmt, commit, _db, mut c) = race(setup, &a, ddl, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{ddl}`");
                holds(&mut c, kept);
            }
        }
    }
}

/// `ALTER TYPE ... CASCADE` and `DROP TYPE ... CASCADE` lock the typed tables they change: they wait for
/// rows written meanwhile, and writers for them.
#[test]
fn a_type_and_the_rows_of_its_typed_tables_wait() {
    let setup = "CREATE TABLE other (i int); CREATE TYPE p AS (a int, b int); CREATE TABLE tt OF p";
    let write = "INSERT INTO tt (b) VALUES (2)";
    for (ddl, column, after_ddl) in [
        ("ALTER TYPE p DROP ATTRIBUTE a CASCADE", "b", Ok(())),
        ("ALTER TYPE p ADD ATTRIBUTE z int CASCADE", "b", Ok(())),
        ("ALTER TYPE p ALTER ATTRIBUTE b TYPE bigint CASCADE", "b", Ok(())),
        ("ALTER TYPE p RENAME ATTRIBUTE b TO c CASCADE", "c", Err("42703")),
        ("DROP TYPE p CASCADE", "", Err("42P01")),
    ] {
        for own in OWN_DDL {
            let a = format!("{write}{own}");
            let (stmt, commit, _db, mut c) = race(setup, &a, ddl, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{ddl}`");
            let good = match column {
                "" => "SELECT (to_regclass('tt') IS NULL)::int".to_owned(),
                column => format!("SELECT (count(*) = 1 AND bool_and({column} = 2))::int FROM tt"),
            };
            holds(&mut c, &good);
        }
        for warm in ["", "CREATE TABLE zz_b (i int)"] {
            let (stmt, commit, _db, _c) = race(setup, ddl, write, warm);
            assert_eq!(stmt.and(commit), after_ddl.map_err(str::to_owned), "A `{ddl}`, B `{write}`");
        }
    }
    // Of a table, it is ALTER TABLE ... RENAME COLUMN.
    let plain = "CREATE TABLE other (i int); CREATE TABLE tt (a int, b int)";
    let rename = "ALTER TYPE tt RENAME ATTRIBUTE b TO c";
    for own in OWN_DDL {
        assert_eq!(outcome(plain, &format!("{write}{own}"), rename), Ok(()));
    }
    assert_eq!(outcome(plain, rename, write), Err("42703".to_owned()));
}

/// `OF` locks the type until the table is committed: a typed table never has other columns than its type.
#[test]
fn a_new_typed_table_and_a_change_of_its_type_wait() {
    let setup = "CREATE TABLE other (i int); CREATE TYPE p AS (a int, b int); CREATE TABLE tt (a int, b int)";
    let columns = |class: &str| {
        format!(
            "(SELECT string_agg(attname || ' ' || atttypid, ',' ORDER BY attnum) FROM pg_attribute a JOIN pg_class c ON c.oid = a.attrelid \
             WHERE attnum > 0 AND NOT attisdropped AND {class})"
        )
    };
    let same = format!("SELECT ({} = {})::int", columns("c.relname = 'p'"), columns("c.reloftype <> 0"));
    let none = "SELECT (NOT EXISTS (SELECT FROM pg_class WHERE reloftype <> 0))::int";
    for (typed, after_ddl) in [("CREATE TABLE nt OF p", Ok(())), ("ALTER TABLE tt OF p", Err("42804"))] {
        let changes = ["ADD ATTRIBUTE z int", "DROP ATTRIBUTE a", "RENAME ATTRIBUTE b TO c", "ALTER ATTRIBUTE b TYPE text"];
        for (change, own) in changes.into_iter().zip(OWN_DDL.into_iter().cycle()) {
            let plain: &'static str = format!("ALTER TYPE p {change}").leak();
            let cascade: &'static str = format!("ALTER TYPE p {change} CASCADE").leak();
            let a = format!("{typed}{own}");
            for (ddl, expected) in [(plain, Err("2BP01")), (cascade, Ok(()))] {
                let (stmt, commit, _db, mut c) = race(setup, &a, ddl, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), expected.map_err(str::to_owned), "A `{a}`, B `{ddl}`");
                holds(&mut c, &same);
            }
            let a = format!("{plain}{own}");
            let (stmt, commit, _db, mut c) = race(setup, &a, typed, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), after_ddl.map_err(str::to_owned), "A `{a}`, B `{typed}`");
            holds(&mut c, if after_ddl.is_ok() { &same } else { none });
        }
        assert_eq!(outcome(setup, typed, "DROP TYPE p"), Err("2BP01".to_owned()), "A `{typed}`");
    }
}

/// A rule and DDL on the tables its condition and actions use wait for each other: a rule never names
/// a column or table that is gone.
#[test]
fn a_rule_and_ddl_on_the_tables_it_uses_wait() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE t (a int); CREATE TABLE log (msg int, x int); CREATE TABLE src (msg int, x int)";
    let writes = "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log (msg) VALUES (new.a)";
    let updates = "CREATE RULE r AS ON UPDATE TO t DO ALSO UPDATE log SET x = 1 WHERE msg = old.a";
    let reads = "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO other SELECT msg FROM src";
    let condition = "CREATE RULE r AS ON INSERT TO t WHERE new.a IN (SELECT msg FROM src) DO INSTEAD NOTHING";
    for (rule, table) in [(writes, "log"), (updates, "log"), (reads, "src"), (condition, "src")] {
        for (ddl, after_rule, before_rule) in [
            ("DROP COLUMN msg", Err("2BP01"), Err("42703")),
            ("RENAME COLUMN msg TO m", Ok(()), Err("42703")),
            ("ALTER COLUMN msg TYPE bigint", Err("0A000"), Ok(())),
        ] {
            let ddl: &'static str = format!("ALTER TABLE {table} {ddl}").leak();
            for (own, warm) in [(OWN_DDL[0], ""), (OWN_DDL[1], "CREATE TABLE zz_b (i int)")] {
                let mut orders = vec![(rule, ddl, after_rule), (ddl, rule, before_rule)];
                if own.is_empty() {
                    // A function's statement takes the same locks.
                    let called: &'static str = format!("DO $$ BEGIN EXECUTE '{rule}'; END $$").leak();
                    orders.extend([(called, ddl, after_rule), (ddl, called, before_rule)]);
                }
                for (a, b, expected) in orders {
                    let a = format!("{a}{own}");
                    let (stmt, commit, _db, mut c) = race(setup, &a, b, warm);
                    assert_eq!(stmt.and(commit), expected.map_err(str::to_owned), "A `{a}`, B `{b}`");
                    if ddl.contains("RENAME") && expected.is_ok() {
                        holds(&mut c, r"SELECT (definition ~ '\mm\M')::int FROM pg_rules WHERE rulename = 'r'");
                    }
                }
            }
        }
    }
}

/// What a rule's locks allow on the tables it uses commits, whichever comes first.
#[test]
fn a_rule_and_harmless_changes_of_the_tables_it_uses_commit() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE t (a int); CREATE TABLE log (msg int, x int); \
        ALTER TABLE log ADD CONSTRAINT nv CHECK (msg > 0) NOT VALID; CREATE TABLE src (msg int, x int); CREATE TABLE p (k int PRIMARY KEY)";
    let rule = "CREATE RULE r AS ON INSERT TO t DO ALSO INSERT INTO log (msg) SELECT msg FROM src";
    for ddl in [
        "INSERT INTO log VALUES (1, 1)",
        "CREATE INDEX ON src (msg)",
        "ALTER TABLE log ALTER msg SET STATISTICS 5",
        "ALTER TABLE log VALIDATE CONSTRAINT nv",
        "ALTER TABLE src ADD FOREIGN KEY (msg) REFERENCES p",
    ] {
        assert_eq!(outcome(setup, ddl, rule), Ok(()), "A `{ddl}`");
        assert_eq!(outcome(setup, rule, ddl), Ok(()), "B `{ddl}`");
    }
}

/// A table two functions of each kind write to and read, and a log of what they did.
const CALLED: &str = "CREATE TABLE other (i int); CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 0); \
    CREATE TABLE log (n bigint); \
    CREATE FUNCTION rows_v() RETURNS bigint LANGUAGE plpgsql AS 'BEGIN RETURN (SELECT count(*) FROM t); END'; \
    CREATE FUNCTION rows_s() RETURNS bigint STABLE LANGUAGE sql AS 'SELECT count(*) FROM t'; \
    CREATE FUNCTION put() RETURNS void LANGUAGE sql AS 'INSERT INTO t VALUES (2, 0)'; \
    CREATE FUNCTION bump() RETURNS int LANGUAGE plpgsql AS \
        'DECLARE r int; BEGIN INSERT INTO log VALUES (-1); UPDATE t SET v = v + 1 WHERE id = 1 RETURNING v INTO r; RETURN r; END'; \
    CREATE FUNCTION on_other() RETURNS trigger LANGUAGE plpgsql AS \
        'BEGIN INSERT INTO log SELECT count(*) FROM t; UPDATE t SET v = v + 1 WHERE id = 1; RETURN NEW; END'; \
    CREATE TRIGGER tr AFTER INSERT ON other FOR EACH ROW EXECUTE FUNCTION on_other()";

/// What a function reads or writes waits for a transaction that has the table locked, and then finds
/// what that one committed, also when the calling statement has written rows and cannot start over.
#[test]
fn a_function_waits_for_a_lock_and_reads_what_was_committed() {
    let lock = "LOCK TABLE t; INSERT INTO t VALUES (3, 0), (4, 0)";
    for (call, rows) in [
        ("INSERT INTO log SELECT rows_v()", 3),
        ("INSERT INTO log SELECT rows_s()", 3),
        ("DO 'BEGIN INSERT INTO log VALUES (0); DELETE FROM log; INSERT INTO log SELECT rows_v(); END'", 3),
        ("DO 'BEGIN PERFORM put(); INSERT INTO log SELECT rows_v(); END'", 4),
        ("INSERT INTO other VALUES (1)", 3),
    ] {
        for warm in ["", "CREATE TABLE zz_b (i int)"] {
            let (stmt, commit, _db, mut c) = race(CALLED, lock, call, warm);
            assert_eq!((stmt, commit), (Ok(()), Ok(())), "`{call}`");
            let got: Vec<i64> = c.query("SELECT n FROM log", &[]).expect("log").iter().map(|r| r.get(0)).collect();
            assert_eq!(got, [rows], "`{call}`");
        }
    }
}

/// A statement of a function that waited for a row goes on from the row's new version; what the
/// function and the calling statement did before it is neither lost nor done twice.
#[test]
fn a_function_updates_a_row_changed_meanwhile() {
    for (call, v, logged) in [
        ("SELECT bump()", 11, 1),
        ("INSERT INTO log SELECT bump()", 11, 2),
        ("DO 'BEGIN INSERT INTO log VALUES (0); PERFORM bump(); PERFORM bump(); END'", 12, 3),
        ("INSERT INTO other VALUES (1), (2)", 12, 2),
        ("WITH w AS (INSERT INTO log VALUES (7) RETURNING n) SELECT bump() FROM w", 11, 2),
    ] {
        for warm in ["", "CREATE TABLE zz_b (i int)"] {
            let (stmt, commit, _db, mut c) = race(CALLED, "UPDATE t SET v = 10 WHERE id = 1", call, warm);
            assert_eq!((stmt, commit), (Ok(()), Ok(())), "`{call}`");
            let row = c.query_one("SELECT (SELECT v FROM t WHERE id = 1), (SELECT count(*) FROM log)", &[]).expect("result");
            assert_eq!((row.get::<_, i32>(0), row.get::<_, i64>(1)), (v, logged), "`{call}`");
        }
    }
}

/// DDL waits for a function's reads and writes, and a function's DDL for others'.
#[test]
fn a_function_and_ddl_wait_for_each_other() {
    let ddl = "ALTER TABLE t ADD CONSTRAINT few CHECK (id < 2)";
    let called: &'static str = "DO 'BEGIN ALTER TABLE t ADD CONSTRAINT few CHECK (id < 2); END'";
    for own in OWN_DDL {
        for ddl in [ddl, called] {
            for write in ["SELECT put()", "INSERT INTO t VALUES (2, 0)"] {
                let write: &'static str = write;
                assert_eq!(outcome(CALLED, &format!("{write}{own}"), ddl), Err("23514".to_owned()), "A `{write}`, B `{ddl}`");
                assert_eq!(outcome(CALLED, &format!("{ddl}{own}"), write), Err("23514".to_owned()), "A `{ddl}`, B `{write}`");
            }
        }
    }
    for read in ["SELECT rows_v()", "SELECT rows_s()"] {
        let (db, mut a) = setup();
        a.batch_execute(CALLED).expect("setup");
        a.batch_execute(&format!("BEGIN; {read}")).expect("A reads");
        let w = spawn(db.connect(), "ALTER TABLE t DROP COLUMN v");
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "DROP COLUMN waits for `{read}`");
        a.batch_execute("COMMIT").expect("A commits");
        assert_eq!(w.outcome(), Ok(vec![]), "after `{read}`");
    }
}

/// An exception block gives up the locks its statements took, also one that only read.
#[test]
fn an_exception_block_releases_the_locks_of_its_statements() {
    let locks = "SELECT count(*) FROM pg_locks l JOIN pg_class c ON c.oid = l.relation WHERE c.relname = 't' AND l.pid = pg_backend_pid()";
    for body in ["PERFORM count(*) FROM t;", "INSERT INTO t VALUES (5, 0);", "PERFORM rows_s();"] {
        let (_db, mut a) = setup();
        a.batch_execute(CALLED).expect("setup");
        let function = |fail: &str| {
            format!(
                "CREATE OR REPLACE FUNCTION f() RETURNS void LANGUAGE plpgsql AS \
                 $$ BEGIN BEGIN {body} {fail} EXCEPTION WHEN division_by_zero THEN NULL; END; END $$"
            )
        };
        for (fail, held) in [("PERFORM 1 / 0;", false), ("", true)] {
            for call in ["SELECT f()", "DO 'BEGIN PERFORM f(); END'"] {
                a.batch_execute(&function(fail)).expect("function");
                a.batch_execute(&format!("BEGIN; {call}")).expect("call");
                let n: i64 = a.query_one(locks, &[]).expect("pg_locks").get(0);
                a.batch_execute("ROLLBACK").expect("rollback");
                assert_eq!(n > 0, held, "`{call}` of `{body} {fail}`");
            }
        }
    }
}

/// A row a function's INSERT sends to a partition waits for DDL on it, and is checked against what
/// that changed.
#[test]
fn a_function_routes_a_row_to_a_partition_changed_meanwhile() {
    let setup = "CREATE TABLE other (i int); CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE pd PARTITION OF par DEFAULT; \
        CREATE FUNCTION w() RETURNS void LANGUAGE plpgsql AS 'BEGIN INSERT INTO par VALUES (5); END'";
    for call in ["SELECT w()", "DO 'BEGIN PERFORM w(); END'"] {
        for own in OWN_DDL {
            let a = format!("ALTER TABLE pd ADD CHECK (i > 9){own}");
            assert_eq!(outcome(setup, &a, call), Err("23514".to_owned()), "A `{a}`, B `{call}`");
        }
    }
}

/// `lock_timeout` ends a wait inside a function; an exception block catches it and goes on.
#[test]
fn a_function_catches_a_lock_timeout() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(CALLED).expect("setup");
    a.batch_execute("BEGIN; LOCK TABLE t").expect("A");
    b.batch_execute("SET lock_timeout = '50ms'").expect("SET");
    for call in ["put()", "rows_v()", "rows_s()"] {
        expect_code(b.batch_execute(&format!("SELECT {call}")), "55P03");
        let caught = format!(
            "DO $$ BEGIN INSERT INTO log VALUES (1); BEGIN PERFORM {call}; EXCEPTION WHEN lock_not_available THEN \
             INSERT INTO log VALUES (2); END; END $$"
        );
        b.batch_execute(&caught).unwrap_or_else(|e| panic!("{call}: {e}"));
    }
    let sum: i64 = b.query_one("SELECT sum(n)::bigint FROM log", &[]).expect("log").get(0);
    assert_eq!(sum, 9);
}

/// A key, or a deleted row, that an undone attempt claimed, an exception block gave up and its handler
/// claimed again stays claimed after the calling statement: others wait for it.
#[test]
fn a_handler_keeps_what_it_claims_again_after_a_rerun() {
    // The first attempt changes row 1 and waits for row 2; the second fails at once.
    let key = "UPDATE t SET id = id + 100, v = 10 / v; EXCEPTION WHEN division_by_zero THEN INSERT INTO t VALUES (101, 5);";
    let row = "UPDATE t SET id = id + 100, v = 10 / v; EXCEPTION WHEN division_by_zero THEN DELETE FROM t WHERE id = 1;";
    for (body, other, expected) in
        [(key, "INSERT INTO t VALUES (101, 9)", Err("23505".to_owned())), (row, "INSERT INTO t VALUES (1, 9)", Ok(vec![]))]
    {
        for call in ["SELECT f()", "DO 'BEGIN PERFORM f(); END'"] {
            let (db, mut b) = setup();
            b.batch_execute("CREATE TABLE t (id int PRIMARY KEY, v int); INSERT INTO t VALUES (1, 1), (2, 1)").expect("setup");
            b.batch_execute(&format!("CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN BEGIN {body} END; END $$"))
                .expect("function");
            let mut a = db.connect();
            a.batch_execute("BEGIN").expect("A begins");
            b.batch_execute("BEGIN; UPDATE t SET v = 0 WHERE id = 2").expect("B");
            let w = spawn(a, call);
            assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{call}` waits for B");
            b.batch_execute("COMMIT").expect("B commits");
            assert!(w.outcome().is_ok(), "`{call}` of `{body}`");
            let mut a = w.join();
            let c = spawn(db.connect(), other);
            assert!(c.outcome_within(Duration::from_millis(150)).is_none(), "`{other}` waits for `{call}`");
            a.batch_execute("COMMIT").expect("A commits");
            assert_eq!(c.outcome(), expected, "`{other}` after `{call}`");
        }
    }
}

#[test]
fn extension_type_and_a_table_of_one_name_do_not_commit_twice() {
    // A creates the table public.citext (and its row type) and commits while B installs citext
    // in public.
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE public.citext (i int)",
        "CREATE EXTENSION citext SCHEMA public",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_type WHERE typname = 'citext' AND typnamespace = 'public'::regnamespace",
    );
}

#[test]
fn extension_function_and_a_user_function_of_one_signature_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE FUNCTION public.digest(text, text) RETURNS bytea LANGUAGE sql AS 'SELECT NULL::bytea'",
        "CREATE EXTENSION pgcrypto SCHEMA public",
        "23505",
        "SELECT (count(*) <= 1)::int FROM pg_proc WHERE proname = 'digest' AND pronargs = 2 AND proargtypes = '25 25'",
    );
}

/// What PostgreSQL lets a user name or define like an extension's own does not keep unrelated
/// transactions from committing.
#[test]
fn names_shared_with_an_extension_do_not_get_in_the_way_of_other_ddl() {
    let (stmt, commit, _db, mut c) = race(
        "CREATE EXTENSION citext; CREATE EXTENSION pgcrypto; CREATE TABLE _citext (i int);
         CREATE OR REPLACE FUNCTION gen_salt(text) RETURNS text LANGUAGE sql AS 'SELECT $1'",
        "CREATE TABLE a1 (i int)",
        "CREATE TABLE b1 (i int)",
        "CREATE TABLE zz_b (i int)",
    );
    assert_eq!((stmt, commit), (Ok(()), Ok(())));
    holds(&mut c, "SELECT (to_regclass('a1') IS NOT NULL AND to_regclass('b1') IS NOT NULL)::int");
}

/// PostgreSQL commits both transactions (nothing of B depends on A's table); pgmem refuses B's
/// COMMIT with 40001 because A's table calls an extension function by name, and B moved it. On either, A's table is there and B's change is there iff
/// B committed.
#[test]
fn set_schema_and_a_new_table_defaulting_to_an_extension_function_end_in_a_consistent_state() {
    let (stmt, commit, _db, mut c) = race(
        "CREATE SCHEMA s1; CREATE EXTENSION pgcrypto",
        "CREATE TABLE d (token bytea DEFAULT public.digest('x', 'sha256'))",
        "ALTER EXTENSION pgcrypto SET SCHEMA s1",
        "CREATE TABLE zz_b (i int)",
    );
    assert!(stmt.is_ok(), "{stmt:?}");
    assert!(commit.is_ok() || commit == Err("40001".to_owned()), "{commit:?}");
    holds(&mut c, "SELECT (to_regclass('d') IS NOT NULL)::int");
    let moved = commit.is_ok();
    // The default follows the function (PostgreSQL stores it by OID).
    let default = c.query_one("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'd'::regclass", &[]).expect("default");
    let default: String = default.get(0);
    assert_eq!(default, if moved { "s1.digest('x'::text, 'sha256'::text)" } else { "digest('x'::text, 'sha256'::text)" });
}

#[test]
fn a_default_follows_its_extension_function_through_set_schema() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA s1; CREATE EXTENSION pgcrypto; CREATE TABLE d (token bytea DEFAULT public.digest('x', 'sha256'))")
        .expect("setup");
    c.batch_execute("ALTER EXTENSION pgcrypto SET SCHEMA s1").expect("move");
    let default = c.query_one("SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'd'::regclass", &[]).expect("default");
    assert_eq!(default.get::<_, String>(0), "s1.digest('x'::text, 'sha256'::text)");
    // Not checked: running the default. PostgreSQL resolves it by OID; pgmem stores the call as
    // written (`public.digest`), so an INSERT using it fails with 42883 (listed in the changelog).
}

/// The function of a new table's default need not be built in: nothing B did changes it.
#[test]
fn an_extension_function_in_a_default_is_not_built_in_for_the_merge() {
    let (stmt, commit, _db, mut c) = race(
        "CREATE EXTENSION pgcrypto",
        "CREATE TABLE a1 (token bytea DEFAULT digest('x', 'sha256'))",
        "CREATE TABLE b1 (i int)",
        "CREATE TABLE zz_b (i int)",
    );
    assert!(stmt.is_ok(), "{stmt:?}");
    assert!(commit.is_ok() || commit == Err("40001".to_owned()), "{commit:?}");
    holds(&mut c, "SELECT (to_regclass('a1') IS NOT NULL)::int");
    holds(&mut c, &format!("SELECT ((to_regclass('b1') IS NOT NULL) = {})::int", commit.is_ok()));
}

const OBJECTS: &str = "CREATE SCHEMA sc; CREATE SCHEMA se; CREATE TABLE sc.tab (id int PRIMARY KEY, s serial); INSERT INTO sc.tab VALUES (1); \
    CREATE TYPE sc.kind AS ENUM ('q', 'r'); CREATE DOMAIN sc.pos AS int CHECK (value > 0); CREATE COLLATION sc.coll FROM \"C\"; \
    CREATE FUNCTION sc.twice(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 * 2'; \
    CREATE FUNCTION sc.reverse(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1'; \
    CREATE TYPE en AS ENUM ('a', 'b'); CREATE DOMAIN dom AS en; CREATE TABLE other (i int, j int); \
    CREATE FUNCTION func(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1'; \
    CREATE FUNCTION func(bigint) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 2'; \
    CREATE FUNCTION add(int, int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT $1 + $2'; \
    CREATE TYPE comp AS (x int); CREATE FUNCTION to_comp(int) RETURNS comp IMMUTABLE LANGUAGE sql AS 'SELECT ROW($1)::comp'; \
    CREATE CAST (int AS comp) WITH FUNCTION to_comp(int); \
    CREATE FUNCTION trig() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
    CREATE TYPE rng AS RANGE (subtype = int); CREATE VIEW vw AS SELECT 1 AS one; \
    CREATE TABLE parted (i int) PARTITION BY LIST (i); CREATE TABLE part PARTITION OF parted FOR VALUES IN (1)";

/// How B's statement ends when it runs while A's transaction is open, and whether it waited for A.
fn outcome_and_wait(level: &str, a_sql: &str, b_sql: &'static str) -> (Result<(), String>, bool) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(OBJECTS).expect("setup");
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; CREATE TABLE zz_b (i int)")).expect("B begins");
    a.batch_execute("BEGIN").expect("A begins");
    a.batch_execute(a_sql).expect("A");
    let w = spawn(b, b_sql);
    let early = w.outcome_within(Duration::from_millis(150));
    a.batch_execute("COMMIT").expect("A commits");
    let waited = early.is_none();
    let stmt = early.unwrap_or_else(|| w.outcome()).map(|_| ());
    let commit = w.join().batch_execute("COMMIT").map_err(|e| crate::support::sqlstate(&e));
    (stmt.and(commit), waited)
}

/// A new use of an object waits for the transaction that drops it, and fails; `DROP` waits for a new
/// use, and is refused.
#[test]
fn a_drop_and_a_new_use_wait_for_each_other() {
    for (drop, create, gone) in [
        ("DROP SCHEMA se", "CREATE TABLE se.n (i int)", "3F000"),
        ("DROP SCHEMA se", "CREATE VIEW se.n AS SELECT 1 AS one", "3F000"),
        ("DROP SCHEMA se", "CREATE SEQUENCE se.n", "3F000"),
        ("DROP SCHEMA se", "ALTER TABLE other SET SCHEMA se", "3F000"),
        ("DROP SCHEMA se", "CREATE FUNCTION se.n() RETURNS int LANGUAGE sql AS 'SELECT 1'", "42704"),
        ("DROP SCHEMA se", "CREATE TYPE se.n AS ENUM ('a')", "42704"),
        ("DROP DOMAIN dom", "CREATE TABLE n (d dom)", "42704"),
        ("DROP DOMAIN dom", "CREATE TABLE n (d dom[])", "42704"),
        ("DROP DOMAIN dom", "ALTER TABLE other ADD COLUMN d dom", "42704"),
        ("DROP DOMAIN dom", "CREATE TYPE n AS (d dom)", "42704"),
        ("DROP DOMAIN dom", "CREATE DOMAIN n AS dom", "42704"),
        ("DROP DOMAIN dom", "CREATE VIEW n AS SELECT 'a'::dom AS d", "42704"),
        ("DROP FUNCTION trig()", "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW EXECUTE FUNCTION trig()", "42704"),
        ("DROP FUNCTION func(int)", "CREATE TABLE n (i int DEFAULT func(1))", "42704"),
        ("DROP FUNCTION func(int)", "ALTER TABLE other ALTER i SET DEFAULT func(1)", "42704"),
        ("DROP FUNCTION func(int)", "CREATE POLICY n ON other USING (func(i) > 0)", "42704"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err(gone.into()), true), "A `{drop}`, B `{create}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (Err("2BP01".into()), true), "A `{create}`, B `{drop}`");
    }
    let (drop, create) = ("DROP DOMAIN dom", "CREATE TABLE n (d dom)");
    assert_eq!(outcome_and_wait("REPEATABLE READ", drop, create), (Err("42704".into()), true), "REPEATABLE READ");
}

/// Every definition that calls a function uses it.
#[test]
fn a_function_drop_and_a_new_use_wait_for_each_other() {
    const FUNC: &str = "DROP FUNCTION func(int)";
    for (drop, create) in [
        (FUNC, "CREATE VIEW n AS SELECT func(1)"),
        (FUNC, "CREATE VIEW n AS SELECT i FROM func(1) i"),
        (FUNC, "CREATE MATERIALIZED VIEW n AS SELECT func(1)"),
        (FUNC, "CREATE TABLE n (i int CHECK (func(i) > 0))"),
        (FUNC, "CREATE TABLE n (i int, j int GENERATED ALWAYS AS (func(i)) STORED)"),
        (FUNC, "CREATE TABLE n (i int) PARTITION BY LIST (func(i))"),
        (FUNC, "ALTER TABLE other ADD CHECK (func(i) > 0)"),
        (FUNC, "CREATE INDEX n ON other (func(i))"),
        (FUNC, "CREATE INDEX n ON other (i) WHERE func(i) > 0"),
        (FUNC, "CREATE STATISTICS n ON (func(i)) FROM other"),
        (FUNC, "CREATE DOMAIN n AS int CHECK (func(value) > 0)"),
        (FUNC, "CREATE DOMAIN n AS int DEFAULT func(1)"),
        (FUNC, "CREATE FUNCTION n(i int DEFAULT func(1)) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (FUNC, "CREATE FUNCTION n() RETURNS int LANGUAGE sql RETURN func(1)"),
        (FUNC, "CREATE AGGREGATE n(int) (SFUNC = add, STYPE = int, FINALFUNC = func)"),
        // PostgreSQL has a function of this name too.
        ("DROP FUNCTION sc.reverse(int)", "SET LOCAL search_path = public, sc; CREATE TABLE n (i int DEFAULT reverse(1))"),
        ("DROP FUNCTION sc.reverse(int)", "SET LOCAL search_path = public, sc; CREATE INDEX n ON other (reverse(i))"),
        // Constants that name the function.
        (FUNC, "CREATE TABLE n (p regprocedure DEFAULT 'func(int)'::regprocedure)"),
        (FUNC, "CREATE TABLE n (p regprocedure DEFAULT 'func(int)')"),
        (FUNC, "ALTER TABLE other ADD CHECK (i <> 'func(int)'::regprocedure::int)"),
        (FUNC, "CREATE INDEX n ON other (i) WHERE i <> 'func(int)'::regprocedure::int"),
        (FUNC, "CREATE POLICY n ON other USING (i <> 'func(int)'::regprocedure::int)"),
        (FUNC, "CREATE DOMAIN n AS regprocedure DEFAULT 'func(int)'"),
        (FUNC, "CREATE FUNCTION n(p regprocedure DEFAULT 'func(int)') RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (FUNC, "CREATE FUNCTION n() RETURNS regprocedure LANGUAGE sql RETURN 'func(int)'::regprocedure"),
        (
            FUNC,
            "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN (NEW.i <> 'func(int)'::regprocedure::int) EXECUTE FUNCTION trig()",
        ),
        // The default is of the overload that takes a bigint.
        ("DROP FUNCTION func(bigint)", "CREATE TABLE n (i int DEFAULT func(1::bigint))"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err("42704".into()), true), "A `{drop}`, B `{create}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (Err("2BP01".into()), true), "A `{create}`, B `{drop}`");
    }
    // Through a cast, which goes with its function.
    let drop = "DROP FUNCTION to_comp(int) CASCADE";
    for create in [
        "CREATE VIEW n AS SELECT 1::comp AS c",
        "CREATE POLICY n ON other USING ((i::comp).x > 0)",
        "CREATE RULE n AS ON INSERT TO other DO ALSO UPDATE sc.tab SET id = (NEW.i::comp).x",
        "CREATE RULE n AS ON INSERT TO other WHERE (NEW.i::comp).x > 0 DO ALSO DELETE FROM sc.tab",
        "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN ((NEW.i::comp).x > 0) EXECUTE FUNCTION trig()",
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err("42704".into()), true), "A `{drop}`, B `{create}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (Ok(()), true), "A `{create}`, B `{drop}`");
    }
}

/// So do a type, or the row type of a table or view, and every kind of definition that uses it.
#[test]
fn a_type_drop_and_a_new_use_wait_for_each_other() {
    const DOM: &str = "DROP DOMAIN dom";
    for (drop, create) in [
        (DOM, "CREATE FUNCTION n(dom) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (DOM, "CREATE FUNCTION n(dom[]) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (DOM, "CREATE FUNCTION n() RETURNS TABLE (d dom) LANGUAGE sql AS 'SELECT NULL::dom'"),
        (DOM, "CREATE FUNCTION n(t text DEFAULT 'a'::dom::text) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (DOM, "CREATE FUNCTION n() RETURNS text LANGUAGE sql RETURN 'a'::dom::text"),
        (DOM, "CREATE AGGREGATE n(dom) (SFUNC = array_append, STYPE = dom[])"),
        (DOM, "CREATE TABLE n (i int CHECK ('a'::dom IS NOT NULL))"),
        (DOM, "CREATE TABLE n (i int, b bool GENERATED ALWAYS AS ('a'::dom IS NULL) STORED)"),
        (DOM, "ALTER TABLE other ADD CHECK ('a'::dom IS NOT NULL)"),
        (DOM, "CREATE INDEX n ON other (i) WHERE 'a'::dom IS NOT NULL"),
        (DOM, "CREATE STATISTICS n ON (i::text::dom IS NULL), i FROM other"),
        (DOM, "CREATE POLICY n ON other USING ('a'::dom IS NOT NULL)"),
        (DOM, "CREATE DOMAIN n AS text CHECK (value::dom IS NOT NULL)"),
        (DOM, "CREATE DOMAIN n AS text DEFAULT 'a'::dom::text"),
        ("DROP TYPE rng", "CREATE FUNCTION n(rng) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("DROP TYPE rng", "CREATE FUNCTION n(rng_multirange) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        // Through a constructor.
        ("DROP TYPE rng", "CREATE VIEW n AS SELECT lower(rng(1, 2))"),
        ("DROP TYPE rng", "CREATE VIEW n AS SELECT isempty(rng_multirange())"),
        ("DROP TYPE rng", "CREATE TABLE n (i int DEFAULT lower(rng(1, 2)))"),
        ("DROP TYPE rng", "ALTER TABLE other ADD CHECK (NOT isempty(rng(i, j)))"),
        ("DROP TYPE rng", "CREATE INDEX n ON other (lower(rng(i, j)))"),
        ("DROP TYPE rng", "CREATE POLICY n ON other USING (NOT isempty(rng(i, j)))"),
        ("DROP TYPE rng", "CREATE RULE n AS ON INSERT TO other DO ALSO DELETE FROM sc.tab WHERE isempty(rng(id, 9))"),
        ("DROP TYPE rng", "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN (isempty(rng(NEW.i, 9))) EXECUTE FUNCTION trig()"),
        ("DROP TYPE rng", "CREATE DOMAIN n AS int CHECK (NOT isempty(rng(value, 9)))"),
        ("DROP TYPE rng", "CREATE FUNCTION n() RETURNS int LANGUAGE sql RETURN lower(rng(1, 2))"),
        ("DROP TABLE other", "CREATE FUNCTION n(other) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("DROP TABLE other", "CREATE FUNCTION n() RETURNS SETOF other LANGUAGE sql AS 'SELECT 1, 2'"),
        ("DROP TABLE parted", "CREATE FUNCTION n(part) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("DROP VIEW vw", "CREATE FUNCTION n(vw) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("DROP SCHEMA sc CASCADE", "CREATE FUNCTION n(sc.tab) RETURNS int LANGUAGE sql AS 'SELECT 1'"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err("42704".into()), true), "A `{drop}`, B `{create}`");
        let refused = if drop.ends_with("CASCADE") { Ok(()) } else { Err("2BP01".into()) };
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (refused, true), "A `{create}`, B `{drop}`");
    }
    // PostgreSQL 16 to 18 fail to open the relation (XX000).
    let (drop, create) = ("DROP TABLE other", "CREATE TABLE n (o other)");
    let (end, waited) = outcome_and_wait("READ COMMITTED", drop, create);
    assert!(waited && matches!(end.as_ref().map_err(String::as_str), Err("42704" | "XX000")), "{end:?}");
    assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (Err("2BP01".into()), true), "A `{create}`, B `{drop}`");
    // A change of the table that keeps the row type does not wait for its new users.
    let (alter, create) = ("CREATE FUNCTION n(other) RETURNS int LANGUAGE sql AS 'SELECT 1'", "ALTER TABLE other ALTER i SET DEFAULT 1");
    assert_eq!(outcome_and_wait("READ COMMITTED", alter, create), (Ok(()), false));
}

/// A `regtype` constant is a use of the type it names, or of the element type of an array type.
#[test]
fn a_type_drop_and_a_new_regtype_constant_wait_for_each_other() {
    const DOM: &str = "DROP DOMAIN dom";
    for (drop, create) in [
        (DOM, "CREATE TABLE n (t regtype DEFAULT 'dom'::regtype)"),
        (DOM, "CREATE TABLE n (t regtype DEFAULT 'dom')"),
        (DOM, "CREATE TABLE n (t regtype DEFAULT 'dom[]')"),
        (DOM, "ALTER TABLE other ADD CHECK (i <> 'dom'::regtype::oid::int)"),
        (DOM, "CREATE TABLE n (t regtype, b bool GENERATED ALWAYS AS (t = 'dom'::regtype) STORED)"),
        (DOM, "CREATE TABLE n (t regtype) PARTITION BY LIST ((t = 'dom'::regtype))"),
        (DOM, "CREATE INDEX n ON other (i) WHERE i <> 'dom'::regtype::oid::int"),
        (DOM, "CREATE POLICY n ON other USING (i <> 'dom'::regtype::oid::int)"),
        (DOM, "CREATE STATISTICS n ON (i = 'dom'::regtype::oid::int), i FROM other"),
        (DOM, "CREATE RULE n AS ON INSERT TO other DO ALSO DELETE FROM sc.tab WHERE id = 'dom'::regtype::oid::int"),
        (DOM, "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN (NEW.i <> 'dom'::regtype::oid::int) EXECUTE FUNCTION trig()"),
        (DOM, "CREATE DOMAIN n AS regtype DEFAULT 'dom'"),
        (DOM, "CREATE DOMAIN n AS regtype CHECK (value <> 'dom'::regtype)"),
        (DOM, "CREATE FUNCTION n(t regtype DEFAULT 'dom') RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        (DOM, "CREATE FUNCTION n() RETURNS regtype LANGUAGE sql RETURN 'dom'::regtype"),
        (DOM, "CREATE VIEW n AS SELECT 'dom'::regtype AS t"),
        (DOM, "CREATE VIEW n AS SELECT 'dom[]'::regtype AS t"),
        ("DROP TYPE rng", "CREATE TABLE n (t regtype DEFAULT 'rng_multirange')"),
        ("DROP TABLE other", "CREATE TABLE n (t regtype DEFAULT 'other')"),
        ("DROP TABLE other", "CREATE TABLE n (t regtype DEFAULT 'other[]')"),
        ("DROP VIEW vw", "CREATE FUNCTION n() RETURNS regtype LANGUAGE sql RETURN 'vw'::regtype"),
        ("DROP SCHEMA sc CASCADE", "CREATE TABLE n (t regtype DEFAULT 'sc.tab')"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err("42704".into()), true), "A `{drop}`, B `{create}`");
        let refused = if drop.ends_with("CASCADE") { Ok(()) } else { Err("2BP01".into()) };
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (refused, true), "A `{create}`, B `{drop}`");
    }
}

/// Runs each pair in both orders: whichever comes second waits, and is refused.
fn wait_for_each_other(drop: &'static str, creates: &[&'static str]) {
    for create in creates {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err("42704".into()), true), "A `{drop}`, B `{create}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", create, drop), (Err("2BP01".into()), true), "A `{create}`, B `{drop}`");
    }
}

/// A `regnamespace` constant is a use of the schema it names.
#[test]
fn a_schema_drop_and_a_new_regnamespace_constant_wait_for_each_other() {
    wait_for_each_other(
        "DROP SCHEMA se",
        &[
            "CREATE TABLE n (s regnamespace DEFAULT 'se'::regnamespace)",
            "CREATE TABLE n (s regnamespace DEFAULT 'se')",
            "ALTER TABLE other ALTER i SET DEFAULT 'se'::regnamespace::oid::int",
            "ALTER TABLE other ADD CHECK (i <> 'se'::regnamespace::oid::int)",
            "CREATE TABLE n (s regnamespace, b bool GENERATED ALWAYS AS (s = 'se'::regnamespace) STORED)",
            "CREATE TABLE n (s regnamespace) PARTITION BY LIST ((s = 'se'::regnamespace))",
            "CREATE INDEX n ON other (i) WHERE i <> 'se'::regnamespace::oid::int",
            "CREATE POLICY n ON other USING (i <> 'se'::regnamespace::oid::int)",
            "CREATE STATISTICS n ON (i = 'se'::regnamespace::oid::int), i FROM other",
            "CREATE RULE n AS ON INSERT TO other DO ALSO DELETE FROM sc.tab WHERE id = 'se'::regnamespace::oid::int",
            "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN (NEW.i <> 'se'::regnamespace::oid::int) EXECUTE FUNCTION trig()",
            "CREATE DOMAIN n AS regnamespace DEFAULT 'se'",
            "CREATE DOMAIN n AS regnamespace CHECK (value <> 'se'::regnamespace)",
            "CREATE FUNCTION n(s regnamespace DEFAULT 'se') RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "CREATE FUNCTION n() RETURNS regnamespace LANGUAGE sql RETURN 'se'::regnamespace",
            "CREATE VIEW n AS SELECT 'se'::regnamespace AS s",
            "CREATE MATERIALIZED VIEW n AS SELECT 'se'::regnamespace AS s",
        ],
    );
}

/// So is a `regcollation` constant of the collation, as every other use of it.
#[test]
fn a_collation_drop_and_a_new_use_wait_for_each_other() {
    wait_for_each_other(
        "DROP COLLATION sc.coll",
        &[
            "CREATE TABLE n (c regcollation DEFAULT 'sc.coll'::regcollation)",
            "CREATE TABLE n (c regcollation DEFAULT 'sc.coll')",
            "ALTER TABLE other ADD CHECK (i <> 'sc.coll'::regcollation::oid::int)",
            "CREATE DOMAIN n AS regcollation DEFAULT 'sc.coll'",
            "CREATE FUNCTION n() RETURNS regcollation LANGUAGE sql RETURN 'sc.coll'::regcollation",
            "CREATE VIEW n AS SELECT 'sc.coll'::regcollation AS c",
            "CREATE RULE n AS ON INSERT TO other DO ALSO DELETE FROM sc.tab WHERE id = 'sc.coll'::regcollation::oid::int",
            "CREATE TABLE n (t text COLLATE sc.coll)",
            "ALTER TABLE other ADD COLUMN t text COLLATE sc.coll",
            "CREATE TABLE n (t text CHECK (t COLLATE sc.coll > 'a'))",
            "CREATE INDEX n ON other ((i::text) COLLATE sc.coll)",
            "CREATE DOMAIN n AS text COLLATE sc.coll",
            "CREATE TYPE n AS (t text COLLATE sc.coll)",
            "CREATE TYPE n AS RANGE (subtype = text, collation = sc.coll)",
            "CREATE VIEW n AS SELECT 'a' COLLATE sc.coll AS t",
            "CREATE POLICY n ON other USING (i::text COLLATE sc.coll > 'a')",
        ],
    );
}

/// With CASCADE the drop takes along what was committed while it waited.
#[test]
fn a_cascading_drop_waits_for_new_constants() {
    let column = "SELECT coalesce(pg_get_expr(adbin, adrelid), '-') FROM pg_attribute LEFT JOIN pg_attrdef ON adrelid = attrelid \
                  WHERE attrelid = 'n'::regclass AND attnum = 1";
    for (create, drop) in [
        ("CREATE TABLE n (s regnamespace DEFAULT 'se')", "DROP SCHEMA se CASCADE"),
        ("CREATE TABLE n (s regcollation DEFAULT 'sc.coll')", "DROP COLLATION sc.coll CASCADE"),
        ("CREATE TABLE n (s regcollation DEFAULT 'sc.coll')", "DROP SCHEMA sc CASCADE"),
    ] {
        let (stmt, commit, _db, mut c) = race(OBJECTS, create, drop, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{create}`, B `{drop}`");
        assert_eq!(texts(&mut c, column), ["-"], "A `{create}`, B `{drop}`");
    }
}

/// They hold the OID of the schema or collation, whose name may be another's by then.
#[test]
fn a_new_regnamespace_or_regcollation_constant_follows_a_rename() {
    const DEFAULT: &str = "INSERT INTO n DEFAULT VALUES RETURNING x::text";
    const NAMESPACE: [(&str, &str); 2] = [("ALTER SCHEMA se RENAME TO sf", "sf"), ("ALTER SCHEMA se RENAME TO sf; CREATE SCHEMA se", "sf")];
    const COLLATION: [(&str, &str); 4] = [
        ("ALTER COLLATION sc.coll RENAME TO coll2", "sc.coll2"),
        ("ALTER COLLATION sc.coll SET SCHEMA se", "se.coll"),
        ("ALTER SCHEMA sc RENAME TO sd", "sd.coll"),
        ("ALTER COLLATION sc.coll RENAME TO coll2; CREATE COLLATION sc.coll FROM \"C\"", "sc.coll2"),
    ];
    for (create, check, alters) in [
        ("CREATE TABLE n (x regnamespace DEFAULT 'se'::regnamespace)", DEFAULT, &NAMESPACE[..]),
        ("CREATE TABLE n (x regnamespace DEFAULT 'se')", DEFAULT, &NAMESPACE),
        ("CREATE TABLE n (x regnamespace[] DEFAULT '{se}')", "INSERT INTO n DEFAULT VALUES RETURNING x[1]::text", &NAMESPACE),
        ("CREATE FUNCTION n() RETURNS regnamespace LANGUAGE sql RETURN 'se'::regnamespace", "SELECT n()::text", &NAMESPACE),
        ("CREATE VIEW n AS SELECT 'se'::regnamespace AS x", "SELECT x::text FROM n", &NAMESPACE),
        ("CREATE TABLE n (x regcollation DEFAULT 'sc.coll'::regcollation)", DEFAULT, &COLLATION),
        ("CREATE TABLE n (x regcollation DEFAULT 'sc.coll')", DEFAULT, &COLLATION),
        (
            "CREATE DOMAIN n AS regcollation DEFAULT 'sc.coll'; CREATE TABLE d (x n)",
            "INSERT INTO d DEFAULT VALUES RETURNING x::text",
            &COLLATION,
        ),
        ("CREATE VIEW n AS SELECT 'sc.coll'::regcollation AS x", "SELECT x::text FROM n", &COLLATION),
    ] {
        for (alter, name) in alters {
            for (a, b) in [(*alter, create), (create, *alter)] {
                let (stmt, commit, _db, mut c) = race(OBJECTS, a, b, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
                assert_eq!(texts(&mut c, check), [*name], "A `{a}`, B `{b}`");
            }
        }
    }
}

/// A drop that waits for a user of the relation does not hold the row type yet: that user can still make
/// something of the type, which the drop then finds. It was a deadlock (40P01).
#[test]
fn a_drop_waiting_for_a_user_of_the_relation_does_not_keep_it_from_the_row_type() {
    const MATVIEW: &str = "CREATE MATERIALIZED VIEW mv AS SELECT 1 AS one";
    const REFUSED: Result<(), &str> = Err("2BP01");
    for (first, drop, create, end) in [
        ("SELECT * FROM other", "DROP TABLE other", "CREATE TABLE n (x other)", REFUSED),
        ("SELECT * FROM other", "DROP TABLE other", "ALTER TABLE own ADD x other", REFUSED),
        ("SELECT * FROM other", "DROP TABLE other", "CREATE VIEW n AS SELECT NULL::other AS x", REFUSED),
        ("SELECT * FROM other", "DROP TABLE other", "CREATE FUNCTION n(other) RETURNS int LANGUAGE sql AS 'SELECT 1'", REFUSED),
        ("INSERT INTO other VALUES (1, 1)", "DROP TABLE other", "CREATE TABLE n (x other)", REFUSED),
        ("INSERT INTO other VALUES (1, 1)", "DROP TABLE other CASCADE", "CREATE TABLE n (x other)", Ok(())),
        ("SELECT * FROM vw", "DROP VIEW vw", "CREATE TABLE n (x vw)", REFUSED),
        ("SELECT * FROM vw", "DROP VIEW vw CASCADE", "CREATE TABLE n (x vw)", Ok(())),
        ("SELECT * FROM mv", "DROP MATERIALIZED VIEW mv", "CREATE TABLE n (x mv)", REFUSED),
        ("SELECT * FROM mv", "DROP MATERIALIZED VIEW mv CASCADE", "CREATE TABLE n (x mv)", Ok(())),
    ] {
        let (db, mut a) = setup();
        a.batch_execute(&format!("{OBJECTS}; {MATVIEW}; CREATE TABLE own (i int)")).expect("setup");
        a.batch_execute(&format!("BEGIN; {first}")).expect("A");
        let w = spawn(db.connect(), drop);
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{drop}` waits for `{first}`");
        a.batch_execute(create).unwrap_or_else(|e| panic!("A `{first}`, B `{drop}`, A `{create}`: {e}"));
        a.batch_execute("COMMIT").expect("A commits");
        assert_eq!(w.outcome().map(|_| ()), end.map_err(String::from), "A `{first}`, B `{drop}`, A `{create}`");
        w.join();
    }
}

/// `CASCADE` waits for those who use what goes with the functions over a type, and takes along functions
/// committed meanwhile.
#[test]
fn a_cascading_type_drop_waits_for_users_of_its_functions() {
    for (drop, function) in [
        ("DROP TYPE en CASCADE", "CREATE FUNCTION over_it(en) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'"),
        ("DROP TABLE other CASCADE", "CREATE FUNCTION over_it(other) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'"),
        ("DROP VIEW vw CASCADE", "CREATE FUNCTION over_it(vw) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'"),
    ] {
        for (user, uses) in [
            ("CREATE TABLE n (i int DEFAULT over_it(NULL))", "INSERT INTO n VALUES (1)"),
            ("CREATE TABLE n (i int CHECK (over_it(NULL) > 0))", "INSERT INTO n VALUES (1)"),
            ("CREATE VIEW n AS SELECT over_it(NULL)", "SELECT 1 FROM n"),
        ] {
            let (db, mut a) = setup();
            a.batch_execute(OBJECTS).expect("setup");
            a.batch_execute(&format!("{function}; {user}; BEGIN; {uses}")).expect("A");
            let w = spawn(db.connect(), drop);
            assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{drop}` waits for `{uses}`, `{user}`");
            a.batch_execute("COMMIT").expect("A commits");
            assert!(w.outcome().is_ok(), "`{drop}`, `{user}`");
            w.join();
            holds(&mut a, "SELECT (count(*) = 0)::int FROM pg_proc WHERE proname = 'over_it'");
        }
        let (stmt, commit, _db, mut c) = race(OBJECTS, function, drop, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{function}`, B `{drop}`");
        holds(&mut c, "SELECT (count(*) = 0)::int FROM pg_proc WHERE proname = 'over_it'");
    }
}

/// So do a move into a schema and its drop, and a use of a type whose name another one has by then.
#[test]
fn a_drop_and_a_move_or_a_reused_name() {
    for (drop, other) in [
        ("DROP TYPE old; ALTER TYPE en RENAME TO old", "CREATE TABLE n (x old)"),
        ("DROP TYPE old; ALTER TYPE en RENAME TO old", "CREATE VIEW n AS SELECT 1 AS one WHERE 'o'::old IS NOT NULL"),
        ("DROP SCHEMA sc", "ALTER DOMAIN dom SET SCHEMA sc"),
        ("DROP SCHEMA sc", "ALTER COLLATION co SET SCHEMA sc"),
    ] {
        assert_eq!(outcome(TYPES, drop, other), Err("42704".into()), "A `{drop}`, B `{other}`");
        assert_eq!(outcome(TYPES, other, drop), Err("2BP01".into()), "A `{other}`, B `{drop}`");
    }
}

/// `CASCADE` takes along what was committed while it waited.
#[test]
fn a_cascading_drop_waits_for_new_uses() {
    let columns = "SELECT count(*)::text FROM pg_attribute WHERE attrelid = to_regclass('n') AND attnum > 0 AND NOT attisdropped";
    for (create, drop) in [
        ("CREATE TABLE n (i int, d dom)", "DROP TYPE en CASCADE"),
        ("CREATE TABLE n (i int, k sc.kind)", "DROP SCHEMA sc CASCADE"),
        ("CREATE TABLE n (i int); CREATE TABLE sc.n (i int)", "DROP SCHEMA sc CASCADE"),
        ("CREATE TABLE n (i int, j int GENERATED ALWAYS AS (func(i)) STORED)", "DROP FUNCTION func(int) CASCADE"),
        ("CREATE TABLE n (i int DEFAULT func(1), CHECK (sc.twice(i) > 0))", "DROP SCHEMA sc CASCADE"),
    ] {
        let (stmt, commit, _db, mut c) = race(OBJECTS, create, drop, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{create}`, B `{drop}`");
        assert_eq!(texts(&mut c, columns), ["1"], "A `{create}`, B `{drop}`");
    }
    for (drop, create, code) in [
        ("DROP TYPE en CASCADE", "CREATE TABLE n (d dom)", "42704"),
        ("DROP SCHEMA sc CASCADE", "CREATE TABLE n (k sc.kind)", "42704"),
        ("DROP SCHEMA sc CASCADE", "INSERT INTO sc.tab VALUES (2)", "42P01"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", drop, create), (Err(code.into()), true), "A `{drop}`, B `{create}`");
    }
}

/// `DROP FUNCTION ... CASCADE` locks what it changes, so it waits for those who use that.
#[test]
fn a_cascading_function_drop_waits_for_users_of_what_goes() {
    for (user, uses) in [
        ("CREATE TABLE n (i int DEFAULT func(1))", "INSERT INTO n VALUES (1)"),
        ("CREATE TABLE n (i int CHECK (func(i) > 0))", "INSERT INTO n VALUES (1)"),
        ("CREATE TABLE n (i int); CREATE INDEX ON n (func(i))", "INSERT INTO n VALUES (1)"),
        ("CREATE VIEW n AS SELECT func(1)", "SELECT 1 FROM n"),
        ("CREATE VIEW n AS SELECT nn() FROM (SELECT 1) x", "SELECT 1 FROM n"),
        ("CREATE TABLE n (i int); CREATE POLICY pol ON n USING (func(i) > 0)", "INSERT INTO n VALUES (1)"),
        ("CREATE TABLE n (i int); CREATE RULE r AS ON DELETE TO n DO ALSO SELECT func(1)", "INSERT INTO n VALUES (1)"),
        (
            "CREATE TABLE n (i int); CREATE TRIGGER t BEFORE UPDATE ON n FOR EACH ROW WHEN (func(NEW.i) > 0) EXECUTE FUNCTION trig()",
            "INSERT INTO n VALUES (1)",
        ),
    ] {
        let (db, mut a) = setup();
        a.batch_execute(OBJECTS).expect("setup");
        a.batch_execute("CREATE FUNCTION nn() RETURNS int LANGUAGE sql RETURN func(1)").expect("setup");
        a.batch_execute(user).expect("user");
        a.batch_execute(&format!("BEGIN; {uses}")).expect("A");
        let w = spawn(db.connect(), "DROP FUNCTION func(int) CASCADE");
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "waits for `{uses}`, `{user}`");
        a.batch_execute("COMMIT").expect("A commits");
        assert!(w.outcome().is_ok(), "`{user}`");
        drop(w.join());
    }
}

/// Users of one object do not wait for each other, nor for a drop that is rolled back.
#[test]
fn uses_of_one_object_do_not_wait() {
    for (a, b) in [
        ("CREATE TABLE sc.n1 (k sc.kind, d dom)", "CREATE TABLE sc.n2 (k sc.kind, d dom)"),
        ("CREATE TABLE sc.n1 (i int DEFAULT func(1))", "CREATE FUNCTION sc.n2() RETURNS int LANGUAGE sql AS 'SELECT 1'"),
        ("DROP SCHEMA se", "CREATE TABLE sc.n (k sc.kind)"),
        ("DROP FUNCTION trig()", "CREATE TABLE n (i int DEFAULT func(1))"),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", a, b), (Ok(()), false), "A `{a}`, B `{b}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", b, a), (Ok(()), false), "A `{b}`, B `{a}`");
    }
    let (db, mut a) = setup();
    a.batch_execute(OBJECTS).expect("setup");
    a.batch_execute("BEGIN; DROP DOMAIN dom").expect("A");
    let w = spawn(db.connect(), "CREATE TABLE n (d dom)");
    assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "B waits");
    a.batch_execute("ROLLBACK").expect("A rolls back");
    w.outcome().expect("B goes on");
    drop(w.join());
}

/// PostgreSQL's objects hold the OID of what they use: they follow a schema renamed meanwhile, whichever
/// commits first.
#[test]
fn objects_follow_a_schema_renamed_meanwhile() {
    const RENAME: &str = "ALTER SCHEMA sc RENAME TO sd";
    let schema_of = |catalog: &str, prefix: &str| {
        format!("SELECT n.nspname::text FROM {catalog} c JOIN pg_namespace n ON n.oid = c.{prefix}namespace WHERE c.{prefix}name = 'n'")
    };
    for (create, check, expected) in [
        ("CREATE VIEW n AS SELECT id, sc.twice(id) AS f, 'q'::sc.kind AS k FROM sc.tab", "SELECT concat(id, f, k) FROM n".into(), "12q"),
        ("CREATE VIEW n AS SELECT id FROM sc.tab", "SELECT pg_get_viewdef('n')".into(), " SELECT id\n   FROM sd.tab;"),
        (
            "CREATE MATERIALIZED VIEW n AS SELECT sc.twice(id) AS f FROM sc.tab",
            "REFRESH MATERIALIZED VIEW n; SELECT f::text FROM n".into(),
            "2",
        ),
        (
            "CREATE TABLE n (k sc.kind DEFAULT 'q'::sc.kind, p sc.pos, c text COLLATE sc.coll); INSERT INTO n VALUES (DEFAULT, 3, 'x')",
            "SELECT concat(k, p, c) FROM n".into(),
            "q3x",
        ),
        (
            "CREATE TABLE n (id int REFERENCES sc.tab)",
            "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'n'::regclass AND contype = 'f'".into(),
            "FOREIGN KEY (id) REFERENCES sd.tab(id)",
        ),
        (
            "CREATE POLICY n ON other USING (i IN (SELECT id FROM sc.tab) AND sc.twice(i) > 0)",
            "SELECT pg_get_expr(polqual, polrelid) FROM pg_policy".into(),
            "((i IN ( SELECT tab.id\n   FROM sd.tab)) AND (sd.twice(i) > 0))",
        ),
        (
            "CREATE RULE n AS ON INSERT TO other DO ALSO INSERT INTO sc.tab VALUES (new.i)",
            "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'n'".into(),
            "CREATE RULE n AS\n    ON INSERT TO public.other DO  INSERT INTO sd.tab (id)\n  VALUES (new.i);",
        ),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql RETURN sc.twice(4)", "SELECT n()::text".into(), "8"),
        ("CREATE FUNCTION sc.n() RETURNS int LANGUAGE sql AS 'SELECT 1'", schema_of("pg_proc", "pro"), "sd"),
        ("CREATE TYPE sc.n AS ENUM ('a')", schema_of("pg_type", "typ"), "sd"),
        ("CREATE INDEX n ON sc.tab (sc.twice(id)); INSERT INTO sc.tab VALUES (9)", "SELECT count(*)::text FROM sd.tab".into(), "2"),
        ("ALTER TABLE sc.tab ADD COLUMN n sc.kind DEFAULT 'r'", "SELECT n::text FROM sd.tab".into(), "r"),
        ("ALTER TYPE sc.kind RENAME TO n", schema_of("pg_type", "typ"), "sd"),
        ("DROP TYPE sc.kind", "SELECT count(*)::text FROM pg_type WHERE typname = 'kind'".into(), "0"),
        ("DROP TABLE sc.tab", "SELECT count(*)::text FROM pg_class WHERE relname = 'tab'".into(), "0"),
    ] {
        let check: String = check;
        for (a, b) in [(RENAME, create), (create, RENAME)] {
            let (stmt, commit, _db, mut c) = race(OBJECTS, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            let (first, last) = check.rsplit_once("; ").unwrap_or(("", &check));
            c.batch_execute(first).unwrap_or_else(|e| panic!("A `{a}`, B `{b}`, {first}: {e}"));
            assert_eq!(texts(&mut c, last), [expected], "A `{a}`, B `{b}`");
        }
    }
}

/// The name may be another schema's by then, and a new relation in the schema looks for it again.
#[test]
fn a_renamed_schema_and_its_name() {
    let view = "SELECT pg_get_viewdef('n')";
    for (a, b, check, expected) in [
        ("ALTER SCHEMA sc RENAME TO sd; CREATE SCHEMA sc", "CREATE VIEW n AS SELECT id FROM sc.tab", view, " SELECT id\n   FROM sd.tab;"),
        (
            "ALTER SCHEMA sc RENAME TO old; ALTER SCHEMA se RENAME TO sc",
            "CREATE VIEW n AS SELECT id FROM sc.tab",
            view,
            " SELECT id\n   FROM old.tab;",
        ),
        (
            "ALTER SCHEMA sc RENAME TO tmp; ALTER SCHEMA se RENAME TO sc; ALTER SCHEMA tmp RENAME TO se",
            "CREATE VIEW n AS SELECT id FROM sc.tab",
            view,
            " SELECT id\n   FROM se.tab;",
        ),
        ("CREATE TABLE sc.n (i serial)", "ALTER SCHEMA sc RENAME TO sd", "INSERT INTO sd.n DEFAULT VALUES RETURNING i::text", "1"),
    ] {
        let (stmt, commit, _db, mut c) = race(OBJECTS, a, b, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
        assert_eq!(texts(&mut c, check), [expected], "A `{a}`, B `{b}`");
    }
    for create in ["CREATE TABLE sc.n (i int)", "CREATE TYPE sc.n AS (i int)", "ALTER TABLE other SET SCHEMA sc"] {
        let got = outcome_and_wait("READ COMMITTED", "ALTER SCHEMA sc RENAME TO sd", create);
        assert_eq!(got, (Err("3F000".into()), true), "{create}");
    }
}

/// So they follow a function that is renamed or moved meanwhile. The two wait for each other.
#[test]
fn objects_follow_a_function_renamed_meanwhile() {
    follows_function("READ COMMITTED", "ALTER FUNCTION func(int) RENAME TO g", "g");
}

#[test]
fn objects_follow_a_function_moved_meanwhile() {
    follows_function("READ COMMITTED", "ALTER FUNCTION func(int) SET SCHEMA se", "se.func");
}

#[test]
fn repeatable_read_objects_follow_a_function_renamed_meanwhile() {
    follows_function("REPEATABLE READ", "ALTER FUNCTION func(int) RENAME TO g", "g");
}

/// `alter` makes `func(int)` print as `name` (`FUNC` below).
fn follows_function(level: &str, alter: &'static str, name: &str) {
    let constraint = "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname LIKE 'n%' AND contype = 'c'";
    let default = "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'n'::regclass";
    for (create, check, expected) in [
        ("CREATE VIEW n AS SELECT func(1), func(1::bigint) AS b", "SELECT concat(func, b) FROM n", "12"),
        ("CREATE VIEW n AS SELECT func(1)", "SELECT pg_get_viewdef('n')", " SELECT FUNC(1) AS func;"),
        ("CREATE VIEW n AS SELECT func FROM func(1)", "SELECT pg_get_viewdef('n')", " SELECT func\n   FROM FUNC(1) func(func);"),
        ("CREATE MATERIALIZED VIEW n AS SELECT func(1)", "REFRESH MATERIALIZED VIEW n; SELECT func::text FROM n", "1"),
        ("CREATE TABLE n (i int DEFAULT func(1))", default, "FUNC(1)"),
        ("CREATE TABLE n (i int CHECK (func(i) > 0))", constraint, "CHECK ((FUNC(i) > 0))"),
        ("CREATE TABLE n (i int, j int GENERATED ALWAYS AS (func(i)) STORED)", default, "FUNC(i)"),
        ("ALTER TABLE other ADD CONSTRAINT n CHECK (func(i) > 0)", constraint, "CHECK ((FUNC(i) > 0))"),
        ("CREATE TABLE n (i int) PARTITION BY LIST (func(i))", "SELECT pg_get_partkeydef('n'::regclass)", "LIST (FUNC(i))"),
        (
            "CREATE INDEX n ON other (func(i))",
            "SELECT pg_get_indexdef('n'::regclass)",
            "CREATE INDEX n ON public.other USING btree (FUNC(i))",
        ),
        ("CREATE DOMAIN n AS int CHECK (func(value) > 0)", constraint, "CHECK ((FUNC(VALUE) > 0))"),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql RETURN func(1)", "SELECT pg_get_function_sqlbody('n'::regproc)", "RETURN FUNC(1)"),
        (
            "CREATE FUNCTION n(i int DEFAULT func(1)) RETURNS int LANGUAGE sql AS 'SELECT 1'",
            "SELECT pg_get_function_arguments('n'::regproc)",
            "i integer DEFAULT FUNC(1)",
        ),
        ("CREATE POLICY n ON other USING (func(i) > 0)", "SELECT pg_get_expr(polqual, polrelid) FROM pg_policy", "(FUNC(i) > 0)"),
        (
            "CREATE RULE n AS ON UPDATE TO other DO ALSO SELECT func(1)",
            "SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'n'",
            "CREATE RULE n AS\n    ON UPDATE TO public.other DO  SELECT FUNC(1) AS func;",
        ),
        ("CREATE TABLE n (p regprocedure DEFAULT 'func(int)')", default, "'FUNC(integer)'::regprocedure"),
        (
            "CREATE DOMAIN n AS regprocedure CHECK (value <> 'func(int)'::regprocedure)",
            constraint,
            "CHECK (((VALUE)::oid <> ('FUNC(integer)'::regprocedure)::oid))",
        ),
        ("CREATE AGGREGATE n(int) (SFUNC = add, STYPE = int, FINALFUNC = func)", "SELECT n(i)::text FROM generate_series(3, 3) i", ""),
    ] {
        let expected = expected.replace("FUNC", name);
        for (a, b) in [(alter, create), (create, alter)] {
            let what = format!("{level}, A `{a}`, B `{b}`");
            let (_db, mut c, waited) = both_commit(level, a, b);
            assert!(waited, "{what}: B waits");
            let (first, last) = check.rsplit_once("; ").unwrap_or(("", check));
            c.batch_execute(first).unwrap_or_else(|e| panic!("{what}, {first}: {e}"));
            let rows = c.query(last, &[]).unwrap_or_else(|e| panic!("{what}, {last}: {e}"));
            let shown: Vec<String> = rows.iter().map(|r| r.get::<_, Option<String>>(0).unwrap_or_default()).collect();
            assert_eq!(shown, [expected.as_str()], "{what}");
        }
    }
}

/// Runs both statements, B's while A's transaction is open, and commits both. Returns whether B waited.
fn both_commit(level: &str, a_sql: &str, b_sql: &'static str) -> (TestDb, Client, bool) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(OBJECTS).expect("setup");
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; CREATE TABLE zz_b (i int)")).expect("B begins");
    a.batch_execute("BEGIN").expect("A begins");
    a.batch_execute(a_sql).expect("A");
    let w = spawn(b, b_sql);
    let early = w.outcome_within(Duration::from_millis(150));
    a.batch_execute("COMMIT").expect("A commits");
    let waited = early.is_none();
    let stmt = early.unwrap_or_else(|| w.outcome());
    assert!(stmt.is_ok(), "A `{a_sql}`, B `{b_sql}`: {stmt:?}");
    w.join().batch_execute("COMMIT").unwrap_or_else(|e| panic!("{level}, A `{a_sql}`, B `{b_sql}`: {e}"));
    (db, a, waited)
}

/// A stored `nextval` holds the OID of its sequence, so it follows one that is renamed or moved meanwhile, also
/// when another sequence has its name by then. The two do not wait for each other.
#[test]
fn objects_follow_a_sequence_renamed_meanwhile() {
    follows_sequence("READ COMMITTED");
}

#[test]
fn repeatable_read_objects_follow_a_sequence_renamed_meanwhile() {
    follows_sequence("REPEATABLE READ");
}

fn follows_sequence(level: &str) {
    const SEQUENCES: &str = "CREATE SCHEMA sq; CREATE SCHEMA to_sc; CREATE SEQUENCE sq.s START 7; CREATE TABLE other (i int); \
        CREATE FUNCTION trig() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'";
    let constraint = "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname LIKE 'n%' AND contype = 'c'";
    let default = "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'n'::regclass";
    let alters = [
        ("ALTER SEQUENCE sq.s RENAME TO z", "sq.z"),
        ("ALTER SEQUENCE sq.s RENAME TO z; CREATE SEQUENCE sq.s START 100", "sq.z"),
        ("ALTER SEQUENCE sq.s SET SCHEMA to_sc", "to_sc.s"),
        // At the stricter levels, a schema renamed meanwhile is 40001.
        ("ALTER SCHEMA sq RENAME TO sz", "sz.s"),
    ];
    let alters = if level == "READ COMMITTED" { &alters[..] } else { &alters[..3] };
    for (create, check, expected) in [
        ("CREATE TABLE n (i bigint DEFAULT nextval('sq.s'))", default, "nextval('SEQ'::regclass)"),
        ("CREATE TABLE n (i bigint DEFAULT nextval('sq.s'))", "INSERT INTO n DEFAULT VALUES RETURNING i::text", "7"),
        ("ALTER TABLE other ADD n bigint DEFAULT 1 + nextval('sq.s'); INSERT INTO other VALUES (1)", "SELECT n::text FROM other", "8"),
        ("ALTER TABLE other ADD CONSTRAINT n CHECK (nextval('sq.s') > i)", constraint, "CHECK ((nextval('SEQ'::regclass) > i))"),
        ("CREATE DOMAIN n AS bigint CHECK (value < nextval('sq.s'))", constraint, "CHECK ((VALUE < nextval('SEQ'::regclass)))"),
        ("CREATE DOMAIN n AS bigint DEFAULT nextval('sq.s'); CREATE TABLE d (i n)", "INSERT INTO d DEFAULT VALUES RETURNING i::text", "7"),
        (
            "CREATE INDEX n ON other (i) WHERE i::oid <> 'sq.s'::regclass",
            "SELECT pg_get_expr(indpred, indrelid) FROM pg_index WHERE indexrelid = 'n'::regclass",
            "((i)::oid <> ('SEQ'::regclass)::oid)",
        ),
        (
            "CREATE POLICY n ON other USING (nextval('sq.s') > 0)",
            "SELECT pg_get_expr(polqual, polrelid) FROM pg_policy",
            "(nextval('SEQ'::regclass) > 0)",
        ),
        (
            "CREATE TRIGGER n BEFORE INSERT ON other FOR EACH ROW WHEN (nextval('sq.s') = 7) EXECUTE FUNCTION trig()",
            "INSERT INTO other VALUES (1) RETURNING i::text",
            "1",
        ),
        ("CREATE FUNCTION n(i bigint DEFAULT nextval('sq.s')) RETURNS bigint LANGUAGE sql AS 'SELECT i'", "SELECT n()::text", "7"),
        ("CREATE FUNCTION n() RETURNS bigint LANGUAGE sql RETURN nextval('sq.s')", "SELECT n()::text", "7"),
        ("CREATE VIEW n AS SELECT nextval('sq.s') AS i", "SELECT i::text FROM n", "7"),
    ] {
        for (alter, name) in alters {
            for (a, b) in [(*alter, create), (create, *alter)] {
                let what = format!("{level}, A `{a}`, B `{b}`");
                let (stmt, commit, _db, mut c) = race_at(level, SEQUENCES, a, b, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "{what}");
                assert_eq!(texts(&mut c, check), [expected.replace("SEQ", name)], "{what}");
            }
        }
    }
}

/// Views, materialized views and SQL-standard bodies hold the OIDs of the relations they read, so these can be
/// renamed or moved next to a change of the view or function, or a new use of it.
#[test]
fn views_and_bodies_follow_a_relation_renamed_meanwhile() {
    follows_relation("READ COMMITTED");
}

#[test]
fn repeatable_read_views_and_bodies_follow_a_relation_renamed_meanwhile() {
    follows_relation("REPEATABLE READ");
}

fn follows_relation(level: &str) {
    const READERS: &str = "CREATE SCHEMA to_sc; CREATE TABLE t (i int); INSERT INTO t VALUES (7); CREATE TABLE other (i int); \
        CREATE VIEW v AS SELECT i FROM t; CREATE VIEW vv AS SELECT v.i FROM v; CREATE MATERIALIZED VIEW m AS SELECT t.i FROM t; \
        CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT t.i FROM t; END";
    for (alter, name) in [
        ("ALTER TABLE t RENAME TO z", "z"),
        ("ALTER TABLE t RENAME TO z; CREATE TABLE t (i int)", "z"),
        ("ALTER TABLE t SET SCHEMA to_sc", "to_sc.t"),
    ] {
        for (change, check) in [
            ("ALTER VIEW v SET (security_barrier = true)", "SELECT concat(i, pg_get_viewdef('v')) FROM v"),
            ("ALTER VIEW v RENAME TO n", "SELECT concat(i, pg_get_viewdef('n')) FROM vv"),
            ("GRANT SELECT ON v TO PUBLIC", "SELECT concat(i, pg_get_viewdef('v')) FROM v"),
            ("CREATE VIEW n AS SELECT v.i FROM v", "SELECT concat(i, pg_get_viewdef('v')) FROM n"),
            ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT v.i FROM v; END", "SELECT concat(n(), pg_get_viewdef('v'))"),
            ("CREATE INDEX n ON m (i)", "REFRESH MATERIALIZED VIEW m; SELECT concat(i, pg_get_viewdef('m')) FROM m"),
            ("ALTER MATERIALIZED VIEW m RENAME TO n", "REFRESH MATERIALIZED VIEW n; SELECT concat(i, pg_get_viewdef('n')) FROM n"),
            ("ALTER FUNCTION f() COST 5", "SELECT concat(f(), pg_get_viewdef('v'))"),
            ("ALTER FUNCTION f() RENAME TO n", "SELECT concat(n(), pg_get_viewdef('v'))"),
            ("CREATE VIEW n AS SELECT f()", "SELECT concat(f, pg_get_viewdef('v')) FROM n"),
        ] {
            for (a, b) in [(alter, change), (change, alter)] {
                let what = format!("{level}, A `{a}`, B `{b}`");
                let (stmt, commit, _db, mut c) = race_at(level, READERS, a, b, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "{what}");
                let (first, last) = check.rsplit_once("; ").unwrap_or(("", check));
                c.batch_execute(first).unwrap_or_else(|e| panic!("{what}, {first}: {e}"));
                assert_eq!(texts(&mut c, last), [format!("7 SELECT i\n   FROM {name};")], "{what}");
            }
        }
    }
}

/// They hold the attribute numbers of the columns too, so one they read can be renamed next to a change of the view
/// or function, or a new use of it, also when another column gets the old name.
#[test]
fn views_and_bodies_follow_a_column_renamed_meanwhile() {
    follows_column("READ COMMITTED");
}

#[test]
fn repeatable_read_views_and_bodies_follow_a_column_renamed_meanwhile() {
    follows_column("REPEATABLE READ");
}

fn follows_column(level: &str) {
    const READERS: &str = "CREATE TABLE t (i int, j int); INSERT INTO t VALUES (7, 8); CREATE TABLE other (i int); \
        CREATE VIEW v AS SELECT i FROM t; CREATE VIEW vv AS SELECT v.i FROM v; CREATE MATERIALIZED VIEW m AS SELECT t.i FROM t; \
        CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC UPDATE t SET i = t.i WHERE i = 7 RETURNING i; END";
    for (alter, name) in [
        ("ALTER TABLE t RENAME COLUMN i TO z", "z"),
        ("ALTER TABLE t RENAME i TO z; ALTER TABLE t RENAME j TO i", "z"),
        ("ALTER TABLE t RENAME i TO z; ALTER TABLE t ADD i int DEFAULT 9", "z"),
    ] {
        for (change, check) in [
            ("ALTER VIEW v SET (security_barrier = true)", "SELECT concat(i, pg_get_viewdef('v')) FROM v"),
            ("ALTER VIEW v RENAME TO n", "SELECT concat(i, pg_get_viewdef('n')) FROM vv"),
            ("GRANT SELECT ON v TO PUBLIC", "SELECT concat(i, pg_get_viewdef('v')) FROM v"),
            ("CREATE VIEW n AS SELECT v.i FROM v", "SELECT concat(i, pg_get_viewdef('v')) FROM n"),
            ("CREATE INDEX n ON m (i)", "REFRESH MATERIALIZED VIEW m; SELECT concat(i, pg_get_viewdef('m')) FROM m"),
            ("ALTER FUNCTION f() COST 5", "SELECT concat(f(), pg_get_viewdef('v'))"),
            ("ALTER FUNCTION f() RENAME TO n", "SELECT concat(n(), pg_get_viewdef('v'))"),
        ] {
            for (a, b) in [(alter, change), (change, alter)] {
                let what = format!("{level}, A `{a}`, B `{b}`");
                let (stmt, commit, _db, mut c) = race_at(level, READERS, a, b, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "{what}");
                let (first, last) = check.rsplit_once("; ").unwrap_or(("", check));
                c.batch_execute(first).unwrap_or_else(|e| panic!("{what}, {first}: {e}"));
                assert_eq!(texts(&mut c, last), [format!("7 SELECT {name} AS i\n   FROM t;")], "{what}");
            }
        }
    }
}

/// A new view or body waits for the rename of a column it names, and is then analyzed with the new names. The rename
/// waits for the view or body, which follows it.
#[test]
fn new_views_and_bodies_next_to_a_renamed_column() {
    const SETUP: &str = "CREATE TABLE t (i int, j int); INSERT INTO t VALUES (7, 8)";
    const RENAME: &str = "ALTER TABLE t RENAME COLUMN i TO z";
    const SWAP: &str = "ALTER TABLE t RENAME i TO z; ALTER TABLE t RENAME j TO i";
    for (create, read) in [
        ("CREATE VIEW n AS SELECT i FROM t", "SELECT i::text FROM n"),
        ("CREATE MATERIALIZED VIEW n AS SELECT i FROM t", "SELECT i::text FROM n"),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT i FROM t; END", "SELECT n()::text"),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC DELETE FROM t WHERE i > 0 RETURNING i; END", "SELECT n()::text"),
    ] {
        let (stmt, _, _db, _c) = race(SETUP, RENAME, create, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt, Err("42703".into()), "{create}");
        let (stmt, commit, _db, mut c) = race(SETUP, SWAP, create, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "{create}");
        assert_eq!(texts(&mut c, read), ["8"], "{create}");
        for alter in [RENAME, SWAP] {
            let (stmt, commit, _db, mut c) = race(SETUP, create, alter, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "{create}, {alter}");
            assert_eq!(texts(&mut c, read), ["7"], "{create}, {alter}");
        }
    }
}

/// Columns and constraints that a view, materialized view or SQL-standard body does not use can change next to a
/// change of it. A new body locks the relations it reads, as a new view does: the other statement waits.
#[test]
fn views_and_bodies_next_to_other_changes_of_the_relation() {
    const READERS: &str = "CREATE TABLE t (i int, j int); CREATE VIEW v AS SELECT i FROM t; CREATE MATERIALIZED VIEW m AS SELECT i FROM t; \
        CREATE FUNCTION f() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT t.i FROM t; END; CREATE TABLE other (i int)";
    const BODY: &str = "CREATE FUNCTION n() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(*) FROM t; END";
    const WRITER: &str = "CREATE FUNCTION n() RETURNS void LANGUAGE sql BEGIN ATOMIC INSERT INTO t (i) VALUES (1); END";
    for alter in
        ["ALTER TABLE t ADD k int", "ALTER TABLE t ADD CHECK (i > 0)", "ALTER TABLE t DROP COLUMN j", "ALTER TABLE t RENAME COLUMN j TO jj"]
    {
        for change in ["ALTER VIEW v SET (security_barrier = true)", "CREATE INDEX n ON m (i)", "ALTER FUNCTION f() COST 5", BODY, WRITER] {
            for (a, b) in [(alter, change), (change, alter)] {
                let (stmt, commit, _db, mut c) = race_at("READ COMMITTED", READERS, a, b, "CREATE TABLE zz_b (i int)");
                assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
                c.batch_execute("SELECT * FROM v; REFRESH MATERIALIZED VIEW m; SELECT f()")
                    .unwrap_or_else(|e| panic!("A `{a}`, B `{b}`: {e}"));
            }
        }
    }
    let rename = "ALTER TABLE t RENAME TO z";
    for create in [BODY, WRITER] {
        let (stmt, _, _db, _c) = race(READERS, rename, create, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt, Err("42P01".into()), "{create}");
        let (stmt, commit, _db, mut c) = race(READERS, create, rename, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "{create}");
        c.batch_execute("SELECT n()").expect("the function finds the table");
    }
}

/// What names the function itself looks for it again, and does not find it.
#[test]
fn a_renamed_function_and_other_changes_of_it() {
    const RENAME: &str = "ALTER FUNCTION func(int) RENAME TO g";
    let gone = || Err("42883".to_owned());
    let updated = || Err("XX000".to_owned());
    for (other, after, before) in [
        ("DROP FUNCTION func(int)", gone(), gone()),
        ("ALTER FUNCTION func(int) RENAME TO h", gone(), gone()),
        ("ALTER FUNCTION func(int) SET SCHEMA se", gone(), gone()),
        ("COMMENT ON FUNCTION func(int) IS 'x'", gone(), Ok(())),
        ("GRANT EXECUTE ON FUNCTION func(int) TO pg_monitor", gone(), Ok(())),
        ("CREATE OR REPLACE FUNCTION func(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 7'", updated(), Ok(())),
        ("ALTER FUNCTION func(int) COST 5", updated(), updated()),
        ("CREATE FUNCTION g(int) RETURNS int LANGUAGE sql AS 'SELECT 1'", Err("23505".into()), Err("23505".into())),
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", RENAME, other), (after, true), "A `{RENAME}`, B `{other}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", other, RENAME), (before, true), "A `{other}`, B `{RENAME}`");
    }
    // These have nothing to do with it.
    for other in [
        "DROP FUNCTION func(bigint)",
        "ALTER FUNCTION func(bigint) RENAME TO g",
        "CREATE FUNCTION func(int, int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE FUNCTION n() RETURNS int LANGUAGE sql AS 'SELECT func(1)'",
        "CREATE VIEW n AS SELECT func(1::bigint)",
        "INSERT INTO other VALUES (1)",
    ] {
        assert_eq!(outcome_and_wait("READ COMMITTED", RENAME, other), (Ok(()), false), "A `{RENAME}`, B `{other}`");
        assert_eq!(outcome_and_wait("READ COMMITTED", other, RENAME), (Ok(()), false), "A `{other}`, B `{RENAME}`");
    }
}

/// At the stricter levels too, when nothing one of them changed uses the other's function.
#[test]
fn unrelated_functions_renamed_or_moved_in_two_transactions_both_commit() {
    let names = "SELECT string_agg(oid::regprocedure::text, ' ' ORDER BY oid) FROM pg_proc WHERE proname IN ('func', 'add', 'g', 'plus')";
    for (a, b, expected) in [
        (
            "ALTER FUNCTION func(int) RENAME TO g",
            "ALTER FUNCTION add(int, int) RENAME TO plus",
            "g(integer) func(bigint) plus(integer,integer)",
        ),
        ("ALTER FUNCTION func(int) RENAME TO g", "ALTER FUNCTION func(bigint) RENAME TO g", "g(integer) g(bigint) add(integer,integer)"),
        (
            "ALTER FUNCTION func(int) SET SCHEMA se",
            "ALTER FUNCTION add(int, int) RENAME TO plus",
            "se.func(integer) func(bigint) plus(integer,integer)",
        ),
        (
            "ALTER FUNCTION func(int) SET SCHEMA se",
            "ALTER FUNCTION add(int, int) SET SCHEMA sc",
            "se.func(integer) func(bigint) sc.add(integer,integer)",
        ),
    ] {
        for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
            for (a, b) in [(a, b), (b, a)] {
                let (_db, mut c, waited) = both_commit(level, a, b);
                assert!(!waited, "{level}, A `{a}`, B `{b}`");
                assert_eq!(texts(&mut c, names), [expected], "{level}, A `{a}`, B `{b}`");
            }
        }
    }
}

/// Its old name, or that of another function renamed too, may be taken by then.
#[test]
fn a_renamed_function_and_its_name() {
    for (a, b, expected) in [
        (
            "ALTER FUNCTION func(int) RENAME TO g; CREATE FUNCTION func(int) RETURNS int LANGUAGE sql AS 'SELECT 50'",
            "CREATE VIEW n AS SELECT func(1)",
            " SELECT g(1) AS func;",
        ),
        (
            "ALTER FUNCTION func(int) RENAME TO t; ALTER FUNCTION func(bigint) RENAME TO g; ALTER FUNCTION add(int, int) RENAME TO func",
            "CREATE VIEW n AS SELECT func(1), add(1, func(1::bigint))",
            " SELECT t(1) AS func,\n    func(1, g((1)::bigint)) AS add;",
        ),
        (
            "ALTER FUNCTION func(int) RENAME TO tmp; ALTER FUNCTION sc.twice(int) SET SCHEMA public; \
             ALTER FUNCTION twice(int) RENAME TO func; ALTER FUNCTION tmp(int) RENAME TO twice",
            "CREATE VIEW n AS SELECT func(1), sc.twice(2)",
            " SELECT twice(1) AS func,\n    func(2) AS twice;",
        ),
    ] {
        for (a, b) in [(a, b), (b, a)] {
            let (_db, mut c, _) = both_commit("READ COMMITTED", a, b);
            assert_eq!(texts(&mut c, "SELECT pg_get_viewdef('n')"), [expected], "A `{a}`, B `{b}`");
        }
    }
    // Which overload a call is of depends on a type that only one transaction knows.
    let (alter, create) = (
        "ALTER FUNCTION func(int) RENAME TO g",
        "CREATE TYPE pair AS (x int, y bigint); CREATE TABLE m (p pair); \
         CREATE VIEW n AS SELECT func((p).x), func((p).y) AS b, func(u.x) AS c FROM m, unnest('{\"(3,4)\"}'::pair[]) u",
    );
    for (a, b) in [(alter, create), (create, alter)] {
        let (_db, mut c, _) = both_commit("READ COMMITTED", a, b);
        c.batch_execute("INSERT INTO m VALUES ('(5,6)')").expect("row");
        assert_eq!(texts(&mut c, "SELECT concat_ws(' ', func, b, c) FROM n"), ["5 2 3"], "A `{a}`, B `{b}`");
    }
    // The table's definition changes with the name of the function, but its rows go on.
    let setup_sql = format!("{OBJECTS}; ALTER TABLE other ALTER i SET DEFAULT func(4)");
    for (a, b) in [
        ("ALTER FUNCTION func(int) RENAME TO g", "INSERT INTO other DEFAULT VALUES; ALTER TABLE other ADD k int"),
        ("INSERT INTO other DEFAULT VALUES; ALTER TABLE other ADD k int", "ALTER FUNCTION func(int) RENAME TO g"),
    ] {
        let (stmt, commit, _db, mut c) = race(&setup_sql, a, b, "CREATE TABLE zz_b (i int)");
        assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
        assert_eq!(texts(&mut c, "INSERT INTO other DEFAULT VALUES RETURNING i::text"), ["4"], "A `{a}`, B `{b}`");
        assert_eq!(
            texts(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 'other'::regclass"),
            ["g(4)"],
            "A `{a}`, B `{b}`"
        );
    }
}

/// The locks on schemas, types and functions are not on relations.
#[test]
fn pg_locks_lists_object_locks() {
    let (_db, mut c) = setup();
    c.batch_execute(OBJECTS).expect("setup");
    c.batch_execute("BEGIN; CREATE TABLE sc.n (d dom, i int DEFAULT func(1)); DROP FUNCTION trig()").expect("DDL");
    let locks = "SELECT l FROM (SELECT concat(classid::regclass, ' ', coalesce(n.nspname, t.typname, 'function'), ' ', mode, ' ', granted, ' ', relation) AS l \
        FROM pg_locks l LEFT JOIN pg_namespace n ON n.oid = objid AND classid = 'pg_namespace'::regclass \
        LEFT JOIN pg_type t ON t.oid = objid AND classid = 'pg_type'::regclass WHERE locktype = 'object' AND pid = pg_backend_pid() \
        AND (n.nspname = 'sc' OR t.typname = 'dom' OR classid = 'pg_proc'::regclass)) x ORDER BY l COLLATE \"C\"";
    assert_eq!(
        texts(&mut c, locks),
        [
            "pg_namespace sc AccessShareLock t ",
            "pg_proc function AccessExclusiveLock t ",
            "pg_proc function AccessShareLock t ",
            "pg_type dom AccessShareLock t ",
        ]
    );
}

/// A statistics object that goes with an attribute locks its table, not a relation that has its name.
#[test]
fn a_dropped_statistics_object_locks_its_own_table() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE co AS (k int, m text); CREATE TABLE ts (a int, r co); CREATE TABLE st (i int); \
         CREATE STATISTICS st ON a, ((r).m) FROM ts",
    )
    .expect("setup");
    c.batch_execute("BEGIN; ALTER TYPE co DROP ATTRIBUTE m CASCADE").expect("DDL");
    // pgmem also takes ShareRowExclusiveLock, to rewrite the rows (`REWRITE_LOCK`).
    let locks = "SELECT concat(relation::regclass, ' ', mode) FROM pg_locks WHERE locktype = 'relation' AND pid = pg_backend_pid() \
        AND mode <> 'ShareRowExclusiveLock' AND relation IN ('ts'::regclass, 'st'::regclass)";
    assert_eq!(texts(&mut c, locks), ["ts ShareUpdateExclusiveLock"]);
}

/// What `sc` has, and what outside of it uses that.
const USED_SCHEMA: &str = "CREATE SCHEMA sc; CREATE SCHEMA se; CREATE TABLE sc.tab (id int PRIMARY KEY); \
    CREATE TYPE sc.kind AS ENUM ('a'); CREATE TYPE sc.co AS (p int, q int); CREATE COLLATION sc.coll FROM \"C\"; \
    CREATE FUNCTION sc.twice(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 2 * $1'; \
    CREATE TABLE t (i int, c sc.co, d int DEFAULT sc.twice(1)); CREATE TABLE u (i int); CREATE TABLE fk (i int REFERENCES sc.tab); \
    CREATE TABLE w (i int, CONSTRAINT wc CHECK (sc.twice(i) > 0)); CREATE POLICY pol ON u USING (sc.twice(i) > 0); \
    CREATE VIEW v AS SELECT id FROM sc.tab; CREATE VIEW vv AS SELECT id FROM v; CREATE MATERIALIZED VIEW mv AS SELECT id FROM sc.tab; \
    CREATE FUNCTION rd() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT (c).p FROM t; END; CREATE TABLE ct (x text COLLATE sc.coll, y int); \
    CREATE TABLE sc.par (i int) PARTITION BY RANGE (i); CREATE TABLE p PARTITION OF sc.par FOR VALUES FROM (0) TO (10); \
    CREATE TABLE fp (i int REFERENCES sc.tab, k int) PARTITION BY RANGE (k); CREATE TABLE fp1 PARTITION OF fp FOR VALUES FROM (0) TO (10)";

/// `drop` takes parts of tables, views and functions outside of what it names: it and a change or new use of one of
/// them wait for each other. For each other statement: how it ends after the drop, and how the drop ends after it.
fn cascade_and_others(setup_sql: &str, drop: &'static str) {
    let ok = || Ok(());
    let is = |code: &str| Err(code.to_owned());
    for (other, after, before) in [
        ("ALTER TABLE t ADD z int", ok(), ok()),
        ("INSERT INTO t (i) VALUES (1)", ok(), ok()),
        ("INSERT INTO u VALUES (1)", ok(), ok()),
        ("INSERT INTO w VALUES (1)", ok(), ok()),
        ("ALTER TABLE fk ADD z int", ok(), ok()),
        ("INSERT INTO ct (y) VALUES (1)", ok(), ok()),
        ("ALTER VIEW vv SET (security_barrier = true)", is("42P01"), ok()),
        ("CREATE INDEX n ON mv (id)", is("42P01"), ok()),
        ("CREATE VIEW n AS SELECT id FROM vv", is("42P01"), ok()),
        ("CREATE VIEW n AS SELECT rd()", is("42704"), ok()),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT rd(); END", is("42704"), ok()),
        ("GRANT EXECUTE ON FUNCTION rd() TO pg_monitor", is("42883"), ok()),
        ("ALTER FUNCTION rd() COST 5", is("XX000"), is("XX000")),
        ("CREATE TABLE n (k sc.kind)", is("42704"), ok()),
        ("INSERT INTO sc.tab VALUES (9)", is("42P01"), ok()),
        // These go, or lose their part, with the partitioned table: no message has them.
        ("INSERT INTO p VALUES (1)", is("42P01"), ok()),
        ("CREATE VIEW n AS SELECT i FROM p", is("42P01"), ok()),
        ("INSERT INTO fp1 (k) VALUES (1)", ok(), ok()),
        ("ALTER TABLE fp1 ADD CHECK (k < 50)", ok(), ok()),
    ] {
        for (a, b, expected) in [(drop, other, after), (other, drop, before)] {
            let (db, mut first) = setup();
            let mut second = db.connect();
            first.batch_execute(setup_sql).expect("setup");
            first.batch_execute("BEGIN").and_then(|()| first.batch_execute(a)).expect("A");
            second.batch_execute("BEGIN; CREATE TABLE zz_b (i int)").expect("B begins");
            let w = spawn(second, b);
            assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "A `{a}`, B `{b}` does not wait");
            first.batch_execute("COMMIT").expect("A commits");
            let stmt = w.outcome().map(|_| ());
            let commit = w.join().batch_execute("COMMIT").map_err(|e| crate::support::sqlstate(&e));
            assert_eq!(stmt.clone().and(commit), expected, "A `{a}`, B `{b}`");
            if stmt.is_ok() {
                let left = "SELECT (NOT EXISTS (SELECT 1 FROM pg_proc WHERE proname IN ('rd', 'n')) AND to_regclass('vv') IS NULL \
                    AND NOT EXISTS (SELECT 1 FROM pg_policy))::int";
                holds(&mut first, left);
                first.batch_execute("INSERT INTO t (i) VALUES (2); SELECT * FROM t, u, w, fk, ct").expect("what is left works");
            }
        }
    }
    // It has nothing to do with these.
    for other in ["CREATE TABLE n (i int)", "CREATE TABLE se.n (i int)"] {
        assert_eq!(outcome(setup_sql, drop, other), Ok(()), "A `{drop}`, B `{other}`");
        assert_eq!(outcome(setup_sql, other, drop), Ok(()), "A `{other}`, B `{drop}`");
    }
}

#[test]
fn a_dropped_schema_and_changes_of_what_uses_it_wait_for_each_other() {
    cascade_and_others(USED_SCHEMA, "DROP SCHEMA sc CASCADE");
}

#[test]
fn drop_owned_and_changes_of_what_goes_along_wait_for_each_other() {
    let owned = format!(
        "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'it_drop_owned_404') THEN DROP OWNED BY it_drop_owned_404; \
         DROP ROLE it_drop_owned_404; END IF; END $$; CREATE ROLE it_drop_owned_404; {USED_SCHEMA}; \
         ALTER TABLE sc.tab OWNER TO it_drop_owned_404; ALTER TYPE sc.kind OWNER TO it_drop_owned_404; \
         ALTER TYPE sc.co OWNER TO it_drop_owned_404; ALTER FUNCTION sc.twice(int) OWNER TO it_drop_owned_404; \
         ALTER COLLATION sc.coll OWNER TO it_drop_owned_404; ALTER TABLE sc.par OWNER TO it_drop_owned_404"
    );
    cascade_and_others(&owned, "DROP OWNED BY it_drop_owned_404 CASCADE");
}

/// Its members go with an extension, and the partitions of others with a table, without being reported.
#[test]
fn a_drop_waits_for_what_goes_silently() {
    const MEMBER: &str =
        "CREATE SCHEMA sc; CREATE EXTENSION hstore SCHEMA sc; CREATE TABLE em (i int); ALTER EXTENSION hstore ADD TABLE em";
    const PARTITION: &str = "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'it_silent_404') THEN DROP OWNED BY it_silent_404; \
        DROP ROLE it_silent_404; END IF; END $$; CREATE ROLE it_silent_404; CREATE TABLE par (i int) PARTITION BY RANGE (i); \
        CREATE TABLE em PARTITION OF par FOR VALUES FROM (0) TO (10); ALTER TABLE par OWNER TO it_silent_404";
    const INSERT: &str = "INSERT INTO em VALUES (1)";
    for (setup_sql, drop) in [(MEMBER, "DROP SCHEMA sc CASCADE"), (PARTITION, "DROP OWNED BY it_silent_404")] {
        assert_eq!(outcome(setup_sql, drop, INSERT), Err("42P01".into()), "A `{drop}`, B `{INSERT}`");
        let (db, mut a) = setup();
        a.batch_execute(setup_sql).expect("setup");
        a.batch_execute("BEGIN; INSERT INTO em VALUES (1)").expect("A");
        let w = spawn(db.connect(), drop);
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "`{drop}` does not wait");
        a.batch_execute("SELECT * FROM em; COMMIT").expect("the table is still there");
        w.outcome().expect("the drop goes on");
    }
}

/// A drop locks the tables that go or lose a part without being reported.
#[test]
fn a_drop_locks_what_goes_silently() {
    let partitions = "CREATE SCHEMA sc; CREATE TABLE sc.par (i int) PARTITION BY RANGE (i); \
        CREATE TABLE p PARTITION OF sc.par FOR VALUES FROM (0) TO (10); \
        CREATE TABLE sc.sub PARTITION OF sc.par FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (i); \
        CREATE TABLE pp PARTITION OF sc.sub FOR VALUES FROM (10) TO (15)";
    let owned = format!(
        "DO $$ BEGIN IF EXISTS (SELECT 1 FROM pg_roles WHERE rolname = 'it_silent_404') THEN DROP OWNED BY it_silent_404; \
         DROP ROLE it_silent_404; END IF; END $$; CREATE ROLE it_silent_404; {partitions}; ALTER TABLE sc.par OWNER TO it_silent_404"
    );
    let on_parent = "CREATE TABLE par (i int) PARTITION BY RANGE (i); CREATE TABLE p PARTITION OF par FOR VALUES FROM (0) TO (10)";
    let trigger = format!(
        "CREATE SCHEMA sc; CREATE FUNCTION sc.f() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; {on_parent}; \
         CREATE TRIGGER t BEFORE INSERT ON par FOR EACH ROW EXECUTE FUNCTION sc.f()"
    );
    let index = format!(
        "CREATE SCHEMA sc; CREATE FUNCTION sc.f(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'; {on_parent}; \
         CREATE INDEX ix ON par (sc.f(i))"
    );
    for (setup_sql, drop, expected) in [
        (partitions, "DROP SCHEMA sc CASCADE", vec!["p", "pp"]),
        (owned.as_str(), "DROP OWNED BY it_silent_404 CASCADE", vec!["p", "pp"]),
        // Nothing that is reported depends on the table, so this is not refused.
        (owned.as_str(), "DROP OWNED BY it_silent_404", vec!["p", "pp"]),
        (trigger.as_str(), "DROP SCHEMA sc CASCADE", vec!["p", "par"]),
        (index.as_str(), "DROP SCHEMA sc CASCADE", vec!["p", "par"]),
        (
            "CREATE TYPE co AS (i int); CREATE TABLE par OF co PARTITION BY RANGE (i); \
             CREATE TABLE p PARTITION OF par FOR VALUES FROM (0) TO (10)",
            "DROP TYPE co CASCADE",
            vec!["p", "par"],
        ),
        (
            "CREATE TABLE t (i int PRIMARY KEY); CREATE TABLE par (i int REFERENCES t) PARTITION BY RANGE (i); \
             CREATE TABLE p PARTITION OF par FOR VALUES FROM (0) TO (10)",
            "ALTER TABLE t DROP COLUMN i CASCADE",
            vec!["p", "par", "t"],
        ),
        (
            "CREATE SCHEMA sc; CREATE EXTENSION citext SCHEMA sc; CREATE TABLE m (i int); ALTER EXTENSION citext ADD TABLE m",
            "DROP SCHEMA sc CASCADE",
            vec!["m"],
        ),
    ] {
        let (db, mut a) = setup();
        a.batch_execute(setup_sql).expect("setup");
        a.batch_execute(&format!("BEGIN; {drop}")).unwrap_or_else(|e| panic!("{drop}: {e}"));
        let locked = "SELECT DISTINCT relname FROM pg_locks JOIN pg_class c ON c.oid = relation \
            WHERE locktype = 'relation' AND mode = 'AccessExclusiveLock' AND granted AND relkind IN ('r', 'p') \
            AND relnamespace = 'public'::regnamespace AND database = (SELECT oid FROM pg_database WHERE datname = current_database()) \
            ORDER BY relname";
        assert_eq!(texts(&mut db.connect(), locked), expected, "`{drop}` after `{setup_sql}`");
    }
}

/// Every definition that the statements of [`follows`] make, on one line.
const DEFINITIONS: &str = "SELECT string_agg(btrim(regexp_replace(d, '\\s+', ' ', 'g')), ' ') FROM ( \
    SELECT pg_get_viewdef(oid) d FROM pg_class WHERE relname = 'n' AND relkind IN ('v', 'm') \
    UNION ALL SELECT pg_get_indexdef(oid) FROM pg_class WHERE relname = 'n' AND relkind = 'i' \
    UNION ALL SELECT pg_get_expr(relpartbound, oid) FROM pg_class WHERE relname = 'np' \
    UNION ALL SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef \
    UNION ALL SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'c' AND connamespace = 'public'::regnamespace \
    UNION ALL SELECT pg_get_expr(polqual, polrelid) FROM pg_policy \
    UNION ALL SELECT pg_get_ruledef(oid) FROM pg_rewrite WHERE rulename = 'n' \
    UNION ALL SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'n' \
    UNION ALL SELECT pg_get_statisticsobjdef(oid) FROM pg_statistic_ext \
    UNION ALL SELECT pg_get_functiondef(oid) FROM pg_proc WHERE proname = 'n') q";

/// `create`, and `rename` in another open transaction, both commit, and the new definition is `expected`: it has the
/// new name of what it was written with, although something else has the old name now.
fn follows(rename: &'static str, cases: &[(&'static str, &str)], rename_first: bool) {
    let setup = format!(
        "{TYPES}; CREATE FUNCTION tg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; CREATE DOMAIN den AS en; \
         CREATE DOMAIN dden AS den; CREATE DOMAIN dens AS en[]; CREATE DOMAIN dtc AS tc"
    );
    for (create, expected) in cases {
        let orders = [(*create, rename), (rename, *create)];
        for (a, b) in orders.into_iter().take(if rename_first { 2 } else { 1 }) {
            let (stmt, commit, _db, mut c) = race(&setup, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
            assert_eq!(texts(&mut c, DEFINITIONS), [*expected], "A `{a}`, B `{b}`");
        }
    }
}

/// PostgreSQL's expressions hold the OID of a label.
#[test]
#[rustfmt::skip]
fn a_new_definition_follows_an_enum_label_renamed_meanwhile() {
    follows(REUSE, &[
        ("CREATE VIEW n AS SELECT 1 AS one FROM tc WHERE e = 'a'", "SELECT 1 AS one FROM tc WHERE (e = 'z'::en);"),
        ("CREATE VIEW n AS SELECT 1 AS one FROM vw WHERE y = 'a'", "SELECT 1 AS one FROM vw WHERE (y = 'z'::en);"),
        ("CREATE VIEW n AS SELECT COALESCE(e, 'a')::text AS y FROM tc", "SELECT (COALESCE(e, 'z'::en))::text AS y FROM tc;"),
        ("CREATE VIEW n AS SELECT 'a'::en AS c", "SELECT 'z'::en AS c;"),
        ("CREATE VIEW n AS SELECT '{b,a}'::en[] AS c", "SELECT '{a,z}'::en[] AS c;"),
        ("CREATE VIEW n AS SELECT den 'a' AS c", "SELECT ('z'::en)::den AS c;"),
        ("CREATE VIEW n AS SELECT dden 'a' AS c", "SELECT ('z'::en)::dden AS c;"),
        ("CREATE VIEW n AS SELECT dens '{b,a}' AS c", "SELECT ('{a,z}'::en[])::dens AS c;"),
        ("CREATE VIEW n AS SELECT dtc '(,a,1)' AS c", "SELECT ('(,z,1)'::tc)::dtc AS c;"),
        ("CREATE TABLE n (x en DEFAULT den 'a')", "('z'::en)::den"),
        ("CREATE VIEW n AS SELECT ROW(NULL, 'a', 1)::tc AS c", "SELECT ROW(NULL::comp, 'z'::en, (1)::dom)::tc AS c;"),
        ("CREATE VIEW n AS SELECT e FROM tc UNION ALL SELECT 'a'", "SELECT tc.e FROM tc UNION ALL SELECT 'z'::en AS e;"),
        ("CREATE VIEW n AS SELECT e, CASE e WHEN 'a' THEN 1 ELSE 2 END AS c FROM tc", "SELECT e, CASE e WHEN 'z'::en THEN 1 ELSE 2 END AS c FROM tc;"),
        ("CREATE VIEW n AS SELECT e = 'a' AS c FROM tc GROUP BY e = 'a'", "SELECT (e = 'z'::en) AS c FROM tc GROUP BY (e = 'z'::en);"),
        ("CREATE MATERIALIZED VIEW n AS SELECT 'a'::en AS c", "SELECT 'z'::en AS c;"),
        ("CREATE TABLE n (k int, x en DEFAULT 'a')", "'z'::en"),
        ("CREATE TABLE n (x en CHECK (x <> 'a'))", "CHECK ((x <> 'z'::en))"),
        ("CREATE TABLE n (x en) PARTITION BY LIST (x); CREATE TABLE np PARTITION OF n FOR VALUES IN ('a')", "FOR VALUES IN ('z')"),
        ("ALTER TABLE u ADD COLUMN x en DEFAULT 'a'", "'z'::en"),
        ("CREATE INDEX n ON tc (d) WHERE e = 'a'", "CREATE INDEX n ON public.tc USING btree (d) WHERE (e = 'z'::en)"),
        ("CREATE POLICY n ON tc USING (e = 'a')", "(e = 'z'::en)"),
        ("CREATE RULE n AS ON INSERT TO tc WHERE NEW.e = 'a' DO ALSO NOTHING", "CREATE RULE n AS ON INSERT TO public.tc WHERE (new.e = 'z'::en) DO NOTHING;"),
        ("CREATE DOMAIN n AS en CHECK (value <> 'a')", "CHECK ((VALUE <> 'z'::en))"),
        ("CREATE FUNCTION n(x en DEFAULT 'a') RETURNS int LANGUAGE sql AS 'SELECT 1'", "CREATE OR REPLACE FUNCTION public.n(x en DEFAULT 'z'::en) RETURNS integer LANGUAGE sql AS $function$SELECT 1$function$"),
        ("CREATE FUNCTION n(c en) RETURNS boolean LANGUAGE sql RETURN c = 'a'", "CREATE OR REPLACE FUNCTION public.n(c en) RETURNS boolean LANGUAGE sql RETURN (c = 'z'::en)"),
        ("CREATE FUNCTION n() RETURNS en LANGUAGE sql RETURN 'a'::en", "CREATE OR REPLACE FUNCTION public.n() RETURNS en LANGUAGE sql RETURN 'z'::en"),
        ("CREATE FUNCTION n() RETURNS void BEGIN ATOMIC INSERT INTO tc (e) VALUES ('a'); END", "CREATE OR REPLACE FUNCTION public.n() RETURNS void LANGUAGE sql BEGIN ATOMIC INSERT INTO tc (e) VALUES ('z'::en); END"),
        ("CREATE STATISTICS n ON (e = 'a'), d FROM tc", "CREATE STATISTICS public.n ON d, (e = 'z'::en) FROM tc"),
        ("CREATE TRIGGER n BEFORE UPDATE ON tc FOR EACH ROW WHEN (NEW.e = 'a') EXECUTE FUNCTION tg()", "CREATE TRIGGER n BEFORE UPDATE ON public.tc FOR EACH ROW WHEN ((new.e = 'z'::en)) EXECUTE FUNCTION tg()"),
    ], true);
    let add = "ALTER TYPE en RENAME VALUE 'a' TO 'z'; ALTER TYPE en ADD VALUE 'a'";
    follows(add, &[("CREATE TABLE n (k int, x en DEFAULT 'a')", "'z'::en"), ("CREATE VIEW n AS SELECT 'a'::en AS c", "SELECT 'z'::en AS c;")], true);
    let create = "CREATE DOMAIN n AS en DEFAULT 'a'; CREATE TABLE d (x n)";
    for (a, b) in [(create, REUSE), (REUSE, create)] {
        assert_eq!(after_both(a, b, "INSERT INTO d DEFAULT VALUES RETURNING x"), ["z"], "A `{a}`, B `{b}`");
    }
}

/// PostgreSQL's expressions hold the number of an attribute or column. With the rename first, the new object waits there if
/// the session has not used the type yet, and is then made with the new names; a session that has used it may follow.
#[test]
#[rustfmt::skip]
fn a_new_definition_follows_an_attribute_renamed_meanwhile() {
    follows(SWAP, &[
        ("CREATE DOMAIN n AS comp CHECK ((value).a = 1)", "CHECK (((VALUE).z = 1))"),
        ("ALTER TABLE tc ADD CONSTRAINT nc CHECK ((x).a = 1)", "CHECK (((x).z = 1))"),
        ("CREATE INDEX n ON tc (((x).a))", "CREATE INDEX n ON public.tc USING btree (((x).z))"),
        ("CREATE UNIQUE INDEX n ON tc (((x).a))", "CREATE UNIQUE INDEX n ON public.tc USING btree (((x).z))"),
        ("CREATE TABLE n (x comp, y int GENERATED ALWAYS AS ((x).a) STORED)", "(x).z"),
        ("CREATE TABLE n (x comp CHECK ((x).a > 0))", "CHECK (((x).z > 0))"),
        ("CREATE TABLE n (x outr CHECK (((x).i).a = 1))", "CHECK (((x).i.z = 1))"),
        ("CREATE TABLE n (x comp[] CHECK ((x[1]).a = 1))", "CHECK ((x[1].z = 1))"),
        ("CREATE VIEW n AS SELECT (x).a AS y FROM tc", "SELECT (x).z AS y FROM tc;"),
        ("CREATE VIEW n AS SELECT (fc()).a AS y", "SELECT (fc()).z AS y;"),
        ("CREATE VIEW n AS SELECT ((1, 2)::comp).a AS y", "SELECT (ROW(1, 2)::comp).z AS y;"),
        ("CREATE POLICY n ON tc USING ((x).a = 1)", "((x).z = 1)"),
        ("CREATE STATISTICS n ON ((x).a), d FROM tc", "CREATE STATISTICS public.n ON d, ((x).z) FROM tc"),
        ("CREATE TRIGGER n BEFORE UPDATE ON tc FOR EACH ROW WHEN ((NEW.x).a = 1) EXECUTE FUNCTION tg()", "CREATE TRIGGER n BEFORE UPDATE ON public.tc FOR EACH ROW WHEN (((new.x).z = 1)) EXECUTE FUNCTION tg()"),
        ("CREATE RULE n AS ON INSERT TO tc WHERE (NEW.x).a = 1 DO ALSO NOTHING", "CREATE RULE n AS ON INSERT TO public.tc WHERE ((new.x).z = 1) DO NOTHING;"),
        ("CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN (c).a", "CREATE OR REPLACE FUNCTION public.n(c comp) RETURNS integer LANGUAGE sql RETURN (c).z"),
        ("CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN c.a", "CREATE OR REPLACE FUNCTION public.n(c comp) RETURNS integer LANGUAGE sql RETURN (c).z"),
        ("CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN (n.c).a", "CREATE OR REPLACE FUNCTION public.n(c comp) RETURNS integer LANGUAGE sql RETURN (c).z"),
        ("CREATE FUNCTION n(x int DEFAULT ((1, 2)::comp).a) RETURNS int LANGUAGE sql AS 'SELECT 1'", "CREATE OR REPLACE FUNCTION public.n(x integer DEFAULT (ROW(1, 2)::comp).z) RETURNS integer LANGUAGE sql AS $function$SELECT 1$function$"),
        ("CREATE FUNCTION n() RETURNS void BEGIN ATOMIC UPDATE tc SET x.a = 1; END", "CREATE OR REPLACE FUNCTION public.n() RETURNS void LANGUAGE sql BEGIN ATOMIC UPDATE tc SET x.z = 1; END"),
        ("CREATE FUNCTION n(c comp) RETURNS int LANGUAGE sql RETURN (SELECT s.a FROM (SELECT (c).*) s)", "CREATE OR REPLACE FUNCTION public.n(c comp) RETURNS integer LANGUAGE sql RETURN (SELECT s.a FROM (SELECT (n.c).z AS a, (n.c).a AS b) s)"),
        ("CREATE VIEW n AS SELECT s.a AS y FROM (SELECT (x).* FROM tc) s", "SELECT a AS y FROM ( SELECT (tc.x).z AS a, (tc.x).a AS b FROM tc) s;"),
        ("CREATE POLICY n ON tc USING ((SELECT s.a FROM (SELECT (x).*) s) = 1)", "(( SELECT s.a FROM ( SELECT (tc.x).z AS a, (tc.x).a AS b) s) = 1)"),
        // The columns of a function in FROM keep the names they had.
        ("CREATE VIEW n AS SELECT a FROM fc()", "SELECT a FROM fc() fc(a, b);"),
        ("CREATE VIEW n AS SELECT f.b FROM fc() WITH ORDINALITY f", "SELECT b FROM fc() WITH ORDINALITY f(a, b, ordinality);"),
        ("CREATE VIEW n AS SELECT a FROM unnest(ARRAY[]::comp[])", "SELECT a FROM unnest(ARRAY[]::comp[]) unnest(a, b);"),
        ("CREATE POLICY n ON tc USING (EXISTS (SELECT FROM fc() WHERE a = d))", "(EXISTS ( SELECT FROM fc() fc(a, b) WHERE (fc.a = (tc.d)::integer)))"),
        ("CREATE RULE n AS ON INSERT TO tc DO ALSO SELECT a FROM fc()", "CREATE RULE n AS ON INSERT TO public.tc DO SELECT fc.a FROM fc() fc(a, b);"),
        ("CREATE FUNCTION n() RETURNS int LANGUAGE sql BEGIN ATOMIC SELECT a FROM fc(); END", "CREATE OR REPLACE FUNCTION public.n() RETURNS integer LANGUAGE sql BEGIN ATOMIC SELECT fc.a FROM fc() fc(a, b); END"),
    ], false);
    follows("ALTER TABLE t RENAME i TO z; ALTER TABLE t ADD COLUMN i int", &[
        ("CREATE TABLE n (r t CHECK ((r).i > 0))", "CHECK (((r).z > 0))"),
        ("CREATE DOMAIN n AS t CHECK ((value).i > 0)", "CHECK (((VALUE).z > 0))"),
        ("CREATE VIEW n AS SELECT (NULL::t).i AS y", "SELECT (NULL::t).z AS y;"),
        ("CREATE FUNCTION n(c t) RETURNS int LANGUAGE sql RETURN (c).i", "CREATE OR REPLACE FUNCTION public.n(c t) RETURNS integer LANGUAGE sql RETURN (c).z"),
        ("CREATE FUNCTION n(c t) RETURNS int LANGUAGE sql RETURN c.i", "CREATE OR REPLACE FUNCTION public.n(c t) RETURNS integer LANGUAGE sql RETURN (c).z"),
    ], false);
}

/// Both sides renamed something the other one uses.
#[test]
fn two_transactions_follow_each_others_renames() {
    let (a, b) = (
        "ALTER TYPE en RENAME VALUE 'a' TO 'z'; CREATE VIEW n AS SELECT ((1, 2)::comp).a AS y",
        "CREATE VIEW m AS SELECT 'a'::en AS y; ALTER TYPE comp RENAME ATTRIBUTE a TO w",
    );
    let check = "SELECT pg_get_viewdef('n') || pg_get_viewdef('m')";
    assert_eq!(after_both(a, b, check), [" SELECT (ROW(1, 2)::comp).w AS y; SELECT 'z'::en AS y;"]);
}

/// What one transaction drops, renames or moves is told from what the other uses by its schema too.
#[test]
fn functions_and_collations_of_the_same_name_in_two_schemas() {
    const SETUP: &str = "CREATE SCHEMA sa; CREATE SCHEMA sb; CREATE FUNCTION sa.f() RETURNS int LANGUAGE sql AS 'SELECT 1'; \
        CREATE FUNCTION sb.f() RETURNS int LANGUAGE sql AS 'SELECT 2'; CREATE COLLATION sa.co FROM \"C\"; \
        CREATE COLLATION sb.co FROM \"C\"; CREATE TABLE t (i int)";
    let both = |a: &'static str, b: &'static str| {
        for (a, b) in [(a, b), (b, a)] {
            let (stmt, commit, _db, _c) = race(SETUP, a, b, "CREATE TABLE zz_b (i int)");
            assert_eq!(stmt.and(commit), Ok(()), "A `{a}`, B `{b}`");
        }
    };
    for change in ["DROP FUNCTION sa.f()", "ALTER FUNCTION sa.f() SET SCHEMA public"] {
        for create in [
            "CREATE VIEW n AS SELECT sb.f()",
            "CREATE VIEW n AS SELECT 1 AS f",
            "CREATE TABLE n (i int DEFAULT sb.f())",
            "CREATE TABLE n (i int CHECK (i > sb.f()))",
            "CREATE TABLE n (x text DEFAULT 'f')",
            "CREATE FUNCTION n() RETURNS int LANGUAGE sql RETURN sb.f()",
            "CREATE POLICY n ON t USING (sb.f() = 1)",
        ] {
            both(change, create);
        }
    }
    for create in ["CREATE TABLE n (x text DEFAULT 'co')", "CREATE TABLE n (x text COLLATE sb.co)"] {
        both("DROP COLLATION sa.co", create);
    }
}

/// A privilege revoked while a transaction is open counts for its next statement, also if it is granted again before the
/// transaction commits.
#[test]
fn a_revoked_privilege_counts_until_it_is_granted_again() {
    let (db, mut a) = setup();
    let role = format!("cta_{}", std::process::id());
    a.batch_execute(&format!(
        "CREATE ROLE {role}; CREATE TABLE t (a text); GRANT SELECT ON t TO {role}; GRANT CREATE, USAGE ON SCHEMA public TO {role}"
    ))
    .expect("setup");
    let mut b = db.connect();
    b.batch_execute(&format!("BEGIN; SET LOCAL ROLE {role}; CREATE TABLE w (i int); SAVEPOINT s")).expect("B");
    a.batch_execute(&format!("BEGIN; REVOKE SELECT ON t FROM {role}; INSERT INTO t VALUES ('secret'); COMMIT")).expect("revoke");
    let denied = b.batch_execute("CREATE TABLE n AS SELECT a FROM t").map_err(|e| crate::support::sqlstate(&e));
    assert_eq!(denied, Err("42501".to_owned()));
    a.batch_execute(&format!("BEGIN; DELETE FROM t; GRANT SELECT ON t TO {role}; COMMIT")).expect("grant");
    b.batch_execute("ROLLBACK TO s; CREATE TABLE n AS SELECT a FROM t; COMMIT").expect("B again");
    assert!(texts(&mut a, "SELECT a FROM n").is_empty());
    a.batch_execute(&format!("DROP OWNED BY {role}; DROP ROLE {role}")).expect("clean up");
}

/// The functions the CHECK constraints of each table call, and of the domains (`-`), from `pg_depend`.
fn calls(c: &mut postgres::Client) -> Vec<(String, String)> {
    c.query(
        "SELECT DISTINCT r.conrelid::regclass::text COLLATE \"C\", d.refobjid::regprocedure::text COLLATE \"C\" \
         FROM pg_depend d JOIN pg_constraint r ON d.classid = 'pg_constraint'::regclass AND d.objid = r.oid \
         WHERE d.refclassid = 'pg_proc'::regclass AND r.contype = 'c' ORDER BY 1, 2",
        &[],
    )
    .expect("pg_depend")
    .iter()
    .map(|r| (r.get(0), r.get(1)))
    .collect()
}

fn pairs(of: &[(&str, &str)]) -> Vec<(String, String)> {
    of.iter().map(|(a, b)| ((*a).to_owned(), (*b).to_owned())).collect()
}

/// `g(bigint)` passes the checks that call it, `g(int)` fits their columns better and does not.
const WIDE: &str = "CREATE FUNCTION g(bigint) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1'";
const NARROW: &str = "CREATE FUNCTION g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT -1'";

/// #767: a stored call keeps its function when an overload that fits better is added in a transaction and another
/// session commits DDL before that transaction does, or before its next statement.
#[test]
fn a_new_overload_leaves_stored_calls_alone_next_to_other_ddl() {
    for next_statement in [false, true] {
        for isolation in ["READ COMMITTED", "REPEATABLE READ"] {
            let (db, mut a) = setup();
            let mut b = db.connect();
            a.batch_execute(&format!(
                "{WIDE}; CREATE TABLE t (k int CHECK (g(k) > 0), n int GENERATED ALWAYS AS (g(k)) STORED, d int DEFAULT g(1)); \
                 CREATE DOMAIN dom AS int CHECK (g(VALUE) > 0); CREATE TABLE w (k int); CREATE UNIQUE INDEX wi ON w (g(k))"
            ))
            .expect("setup");
            a.batch_execute(&format!("BEGIN ISOLATION LEVEL {isolation}; {NARROW}")).expect("A");
            b.batch_execute("CREATE TABLE other (a int)").expect("B");
            if next_statement {
                assert_eq!(calls(&mut a), pairs(&[("-", "g(bigint)"), ("t", "g(bigint)")]), "{isolation}");
                a.batch_execute("INSERT INTO t (k) VALUES (1); SELECT 1::dom").expect("in A");
                b.batch_execute("CREATE TABLE another (a int)").expect("B again");
            }
            a.batch_execute("COMMIT").expect("A commits");
            for c in [&mut a, &mut b] {
                assert_eq!(calls(c), pairs(&[("-", "g(bigint)"), ("t", "g(bigint)")]), "{isolation}");
                c.batch_execute("INSERT INTO t (k) VALUES (1); SELECT 1::dom").expect("the checks call g(bigint)");
                let row = c.query_one("SELECT min(n), min(d) FROM t", &[]).expect("t");
                assert_eq!((row.get::<_, i32>(0), row.get::<_, i32>(1)), (1, 1), "{isolation}");
            }
            expect_code(b.batch_execute("DROP FUNCTION g(bigint)"), "2BP01");
            b.batch_execute("DROP FUNCTION g(int)").expect("nothing calls g(int)");
        }
    }
}

/// So does a call that the other session stored, which the transaction with the overload had not seen, and one
/// that the transaction stored before another session's overload.
#[test]
fn a_new_overload_leaves_calls_stored_by_the_other_session_alone() {
    for overload_first in [true, false] {
        let (db, mut a) = setup();
        let mut b = db.connect();
        a.batch_execute(WIDE).expect("setup");
        let table = "CREATE TABLE t (k int CHECK (g(k) > 0))";
        let (first, second) = if overload_first { (NARROW, table) } else { (table, NARROW) };
        a.batch_execute(&format!("BEGIN; {first}")).expect("A");
        b.batch_execute(second).expect("B");
        a.batch_execute("CREATE TABLE later (k int CHECK (g(k) > 0)); COMMIT").expect("A commits");
        // A knows both functions by then.
        assert_eq!(calls(&mut b), pairs(&[("later", "g(integer)"), ("t", "g(bigint)")]), "{first}");
        b.batch_execute("INSERT INTO t VALUES (1)").expect("t calls g(bigint)");
        expect_code(b.batch_execute("INSERT INTO later VALUES (1)"), "23514");
    }
}

/// A function renamed or moved to the name of a called one is a new overload too.
#[test]
fn a_function_renamed_to_an_overload_leaves_stored_calls_alone_next_to_other_ddl() {
    for (create, alter) in [
        ("CREATE FUNCTION h(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT -1'", "ALTER FUNCTION h(int) RENAME TO g"),
        (
            "CREATE SCHEMA s; CREATE FUNCTION s.g(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT -1'",
            "ALTER FUNCTION s.g(int) SET SCHEMA public",
        ),
    ] {
        let (db, mut a) = setup();
        let mut b = db.connect();
        a.batch_execute(&format!("{WIDE}; {create}; CREATE TABLE t (k int CHECK (g(k) > 0))")).expect("setup");
        a.batch_execute(&format!("BEGIN; {alter}")).expect("A");
        b.batch_execute("CREATE TABLE other (k int CHECK (g(k) > 0))").expect("B");
        a.batch_execute("COMMIT").expect("A commits");
        assert_eq!(calls(&mut b), pairs(&[("other", "g(bigint)"), ("t", "g(bigint)")]), "{alter}");
        b.batch_execute("INSERT INTO t VALUES (1); INSERT INTO other VALUES (1)").expect(alter);
    }
}

/// Whether column `d` of `t` has a missing value, and its default.
const MISSING: &str = "SELECT concat_ws(' ', atthasmissing, pg_get_expr(adbin, adrelid)) FROM pg_attribute
    JOIN pg_attrdef ON adrelid = attrelid AND adnum = attnum WHERE attrelid = 't'::regclass AND attname = 'd'";

/// #900: a copied table has no missing values, but the rows of an older snapshot still read them.
#[test]
fn an_older_snapshot_reads_a_column_added_before_the_table_was_copied() {
    for copy in ["VACUUM FULL t", "CLUSTER t USING t_pkey"] {
        let (db, mut a) = setup();
        let mut b = db.connect();
        a.batch_execute("CREATE TABLE t (id int PRIMARY KEY); INSERT INTO t VALUES (1)").expect("setup");
        b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1 FROM pg_class").expect("snapshot");
        a.batch_execute("ALTER TABLE t ADD COLUMN d int DEFAULT 5").expect("add");
        a.batch_execute(copy).expect(copy);
        assert_eq!(text_value(&mut a, MISSING).as_deref(), Some("f 5"), "{copy}");
        for c in [&mut a, &mut b] {
            assert_eq!(text_value(c, "SELECT d FROM t").as_deref(), Some("5"), "{copy}");
            assert_eq!(text_value(c, "SELECT id FROM t WHERE d = 5").as_deref(), Some("1"), "{copy}");
        }
        b.batch_execute("COMMIT").expect("COMMIT");
    }
}

/// #900: VACUUM FULL changes the definition of a table with missing values, so it waits for who else does.
#[test]
fn vacuum_full_waits_for_a_change_of_the_definition() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN d int DEFAULT 5").expect("setup");
    a.batch_execute("BEGIN; ALTER TABLE t ALTER d SET DEFAULT 6").expect("holder");
    let waiter = spawn(db.connect(), "VACUUM FULL t");
    waiter.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(waiter.outcome(), Ok(vec![]));
    assert_eq!(text_value(&mut a, MISSING).as_deref(), Some("f 6"));
    assert_eq!(text_value(&mut a, "SELECT d FROM t").as_deref(), Some("5"));
}

/// #929: VACUUM FULL waits for who uses the table, so it copies a column that was not committed when it began.
#[test]
fn vacuum_full_waits_for_an_uncommitted_column() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1)").expect("setup");
    a.batch_execute("BEGIN; ALTER TABLE t ADD COLUMN d int DEFAULT 5").expect("holder");
    let waiter = spawn(db.connect(), "VACUUM FULL t");
    waiter.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(waiter.outcome(), Ok(vec![]));
    assert_eq!(text_value(&mut a, MISSING).as_deref(), Some("f 5"));
    assert_eq!(text_value(&mut a, "SELECT d FROM t").as_deref(), Some("5"));
}

/// #929: with SKIP_LOCKED it leaves out a table in use, with a warning.
#[test]
fn vacuum_full_skip_locked_leaves_out_a_table_in_use() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN d int DEFAULT 5").expect("setup");
    let mut raw = RawConn::connect(&db, &mut a);
    a.batch_execute("BEGIN; SELECT FROM t").expect("holder");
    let r = raw.query("VACUUM (FULL, SKIP_LOCKED) t");
    assert_eq!(r.tags, ["VACUUM"], "{:?}", r.errors);
    assert_eq!(r.notices, ["skipping vacuum of \"t\" --- lock not available"]);
    assert_eq!(r.notice_codes, ["55P03"]);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(text_value(&mut a, MISSING).as_deref(), Some("t 5"));
    let r = raw.query("VACUUM (FULL, SKIP_LOCKED) t");
    assert!(r.errors.is_empty() && r.notices.is_empty(), "{:?} {:?}", r.errors, r.notices);
    assert_eq!(text_value(&mut a, MISSING).as_deref(), Some("f 5"));
}

/// #929: a table left out by SKIP_LOCKED is not analyzed either, and one the statement does not name has no warning.
#[test]
fn vacuum_full_skip_locked_does_not_analyze_a_table_it_leaves_out() {
    const ANALYZED: &str = "SELECT string_agg(relname || ' ' || analyze_count, ', ' ORDER BY relname) FROM pg_stat_user_tables";
    let (db, mut a) = setup();
    a.batch_execute(
        "CREATE TABLE p (i int) PARTITION BY LIST (i); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2); CREATE TABLE t (i int)",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut a);
    a.batch_execute("BEGIN; SELECT FROM t; SELECT FROM p1").expect("holder");
    let named = raw.query("VACUUM (FULL, ANALYZE, SKIP_LOCKED) t, p");
    let all = raw.query("VACUUM (FULL, ANALYZE, SKIP_LOCKED)");
    // #961: named with its parent, the partition is there twice, and only the entry with its name has a warning.
    let twice = ["p, p1", "p1, p"].map(|tables| raw.query(&format!("VACUUM (FULL, SKIP_LOCKED) {tables}")));
    a.batch_execute("COMMIT").expect("COMMIT");
    assert!(named.errors.is_empty() && all.errors.is_empty(), "{:?} {:?}", named.errors, all.errors);
    assert_eq!(named.notices, ["skipping vacuum of \"t\" --- lock not available"]);
    assert!(all.notices.is_empty(), "{:?}", all.notices);
    for r in twice {
        assert!(r.errors.is_empty(), "{:?}", r.errors);
        assert_eq!(r.notices, ["skipping vacuum of \"p1\" --- lock not available"]);
    }
    assert_eq!(text_value(&mut a, ANALYZED).as_deref(), Some("p 2, p1 0, p2 2, t 0"));
}

/// #929: CLUSTER without a table copies each table that was clustered before, once nobody uses it.
#[test]
fn cluster_without_a_table_copies_the_clustered_ones() {
    const MISSING_IN: &str = "SELECT string_agg(attrelid::regclass || ' ' || atthasmissing, ', ' ORDER BY attrelid::regclass::text)
        FROM pg_attribute WHERE attrelid IN ('t'::regclass, 'u'::regclass) AND attname = 'd'";
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE t (id int PRIMARY KEY); CREATE TABLE u (id int PRIMARY KEY); INSERT INTO t VALUES (1)").expect("setup");
    a.batch_execute("CLUSTER t USING t_pkey").expect("mark");
    a.batch_execute("ALTER TABLE t ADD COLUMN d int DEFAULT 5; ALTER TABLE u ADD COLUMN d int DEFAULT 5").expect("add");
    assert_eq!(text_value(&mut a, MISSING_IN).as_deref(), Some("t true, u true"));
    a.batch_execute("BEGIN; INSERT INTO t VALUES (2)").expect("holder");
    let waiter = spawn(db.connect(), "CLUSTER");
    waiter.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(waiter.outcome(), Ok(vec![]));
    assert_eq!(text_value(&mut a, MISSING_IN).as_deref(), Some("t false, u true"));
    assert_eq!(text_value(&mut a, "SELECT string_agg(id || ' ' || d, ', ' ORDER BY id) FROM t").as_deref(), Some("1 5, 2 5"));
    // One that is no longer marked when its turn comes is left alone.
    a.batch_execute("ALTER TABLE t DROP COLUMN d; ALTER TABLE t ADD COLUMN d int DEFAULT 6").expect("add again");
    a.batch_execute("BEGIN; ALTER TABLE t SET WITHOUT CLUSTER").expect("holder");
    let waiter = spawn(db.connect(), "CLUSTER");
    waiter.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(waiter.outcome(), Ok(vec![]));
    assert_eq!(text_value(&mut a, MISSING_IN).as_deref(), Some("t true, u true"));
}

/// #929: a dropped column has no missing value, but the rows of an older snapshot still read it.
#[test]
fn a_dropped_column_has_no_missing_value() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute("CREATE TABLE t (id int); INSERT INTO t VALUES (1); ALTER TABLE t ADD COLUMN d int DEFAULT 5").expect("setup");
    a.batch_execute("ALTER TABLE t ADD COLUMN e int DEFAULT 6").expect("add");
    b.batch_execute("BEGIN ISOLATION LEVEL REPEATABLE READ; SELECT 1 FROM pg_class").expect("snapshot");
    a.batch_execute("ALTER TABLE t DROP COLUMN d").expect("drop");
    let missing = "SELECT string_agg(attisdropped || ' ' || atthasmissing, ', ' ORDER BY attnum)
        FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 1";
    assert_eq!(text_value(&mut a, missing).as_deref(), Some("true false, false true"));
    assert_eq!(text_value(&mut a, "SELECT t::text FROM t").as_deref(), Some("(1,6)"));
    b.batch_execute("COMMIT").expect("COMMIT");
}
