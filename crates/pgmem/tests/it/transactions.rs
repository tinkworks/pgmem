use crate::support::{RawConn, TestDb, expect_code, setup};
use postgres::Client;

/// A fresh database with an `accounts` table and one pinned connection.
fn txn_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE accounts (id int PRIMARY KEY, name text NOT NULL)").expect("CREATE");
    (db, c)
}

fn count_accounts(c: &mut Client) -> usize {
    c.query("SELECT id FROM accounts", &[]).expect("SELECT").len()
}

#[test]
fn txn_rollback_undoes_insert() {
    let (_db, mut c) = txn_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("INSERT INTO accounts (id, name) VALUES (1, 'alice')", &[]).expect("INSERT");
    assert_eq!(count_accounts(&mut c), 1, "in-tx count");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(count_accounts(&mut c), 0, "post-rollback count");
}

#[test]
fn txn_commit_persists_insert() {
    let (_db, mut c) = txn_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("INSERT INTO accounts (id, name) VALUES (1, 'alice')", &[]).expect("INSERT");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(count_accounts(&mut c), 1, "post-commit count");
}

#[test]
fn txn_aborted_state_poisons_block() {
    let (_db, mut c) = txn_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("INSERT INTO accounts (id, name) VALUES (1, 'alice')", &[]).expect("first INSERT");
    expect_code(c.execute("INSERT INTO accounts (id, name) VALUES (1, 'alice-clone')", &[]), "23505");
    expect_code(c.execute("INSERT INTO accounts (id, name) VALUES (2, 'bob')", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("INSERT INTO accounts (id, name) VALUES (2, 'bob')", &[]).expect("post-rollback INSERT");
    assert_eq!(count_accounts(&mut c), 1, "only bob: the first txn's alice was rolled back");
}

#[test]
fn txn_failed_set_aborts_block() {
    let (_db, mut c) = txn_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    expect_code(c.batch_execute("SET statement_timeout = 'bogus'"), "22023");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 1", &[]).expect("post-rollback SELECT");
}

#[test]
fn txn_failed_set_outside_block_leaves_session_usable() {
    let (_db, mut c) = txn_setup();
    expect_code(c.batch_execute("SET statement_timeout = 'bogus'"), "22023");
    c.execute("SELECT 1", &[]).expect("SELECT after failed autocommit SET");
    c.batch_execute("BEGIN").expect("BEGIN still works");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
}

#[test]
fn txn_failed_lock_missing_table_aborts_block() {
    let (_db, mut c) = txn_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    expect_code(c.batch_execute("LOCK TABLE missing IN ACCESS EXCLUSIVE MODE"), "42P01");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 1", &[]).expect("post-rollback SELECT");
}

#[test]
fn txn_failed_lock_outside_block_leaves_session_usable() {
    let (_db, mut c) = txn_setup();
    expect_code(c.batch_execute("LOCK TABLE missing"), "25P01");
    c.execute("SELECT 1", &[]).expect("SELECT after failed LOCK outside block");
}

#[test]
fn txn_failed_set_in_implicit_batch_does_not_poison_session() {
    let (db, mut c) = txn_setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let (tags, errors) = raw.simple_query("SELECT 1; SET statement_timeout = 'bogus'; SELECT 2");
    assert_eq!(tags, vec!["SELECT 1".to_owned()]);
    assert_eq!(errors, vec!["22023".to_owned()]);
    let (tags, errors) = raw.simple_query("SELECT 1");
    assert!(errors.is_empty(), "session poisoned: {errors:?}");
    assert_eq!(tags, vec!["SELECT 1".to_owned()]);
}

#[test]
fn txn_failed_savepoint_control_in_implicit_batch_does_not_poison_session() {
    let (db, mut c) = txn_setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let (tags, errors) = raw.simple_query("ROLLBACK TO SAVEPOINT missing; SELECT 1");
    assert!(tags.is_empty(), "batch continued after error: {tags:?}");
    assert_eq!(errors, vec!["25P01".to_owned()]);
    let (tags, errors) = raw.simple_query("SELECT 1");
    assert!(errors.is_empty(), "session poisoned: {errors:?}");
    assert_eq!(tags, vec!["SELECT 1".to_owned()]);
}

#[test]
fn txn_commit_after_error_acts_as_rollback() {
    let (db, mut c) = txn_setup();
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.simple_query("BEGIN"), (vec!["BEGIN".to_owned()], vec![]));
    assert_eq!(raw.simple_query("INSERT INTO accounts (id, name) VALUES (1, 'alice')").1, Vec::<String>::new());
    // Poisons the transaction.
    assert_eq!(raw.simple_query("INSERT INTO accounts (id, name) VALUES (1, 'dup')").1, vec!["23505".to_owned()]);
    let (tags, errors) = raw.simple_query("COMMIT");
    assert!(errors.is_empty(), "COMMIT errored: {errors:?}");
    assert_eq!(tags, vec!["ROLLBACK".to_owned()], "CommandComplete tag");
    assert_eq!(count_accounts(&mut c), 0, "commit-after-error must roll back");
}

#[test]
fn txn_implicit_autocommit() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE bare (n int NOT NULL)").expect("CREATE");
    c.execute("INSERT INTO bare (n) VALUES (1), (2), (3)", &[]).expect("INSERT");
    // A different connection sees the rows, so they were committed.
    let mut other = db.connect();
    let rows = other.query("SELECT n FROM bare", &[]).expect("SELECT");
    let mut got: Vec<i32> = rows.iter().map(|r| r.get(0)).collect();
    got.sort_unstable();
    assert_eq!(got, vec![1, 2, 3]);
}

const SHOW_MODES: &str = "SHOW transaction_isolation; SHOW transaction_read_only; SHOW transaction_deferrable";

/// The isolation level, READ ONLY and DEFERRABLE that `SHOW_MODES`, run after `sql` in one simple query, prints.
fn modes_after(raw: &mut RawConn, sql: &str) -> Vec<String> {
    let r = raw.query(&format!("{sql}; {SHOW_MODES}"));
    assert_eq!(r.errors, Vec::<String>::new(), "{sql}");
    let shown = r.values.len() - 3;
    r.values.into_iter().skip(shown).map(Option::unwrap_or_default).collect()
}

/// Runs `sql` in a new session: the modes shown after it, in the same simple query.
fn modes_in_new_session(sql: &str) -> Vec<String> {
    let (db, mut c) = setup();
    modes_after(&mut RawConn::connect(&db, &mut c), sql)
}

#[test]
fn deferrable_in_begin_and_set_transaction() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    for (sql, expected) in [
        ("BEGIN ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE", ["serializable", "on", "on"]),
        ("BEGIN ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE", ["serializable", "on", "on"]),
        ("BEGIN TRANSACTION NOT DEFERRABLE", ["read committed", "off", "off"]),
        ("START TRANSACTION NOT DEFERRABLE, READ ONLY, DEFERRABLE", ["read committed", "on", "on"]),
        ("BEGIN; SET TRANSACTION ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE", ["serializable", "on", "on"]),
        ("BEGIN DEFERRABLE; SET TRANSACTION NOT DEFERRABLE", ["read committed", "off", "off"]),
        ("BEGIN ISOLATION LEVEL SERIALIZABLE, DEFERRABLE; COMMIT AND CHAIN", ["serializable", "off", "on"]),
    ] {
        assert_eq!(modes_after(&mut raw, sql), expected, "{sql}");
        assert_eq!(modes_after(&mut raw, "ROLLBACK"), ["read committed", "off", "off"], "after {sql}");
    }
}

#[test]
fn deferrable_transaction_through_the_driver() {
    let (_db, mut c) = setup();
    let mut t = c
        .build_transaction()
        .isolation_level(postgres::IsolationLevel::Serializable)
        .read_only(true)
        .deferrable(true)
        .start()
        .expect("start");
    let on: String = t.query_one("SELECT current_setting('transaction_deferrable')", &[]).expect("current_setting").get(0);
    assert_eq!(on, "on");
    t.commit().expect("commit");
}

#[test]
fn deferrable_is_set_before_the_first_query() {
    let (_db, mut c) = setup();
    for (sql, message) in [
        ("BEGIN; SELECT 1; SET TRANSACTION NOT DEFERRABLE", "SET TRANSACTION [NOT] DEFERRABLE must be called before any query"),
        ("BEGIN; SELECT 1; SET transaction_deferrable = on", "SET TRANSACTION [NOT] DEFERRABLE must be called before any query"),
        (
            "BEGIN; SELECT set_config('transaction_deferrable', 'on', true)",
            "SET TRANSACTION [NOT] DEFERRABLE must be called before any query",
        ),
        ("BEGIN; SAVEPOINT a; SET TRANSACTION DEFERRABLE", "SET TRANSACTION [NOT] DEFERRABLE cannot be called within a subtransaction"),
    ] {
        let e = expect_code(c.batch_execute(sql), "25001");
        assert_eq!(crate::support::message(&e), message, "{sql}");
        c.batch_execute("ROLLBACK").expect("ROLLBACK");
    }
    for sql in [
        "BEGIN DEFERRABLE,",
        "BEGIN NOT READ ONLY",
        "SET TRANSACTION",
        "SET TRANSACTION ISOLATION LEVEL SNAPSHOT",
        "SET LOCAL TRANSACTION FOO",
        "SET SESSION TRANSACTION FOO",
        "SET SESSION CHARACTERISTICS AS TRANSACTION FOO",
        "SET SESSION CHARACTERISTICS AS TRANSACTION",
        "SET SESSION CHARACTERISTICS FOO",
    ] {
        expect_code(c.batch_execute(sql), "42601");
    }
}

#[test]
fn session_characteristics_set_every_default() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    raw.query("SET SESSION CHARACTERISTICS AS TRANSACTION ISOLATION LEVEL SERIALIZABLE READ ONLY DEFERRABLE");
    assert_eq!(modes_after(&mut raw, "SELECT 1"), ["serializable", "on", "on"]);
}

const SET_DEFAULTS: &str = "SET default_transaction_isolation = 'serializable'; SET default_transaction_read_only = on; \
     SET default_transaction_deferrable = on";

#[test]
fn implicit_block_keeps_the_modes_it_started_with() {
    let old = ["read committed", "off", "off"];
    let new = ["serializable", "on", "on"];
    for (sql, expected) in [
        (SET_DEFAULTS.to_owned(), old),
        (format!("{SET_DEFAULTS}; BEGIN"), old),
        (format!("{SET_DEFAULTS}; SELECT 1; BEGIN"), old),
        // COMMIT ends the block; the next statement starts another one.
        (format!("{SET_DEFAULTS}; COMMIT; BEGIN"), new),
        (format!("SELECT 1; COMMIT; {SET_DEFAULTS}; BEGIN"), old),
        (format!("BEGIN; COMMIT; {SET_DEFAULTS}; BEGIN"), old),
        // What is set for the implicit block holds after BEGIN.
        ("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE, READ ONLY, DEFERRABLE; BEGIN".to_owned(), new),
    ] {
        assert_eq!(modes_in_new_session(&sql), expected, "{sql}");
    }
}

#[test]
fn defaults_hold_from_the_next_query_on() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    raw.query(SET_DEFAULTS);
    assert_eq!(raw.query("SHOW transaction_isolation").values, [Some("serializable".to_owned())]);
    assert_eq!(raw.query("SHOW transaction_read_only").values, [Some("on".to_owned())]);
    assert_eq!(modes_after(&mut raw, "BEGIN"), ["serializable", "on", "on"]);
}

#[test]
fn pipeline_keeps_the_isolation_it_started_with() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.pipeline(&["SET default_transaction_isolation = 'serializable'", "BEGIN", "SHOW transaction_isolation", "COMMIT"]);
    assert_eq!((r.errors, r.values), (vec![], vec![Some("read committed".to_owned())]));
    assert_eq!(raw.query("SHOW transaction_isolation").values, [Some("serializable".to_owned())]);
}

#[test]
fn statements_after_commit_in_a_batch_share_an_implicit_block() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("CREATE TABLE");
    expect_code(c.batch_execute("BEGIN; INSERT INTO t VALUES (1); COMMIT; INSERT INTO t VALUES (2); SELECT 1/0"), "22012");
    let ids: Vec<i32> = c.query("SELECT id FROM t", &[]).expect("SELECT").iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, [1]);
}

#[test]
fn refused_begin_rolls_back_the_implicit_transaction() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int)").expect("CREATE TABLE");
    let mut raw = RawConn::connect(&db, &mut c);
    for begin in ["BEGIN DEFERRABLE", "BEGIN ISOLATION LEVEL SERIALIZABLE"] {
        let simple = raw.query(&format!("INSERT INTO t VALUES (1); {begin}"));
        assert_eq!((simple.errors, simple.status), (vec!["25001".to_owned()], b'I'), "simple query: {begin}");
        let pipeline = raw.pipeline(&["INSERT INTO t VALUES (2)", begin]);
        assert_eq!((pipeline.errors, pipeline.status), (vec!["25001".to_owned()], b'I'), "pipeline: {begin}");
        // The session is out of the transaction: this commits by itself.
        assert_eq!(raw.query("INSERT INTO t VALUES (3)").status, b'I', "after {begin}");
        let ids: Vec<i32> = c.query("SELECT id FROM t", &[]).expect("SELECT").iter().map(|r| r.get(0)).collect();
        assert_eq!(ids, [3], "{begin}");
        c.batch_execute("TRUNCATE t").expect("TRUNCATE");
    }
}
