//! Unique indexes under concurrent transactions (#317): full, partial (`WHERE`) and expression
//! unique indexes keep one row per key however many sessions insert it at once.
//!
//! Postgres makes the second inserter of a key wait for the first, then fail with 23505 (or,
//! with ON CONFLICT, skip or update). pgmem never blocks: every insert goes through and the
//! later COMMITs fail with 23505 instead. On pgmem each session therefore inserts, waits for
//! the others to have inserted too, and only then commits, so every commit races. On Postgres
//! that wait would deadlock with the blocked inserts, so the sessions only start together.

use crate::support::{TestDb, expect_code, message, setup, sqlstate};
use std::sync::Barrier;

const SESSIONS: usize = 8;

/// What one session saw: success, or the SQLSTATE and message of its INSERT or COMMIT.
type Outcome = Result<(), (String, String)>;

/// Runs `stmt` in its own transaction on `SESSIONS` connections at once.
fn race(db: &TestDb, stmt: &str) -> Vec<Outcome> {
    let start = Barrier::new(SESSIONS);
    let inserted = Barrier::new(SESSIONS);
    let pgmem = !db.is_real_postgres();
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..SESSIONS)
            .map(|_| {
                let (start, inserted) = (&start, &inserted);
                s.spawn(move || {
                    let mut c = db.connect();
                    c.batch_execute("BEGIN").expect("BEGIN");
                    start.wait();
                    let insert = c.batch_execute(stmt);
                    if pgmem {
                        inserted.wait();
                    }
                    let commit = c.batch_execute("COMMIT");
                    insert.and(commit).map_err(|e| (sqlstate(&e), message(&e)))
                })
            })
            .collect();
        handles.into_iter().map(|h| h.join().expect("session thread")).collect()
    })
}

fn count(c: &mut postgres::Client, sql: &str) -> i64 {
    c.query_one(sql, &[]).expect("count").get(0)
}

/// Exactly one session succeeded; every other one failed with `constraint`'s unique violation.
#[track_caller]
fn assert_one_winner(outcomes: &[Outcome], constraint: &str) {
    let won = outcomes.iter().filter(|o| o.is_ok()).count();
    assert_eq!(won, 1, "one session commits: {outcomes:?}");
    let expected = format!("duplicate key value violates unique constraint \"{constraint}\"");
    for (code, msg) in outcomes.iter().filter_map(|o| o.as_ref().err()) {
        assert_eq!((code.as_str(), msg.as_str()), ("23505", expected.as_str()));
    }
}

#[test]
fn concurrent_inserts_respect_a_partial_unique_index() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (k int); CREATE UNIQUE INDEX u_k_live ON u (k) WHERE k IS NOT NULL").expect("setup");
    assert_one_winner(&race(&db, "INSERT INTO u VALUES (1)"), "u_k_live");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u WHERE k = 1"), 1);
}

#[test]
fn concurrent_inserts_respect_a_full_unique_index() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (k int); CREATE UNIQUE INDEX u_k_all ON u (k)").expect("setup");
    assert_one_winner(&race(&db, "INSERT INTO u VALUES (1)"), "u_k_all");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), 1);
}

#[test]
fn concurrent_inserts_respect_an_expression_unique_index() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (name text); CREATE UNIQUE INDEX u_lower ON u (lower(name))").expect("setup");
    assert_one_winner(&race(&db, "INSERT INTO u VALUES ('Ann')"), "u_lower");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), 1);
}

/// Rows outside the predicate are not in the index: every session commits.
#[test]
fn concurrent_inserts_outside_the_predicate_all_commit() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (k int, live bool); CREATE UNIQUE INDEX u_k_live ON u (k) WHERE live").expect("setup");
    let outcomes = race(&db, "INSERT INTO u VALUES (1, false)");
    assert!(outcomes.iter().all(Result::is_ok), "{outcomes:?}");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), SESSIONS as i64);
}

/// ON CONFLICT on a partial unique index keeps one row. Postgres makes every caller wait and
/// then skip or update, so all succeed; pgmem's losers fail at COMMIT with 23505 until writers
/// wait (#318).
#[test]
fn concurrent_on_conflict_on_a_partial_unique_index_keeps_one_row() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (k int, n int NOT NULL DEFAULT 1); CREATE UNIQUE INDEX u_k_live ON u (k) WHERE k IS NOT NULL")
        .expect("setup");
    let nothing = race(&db, "INSERT INTO u (k) VALUES (1) ON CONFLICT (k) WHERE k IS NOT NULL DO NOTHING");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), 1);
    c.batch_execute("DELETE FROM u").expect("DELETE");
    let update = race(&db, "INSERT INTO u (k) VALUES (1) ON CONFLICT (k) WHERE k IS NOT NULL DO UPDATE SET n = u.n + 1");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), 1);
    let n = count(&mut c, "SELECT n::int8 FROM u");
    if db.is_real_postgres() {
        assert!(nothing.iter().chain(&update).all(Result::is_ok), "{nothing:?} {update:?}");
        assert_eq!(n, SESSIONS as i64);
    } else {
        assert_one_winner(&nothing, "u_k_live");
        assert_one_winner(&update, "u_k_live");
        assert_eq!(n, 1);
    }
}

/// Pin: in one session a partial unique index fails the INSERT itself, with Postgres' detail,
/// and ignores rows outside its predicate.
#[test]
fn single_session_partial_unique_index_is_unchanged() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (k int, live bool); CREATE UNIQUE INDEX u_k_live ON u (k) WHERE live").expect("setup");
    c.batch_execute("INSERT INTO u VALUES (1, true), (1, false), (1, false), (NULL, true), (NULL, true)").expect("INSERT");
    let e = expect_code(c.batch_execute("INSERT INTO u VALUES (1, true)"), "23505");
    assert_eq!(message(&e), "duplicate key value violates unique constraint \"u_k_live\"");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("Key (k)=(1) already exists."));
    c.batch_execute("BEGIN; INSERT INTO u VALUES (2, true)").expect("INSERT 2");
    expect_code(c.batch_execute("INSERT INTO u VALUES (2, true)"), "23505");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.batch_execute("UPDATE u SET live = false WHERE k = 1; INSERT INTO u VALUES (1, true)").expect("key freed by the predicate");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u WHERE live"), 3);
}
