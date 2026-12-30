//! Deferred constraint triggers (#406): what the corpus (`conformance/constraints/deferred_triggers.slt`)
//! cannot show, such as notices of the commit, the extended protocol and other sessions.

use crate::support::{RawConn, TestDb, expect_code, message, setup, text_value};
use postgres::Client;

fn deferred_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           RAISE NOTICE 'fired for %, % rows', NEW.id, (SELECT count(*) FROM t);
           IF NEW.id < 0 THEN RAISE EXCEPTION 'negative' USING ERRCODE = '23514'; END IF;
           RETURN NULL;
         END $$;
         CREATE CONSTRAINT TRIGGER c AFTER INSERT ON t DEFERRABLE INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn notices_of_deferred_triggers_come_with_the_commit() {
    let (db, mut c) = deferred_setup();
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.query("INSERT INTO t VALUES (1)").notices, ["fired for 1, 1 rows"]);
    assert_eq!(raw.query("BEGIN").notices, [""; 0]);
    assert_eq!(raw.query("INSERT INTO t VALUES (2), (3)").notices, [""; 0]);
    let commit = raw.query("COMMIT");
    assert_eq!(commit.notices, ["fired for 2, 3 rows", "fired for 3, 3 rows"]);
    assert_eq!((commit.tags, commit.status), (vec!["COMMIT".to_owned()], b'I'));
    // An implicit block commits after its last statement.
    assert_eq!(raw.query("INSERT INTO t VALUES (4); INSERT INTO t VALUES (5)").notices, ["fired for 4, 5 rows", "fired for 5, 5 rows"]);
    raw.query("BEGIN; INSERT INTO t VALUES (6)");
    assert_eq!(raw.query("SET CONSTRAINTS c IMMEDIATE").notices, ["fired for 6, 6 rows"]);
    assert_eq!(raw.query("COMMIT").notices, [""; 0]);
}

#[test]
fn a_failing_deferred_trigger_rolls_back_whatever_commits() {
    let (db, mut c) = deferred_setup();
    let mut raw = RawConn::connect(&db, &mut c);
    for sql in
        ["INSERT INTO t VALUES (-1)", "INSERT INTO t VALUES (1); INSERT INTO t VALUES (-1)", "BEGIN; INSERT INTO t VALUES (-1); COMMIT"]
    {
        let r = raw.query(sql);
        assert_eq!((r.errors, r.status), (vec!["23514".to_owned()], b'I'), "{sql}");
        assert_eq!(r.notices.last().map(|n| n.starts_with("fired for -1")), Some(true), "{sql}");
    }
    let r = raw.pipeline(&["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (-1)"]);
    assert_eq!((r.errors, r.status), (vec!["23514".to_owned()], b'I'));
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM t").as_deref(), Some("0"));
    // A pipeline commits at its Sync.
    let r = raw.pipeline(&["INSERT INTO t VALUES (1)", "INSERT INTO t VALUES (2)"]);
    assert_eq!(r.notices, ["fired for 1, 2 rows", "fired for 2, 2 rows"]);
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM t").as_deref(), Some("2"));
}

#[test]
fn deferred_triggers_read_what_others_committed_at_read_committed() {
    for (level, seen) in [("READ COMMITTED", "2 rows"), ("REPEATABLE READ", "1 rows")] {
        let (db, mut c) = deferred_setup();
        let mut raw = RawConn::connect(&db, &mut c);
        raw.query(&format!("BEGIN ISOLATION LEVEL {level}"));
        raw.query("INSERT INTO t VALUES (1)");
        c.batch_execute("INSERT INTO t VALUES (2)").expect("another session");
        assert_eq!(raw.query("COMMIT").notices, [format!("fired for 1, {seen}")], "{level}");
    }
}

#[test]
fn prepared_statements_and_transactions_of_a_driver() {
    let (_db, mut c) = deferred_setup();
    let mut tx = c.transaction().expect("BEGIN");
    tx.execute("INSERT INTO t VALUES ($1)", &[&-1]).expect("queued");
    let mut sp = tx.transaction().expect("SAVEPOINT");
    sp.execute("INSERT INTO t VALUES ($1)", &[&7]).expect("queued");
    sp.rollback().expect("ROLLBACK TO");
    let e = expect_code(tx.commit(), "23514");
    assert_eq!(message(&e), "negative");
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM t").as_deref(), Some("0"));
}

#[test]
fn events_of_a_dropped_trigger_are_skipped() {
    let (db, mut c) = deferred_setup();
    c.batch_execute("CREATE CONSTRAINT TRIGGER d AFTER INSERT ON t INITIALLY DEFERRED FOR EACH ROW EXECUTE FUNCTION f()").expect("second");
    let mut raw = RawConn::connect(&db, &mut c);
    raw.query("BEGIN; INSERT INTO t VALUES (1); DROP TRIGGER c ON t");
    let commit = raw.query("COMMIT");
    assert_eq!((commit.errors, commit.notices), (vec![], vec!["fired for 1, 1 rows".to_owned()]));
    raw.query("BEGIN; INSERT INTO t VALUES (2); DROP TRIGGER d ON t");
    assert_eq!(raw.query("ALTER TABLE t ADD z int").errors, ["55006"], "its events still count as pending");
}
