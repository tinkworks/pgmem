//! Unique indexes under concurrent transactions (#317): full, partial (`WHERE`) and expression
//! unique indexes keep one row per key however many sessions insert it at once.
//!
//! The second inserter of a key waits for the first (#318), then fails with 23505 at its
//! INSERT, or with ON CONFLICT skips or updates, on pgmem as on Postgres. The sessions start
//! together and each commits once its INSERT returns.

use crate::support::{TestDb, expect_code, message, setup, sqlstate};
use std::sync::Barrier;

const SESSIONS: usize = 8;

/// What one session saw: success, or the SQLSTATE and message of its INSERT (a failed INSERT
/// aborts the transaction, so its COMMIT only rolls back).
type Outcome = Result<(), (String, String)>;

/// Runs `stmt` in its own transaction on `SESSIONS` connections at once.
fn race(db: &TestDb, stmt: &str) -> Vec<Outcome> {
    let start = Barrier::new(SESSIONS);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..SESSIONS)
            .map(|_| {
                let start = &start;
                s.spawn(move || {
                    let mut c = db.connect();
                    c.batch_execute("BEGIN").expect("BEGIN");
                    start.wait();
                    let insert = c.batch_execute(stmt).map_err(|e| (sqlstate(&e), message(&e)));
                    c.batch_execute("COMMIT").expect("COMMIT");
                    insert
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

#[test]
fn expression_unique_keys_follow_committed_row_versions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (name text); CREATE UNIQUE INDEX u_name ON u (lower(name)); INSERT INTO u VALUES ('Ann');")
        .expect("setup and initial insert");
    c.batch_execute("UPDATE u SET name = 'Bob'; INSERT INTO u VALUES ('Ann')").expect("old key is available");
    expect_code(c.batch_execute("INSERT INTO u VALUES ('BOB')"), "23505");
}

#[test]
fn recreated_expression_unique_index_uses_new_rule_cache() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (name text); CREATE UNIQUE INDEX u_expr ON u (lower(name)); INSERT INTO u VALUES ('Ann');")
        .expect("setup and initial insert");
    c.batch_execute("DROP INDEX u_expr; CREATE UNIQUE INDEX u_expr ON u (length(name))").expect("replace index expression");
    expect_code(c.batch_execute("INSERT INTO u VALUES ('Bob')"), "23505");
}

#[test]
fn expression_keys_follow_alter_column_rewrite() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (val int); CREATE UNIQUE INDEX u_val ON u ((val + 1)); INSERT INTO u VALUES (1), (2);")
        .expect("setup and initial insert");
    c.batch_execute("ALTER TABLE u ALTER COLUMN val TYPE int USING (val * 10)").expect("rewrite values");
    expect_code(c.batch_execute("INSERT INTO u VALUES (10)"), "23505");
    c.batch_execute("INSERT INTO u VALUES (1)").expect("old key is available");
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

/// ON CONFLICT on a partial unique index keeps one row: every caller waits for the inserter,
/// then skips or updates, so all succeed.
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
    assert!(nothing.iter().chain(&update).all(Result::is_ok), "{nothing:?} {update:?}");
    assert_eq!(count(&mut c, "SELECT n::int8 FROM u"), SESSIONS as i64);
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
