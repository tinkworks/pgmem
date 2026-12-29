use crate::support::{TestDb, expect_code, message, setup, texts};
use postgres::Client;

/// customers + orders (FK) with one customer row.
fn fk_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE customers (id int PRIMARY KEY, name text NOT NULL);
         CREATE TABLE orders (id int PRIMARY KEY, customer_id int NOT NULL REFERENCES customers(id));
         INSERT INTO customers (id, name) VALUES (1, 'alice');",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn fk_insert_rejects_missing_parent() {
    let (_db, mut c) = fk_setup();
    expect_code(c.execute("INSERT INTO orders (id, customer_id) VALUES (10, 999)", &[]), "23503");
}

#[test]
fn fk_insert_accepts_existing_parent() {
    let (_db, mut c) = fk_setup();
    c.execute("INSERT INTO orders (id, customer_id) VALUES (10, 1)", &[]).expect("insert");
}

#[test]
fn fk_update_rejects_missing_parent() {
    let (_db, mut c) = fk_setup();
    c.execute("INSERT INTO orders (id, customer_id) VALUES (10, 1)", &[]).expect("seed");
    expect_code(c.execute("UPDATE orders SET customer_id = 42 WHERE id = 10", &[]), "23503");
}

#[test]
fn fk_delete_parent_with_children_restricts() {
    let (_db, mut c) = fk_setup();
    c.execute("INSERT INTO orders (id, customer_id) VALUES (10, 1)", &[]).expect("seed");
    expect_code(c.execute("DELETE FROM customers WHERE id = 1", &[]), "23503");
    let id: i32 = c.query_one("SELECT id FROM customers WHERE id = 1", &[]).expect("readback").get(0);
    assert_eq!(id, 1);
}

#[test]
fn fk_delete_parent_without_children_ok() {
    let (_db, mut c) = fk_setup();
    c.execute("DELETE FROM customers WHERE id = 1", &[]).expect("delete");
}

#[test]
fn fk_null_value_allowed() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE customers (id int PRIMARY KEY);
         CREATE TABLE notes (id int PRIMARY KEY, customer_id int REFERENCES customers(id));",
    )
    .expect("setup");
    // MATCH SIMPLE: a NULL in a nullable FK column skips the existence check.
    c.execute("INSERT INTO notes (id, customer_id) VALUES ($1, $2)", &[&1i32, &None::<i32>]).expect("insert");
}

#[test]
fn fk_visible_within_transaction() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE customers (id int PRIMARY KEY);
         CREATE TABLE notes (id int PRIMARY KEY, customer_id int NOT NULL REFERENCES customers(id));",
    )
    .expect("setup");
    c.batch_execute("BEGIN").expect("BEGIN");
    c.execute("INSERT INTO customers (id) VALUES (1)", &[]).expect("INSERT customer");
    c.execute("INSERT INTO notes (id, customer_id) VALUES (10, 1)", &[]).expect("child INSERT in same tx");
    c.batch_execute("COMMIT").expect("COMMIT");
}

#[test]
fn replica_role_skips_foreign_key_enforcement_and_actions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE rp (id int PRIMARY KEY);
         CREATE TABLE rc (id int, pid int REFERENCES rp ON DELETE CASCADE ON UPDATE CASCADE);
         CREATE TABLE rn (id int, pid int REFERENCES rp ON DELETE SET NULL);
         CREATE TABLE rd (id int, pid int REFERENCES rp DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO rp VALUES (1), (2); INSERT INTO rc VALUES (1, 1); INSERT INTO rn VALUES (1, 2);
         SET session_replication_role = replica",
    )
    .expect("setup");
    c.batch_execute("INSERT INTO rc VALUES (2, 99); UPDATE rc SET pid = 98 WHERE id = 1; INSERT INTO rd VALUES (1, 77)")
        .expect("no fk check");
    // Referential actions do not fire either: the children keep their keys.
    c.batch_execute("DELETE FROM rp WHERE id = 1; DELETE FROM rp WHERE id = 2; UPDATE rp SET id = 5 WHERE id = 3").expect("no actions");
    assert_eq!(
        texts(&mut c, "SELECT id, pid FROM rc ORDER BY id"),
        [[Some("1".into()), Some("98".into())], [Some("2".into()), Some("99".into())]]
    );
    assert_eq!(texts(&mut c, "SELECT id, pid FROM rn"), [[Some("1".into()), Some("2".into())]]);
    // A deferred foreign key is not checked at commit.
    c.batch_execute("BEGIN; INSERT INTO rd VALUES (2, 66); COMMIT").expect("deferred");
    c.batch_execute("SET session_replication_role = origin").expect("origin");
    // Back in the origin role the constraints enforce again, and ADD CONSTRAINT validates.
    let e = expect_code(c.batch_execute("INSERT INTO rc VALUES (3, 99)"), "23503");
    assert_eq!(message(&e), "insert or update on table \"rc\" violates foreign key constraint \"rc_pid_fkey\"");
    c.batch_execute("SET session_replication_role = replica").expect("replica");
    expect_code(c.batch_execute("ALTER TABLE rn ADD CONSTRAINT rn_fk2 FOREIGN KEY (id) REFERENCES rp"), "23503");
}

/// The message of the error that ends `sql`, None when it commits.
fn deferred_outcome(c: &mut Client, sql: &str) -> Option<String> {
    let r = c.batch_execute(sql);
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    r.err().map(|e| message(&expect_code(Err::<(), _>(e), "23503")))
}

#[test]
fn a_deferred_foreign_key_names_the_side_that_broke_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int PRIMARY KEY);
         CREATE TABLE c (a int CONSTRAINT cfk REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1), (2);
         INSERT INTO c VALUES (1)",
    )
    .expect("setup");
    let parent = Some("update or delete on table \"p\" violates foreign key constraint \"cfk\" on table \"c\"");
    let child = Some("insert or update on table \"c\" violates foreign key constraint \"cfk\"");
    for (sql, expected) in [
        ("DELETE FROM p WHERE a = 1; SAVEPOINT s; INSERT INTO p VALUES (1); ROLLBACK TO s", parent),
        ("DELETE FROM p WHERE a = 1; SAVEPOINT s; INSERT INTO p VALUES (1); ROLLBACK TO s; SET CONSTRAINTS cfk IMMEDIATE", parent),
        ("DELETE FROM p WHERE a = 1", parent),
        ("UPDATE p SET a = 5 WHERE a = 1", parent),
        // The first check to fail is that of the first statement.
        ("DELETE FROM p WHERE a = 2; INSERT INTO c VALUES (2)", parent),
        ("INSERT INTO c VALUES (2); DELETE FROM p WHERE a = 2", child),
        ("INSERT INTO c VALUES (2); DELETE FROM p WHERE a = 1", parent),
        ("DELETE FROM p WHERE a = 1; INSERT INTO c VALUES (9)", parent),
        ("INSERT INTO c VALUES (9); DELETE FROM p WHERE a = 1", child),
        ("DELETE FROM p WHERE a = 1; INSERT INTO p VALUES (1)", None),
        ("DELETE FROM p WHERE a = 1; DELETE FROM c", None),
        ("DELETE FROM p WHERE a = 1; UPDATE c SET a = 2", None),
    ] {
        // Each leaves the tables as they were.
        let reset = "BEGIN; SET CONSTRAINTS ALL DEFERRED; DELETE FROM c; DELETE FROM p; INSERT INTO p VALUES (1), (2); \
                     INSERT INTO c VALUES (1); COMMIT";
        c.batch_execute(reset).expect("reset");
        assert_eq!(deferred_outcome(&mut c, &format!("BEGIN; {sql}; COMMIT")).as_deref(), expected, "{sql}");
    }
}

#[test]
fn a_deferred_foreign_key_to_a_partitioned_table_names_the_partition() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int PRIMARY KEY) PARTITION BY LIST (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
         CREATE TABLE c (a int CONSTRAINT cfk REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1), (2);
         INSERT INTO c VALUES (1), (2)",
    )
    .expect("setup");
    let outcome = deferred_outcome(&mut c, "BEGIN; DELETE FROM p WHERE a = 2; COMMIT");
    assert_eq!(outcome.as_deref(), Some("update or delete on table \"p2\" violates foreign key constraint \"cfk_2\" on table \"c\""));
    assert_eq!(deferred_outcome(&mut c, "BEGIN; DELETE FROM p1; INSERT INTO p VALUES (1); COMMIT"), None);
}

/// PostgreSQL refuses the DROP, pgmem the COMMIT.
#[test]
fn a_deferred_foreign_key_is_checked_when_the_partition_the_key_left_is_gone() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int PRIMARY KEY) PARTITION BY LIST (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE c (a int CONSTRAINT cfk REFERENCES p DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO p VALUES (1);
         INSERT INTO c VALUES (1)",
    )
    .expect("setup");
    let r = c.batch_execute("BEGIN; DELETE FROM p WHERE a = 1; ALTER TABLE p DETACH PARTITION p1; DROP TABLE p1; COMMIT");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    r.expect_err("the row of c references nothing");
    let kept: i64 = c.query_one("SELECT count(*) FROM p JOIN c USING (a)", &[]).expect("count").get(0);
    assert_eq!(kept, 1);
}
