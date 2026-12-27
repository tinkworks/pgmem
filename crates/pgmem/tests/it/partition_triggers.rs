//! Triggers on partitioned tables and TRUNCATE triggers: the error details and notices, which
//! `conformance/ddl/partition_triggers.slt` (firing order, results) does not record.

use crate::row_lock_waits::{ints, spawn};
use crate::support::{RawConn, expect_code, message, setup, texts};

fn detail(e: &postgres::Error) -> Option<String> {
    e.as_db_error().and_then(|d| d.detail()).map(str::to_owned)
}

fn hint(e: &postgres::Error) -> Option<String> {
    e.as_db_error().and_then(|d| d.hint()).map(str::to_owned)
}

#[test]
fn before_insert_trigger_may_not_move_the_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (id int) PARTITION BY LIST (id);
         CREATE TABLE q1 PARTITION OF q FOR VALUES IN (1);
         CREATE TABLE q2 PARTITION OF q FOR VALUES IN (2);
         CREATE FUNCTION k() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.id := NEW.id + 1; RETURN NEW; END $$;
         CREATE TRIGGER k BEFORE INSERT ON q FOR EACH ROW EXECUTE FUNCTION k()",
    )
    .expect("schema");
    for sql in ["INSERT INTO q VALUES (1)", "INSERT INTO q1 VALUES (1)"] {
        let e = expect_code(c.batch_execute(sql), "0A000");
        assert_eq!(message(&e), "moving row to another partition during a BEFORE FOR EACH ROW trigger is not supported");
        assert_eq!(detail(&e).as_deref(), Some("Before executing trigger \"k\", the row was to be in partition \"public.q1\"."));
    }
}

#[test]
fn moved_row_fires_delete_and_insert_triggers() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE lg (n serial, m text);
         CREATE TABLE p (id int) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
         INSERT INTO p VALUES (1);
         CREATE FUNCTION l() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           INSERT INTO lg (m) VALUES (concat_ws(' ', TG_WHEN, TG_OP, TG_TABLE_NAME));
           IF TG_OP = 'DELETE' THEN RETURN OLD; END IF; RETURN NEW; END $$;
         CREATE TRIGGER b BEFORE INSERT OR UPDATE OR DELETE ON p FOR EACH ROW EXECUTE FUNCTION l();
         CREATE TRIGGER a AFTER INSERT OR UPDATE OR DELETE ON p FOR EACH ROW EXECUTE FUNCTION l()",
    )
    .expect("schema");
    assert_eq!(c.execute("UPDATE p SET id = 2", &[]).expect("update"), 1);
    let log: Vec<_> = texts(&mut c, "SELECT m FROM lg ORDER BY n").into_iter().flatten().flatten().collect();
    assert_eq!(log, ["BEFORE UPDATE p1", "BEFORE DELETE p1", "BEFORE INSERT p2", "AFTER DELETE p1", "AFTER INSERT p2"]);
}

#[test]
fn truncate_reaches_referencing_tables_and_fires_triggers() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE r (id int PRIMARY KEY) PARTITION BY LIST (id);
         CREATE TABLE r1 PARTITION OF r FOR VALUES IN (1);
         CREATE TABLE s (r int REFERENCES r);
         CREATE FUNCTION n() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           RAISE NOTICE '% % %', TG_WHEN, TG_OP, TG_TABLE_NAME; RETURN NULL; END $$;
         CREATE TRIGGER b BEFORE TRUNCATE ON r1 EXECUTE FUNCTION n();
         CREATE TRIGGER a AFTER TRUNCATE ON r1 EXECUTE FUNCTION n();
         CREATE TRIGGER a AFTER TRUNCATE ON s EXECUTE FUNCTION n()",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("TRUNCATE r1"), "0A000");
    assert_eq!(detail(&e).as_deref(), Some("Table \"s\" references \"r1\"."));
    let e = expect_code(c.batch_execute("TRUNCATE ONLY r"), "42809");
    assert_eq!(hint(&e).as_deref(), Some("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly."));
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("TRUNCATE r CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.notices, ["truncate cascades to table \"s\"", "BEFORE TRUNCATE r1", "AFTER TRUNCATE r1", "AFTER TRUNCATE s"]);
}

#[test]
fn before_delete_trigger_may_not_change_the_moving_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int, v text) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
         INSERT INTO p VALUES (1, 'a');
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN UPDATE p1 SET v = 'x'; RETURN OLD; END $$;
         CREATE TRIGGER t BEFORE DELETE ON p1 FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .expect("schema");
    let e = expect_code(c.batch_execute("UPDATE p SET id = 2"), "27000");
    assert_eq!(message(&e), "tuple to be deleted was already modified by an operation triggered by the current command");
    assert_eq!(
        hint(&e).as_deref(),
        Some("Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows.")
    );
    assert_eq!(texts(&mut c, "SELECT tableoid::regclass::text, v FROM p"), [[Some("p1".to_owned()), Some("a".to_owned())]]);
}

/// The UPDATE has moved a row, past a BEFORE INSERT trigger, when it meets a row that a concurrent
/// transaction changed: it still goes on with that row's new version.
#[test]
fn an_update_that_moved_rows_waits_for_a_concurrent_change() {
    let (db, mut a) = setup();
    a.batch_execute(
        "CREATE TABLE p (id int, n int) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
         CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2);
         CREATE TABLE p3 PARTITION OF p FOR VALUES IN (3);
         INSERT INTO p VALUES (1, 1), (2, 2);
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           NEW.n := NEW.n + (SELECT count(*) FROM p3) * 1000; RETURN NEW; END $$;
         CREATE TRIGGER t BEFORE INSERT ON p3 FOR EACH ROW EXECUTE FUNCTION f()",
    )
    .expect("schema");
    let b = db.connect();
    a.batch_execute("BEGIN; UPDATE p2 SET n = 20").expect("A");
    let w = spawn(b, "UPDATE p SET id = CASE id WHEN 1 THEN 3 ELSE id END, n = n + 100 RETURNING n");
    w.assert_waiting(&db);
    a.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Ok(vec![101, 120]));
    w.join();
    assert_eq!(ints(&mut a, "SELECT n FROM p ORDER BY id"), [120, 101]);
}
