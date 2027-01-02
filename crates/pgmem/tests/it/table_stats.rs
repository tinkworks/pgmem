//! `pg_stat_xact_user_tables` and `pg_stat_user_tables` between sessions (#503). What each statement
//! counts is in `conformance/ddl/table_rewrites.slt` and `conformance/catalog/table_statistics.slt`.

use crate::row_lock_waits::{spawn, wait_until_blocked};
use crate::support::{RawConn, setup, texts};
use postgres::Client;

/// (seq_scan, n_tup_upd) of table `t` in `view`.
fn counts(c: &mut Client, view: &str, t: &str) -> (i64, i64) {
    let r = c.query_one(&format!("SELECT seq_scan, n_tup_upd FROM {view} WHERE relname = '{t}'"), &[]).expect(view);
    (r.get(0), r.get(1))
}

/// Sends the counts of the session's ended transactions at once: PostgreSQL may wait for a second.
fn flush(c: &mut Client) {
    c.batch_execute("SELECT pg_stat_force_next_flush()").expect("flush");
}

#[test]
fn a_transaction_counts_for_itself_until_it_ends() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute("CREATE TABLE t (a int); INSERT INTO t VALUES (1)").expect("setup");
    flush(&mut a);
    a.batch_execute("BEGIN; UPDATE t SET a = 2").expect("a");
    assert_eq!(counts(&mut a, "pg_stat_xact_user_tables", "t"), (1, 1));
    assert_eq!(counts(&mut b, "pg_stat_xact_user_tables", "t"), (0, 0), "another session's");
    assert_eq!(counts(&mut b, "pg_stat_user_tables", "t"), (0, 0), "not ended");
    a.batch_execute("ROLLBACK").expect("a");
    flush(&mut a);
    assert_eq!(counts(&mut b, "pg_stat_user_tables", "t"), (1, 1), "a rolled back transaction counts");
}

#[test]
fn a_rewrite_that_is_rolled_back_keeps_the_file() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    let node = |c: &mut Client| -> u32 { c.query_one("SELECT relfilenode FROM pg_class WHERE relname = 't'", &[]).expect("node").get(0) };
    a.batch_execute("CREATE TABLE t (a int); INSERT INTO t VALUES (1)").expect("setup");
    let first = node(&mut a);
    a.batch_execute("BEGIN; SAVEPOINT s; ALTER TABLE t ALTER a TYPE bigint").expect("rewrite");
    assert_ne!(node(&mut a), first);
    a.batch_execute("ROLLBACK TO s").expect("undo");
    assert_eq!(node(&mut a), first);
    a.batch_execute("TRUNCATE t; ROLLBACK").expect("truncate");
    assert_eq!(node(&mut a), first);
    a.batch_execute("TRUNCATE t").expect("truncate");
    let second = node(&mut a);
    assert_ne!(second, first);
    assert_eq!(node(&mut b), second, "committed for every session");
}

/// READ COMMITTED runs an UPDATE again once the row it waited for changed; it counts once, as PostgreSQL,
/// which looks at the new version of that row alone.
#[test]
fn a_statement_that_waited_for_a_row_counts_once() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE plain (id int, n int); INSERT INTO plain VALUES (1, 0)").expect("setup");
    flush(&mut a);
    a.batch_execute("BEGIN; UPDATE plain SET n = 1").expect("holder");
    let mut b = db.connect();
    b.batch_execute("BEGIN").expect("BEGIN");
    let waiter = spawn(b, "UPDATE plain SET n = n + 1 RETURNING n");
    waiter.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(waiter.outcome(), Ok(vec![2]));
    let mut b = waiter.join();
    assert_eq!(counts(&mut b, "pg_stat_xact_user_tables", "plain"), (1, 1));
}

/// VACUUM and ANALYZE skip the tables the role may not maintain, with a warning. A partition is checked for
/// itself, whatever the role may do with its parent.
#[test]
fn maintenance_skips_tables_without_maintain() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query(
        "CREATE ROLE ts_joe;
         CREATE TABLE a (i int);
         CREATE TABLE b (i int);
         CREATE TABLE p (i int) PARTITION BY LIST (i);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
         GRANT MAINTAIN ON b, p1 TO ts_joe;
         CREATE TABLE file AS SELECT oid AS rel, relfilenode AS node FROM pg_class WHERE relname IN ('a', 'b');
         SET ROLE ts_joe",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let ran = ["VACUUM a, b", "VACUUM (FULL) a, b", "VACUUM (ANALYZE) a, b", "ANALYZE a, b", "VACUUM p", "ANALYZE p"]
        .map(|sql| (sql, raw.query(sql)));
    let member = raw.query("RESET ROLE; GRANT pg_maintain TO ts_joe; SET ROLE ts_joe");
    let all = raw.query("ANALYZE a");
    // A role is global on a server, so it goes before anything can fail.
    let cleanup = raw.query("RESET ROLE; DROP OWNED BY ts_joe; DROP ROLE ts_joe");
    assert!(cleanup.errors.is_empty(), "{:?}", cleanup.errors);
    let skipped = [
        vec!["vacuum \"a\""],
        vec!["vacuum \"a\""],
        vec!["vacuum \"a\""],
        vec!["analyze \"a\""],
        vec!["vacuum \"p\"", "vacuum \"p2\""],
        vec!["analyze \"p\"", "analyze \"p2\""],
    ];
    for ((sql, r), skipped) in ran.iter().zip(skipped) {
        assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
        let want: Vec<String> = skipped.iter().map(|s| format!("permission denied to {s}, skipping it")).collect();
        assert_eq!(r.notices, want, "{sql}");
    }
    assert!(member.errors.is_empty() && all.errors.is_empty(), "{:?} {:?}", member.errors, all.errors);
    assert!(all.notices.is_empty(), "{:?}", all.notices);
    let rows = texts(
        &mut c,
        "SELECT concat_ws(' ', s.relname, vacuum_count, analyze_count, relfilenode <> node)
         FROM pg_stat_user_tables s JOIN pg_class c ON c.oid = relid LEFT JOIN file ON rel = relid
         WHERE s.relname <> 'file' ORDER BY s.relname",
    );
    let rows: Vec<String> = rows.into_iter().flatten().flatten().collect();
    assert_eq!(rows, ["a 0 1 f", "b 2 2 t", "p 0 0", "p1 1 1", "p2 0 0"]);
}

/// #929: CLUSTER without a table skips the clustered tables the role may not maintain, with a warning.
#[test]
fn cluster_skips_tables_without_maintain() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query(
        "CREATE ROLE ts_ann;
         CREATE TABLE a (i int PRIMARY KEY);
         CREATE TABLE b (i int PRIMARY KEY);
         ALTER TABLE a CLUSTER ON a_pkey;
         ALTER TABLE b CLUSTER ON b_pkey;
         GRANT MAINTAIN ON b TO ts_ann;
         CREATE TABLE file AS SELECT oid AS rel, relfilenode AS node FROM pg_class WHERE relname IN ('a', 'b');
         SET ROLE ts_ann",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let mut copied = || {
        let sql = "SELECT concat_ws(' ', relname, relfilenode <> node) FROM pg_class JOIN file ON rel = oid ORDER BY relname";
        texts(&mut c, sql).into_iter().flatten().flatten().collect::<Vec<String>>()
    };
    let r = raw.query("CLUSTER");
    let some = copied();
    let member = raw.query("RESET ROLE; GRANT pg_maintain TO ts_ann; SET ROLE ts_ann");
    let all = raw.query("CLUSTER");
    let one = raw.query("CLUSTER a");
    let every = copied();
    // A role is global on a server, so it goes before anything can fail.
    let cleanup = raw.query("RESET ROLE; DROP OWNED BY ts_ann; DROP ROLE ts_ann");
    assert!(cleanup.errors.is_empty(), "{:?}", cleanup.errors);
    assert_eq!(r.tags, ["CLUSTER"], "{:?}", r.errors);
    assert_eq!(r.notices, ["permission denied to cluster \"a\", skipping it"]);
    assert_eq!(some, ["a f", "b t"]);
    assert!(member.errors.is_empty() && all.errors.is_empty(), "{:?} {:?}", member.errors, all.errors);
    assert!(all.notices.is_empty() && one.errors.is_empty(), "{:?} {:?}", all.notices, one.errors);
    assert_eq!(every, ["a t", "b t"]);
}

/// #929: CLUSTER checks the privilege again once it has the lock, and warns then too.
#[test]
fn cluster_warns_of_a_privilege_revoked_while_it_waits() {
    let (db, mut a) = setup();
    let mut raw = RawConn::connect(&db, &mut a);
    a.batch_execute(
        "CREATE ROLE ts_eve;
         CREATE TABLE a (i int PRIMARY KEY);
         ALTER TABLE a CLUSTER ON a_pkey;
         GRANT MAINTAIN ON a TO ts_eve",
    )
    .expect("setup");
    let other = "SELECT pid FROM pg_stat_activity
        WHERE datname = current_database() AND backend_type = 'client backend' AND pid <> pg_backend_pid()";
    let pid: i32 = a.query_one(other, &[]).expect("pid").get(0);
    a.batch_execute("BEGIN; SELECT FROM a; REVOKE MAINTAIN ON a FROM ts_eve").expect("holder");
    assert!(raw.query("SET ROLE ts_eve").errors.is_empty());
    raw.send(Some(b'Q'), b"CLUSTER\0");
    wait_until_blocked(&db, pid);
    a.batch_execute("COMMIT").expect("COMMIT");
    let r = raw.reply();
    let cleanup = raw.query("RESET ROLE; DROP OWNED BY ts_eve; DROP ROLE ts_eve");
    assert!(cleanup.errors.is_empty(), "{:?}", cleanup.errors);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.notices, ["permission denied to cluster \"a\", skipping it"]);
}
