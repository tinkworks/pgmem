//! `pg_stat_xact_user_tables` and `pg_stat_user_tables` between sessions (#503). What each statement
//! counts is in `conformance/ddl/table_rewrites.slt` and `conformance/catalog/table_statistics.slt`.

use crate::row_lock_waits::spawn;
use crate::support::setup;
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
