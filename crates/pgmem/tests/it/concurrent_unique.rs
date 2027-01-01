//! Unique indexes under concurrent transactions (#317): full, partial (`WHERE`) and expression
//! unique indexes keep one row per key however many sessions insert it at once.
//!
//! The second inserter of a key waits for the first (#318), then fails with 23505 at its
//! INSERT, or with ON CONFLICT skips or updates, on pgmem as on Postgres. The sessions start
//! together and each commits once its INSERT returns.

use crate::row_lock_waits::spawn;
use crate::support::{TestDb, expect_code, message, setup, sqlstate};
use postgres::Client;
use std::sync::Barrier;

const SESSIONS: usize = 8;

/// What one session saw: success, or the SQLSTATE and message of its INSERT (a failed INSERT
/// aborts the transaction, so its COMMIT only rolls back).
type Outcome = Result<(), (String, String)>;

/// Runs `stmt` in its own transaction on `SESSIONS` connections at once.
fn race(db: &TestDb, stmt: &str) -> Vec<Outcome> {
    race_with(db, |c, _, start| {
        c.batch_execute("BEGIN").expect("BEGIN");
        start.wait();
        let outcome = c.batch_execute(stmt);
        c.batch_execute("COMMIT").expect("COMMIT");
        outcome
    })
}

/// Runs `session` on `SESSIONS` connections at once, with the session's number (from 0) and the
/// barrier it waits at before the statement that races.
fn race_with(db: &TestDb, session: impl Fn(&mut Client, usize, &Barrier) -> Result<(), postgres::Error> + Sync) -> Vec<Outcome> {
    let start = Barrier::new(SESSIONS);
    std::thread::scope(|s| {
        let handles: Vec<_> = (0..SESSIONS)
            .map(|i| {
                let (start, session) = (&start, &session);
                s.spawn(move || session(&mut db.connect(), i, start).map_err(|e| (sqlstate(&e), message(&e))))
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

/// Keys of `bpchar` that differ only in their trailing spaces are one key (#913).
#[test]
fn concurrent_inserts_of_a_padded_key_keep_one_row() {
    for index in ["ON u (k)", "ON u (k) WHERE k IS NOT NULL", "ON u ((CASE WHEN k > '' THEN k END))"] {
        let (db, mut c) = setup();
        c.batch_execute(&format!("CREATE TABLE u (k bpchar); CREATE UNIQUE INDEX u_padded {index}")).expect("setup");
        let outcomes = race_with(&db, |c, i, start| {
            c.batch_execute("BEGIN").expect("BEGIN");
            start.wait();
            let outcome = c.batch_execute(&format!("INSERT INTO u VALUES ('a{}')", " ".repeat(i)));
            c.batch_execute("COMMIT").expect("COMMIT");
            outcome
        });
        assert_one_winner(&outcomes, "u_padded");
        assert_eq!(count(&mut c, "SELECT count(*) FROM u"), 1, "{index}");
    }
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

/// A full, a partial and an expression unique index `u_key` on `u`. In each, two rows with
/// `live` set and the same `k` have the same key.
const INDEXES: [&str; 3] =
    ["CREATE UNIQUE INDEX u_key ON u (k)", "CREATE UNIQUE INDEX u_key ON u (k) WHERE live", "CREATE UNIQUE INDEX u_key ON u (lower(k))"];

/// A database with the table `u` and `index` on it.
fn keyed(index: &str) -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE u (id int, k text, live bool NOT NULL DEFAULT true)").expect("table");
    c.batch_execute(index).expect(index);
    (db, c)
}

/// The ids of the rows of `u`, in order.
fn ids(c: &mut Client) -> Vec<i32> {
    crate::row_lock_waits::ints(c, "SELECT id FROM u ORDER BY id")
}

/// `waiter` waits for a transaction that ran `holder`, and returns `expected` once that
/// transaction has run `end`.
#[track_caller]
fn released_by(db: &TestDb, a: &mut Client, holder: &str, waiter: &'static str, end: &str, expected: Result<Vec<i32>, &str>) {
    a.batch_execute("BEGIN").expect("BEGIN");
    a.batch_execute(holder).expect(holder);
    let w = spawn(db.connect(), waiter);
    w.assert_waiting(db);
    a.batch_execute(end).expect(end);
    assert_eq!(w.outcome(), expected.map_err(str::to_owned), "{waiter} after {holder}; {end}");
    w.join();
}

/// #326: rows that were outside the index race into it by UPDATE.
#[test]
fn concurrent_updates_into_the_predicate_keep_one_row() {
    let (db, mut c) = keyed(INDEXES[1]);
    c.batch_execute("INSERT INTO u SELECT i, 'a', false FROM generate_series(0, 7) i").expect("rows outside the predicate");
    let outcomes = race_with(&db, |c, i, start| {
        c.batch_execute("BEGIN").expect("BEGIN");
        start.wait();
        let update = c.batch_execute(&format!("UPDATE u SET live = true WHERE id = {i}"));
        c.batch_execute("COMMIT").expect("COMMIT");
        update
    });
    assert_one_winner(&outcomes, "u_key");
    assert_eq!(count(&mut c, "SELECT count(*) FROM u WHERE live"), 1);
    assert_eq!(count(&mut c, "SELECT count(*) FROM u"), SESSIONS as i64);
}

#[test]
fn an_update_into_the_predicate_holds_up_the_same_key_until_it_ends() {
    const UPDATE: &str = "UPDATE u SET live = true WHERE id = 2 RETURNING id";
    const INSERT: &str = "INSERT INTO u VALUES (3, 'a', true) RETURNING id";
    for (waiter, id) in [(UPDATE, 2), (INSERT, 3)] {
        for (end, expected) in [("COMMIT", Err("23505")), ("ROLLBACK", Ok(vec![id]))] {
            let (db, mut a) = keyed(INDEXES[1]);
            a.batch_execute("INSERT INTO u VALUES (1, 'a', false), (2, 'a', false)").expect("rows outside the predicate");
            released_by(&db, &mut a, "UPDATE u SET live = true WHERE id = 1", waiter, end, expected);
            assert_eq!(count(&mut a, "SELECT count(*) FROM u WHERE live"), 1);
        }
    }
}

/// The key a DELETE frees, or an UPDATE that moves the row out of the predicate, is another
/// session's once that commits.
#[test]
fn a_freed_key_is_taken_once_the_holder_commits() {
    const INSERT: &str = "INSERT INTO u VALUES (2, 'a') RETURNING id";
    let delete = "DELETE FROM u WHERE id = 1";
    let cases = INDEXES.map(|index| (index, delete)).into_iter().chain([(INDEXES[1], "UPDATE u SET live = false WHERE id = 1")]);
    for (index, holder) in cases {
        for (end, expected) in [("COMMIT", Ok(vec![2])), ("ROLLBACK", Err("23505"))] {
            let (db, mut a) = keyed(index);
            a.batch_execute("INSERT INTO u VALUES (1, 'a')").expect("row");
            released_by(&db, &mut a, holder, INSERT, end, expected);
            assert_eq!(count(&mut a, "SELECT count(*) FROM u WHERE live"), 1, "{index}: {holder}; {end}");
        }
    }
}

/// DELETE then INSERT of the same key in one transaction: the key is never free for another
/// session, whether the new row commits or the old one comes back.
#[test]
fn a_key_deleted_and_inserted_again_is_not_free() {
    for index in INDEXES {
        for (end, kept) in [("COMMIT", 2), ("ROLLBACK", 1)] {
            let (db, mut a) = keyed(index);
            a.batch_execute("INSERT INTO u VALUES (1, 'a')").expect("row");
            let replace = "DELETE FROM u WHERE k = 'a'; INSERT INTO u VALUES (2, 'a')";
            released_by(&db, &mut a, replace, "INSERT INTO u VALUES (3, 'a') RETURNING id", end, Err("23505"));
            assert_eq!(ids(&mut a), [kept], "{index}; {end}");
        }
    }
}

/// Every session replaces the row. One that starts after another's COMMIT deletes that one's row,
/// so more than one can succeed; the others meet a row their DELETE did not see.
#[test]
fn concurrent_delete_then_insert_keeps_one_row() {
    for index in INDEXES {
        let (db, mut c) = keyed(index);
        c.batch_execute("INSERT INTO u VALUES (1, 'a')").expect("row");
        let outcomes = race(&db, "DELETE FROM u WHERE k = 'a'; INSERT INTO u VALUES (2, 'a')");
        assert!(outcomes.iter().any(Result::is_ok), "{index}: {outcomes:?}");
        assert!(outcomes.iter().filter_map(|o| o.as_ref().err()).all(|(code, _)| code == "23505"), "{index}: {outcomes:?}");
        assert_eq!(ids(&mut c), [2], "{index}");
    }
}

/// A rollback to a savepoint gives the key up at once, before its transaction ends.
#[test]
fn rollback_to_a_savepoint_frees_the_key() {
    for index in INDEXES {
        let (db, mut a) = keyed(index);
        let insert = "SAVEPOINT s; INSERT INTO u VALUES (1, 'a')";
        released_by(&db, &mut a, insert, "INSERT INTO u VALUES (2, 'a') RETURNING id", "ROLLBACK TO s", Ok(vec![2]));
        // Still in its transaction, `a` now meets the other session's row.
        expect_code(a.batch_execute("INSERT INTO u VALUES (3, 'a')"), "23505");
        a.batch_execute("ROLLBACK TO s; INSERT INTO u VALUES (4, 'b'); COMMIT").expect("another key");
        assert_eq!(ids(&mut a), [2, 4], "{index}");
    }
}

/// A key inserted before the savepoint, or after a rollback to it, stays taken.
#[test]
fn rollback_to_a_savepoint_keeps_the_other_keys_of_the_transaction() {
    for index in INDEXES {
        for holder in [
            "INSERT INTO u VALUES (1, 'a'); SAVEPOINT s; INSERT INTO u VALUES (5, 'b'); ROLLBACK TO s",
            "SAVEPOINT s; INSERT INTO u VALUES (5, 'a'); ROLLBACK TO s; INSERT INTO u VALUES (1, 'a')",
        ] {
            let (db, mut a) = keyed(index);
            released_by(&db, &mut a, holder, "INSERT INTO u VALUES (2, 'a') RETURNING id", "COMMIT", Err("23505"));
            assert_eq!(ids(&mut a), [1], "{index}: {holder}");
        }
    }
}

#[test]
fn concurrent_inserts_after_a_rollback_to_a_savepoint_keep_one_row() {
    for index in INDEXES {
        let (db, mut c) = keyed(index);
        let insert = "INSERT INTO u VALUES (1, 'a')";
        assert_one_winner(&race(&db, &format!("SAVEPOINT s; {insert}; ROLLBACK TO s; {insert}")), "u_key");
        assert_eq!(ids(&mut c), [1], "{index}");
    }
}

/// Without a transaction block the commit is part of the statement: at its end in the simple
/// protocol, at Sync in the extended one.
#[test]
fn concurrent_autocommit_inserts_keep_one_row() {
    const INSERT: &str = "INSERT INTO u VALUES (1, 'a')";
    for index in INDEXES {
        for extended in [false, true] {
            let (db, mut c) = keyed(index);
            let outcomes = race_with(&db, |c, _, start| {
                start.wait();
                if extended { c.execute(INSERT, &[]).map(drop) } else { c.batch_execute(INSERT) }
            });
            assert_one_winner(&outcomes, "u_key");
            assert_eq!(ids(&mut c), [1], "{index}, extended: {extended}");
        }
    }
}

/// An autocommit INSERT waits for a transaction block that holds its key.
#[test]
fn an_autocommit_insert_waits_for_a_transaction_block() {
    const INSERT: &str = "INSERT INTO u VALUES (2, 'a') RETURNING id";
    for index in INDEXES {
        for (end, expected, kept) in [("COMMIT", Err("23505"), 1), ("ROLLBACK", Ok(vec![2]), 2)] {
            let (db, mut a) = keyed(index);
            released_by(&db, &mut a, "INSERT INTO u VALUES (1, 'a')", INSERT, end, expected);
            assert_eq!(ids(&mut a), [kept], "{index}; {end}");
        }
    }
}
