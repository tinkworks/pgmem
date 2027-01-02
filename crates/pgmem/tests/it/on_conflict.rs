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

/// `sql` fails because `constraint` is deferrable.
fn refuses_deferrable(c: &mut Client, sql: &str, constraint: &str) {
    let err = c.execute(sql, &[]).expect_err(sql);
    let err = err.as_db_error().expect("db error");
    assert_eq!(err.code().code(), "55000", "{sql}");
    assert_eq!(err.message(), "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters");
    assert_eq!(err.constraint(), Some(constraint), "{sql}");
}

/// #461: a deferrable constraint is no arbiter, named, inferred or found by a bare DO NOTHING.
#[test]
fn on_conflict_refuses_deferrable_constraints() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE e (id int UNIQUE DEFERRABLE);
         CREATE TABLE x (r int4range, CONSTRAINT x_r EXCLUDE USING gist (r WITH &&) DEFERRABLE);
         CREATE TABLE p (id int, UNIQUE (id) DEFERRABLE) PARTITION BY RANGE (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);",
    )
    .expect("setup");
    let clauses = ["DO NOTHING", "(id) DO NOTHING", "(id) DO UPDATE SET id = 2"];
    for clause in clauses.into_iter().chain(["ON CONSTRAINT e_id_key DO NOTHING"]) {
        refuses_deferrable(&mut c, &format!("INSERT INTO e VALUES (1) ON CONFLICT {clause}"), "e_id_key");
        // Only a row gets there.
        let none = c.execute(&format!("INSERT INTO e SELECT 1 WHERE false ON CONFLICT {clause}"), &[]).expect(clause);
        assert_eq!(none, 0);
    }
    refuses_deferrable(&mut c, "INSERT INTO e VALUES (NULL) ON CONFLICT DO NOTHING", "e_id_key");
    for clause in clauses {
        refuses_deferrable(&mut c, &format!("INSERT INTO p VALUES (1) ON CONFLICT {clause}"), "p1_id_key");
    }
    refuses_deferrable(&mut c, "INSERT INTO x VALUES ('[1,2)') ON CONFLICT DO NOTHING", "x_r");
}

/// The arbiters of an insert through a partitioned table are the partition's indexes below that
/// table's, not those the partition has of its own.
#[test]
fn on_conflict_through_a_partitioned_table_ignores_a_partitions_own_constraint() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int UNIQUE, v int) PARTITION BY RANGE (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES FROM (0) TO (10);
         ALTER TABLE p1 ADD CONSTRAINT extra UNIQUE (id) DEFERRABLE;
         CREATE TABLE m PARTITION OF p FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (id);
         ALTER TABLE m ADD CONSTRAINT m_extra UNIQUE (id) DEFERRABLE;
         CREATE TABLE m1 PARTITION OF m FOR VALUES FROM (10) TO (20);",
    )
    .expect("setup");
    for id in [1, 11] {
        for (clause, first, again) in
            [("(id) DO NOTHING", 1, 0), ("(id) DO UPDATE SET v = 2", 1, 1), ("ON CONSTRAINT p_id_key DO NOTHING", 1, 0)]
        {
            let sql = format!("INSERT INTO p VALUES ({id}, 1) ON CONFLICT {clause}");
            assert_eq!(c.execute(&sql, &[]).expect(&sql), first, "{sql}");
            assert_eq!(c.execute(&sql, &[]).expect(&sql), again, "{sql}, again");
            c.batch_execute("TRUNCATE p").expect("truncate");
        }
    }
    // Every index of the partition is an arbiter without a target, and when it is the target itself.
    refuses_deferrable(&mut c, "INSERT INTO p VALUES (1) ON CONFLICT DO NOTHING", "extra");
    refuses_deferrable(&mut c, "INSERT INTO p1 VALUES (1) ON CONFLICT (id) DO NOTHING", "extra");
    // `m`'s constraint is an arbiter of an insert through `m`, not through `p`.
    refuses_deferrable(&mut c, "INSERT INTO m VALUES (11) ON CONFLICT (id) DO NOTHING", "m1_id_key1");
}

/// The arbiters are tried in the order of their OIDs, so a row that clashes with one before the
/// deferrable constraint is skipped or updated.
#[test]
fn on_conflict_tries_arbiters_before_a_deferrable_one() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE late (x int PRIMARY KEY, y int UNIQUE DEFERRABLE); INSERT INTO late VALUES (1, 1);
         CREATE TABLE early (y int UNIQUE DEFERRABLE, x int UNIQUE); INSERT INTO early VALUES (1, 1);
         CREATE TABLE pk (y int UNIQUE DEFERRABLE, x int PRIMARY KEY); INSERT INTO pk VALUES (1, 1);
         CREATE TABLE excl (r int4range, x int, EXCLUDE USING gist (r WITH &&));
         ALTER TABLE excl ADD UNIQUE (x) DEFERRABLE; INSERT INTO excl VALUES ('[1,2)', 1);
         CREATE TABLE same (x int UNIQUE); ALTER TABLE same ADD CONSTRAINT same_later UNIQUE (x) DEFERRABLE;
         INSERT INTO same VALUES (1);",
    )
    .expect("setup");
    let mut affected = |sql: &str| c.execute(sql, &[]).expect(sql);
    assert_eq!(affected("INSERT INTO late VALUES (1, 2) ON CONFLICT DO NOTHING"), 0);
    assert_eq!(affected("INSERT INTO pk VALUES (1, 1) ON CONFLICT DO NOTHING"), 0, "a primary key is created first");
    assert_eq!(affected("INSERT INTO excl VALUES ('[1,2)', 2) ON CONFLICT DO NOTHING"), 0);
    assert_eq!(affected("INSERT INTO same VALUES (1) ON CONFLICT (x) DO NOTHING"), 0);
    // Constraints that are no arbiters may be deferrable.
    assert_eq!(affected("INSERT INTO late VALUES (2, 2) ON CONFLICT (x) DO NOTHING"), 1);
    assert_eq!(affected("INSERT INTO late VALUES (1, 2) ON CONFLICT (x) DO UPDATE SET y = 5"), 1);

    refuses_deferrable(&mut c, "INSERT INTO late VALUES (1, 7), (9, 9) ON CONFLICT DO NOTHING", "late_y_key");
    refuses_deferrable(&mut c, "INSERT INTO early VALUES (1, 1) ON CONFLICT DO NOTHING", "early_y_key");
    refuses_deferrable(&mut c, "INSERT INTO excl VALUES ('[5,6)', 2) ON CONFLICT DO NOTHING", "excl_x_key");
    // Every index on the columns is an arbiter.
    refuses_deferrable(&mut c, "INSERT INTO same VALUES (2) ON CONFLICT (x) DO NOTHING", "same_later");
}

/// The row waits for a transaction that inserted its key in an earlier arbiter.
#[test]
fn on_conflict_waits_before_a_deferrable_arbiter() {
    let (db, mut a) = setup();
    a.batch_execute("CREATE TABLE w (x int PRIMARY KEY, y int UNIQUE DEFERRABLE)").expect("setup");
    let mut b = db.connect();
    b.batch_execute("SET lock_timeout = '50ms'").expect("lock_timeout");
    a.batch_execute("BEGIN; INSERT INTO w VALUES (1, 1)").expect("in flight");
    expect_code(b.execute("INSERT INTO w VALUES (1, 2) ON CONFLICT DO NOTHING", &[]), "55P03");
    a.batch_execute("COMMIT").expect("commit");
    assert_eq!(b.execute("INSERT INTO w VALUES (1, 2) ON CONFLICT DO NOTHING", &[]).expect("skipped"), 0);
}

/// An index `WHERE true`, or with another predicate that is constant true, needs no clause to be inferred.
#[test]
fn on_conflict_infers_an_index_whose_predicate_is_always_true() {
    let (_db, mut c) = setup();
    for predicate in ["true", "1 < 2", "'1.5'::float8 IS DISTINCT FROM '0.1'::float8", "true AND NOT false"] {
        c.batch_execute(&format!("DROP TABLE IF EXISTS h; CREATE TABLE h (k int, v int); CREATE UNIQUE INDEX ON h (k) WHERE {predicate}"))
            .expect(predicate);
        let mut affected = |sql: &str| c.execute(sql, &[]).unwrap_or_else(|e| panic!("{predicate}: {sql}: {e}"));
        assert_eq!(affected("INSERT INTO h VALUES (1, 1) ON CONFLICT (k) DO NOTHING"), 1);
        assert_eq!(affected("INSERT INTO h VALUES (1, 2) ON CONFLICT (k) DO NOTHING"), 0);
        assert_eq!(affected("INSERT INTO h VALUES (1, 3) ON CONFLICT (k) WHERE v > 0 DO UPDATE SET v = excluded.v"), 1);
        assert_eq!(c.query_one("SELECT v FROM h", &[]).expect("one row").get::<_, i32>(0), 3);
    }
    // One that is not needs the clause.
    for predicate in ["false", "k > 0"] {
        c.batch_execute(&format!("DROP TABLE h; CREATE TABLE h (k int, v int); CREATE UNIQUE INDEX ON h (k) WHERE {predicate}"))
            .expect(predicate);
        expect_code(c.batch_execute("INSERT INTO h VALUES (1, 1) ON CONFLICT (k) DO NOTHING"), "42P10");
    }
}

/// `ON CONSTRAINT` takes a constraint with an index, not an index alone (#896).
#[test]
fn on_constraint_takes_no_index_without_a_constraint() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY);
         CREATE TABLE t (id int PRIMARY KEY, y int CONSTRAINT y_set NOT NULL, r int CONSTRAINT r_fk REFERENCES p);
         CREATE UNIQUE INDEX x ON t (y);",
    )
    .expect("setup");
    let fails = |c: &mut Client, name: &str, code: &str, message: &str| {
        for action in ["DO NOTHING", "DO UPDATE SET y = 2"] {
            let sql = format!("INSERT INTO t (id, y) VALUES (1, 1) ON CONFLICT ON CONSTRAINT {name} {action}");
            let err = c.batch_execute(&sql).expect_err(&sql);
            let err = err.as_db_error().expect("db error");
            assert_eq!((err.code().code(), err.message()), (code, message), "{sql}");
        }
    };
    fails(&mut c, "x", "42704", "constraint \"x\" for table \"t\" does not exist");
    // The CHECK is the constraint of that name.
    c.batch_execute("ALTER TABLE t ADD CONSTRAINT x CHECK (y > 0)").expect("check");
    for name in ["x", "r_fk", "y_set"] {
        fails(&mut c, name, "42809", "constraint in ON CONFLICT clause has no associated index");
    }
    c.batch_execute("ALTER TABLE t DROP CONSTRAINT x; ALTER TABLE t ADD UNIQUE USING INDEX x").expect("unique");
    let insert = "INSERT INTO t (id, y) VALUES (1, 1), (2, 1) ON CONFLICT ON CONSTRAINT x DO NOTHING";
    assert_eq!(c.execute(insert, &[]).expect("arbiter"), 1);
}

/// The constraint of a constraint trigger has no index (#935).
#[test]
fn on_constraint_finds_the_constraint_of_a_trigger() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE CONSTRAINT TRIGGER ct AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TRIGGER plain AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION f();",
    )
    .expect("setup");
    for (name, code, message) in [
        ("ct", "42809", "constraint in ON CONFLICT clause has no associated index"),
        ("plain", "42704", "constraint \"plain\" for table \"t\" does not exist"),
    ] {
        let sql = format!("INSERT INTO t VALUES (1) ON CONFLICT ON CONSTRAINT {name} DO NOTHING");
        let err = c.batch_execute(&sql).expect_err(&sql);
        let err = err.as_db_error().expect("db error");
        assert_eq!((err.code().code(), err.message()), (code, message), "{sql}");
    }
}
