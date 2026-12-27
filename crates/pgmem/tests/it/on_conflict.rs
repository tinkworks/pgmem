use crate::support::{TestDb, expect_code, setup};
use postgres::Client;

fn conflict_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int PRIMARY KEY, name text NOT NULL); INSERT INTO t (id, name) VALUES (1, 'alice');")
        .expect("setup");
    (db, c)
}

fn name_of(c: &mut Client, id: i32) -> String {
    c.query_one("SELECT name FROM t WHERE id = $1", &[&id]).expect("readback").get(0)
}

fn count(c: &mut Client) -> i64 {
    c.query_one("SELECT count(*) FROM t", &[]).expect("count").get(0)
}

#[test]
fn on_conflict_do_nothing_skips() {
    let (_db, mut c) = conflict_setup();
    let n = c.execute("INSERT INTO t (id, name) VALUES (1, 'duplicate') ON CONFLICT (id) DO NOTHING", &[]).expect("upsert");
    assert_eq!(n, 0);
    assert_eq!(name_of(&mut c, 1), "alice");
}

#[test]
fn on_conflict_do_nothing_inserts_new() {
    let (_db, mut c) = conflict_setup();
    let n = c.execute("INSERT INTO t (id, name) VALUES (2, 'bob') ON CONFLICT (id) DO NOTHING", &[]).expect("insert");
    assert_eq!(n, 1);
}

#[test]
fn on_conflict_do_nothing_mixed_batch() {
    let (_db, mut c) = conflict_setup();
    let n = c.execute("INSERT INTO t (id, name) VALUES (1, 'dup'), (3, 'carol') ON CONFLICT (id) DO NOTHING", &[]).expect("upsert");
    assert_eq!(n, 1);
    assert_eq!(count(&mut c), 2, "alice, carol");
}

#[test]
fn on_conflict_do_update_excluded() {
    let (_db, mut c) = conflict_setup();
    let n = c
        .execute("INSERT INTO t (id, name) VALUES (1, 'updated') ON CONFLICT (id) DO UPDATE SET name = excluded.name", &[])
        .expect("upsert");
    assert_eq!(n, 1);
    assert_eq!(name_of(&mut c, 1), "updated");
}

#[test]
fn on_conflict_do_update_references_existing() {
    let (_db, mut c) = conflict_setup();
    // Deviation from pgmem-go: Go expected an unqualified `name` to resolve to the existing row;
    // Postgres rejects it as ambiguous (42702) because both `t` and `excluded` are in scope.
    let ambiguous = "INSERT INTO t (id, name) VALUES (1, 'bob') ON CONFLICT (id) DO UPDATE SET name = name || ' / ' || excluded.name";
    expect_code(c.execute(ambiguous, &[]), "42702");
    c.execute("INSERT INTO t (id, name) VALUES (1, 'bob') ON CONFLICT (id) DO UPDATE SET name = t.name || ' / ' || excluded.name", &[])
        .expect("upsert");
    assert_eq!(name_of(&mut c, 1), "alice / bob");
}

#[test]
fn on_conflict_do_update_returning() {
    let (_db, mut c) = conflict_setup();
    let row = c
        .query_one(
            "INSERT INTO t (id, name) VALUES (1, 'changed') ON CONFLICT (id) DO UPDATE SET name = excluded.name RETURNING id, name",
            &[],
        )
        .expect("query");
    let (id, name): (i32, String) = (row.get(0), row.get(1));
    assert_eq!((id, name.as_str()), (1, "changed"));
}

#[test]
fn on_conflict_do_update_new_row_still_inserts() {
    let (_db, mut c) = conflict_setup();
    let n =
        c.execute("INSERT INTO t (id, name) VALUES (5, 'new') ON CONFLICT (id) DO UPDATE SET name = excluded.name", &[]).expect("insert");
    assert_eq!(n, 1);
    assert_eq!(count(&mut c), 2, "alice + new");
}

#[test]
fn on_conflict_returning_only_for_actual_inserts() {
    let (_db, mut c) = conflict_setup();
    let rows = c.query("INSERT INTO t (id, name) VALUES (1, 'dup') ON CONFLICT (id) DO NOTHING RETURNING id", &[]).expect("query");
    assert!(rows.is_empty(), "got a RETURNING row for a skipped conflict");
}

/// The proposed row's constraints are checked before the conflict is looked for (#492).
#[test]
fn on_conflict_checks_the_proposed_row_first() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, v text NOT NULL, n int CONSTRAINT n_positive CHECK (n > 0));
         INSERT INTO t VALUES (1, 'a', 1);",
    )
    .expect("setup");
    for action in ["DO NOTHING", "(id) DO NOTHING", "(id) DO UPDATE SET v = 'b'", "(id) DO UPDATE SET v = 'b' WHERE false"] {
        let err = c.execute(&format!("INSERT INTO t VALUES (1, NULL, 1) ON CONFLICT {action}"), &[]).expect_err(action);
        let err = err.as_db_error().expect("db error");
        assert_eq!(err.code().code(), "23502", "{action}");
        assert_eq!(err.message(), "null value in column \"v\" of relation \"t\" violates not-null constraint");
        assert_eq!(err.detail(), Some("Failing row contains (1, null, 1)."));

        let err = c.execute(&format!("INSERT INTO t VALUES (1, 'x', -1) ON CONFLICT {action}"), &[]).expect_err(action);
        let err = err.as_db_error().expect("db error");
        assert_eq!(err.code().code(), "23514", "{action}");
        assert_eq!(err.message(), "new row for relation \"t\" violates check constraint \"n_positive\"");
        assert_eq!(err.detail(), Some("Failing row contains (1, x, -1)."));
    }
    // Also when the row it clashes with comes from the same statement.
    expect_code(c.execute("INSERT INTO t VALUES (2, 'x', 1), (2, 'y', -1) ON CONFLICT DO NOTHING", &[]), "23514");
    let row = c.query_one("SELECT v, n, (SELECT count(*) FROM t) FROM t", &[]).expect("unchanged");
    assert_eq!((row.get::<_, String>(0), row.get::<_, i32>(1), row.get::<_, i64>(2)), ("a".into(), 1, 1));
}

/// So are the bounds of a partition that is the statement's target.
#[test]
fn on_conflict_checks_partition_bounds_first() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int, k int) PARTITION BY RANGE (k);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         CREATE UNIQUE INDEX p1_id ON p1 (id);
         INSERT INTO p1 VALUES (1, 1);",
    )
    .expect("setup");
    for action in ["DO NOTHING", "(id) DO UPDATE SET k = 2"] {
        let err = c.execute(&format!("INSERT INTO p1 VALUES (1, 50) ON CONFLICT {action}"), &[]).expect_err(action);
        let err = err.as_db_error().expect("db error");
        assert_eq!(err.code().code(), "23514", "{action}");
        assert_eq!(err.message(), "new row for relation \"p1\" violates partition constraint");
    }
}
