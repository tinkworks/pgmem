use crate::support::{TestDb, expect_code, message, setup, text_value};
use postgres::Client;

/// A fresh database with an `items` table and one pinned connection.
fn savepoint_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE items (id int PRIMARY KEY, label text NOT NULL)").expect("CREATE");
    (db, c)
}

fn item_count(c: &mut Client) -> usize {
    c.query("SELECT id FROM items", &[]).expect("SELECT").len()
}

#[test]
fn savepoint_rollback_to_recovers_from_poisoned_block() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("INSERT 1");
    c.batch_execute("SAVEPOINT before_dup").expect("SAVEPOINT");
    expect_code(c.execute("INSERT INTO items (id, label) VALUES (1, 'dup')", &[]), "23505");
    // Without ROLLBACK TO this would be 25P02; with it, the block recovers.
    c.batch_execute("ROLLBACK TO SAVEPOINT before_dup").expect("ROLLBACK TO");
    c.execute("INSERT INTO items (id, label) VALUES (2, 'b')", &[]).expect("INSERT after recovery");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 2, "id=1 (pre-savepoint) + id=2 (post-recovery)");
}

#[test]
fn savepoint_set_constraints_failure_aborts_and_recovers() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute(
        "CREATE TABLE parents (id int PRIMARY KEY);
         CREATE TABLE children (id int REFERENCES parents DEFERRABLE INITIALLY DEFERRED)",
    )
    .expect("deferred tables");
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT before_check").expect("SAVEPOINT");
    c.execute("INSERT INTO children (id) VALUES (1)", &[]).expect("deferred violation");
    expect_code(c.batch_execute("SET CONSTRAINTS ALL IMMEDIATE"), "23503");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK TO SAVEPOINT before_check").expect("ROLLBACK TO");
    c.execute("SELECT 1", &[]).expect("recovered after ROLLBACK TO");
    // A second failure in the same block is cleared by a plain ROLLBACK.
    expect_code(c.batch_execute("SET statement_timeout = 'bogus'"), "22023");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 1", &[]).expect("usable after ROLLBACK");
}

#[test]
fn savepoint_release_does_not_undo_work() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT s1").expect("SAVEPOINT");
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("INSERT");
    c.batch_execute("RELEASE SAVEPOINT s1").expect("RELEASE");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 1);
}

#[test]
fn savepoint_outside_tx_is_rejected() {
    let (_db, mut c) = savepoint_setup();
    expect_code(c.batch_execute("SAVEPOINT s1"), "25P01");
}

#[test]
fn savepoint_unknown_name_rejects() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    expect_code(c.batch_execute("ROLLBACK TO SAVEPOINT does_not_exist"), "3B001");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
}

#[test]
fn savepoint_release_unknown_name_aborts_block() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    let e = expect_code(c.batch_execute("RELEASE SAVEPOINT missing"), "3B001");
    assert_eq!(message(&e), "savepoint \"missing\" does not exist");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 1", &[]).expect("usable after ROLLBACK");
}

#[test]
fn savepoint_rollback_to_unknown_name_aborts_block() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    let e = expect_code(c.batch_execute("ROLLBACK TO SAVEPOINT missing"), "3B001");
    assert_eq!(message(&e), "savepoint \"missing\" does not exist");
    expect_code(c.execute("SELECT 1", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 1", &[]).expect("usable after ROLLBACK");
}

#[test]
fn savepoint_release_and_rollback_to_outside_tx_leave_session_usable() {
    let (_db, mut c) = savepoint_setup();
    let e = expect_code(c.batch_execute("RELEASE SAVEPOINT missing"), "25P01");
    assert_eq!(message(&e), "RELEASE SAVEPOINT can only be used in transaction blocks");
    c.execute("SELECT 1", &[]).expect("usable after failed RELEASE");
    let e = expect_code(c.batch_execute("ROLLBACK TO SAVEPOINT missing"), "25P01");
    assert_eq!(message(&e), "ROLLBACK TO SAVEPOINT can only be used in transaction blocks");
    c.execute("SELECT 1", &[]).expect("usable after failed ROLLBACK TO");
}

#[test]
fn savepoint_set_transaction_isolation_after_query_aborts_block() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("SELECT 1", &[]).expect("first query");
    let e = expect_code(c.batch_execute("SET TRANSACTION ISOLATION LEVEL SERIALIZABLE"), "25001");
    assert_eq!(message(&e), "SET TRANSACTION ISOLATION LEVEL must be called before any query");
    expect_code(c.execute("SELECT 2", &[]), "25P02");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.execute("SELECT 2", &[]).expect("usable after ROLLBACK");
}

#[test]
fn savepoint_rollback_to_undoes_set_transaction_read_only() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT s").expect("SAVEPOINT");
    c.batch_execute("SET TRANSACTION READ ONLY").expect("SET TRANSACTION");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    c.batch_execute("ROLLBACK TO SAVEPOINT s").expect("ROLLBACK TO");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("off"));
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("write after rollback");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 1);
}

#[test]
fn savepoint_rollback_to_keeps_read_only_set_before_savepoint() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SET TRANSACTION READ ONLY").expect("SET TRANSACTION");
    c.batch_execute("SAVEPOINT s").expect("SAVEPOINT");
    c.batch_execute("ROLLBACK TO SAVEPOINT s").expect("ROLLBACK TO");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    let e = expect_code(c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]), "25006");
    assert_eq!(message(&e), "cannot execute INSERT in a read-only transaction");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
}

#[test]
fn savepoint_nested_rollback_restores_read_only_per_savepoint() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT sp_outer").expect("SAVEPOINT sp_outer");
    c.batch_execute("SET TRANSACTION READ ONLY").expect("SET TRANSACTION");
    c.batch_execute("SAVEPOINT sp_inner").expect("SAVEPOINT sp_inner");
    c.batch_execute("ROLLBACK TO SAVEPOINT sp_inner").expect("ROLLBACK TO inner");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    c.batch_execute("ROLLBACK TO SAVEPOINT sp_outer").expect("ROLLBACK TO outer");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("off"));
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("write after outer rollback");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 1);
}

#[test]
fn savepoint_release_restores_enclosing_read_only_state() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT s").expect("SAVEPOINT");
    c.batch_execute("SET TRANSACTION READ ONLY").expect("SET TRANSACTION");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    c.batch_execute("RELEASE SAVEPOINT s").expect("RELEASE");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("off"));
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("write after release");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 1);
}

#[test]
fn savepoint_read_only_mode_changes_validate_and_recover() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN READ ONLY; SELECT 1; SAVEPOINT s").expect("setup");
    let e = expect_code(c.batch_execute("SET TRANSACTION READ WRITE"), "25001");
    assert_eq!(message(&e), "cannot set transaction read-write mode inside a read-only transaction");
    expect_code(c.batch_execute("SELECT 1"), "25P02");
    c.batch_execute("ROLLBACK TO SAVEPOINT s").expect("recover");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    c.batch_execute("RELEASE SAVEPOINT s").expect("release");
    // The earlier query still forbids read-write at top level.
    let e = expect_code(c.batch_execute("SET TRANSACTION READ WRITE"), "25001");
    assert_eq!(message(&e), "transaction read-write mode must be set before any query");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    // A subtransaction created before any query still refuses read-write...
    c.batch_execute("BEGIN READ ONLY; SAVEPOINT s").expect("setup");
    let e = expect_code(c.batch_execute("SET TRANSACTION READ WRITE"), "25001");
    assert_eq!(message(&e), "cannot set transaction read-write mode inside a read-only transaction");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    // ...but after it is released and before any query, read-write is allowed.
    c.batch_execute("BEGIN READ ONLY; SAVEPOINT s; RELEASE SAVEPOINT s; SET TRANSACTION READ WRITE").expect("allowed after release");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("off"));
    c.batch_execute("COMMIT").expect("COMMIT");
}

#[test]
fn savepoint_nested_release_restores_read_only_per_savepoint() {
    let (_db, mut c) = savepoint_setup();
    c.batch_execute("BEGIN").expect("BEGIN");
    c.batch_execute("SAVEPOINT sp_outer").expect("SAVEPOINT sp_outer");
    c.batch_execute("SET TRANSACTION READ ONLY").expect("SET TRANSACTION");
    c.batch_execute("SAVEPOINT sp_inner").expect("SAVEPOINT sp_inner");
    c.batch_execute("RELEASE SAVEPOINT sp_inner").expect("RELEASE inner");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("on"));
    c.batch_execute("RELEASE SAVEPOINT sp_outer").expect("RELEASE outer");
    assert_eq!(text_value(&mut c, "SHOW transaction_read_only").as_deref(), Some("off"));
    c.execute("INSERT INTO items (id, label) VALUES (1, 'a')", &[]).expect("write after outer release");
    c.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(item_count(&mut c), 1);
}
