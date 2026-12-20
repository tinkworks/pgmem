//! DDL in two open transactions that touch unrelated objects does not interact (#403).
//!
//! Every object gets an OID no other open transaction can also hand out, so relation locks
//! (#208) keyed by OID never make one session wait for another's unrelated table, and both
//! transactions commit. Each statement that could wait runs in a thread with a bound, so a
//! regression fails the test instead of hanging it.

use crate::row_lock_waits::spawn_simple as spawn;
use crate::support::{TestDb, expect_code, setup};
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
    // pgmem merges only tables and sequences (#404): A's commit may be refused with 40001.
    if let Err(e) = a.batch_execute("COMMIT") {
        assert!(!db.is_real_postgres(), "PostgreSQL commits both: {e}");
        assert_eq!(crate::support::sqlstate(&e), "40001");
        return;
    }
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
            // pgmem refuses B: A changed a table that existed, which B's copy does not show (#404).
            match b.batch_execute("COMMIT") {
                Ok(()) => b.batch_execute("INSERT INTO t1 (i, x) VALUES (1, 2); INSERT INTO t2 (i) VALUES (3)").expect("both exist"),
                Err(e) => {
                    assert!(!db.is_real_postgres(), "PostgreSQL commits both: {e}");
                    assert_eq!(crate::support::sqlstate(&e), "40001");
                }
            }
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
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).expect("setup");
    a.batch_execute("BEGIN").expect("A begins");
    a.batch_execute(a_sql).expect("A");
    b.batch_execute(&format!("BEGIN; {b_warm}")).expect("B begins");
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

/// Two open transactions that create a same-named object of a kind the name claim does not
/// cover never commit both: one of them fails (on PostgreSQL B's statement waits for A and then
/// fails; on pgmem B's COMMIT fails with 40001).
fn duplicates_never_commit(setup_sql: &str, a_sql: &str, b_sql: &'static str, check: &str) {
    let (stmt, commit, _db, mut c) = race(setup_sql, a_sql, b_sql, "CREATE TABLE zz_b (i int)");
    assert!(stmt.is_err() || commit.is_err(), "B must not get through: {stmt:?} {commit:?}");
    holds(&mut c, check);
}

#[test]
fn same_function_in_two_transactions_does_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "SELECT (count(*) <= 1)::int FROM pg_proc WHERE proname = 'f'",
    );
}

#[test]
fn same_index_name_on_two_tables_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE t1 (i int); CREATE TABLE t2 (i int)",
        "CREATE INDEX ix ON t1 (i)",
        "CREATE INDEX ix ON t2 (i)",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'ix'",
    );
}

#[test]
fn table_and_sequence_of_one_name_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (i int)",
        "CREATE SEQUENCE x",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'x'",
    );
}

#[test]
fn table_and_type_of_one_name_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (i int)",
        "CREATE TYPE x AS ENUM ('a')",
        "SELECT (count(*) <= 1)::int FROM pg_type WHERE typname = 'x'",
    );
}

#[test]
fn serial_sequence_name_taken_by_another_table_does_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE x (id serial)",
        "CREATE TABLE x_id_seq (i int)",
        "SELECT (count(*) <= 1)::int FROM pg_class WHERE relname = 'x_id_seq'",
    );
}

#[test]
fn two_partitions_with_one_bound_do_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE par (i int) PARTITION BY RANGE (i)",
        "CREATE TABLE p1 PARTITION OF par FOR VALUES FROM (0) TO (10)",
        "CREATE TABLE p2 PARTITION OF par FOR VALUES FROM (0) TO (10)",
        "SELECT (count(*) <= 1)::int FROM pg_inherits WHERE inhparent = 'par'::regclass",
    );
}

#[test]
fn same_statistics_name_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TABLE t1 (a int, b int); CREATE TABLE t2 (a int, b int)",
        "CREATE STATISTICS st ON a, b FROM t1",
        "CREATE STATISTICS st ON a, b FROM t2",
        "SELECT (count(*) <= 1)::int FROM pg_statistic_ext WHERE stxname = 'st'",
    );
}

#[test]
fn same_cast_does_not_commit_twice() {
    duplicates_never_commit(
        "CREATE TYPE ct AS (a int); CREATE FUNCTION cf(ct) RETURNS text LANGUAGE sql AS 'SELECT 1::text'",
        "CREATE CAST (ct AS text) WITH FUNCTION cf(ct)",
        "CREATE CAST (ct AS text) WITH FUNCTION cf(ct)",
        "SELECT (count(*) <= 1)::int FROM pg_cast WHERE castsource = 'ct'::regtype",
    );
}

/// B writes to a table after A committed a change to its definition, in a transaction whose
/// catalog copy is older. What B wrote must fit the new definition: on PostgreSQL the statement
/// fails (or converts the value), on pgmem the COMMIT fails with 40001. Either way the table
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
/// statement then reads, and B commits. PostgreSQL's B sees A's change; pgmem does not record what a
/// transaction read, so it refuses B's COMMIT with 40001 (it merges B only when A just added
/// tables and sequences). `check` (1 = fine) must hold afterwards either way.
fn refused(setup_sql: &str, a_ddl: &str, b_stmt: &'static str, check: &str) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(setup_sql).expect("setup");
    b.batch_execute("BEGIN; CREATE TABLE zz_b (i int)").expect("B begins with DDL of its own");
    a.batch_execute(a_ddl).expect("A commits");
    let w = spawn(b, b_stmt);
    let stmt = w.outcome();
    let mut b = w.join();
    let commit = if stmt.is_ok() {
        b.batch_execute("COMMIT").map_err(|e| crate::support::sqlstate(&e))
    } else {
        b.batch_execute("ROLLBACK").map_err(|e| e.to_string())
    };
    if !db.is_real_postgres() {
        assert_eq!((stmt, commit), (Ok(vec![]), Err("40001".to_owned())), "B on a stale catalog is refused at COMMIT");
    }
    holds(&mut a, check);
}

#[test]
fn create_table_as_after_a_column_was_retyped_meanwhile() {
    refused(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1)",
        "ALTER TABLE t ALTER a TYPE text USING 'abc'",
        "CREATE TABLE n AS SELECT a FROM t",
        "SELECT (to_regclass('n') IS NULL OR (SELECT data_type FROM information_schema.columns WHERE table_name = 'n' AND column_name = 'a') = 'text')::int",
    );
}

#[test]
fn insert_select_after_a_column_was_retyped_meanwhile() {
    refused(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int)",
        "ALTER TABLE t ALTER a TYPE text USING 'abc'",
        "INSERT INTO n SELECT a FROM t",
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_after_select_was_revoked_meanwhile() {
    refused(
        "DROP ROLE IF EXISTS cd_rd; CREATE ROLE cd_rd; CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int); \
         GRANT SELECT ON t TO cd_rd; GRANT INSERT ON n TO cd_rd",
        "REVOKE SELECT ON t FROM cd_rd",
        "SET ROLE cd_rd; INSERT INTO n SELECT a FROM t",
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_after_row_security_was_enabled_meanwhile() {
    refused(
        "DROP ROLE IF EXISTS cd_rd2; CREATE ROLE cd_rd2; CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE TABLE n (a int); \
         GRANT SELECT ON t TO cd_rd2; GRANT INSERT ON n TO cd_rd2",
        "ALTER TABLE t ENABLE ROW LEVEL SECURITY",
        "SET ROLE cd_rd2; INSERT INTO n SELECT a FROM t",
        "SELECT (count(*) = 0)::int FROM n",
    );
}

#[test]
fn insert_select_from_a_view_replaced_meanwhile() {
    refused(
        "CREATE TABLE t (a int); INSERT INTO t VALUES (1); CREATE VIEW vw AS SELECT a FROM t; CREATE TABLE n (a int)",
        "CREATE OR REPLACE VIEW vw AS SELECT a + 100 AS a FROM t",
        "INSERT INTO n SELECT a FROM vw",
        "SELECT (SELECT count(*) = 0 OR bool_and(a > 100) FROM n)::int",
    );
}

#[test]
fn insert_select_calling_a_function_replaced_meanwhile() {
    refused(
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'; CREATE TABLE n (a int)",
        "CREATE OR REPLACE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 2'",
        "INSERT INTO n SELECT f()",
        "SELECT (SELECT count(*) = 0 OR bool_and(a = 2) FROM n)::int",
    );
}

#[test]
fn create_table_like_after_a_column_was_added_meanwhile() {
    refused(
        "CREATE TABLE t (a int)",
        "ALTER TABLE t ADD COLUMN b int",
        "CREATE TABLE n (LIKE t)",
        "SELECT (to_regclass('n') IS NULL OR (SELECT count(*) FROM information_schema.columns WHERE table_name = 'n') \
         = (SELECT count(*) FROM information_schema.columns WHERE table_name = 't'))::int",
    );
}

#[test]
fn select_star_view_after_a_column_was_added_meanwhile() {
    refused(
        "CREATE TABLE t (a int)",
        "ALTER TABLE t ADD COLUMN b int",
        "CREATE VIEW sv AS SELECT * FROM t",
        "SELECT (to_regclass('sv') IS NULL OR (SELECT count(*) FROM information_schema.columns WHERE table_name = 'sv') \
         = (SELECT count(*) FROM information_schema.columns WHERE table_name = 't'))::int",
    );
}

#[test]
fn a_foreign_key_to_a_quoted_key_dropped_meanwhile() {
    refused(
        "CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY)",
        "ALTER TABLE \"a\"\"b\" DROP CONSTRAINT \"a\"\"b_pkey\"",
        "CREATE TABLE c (p int REFERENCES \"a\"\"b\" (id))",
        "SELECT (to_regclass('c') IS NULL)::int",
    );
}

#[test]
fn a_quoted_parent_row_deleted_after_a_foreign_key_was_added_meanwhile() {
    refused(
        "CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY); CREATE TABLE c (p int); INSERT INTO \"a\"\"b\" VALUES (1); INSERT INTO c VALUES (1)",
        "ALTER TABLE c ADD FOREIGN KEY (p) REFERENCES \"a\"\"b\" (id)",
        "DELETE FROM \"a\"\"b\"",
        "SELECT (count(*) = 0)::int FROM c WHERE p NOT IN (SELECT id FROM \"a\"\"b\")",
    );
}

#[test]
fn a_column_of_a_row_type_after_the_table_changed_meanwhile() {
    refused("CREATE TABLE t (a int)", "ALTER TABLE t ADD COLUMN b int", "CREATE TABLE n (r t)", "SELECT 1");
}

const SETUP: &str = "CREATE TABLE t1 (i int PRIMARY KEY); CREATE TABLE t2 (i int); INSERT INTO t1 VALUES (1); \
    CREATE TABLE \"a\"\"b\" (id int PRIMARY KEY); INSERT INTO \"a\"\"b\" VALUES (1); \
    CREATE VIEW v AS SELECT i FROM t1; GRANT SELECT ON t2 TO PUBLIC; \
    CREATE FUNCTION trg() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'";

/// Statements two transactions run against [`SETUP`]: new tables (one name twice), ALTERs, writes,
/// deletes and TRUNCATE, indexes, drops, functions (replaced and renamed), foreign keys,
/// inheritance, GRANT and REVOKE, triggers, policies and default privileges.
const STATEMENTS: [&str; 25] = [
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
/// only A's change is there. Failing with 40001 too often is allowed; a catalog or rows no serial
/// order could produce is not. One test per statement of A, so each stays short.
fn serial_outcomes(a: usize) {
    let a_sql = STATEMENTS[a];
    for b_sql in STATEMENTS {
        let (stmt, commit, _db, mut c) = race(SETUP, a_sql, b_sql, "CREATE TABLE zz_b (i int)");
        let got = state(&mut c);
        if stmt.is_err() || commit.is_err() {
            assert_eq!(got, after(&[a_sql]), "B failed: A `{a_sql}`, B `{b_sql}`");
        } else {
            let a_then_b = after(&[a_sql, "CREATE TABLE zz_b (i int)", b_sql]);
            let b_then_a = after(&["CREATE TABLE zz_b (i int)", b_sql, a_sql]);
            assert!(
                got == a_then_b || got == b_then_a,
                "A `{a_sql}`, B `{b_sql}`: {got:?}\nA then B: {a_then_b:?}\nB then A: {b_then_a:?}"
            );
        }
    }
}

macro_rules! serial_outcome_tests {
    ($($name:ident => $a:expr),* $(,)?) => { $(#[test] fn $name() { serial_outcomes($a); })* };
}

serial_outcome_tests!(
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
);

#[test]
fn extension_type_and_a_table_of_one_name_do_not_commit_twice() {
    // A creates the table public.citext (and its row type) and commits while B installs citext
    // in public.
    duplicates_never_commit(
        "SELECT 1",
        "CREATE TABLE public.citext (i int)",
        "CREATE EXTENSION citext SCHEMA public",
        "SELECT (count(*) <= 1)::int FROM pg_type WHERE typname = 'citext' AND typnamespace = 'public'::regnamespace",
    );
}

#[test]
fn extension_function_and_a_user_function_of_one_signature_do_not_commit_twice() {
    duplicates_never_commit(
        "SELECT 1",
        "CREATE FUNCTION public.digest(text, text) RETURNS bytea LANGUAGE sql AS 'SELECT NULL::bytea'",
        "CREATE EXTENSION pgcrypto SCHEMA public",
        "SELECT (count(*) <= 1)::int FROM pg_proc WHERE proname = 'digest' AND pronargs = 2 AND proargtypes = '25 25'",
    );
}

/// PostgreSQL commits both transactions (nothing of B depends on A's table); pgmem refuses B's
/// COMMIT with 40001 because A's table calls an extension function by schema, which the merge
/// does not treat as built in (#405). On either, A's table is there and B's change is there iff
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

/// PostgreSQL commits both transactions; pgmem refuses B's COMMIT with 40001 (see above).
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
