use crate::support::{TestDb, expect_code, setup};
use postgres::Client;

/// customers (1, 2) and orders 10, 11 -> customer 1, 12 -> customer 2, with the given FK clause.
fn cascade_setup(fk_clause: &str) -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(&format!(
        "CREATE TABLE customers (id int PRIMARY KEY);
         CREATE TABLE orders (id int PRIMARY KEY, customer_id int {fk_clause});
         INSERT INTO customers (id) VALUES (1), (2);
         INSERT INTO orders (id, customer_id) VALUES (10, 1), (11, 1), (12, 2);"
    ))
    .expect("setup");
    (db, c)
}

fn order_customer_ids(c: &mut Client) -> Vec<Option<i32>> {
    c.query("SELECT customer_id FROM orders ORDER BY id", &[]).expect("SELECT").iter().map(|r| r.get(0)).collect()
}

#[test]
fn fk_on_delete_cascade() {
    let (_db, mut c) = cascade_setup("NOT NULL REFERENCES customers(id) ON DELETE CASCADE");
    c.execute("DELETE FROM customers WHERE id = 1", &[]).expect("DELETE customer");
    assert_eq!(order_customer_ids(&mut c), vec![Some(2)], "only customer 2's order survives");
}

#[test]
fn fk_on_delete_set_null() {
    let (_db, mut c) = cascade_setup("REFERENCES customers(id) ON DELETE SET NULL");
    c.execute("DELETE FROM customers WHERE id = 1", &[]).expect("DELETE customer");
    // Ordered by order id: 10 and 11 are nulled, 12 still points at 2.
    assert_eq!(order_customer_ids(&mut c), vec![None, None, Some(2)]);
}

#[test]
fn fk_default_is_restrict() {
    let (_db, mut c) = cascade_setup("NOT NULL REFERENCES customers(id)");
    expect_code(c.execute("DELETE FROM customers WHERE id = 1", &[]), "23503");
    let id: i32 = c.query_one("SELECT id FROM customers WHERE id = 1", &[]).expect("parent still present").get(0);
    assert_eq!(id, 1);
}

#[test]
fn fk_on_delete_cascade_recursive() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int PRIMARY KEY);
         CREATE TABLE b (id int PRIMARY KEY, a_id int NOT NULL REFERENCES a(id) ON DELETE CASCADE);
         CREATE TABLE c (id int PRIMARY KEY, b_id int NOT NULL REFERENCES b(id) ON DELETE CASCADE);
         INSERT INTO a (id) VALUES (1);
         INSERT INTO b (id, a_id) VALUES (10, 1);
         INSERT INTO c (id, b_id) VALUES (100, 10);",
    )
    .expect("setup");
    c.execute("DELETE FROM a WHERE id = 1", &[]).expect("cascade delete");
    for table in ["b", "c"] {
        let rows = c.query(&format!("SELECT id FROM {table} LIMIT 1"), &[]).expect("select");
        assert!(rows.is_empty(), "table {table}: expected empty, found {} row(s)", rows.len());
    }
}

#[test]
fn fk_on_delete_set_null_only_affects_matching() {
    let (_db, mut c) = cascade_setup("REFERENCES customers(id) ON DELETE SET NULL");
    c.execute("DELETE FROM customers WHERE id = 2", &[]).expect("DELETE");
    // Order 12 (customer 2) is nulled; orders 10 and 11 (customer 1) are untouched.
    assert_eq!(order_customer_ids(&mut c), vec![Some(1), Some(1), None]);
}

/// A table `p` with the keys `ids`, stored in that order, and `t` with the columns `columns`, which reference it.
fn two_keys(ids: &str, columns: &str, rows: &str) -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(&format!(
        "CREATE TABLE p (id int PRIMARY KEY); INSERT INTO p SELECT unnest(ARRAY[{ids}]);
         CREATE TABLE t (n int, {columns}); INSERT INTO t VALUES {rows};"
    ))
    .expect("setup");
    (db, c)
}

fn rows_of_t(c: &mut Client) -> Vec<String> {
    c.query("SELECT t::text FROM t ORDER BY n", &[]).expect("SELECT").iter().map(|r| r.get(0)).collect()
}

/// #903: the actions of all foreign keys run for one parent row, then for the next.
#[test]
fn actions_run_parent_row_by_parent_row() {
    let (_db, mut c) =
        two_keys("1, 2", "a int REFERENCES p ON DELETE SET NULL, b int REFERENCES p ON DELETE CASCADE", "(1, NULL, 1), (1, 2, NULL)");
    c.batch_execute("CREATE UNIQUE INDEX ON t (n) WHERE a IS NULL").expect("index");
    assert_eq!(c.execute("DELETE FROM p", &[]).expect("DELETE"), 2);
    assert_eq!(rows_of_t(&mut c), ["(1,,)"]);
}

#[test]
fn a_row_that_an_earlier_parent_row_deletes_blocks_no_later_one() {
    for (action, code) in [("NO ACTION", "23503"), ("RESTRICT", "23001")] {
        let columns = format!("a int REFERENCES p ON DELETE {action}, b int REFERENCES p ON DELETE CASCADE");
        let (_db, mut c) = two_keys("1, 2", &columns, "(1, 2, 1)");
        assert_eq!(c.execute("DELETE FROM p", &[]).expect("DELETE"), 2);
        assert!(rows_of_t(&mut c).is_empty());
        // The other way round, the row is still there when the turn of its key comes.
        c.batch_execute("INSERT INTO p VALUES (1), (2); INSERT INTO t VALUES (1, 1, 2)").expect("rows");
        let refused = c.execute("DELETE FROM p", &[]).expect_err("referenced");
        // PostgreSQL before 18 has 23503 for RESTRICT too.
        let got = refused.code().map(|c| c.code().to_owned());
        assert!(got.as_deref() == Some(code) || got.as_deref() == Some("23503"), "{action}: {got:?}");
    }
}

#[test]
fn a_key_that_another_parent_row_takes_over_still_moves_its_rows() {
    let columns = "a int REFERENCES p ON UPDATE CASCADE, b int REFERENCES p ON UPDATE SET NULL";
    let (_db, mut c) = two_keys("3, 2, 1", columns, "(1, 1, 2), (2, 2, 3), (3, 3, 1)");
    c.execute("UPDATE p SET id = id + 1", &[]).expect("UPDATE");
    assert_eq!(rows_of_t(&mut c), ["(1,2,)", "(2,3,)", "(3,4,)"]);
}

#[test]
fn no_action_takes_a_key_that_another_parent_row_has_now() {
    let (_db, mut c) = two_keys("3, 2, 1", "a int REFERENCES p", "(1, 2)");
    c.execute("UPDATE p SET id = id + 1", &[]).expect("2 is there again");
    expect_code(c.execute("UPDATE p SET id = id + 1", &[]), "23503");
}

#[test]
fn triggers_of_the_referencing_table_fire_parent_row_by_parent_row() {
    let columns = "a int REFERENCES p ON DELETE SET NULL, b int REFERENCES p ON DELETE CASCADE";
    let (_db, mut c) = two_keys("1, 2, 3", columns, "(1, 1, 2), (2, 2, 3), (3, 3, 1), (4, 1, NULL)");
    c.batch_execute(
        "CREATE TABLE log (i serial, m text);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO log (m) VALUES (concat_ws(' ', TG_WHEN, TG_OP, CASE WHEN TG_LEVEL = 'ROW' THEN OLD::text END));
           RETURN CASE WHEN TG_OP = 'DELETE' THEN OLD ELSE NEW END; END $$;
         CREATE TRIGGER bs BEFORE UPDATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION f();
         CREATE TRIGGER br BEFORE UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TRIGGER ar AFTER UPDATE OR DELETE ON t FOR EACH ROW EXECUTE FUNCTION f();
         CREATE TRIGGER ast AFTER UPDATE OR DELETE ON t FOR EACH STATEMENT EXECUTE FUNCTION f();
         DELETE FROM p;",
    )
    .expect("DELETE");
    let log: Vec<String> = c.query("SELECT m FROM log ORDER BY i", &[]).expect("log").iter().map(|r| r.get(0)).collect();
    let expected = [
        "BEFORE UPDATE",
        "BEFORE UPDATE (1,1,2)",
        "BEFORE UPDATE (4,1,)",
        "BEFORE DELETE",
        "BEFORE DELETE (3,3,1)",
        "BEFORE UPDATE (2,2,3)",
        "BEFORE DELETE (1,,2)",
        "BEFORE DELETE (2,,3)",
        "AFTER UPDATE (1,1,2)",
        "AFTER UPDATE (4,1,)",
        "AFTER DELETE (3,3,1)",
        "AFTER UPDATE (2,2,3)",
        "AFTER DELETE (1,,2)",
        "AFTER UPDATE",
        "AFTER DELETE (2,,3)",
        "AFTER DELETE",
    ];
    assert_eq!(log, expected);
    assert_eq!(rows_of_t(&mut c), ["(4,,)"]);
}

/// The rows that reference a key are found in the columns' own types, or by comparing them all.
#[test]
fn actions_find_rows_whose_key_has_another_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (c char(5) PRIMARY KEY, ts timestamp UNIQUE, v text UNIQUE, i int UNIQUE, n numeric UNIQUE);
         INSERT INTO p VALUES ('a', '2024-01-01', 'x', 1, 1.0), ('b', '2024-01-02', 'y', 2, 2);
         CREATE TABLE t (n int, c3 char(3) REFERENCES p (c) ON DELETE SET NULL, tx text REFERENCES p (c) ON DELETE SET NULL,
           d date REFERENCES p (ts) ON DELETE SET NULL, v4 char(4) REFERENCES p (v) ON DELETE SET NULL,
           b bigint REFERENCES p (i) ON DELETE SET NULL, i int REFERENCES p (n) ON DELETE SET NULL ON UPDATE CASCADE);
         INSERT INTO t VALUES (1, 'a', 'a ', '2024-01-01', 'x', 1, 1), (2, 'b', 'b', '2024-01-02', 'y', 2, 2);
         DELETE FROM p WHERE i = 1;",
    )
    .expect("DELETE");
    assert_eq!(rows_of_t(&mut c), ["(1,,,,,,)", "(2,\"b  \",b,2024-01-02,\"y   \",2,2)"]);
}

/// `-0` equals `0` but is another value, so the actions run (#927).
#[test]
fn a_key_that_becomes_minus_zero_runs_the_actions() {
    let setup_with = |action: &str| {
        let (db, mut c) = setup();
        let sql = format!(
            "CREATE TABLE p (id float8 PRIMARY KEY); INSERT INTO p VALUES (0);
             CREATE TABLE t (n int, a float8 REFERENCES p ON UPDATE {action}); INSERT INTO t VALUES (1, 0);"
        );
        c.batch_execute(&sql).expect("setup");
        (db, c)
    };
    let updates = [
        "UPDATE p SET id = '-0'::float8",
        "MERGE INTO p USING (VALUES (1)) s (x) ON p.id = 0 WHEN MATCHED THEN UPDATE SET id = '-0'::float8",
        "INSERT INTO p VALUES (0) ON CONFLICT (id) DO UPDATE SET id = '-0'::float8",
    ];
    for update in updates {
        for (action, expected) in [("CASCADE", "(1,-0)"), ("SET NULL", "(1,)"), ("NO ACTION", "(1,0)")] {
            let (_db, mut c) = setup_with(action);
            c.batch_execute("UPDATE p SET id = 0").expect("the same key");
            assert_eq!(rows_of_t(&mut c), ["(1,0)"], "{action}");
            c.batch_execute(update).expect(action);
            assert_eq!(rows_of_t(&mut c), [expected], "{action}: {update}");
        }
        let (_db, mut c) = setup_with("RESTRICT");
        c.batch_execute("UPDATE p SET id = 0").expect("the same key");
        expect_code(c.batch_execute(update), "23001");
    }
}

/// A `text` that references a `char(n)` is found by comparing the rows, also those that an earlier parent
/// row's action or a trigger wrote (#927).
#[test]
fn actions_find_rows_that_the_statement_wrote_by_a_key_of_another_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id char(3) PRIMARY KEY); INSERT INTO p VALUES ('c'), ('b'), ('a');
         CREATE TABLE t (n int, a text REFERENCES p ON UPDATE CASCADE);
         INSERT INTO t VALUES (1, 'a'), (2, 'b '), (3, 'c'), (4, NULL);
         UPDATE p SET id = chr(ascii(id) + 1);",
    )
    .expect("UPDATE");
    assert_eq!(rows_of_t(&mut c), ["(1,b)", "(2,c)", "(3,d)", "(4,)"]);

    // The row a trigger adds for a parent row whose turn is still to come, and one it takes away.
    c.batch_execute(
        "CREATE TABLE q (id char(3) PRIMARY KEY); INSERT INTO q VALUES ('a'), ('b'), ('c');
         CREATE TABLE u (n int, a text REFERENCES q ON DELETE CASCADE DEFERRABLE INITIALLY DEFERRED);
         INSERT INTO u VALUES (1, 'a'), (2, 'c');
         CREATE TABLE log (i serial, n int);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO log (n) VALUES (OLD.n);
           IF OLD.n = 1 THEN UPDATE u SET a = NULL WHERE n = 2; UPDATE u SET a = 'c ', n = 3 WHERE n = 2; END IF;
           RETURN OLD; END $$;
         CREATE TRIGGER br BEFORE DELETE ON u FOR EACH ROW EXECUTE FUNCTION f();
         DELETE FROM q;",
    )
    .expect("DELETE");
    let log: Vec<i32> = c.query("SELECT n FROM log ORDER BY i", &[]).expect("log").iter().map(|r| r.get(0)).collect();
    assert_eq!(log, [1, 3]);
}

/// The key of a unique expression index is checked against the rows as the earlier parent rows' actions
/// left them (#927).
#[test]
fn actions_check_a_unique_expression_index_against_the_rows_written_before() {
    let on_update = |ids: &str| {
        let (db, mut c) = two_keys(ids, "a int REFERENCES p ON UPDATE CASCADE", "(1, 1), (2, 2), (3, 3)");
        c.batch_execute("CREATE UNIQUE INDEX ON t ((a * 10))").expect("index");
        (db, c)
    };
    let (_db, mut c) = on_update("3, 2, 1");
    c.batch_execute("UPDATE p SET id = id + 1").expect("each key is free by then");
    assert_eq!(rows_of_t(&mut c), ["(1,2)", "(2,3)", "(3,4)"]);

    // Two parent rows whose rows get one key, by way of a default.
    let (_db, mut c) = two_keys("1, 2, 3", "a int DEFAULT 3 REFERENCES p ON DELETE SET DEFAULT", "(1, 1), (2, 2)");
    c.batch_execute("CREATE UNIQUE INDEX ON t ((a * 10))").expect("index");
    expect_code(c.batch_execute("DELETE FROM p WHERE id < 3"), "23505");
    // The DELETE itself fails, not the COMMIT.
    c.batch_execute("BEGIN").expect("BEGIN");
    expect_code(c.batch_execute("DELETE FROM p WHERE id < 3"), "23505");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    c.batch_execute("DELETE FROM p WHERE id = 1").expect("one row");
    assert_eq!(rows_of_t(&mut c), ["(1,3)", "(2,2)"]);
}

/// A row trigger makes the action look the keys up again for each row: it finds the row written just before.
#[test]
fn an_action_with_a_row_trigger_checks_a_unique_expression_index_row_by_row() {
    let (_db, mut c) = two_keys("1, 2, 3", "a int DEFAULT 3 REFERENCES p ON DELETE SET DEFAULT", "(1, 1), (2, 1)");
    c.batch_execute(
        "CREATE UNIQUE INDEX ON t ((a * 10 + CASE a WHEN 3 THEN 0 ELSE n END));
         CREATE FUNCTION keep() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER keep BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION keep();
         BEGIN",
    )
    .expect("setup");
    expect_code(c.batch_execute("DELETE FROM p WHERE id = 1"), "23505");
    c.batch_execute("ROLLBACK").expect("ROLLBACK");
    assert_eq!(rows_of_t(&mut c), ["(1,1)", "(2,1)"]);
}
