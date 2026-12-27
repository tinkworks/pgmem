//! The triggers INSERT ... ON CONFLICT fires. DO UPDATE fires the UPDATE triggers of the rows it
//! updates, and the statement-level UPDATE triggers even when it updates none (PostgreSQL's
//! documentation, "Overview of Trigger Behavior").

use crate::row_lock_waits::{ints, spawn};
use crate::support::{TestDb, setup, texts};
use postgres::Client;

/// Table `t` with the row (1, 'a', 0), and `note()`, which logs the trigger that called it.
fn logged() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY, v text, w int DEFAULT 0);
         INSERT INTO t VALUES (1, 'a');
         CREATE TABLE log (n serial, what text);
         CREATE FUNCTION note() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN
             IF TG_LEVEL = 'STATEMENT' THEN
               INSERT INTO log (what) VALUES (TG_NAME || ': ' || TG_WHEN || ' ' || TG_OP || ' STATEMENT');
               RETURN NULL;
             ELSIF TG_OP = 'UPDATE' THEN
               INSERT INTO log (what) VALUES (TG_NAME || ': ' || TG_WHEN || ' UPDATE ' || OLD.v || ' to ' || NEW.v);
             ELSE
               INSERT INTO log (what) VALUES (TG_NAME || ': ' || TG_WHEN || ' INSERT ' || NEW.v);
             END IF;
             RETURN NEW;
           END $$",
    )
    .expect("schema");
    (db, c)
}

/// BEFORE and AFTER triggers for INSERT and UPDATE, for each row and each statement of `t`.
fn every_trigger(c: &mut Client) {
    for (name, when) in [("b", "BEFORE"), ("a", "AFTER")] {
        for (op, event) in [("i", "INSERT"), ("u", "UPDATE")] {
            for (level, each) in [("r", "ROW"), ("s", "STATEMENT")] {
                c.batch_execute(&format!("CREATE TRIGGER {name}{op}{level} {when} {event} ON t FOR EACH {each} EXECUTE FUNCTION note()"))
                    .expect("trigger");
            }
        }
    }
}

/// Runs `sql` and returns what the triggers logged, in order.
fn fired(c: &mut Client, sql: &str) -> Vec<String> {
    c.batch_execute("TRUNCATE log").expect("truncate");
    c.batch_execute(sql).expect(sql);
    texts(c, "SELECT what FROM log ORDER BY n").into_iter().flatten().flatten().collect()
}

#[test]
fn do_update_fires_the_update_triggers_of_the_rows_it_updates() {
    let (_db, mut c) = logged();
    every_trigger(&mut c);
    assert_eq!(
        fired(&mut c, "INSERT INTO t VALUES (2, 'x'), (1, 'b'), (3, 'y') ON CONFLICT (id) DO UPDATE SET v = excluded.v"),
        [
            "bis: BEFORE INSERT STATEMENT",
            "bus: BEFORE UPDATE STATEMENT",
            "bir: BEFORE INSERT x",
            "bir: BEFORE INSERT b",
            "bur: BEFORE UPDATE a to b",
            "bir: BEFORE INSERT y",
            "air: AFTER INSERT x",
            "aur: AFTER UPDATE a to b",
            "air: AFTER INSERT y",
            "aus: AFTER UPDATE STATEMENT",
            "ais: AFTER INSERT STATEMENT",
        ]
    );
}

#[test]
fn do_nothing_fires_no_update_trigger() {
    let (_db, mut c) = logged();
    every_trigger(&mut c);
    for target in ["", "(id)"] {
        assert_eq!(
            fired(&mut c, &format!("INSERT INTO t VALUES (1, 'b') ON CONFLICT {target} DO NOTHING")),
            ["bis: BEFORE INSERT STATEMENT", "bir: BEFORE INSERT b", "ais: AFTER INSERT STATEMENT"]
        );
    }
}

#[test]
fn do_update_that_updates_no_row_fires_the_statement_triggers() {
    let (_db, mut c) = logged();
    every_trigger(&mut c);
    // The row its WHERE leaves out.
    assert_eq!(
        fired(&mut c, "INSERT INTO t VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET v = excluded.v WHERE false"),
        [
            "bis: BEFORE INSERT STATEMENT",
            "bus: BEFORE UPDATE STATEMENT",
            "bir: BEFORE INSERT b",
            "aus: AFTER UPDATE STATEMENT",
            "ais: AFTER INSERT STATEMENT",
        ]
    );
    // No row at all.
    assert_eq!(
        fired(&mut c, "INSERT INTO t SELECT 1, 'b' WHERE false ON CONFLICT (id) DO UPDATE SET v = excluded.v"),
        ["bis: BEFORE INSERT STATEMENT", "bus: BEFORE UPDATE STATEMENT", "aus: AFTER UPDATE STATEMENT", "ais: AFTER INSERT STATEMENT",]
    );
}

#[test]
fn update_of_looks_at_the_columns_do_update_sets() {
    let (_db, mut c) = logged();
    c.batch_execute(
        "CREATE TRIGGER br_v BEFORE UPDATE OF v ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER br_w BEFORE UPDATE OF w ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER ar_v AFTER UPDATE OF v ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER ar_w AFTER INSERT OR UPDATE OF w ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER as_v AFTER UPDATE OF v ON t EXECUTE FUNCTION note();
         CREATE TRIGGER as_w AFTER UPDATE OF w ON t EXECUTE FUNCTION note()",
    )
    .expect("triggers");
    // The INSERT's own columns don't count.
    assert_eq!(
        fired(&mut c, "INSERT INTO t (id, v, w) VALUES (1, 'b', 5) ON CONFLICT (id) DO UPDATE SET v = excluded.v"),
        ["br_v: BEFORE UPDATE a to b", "ar_v: AFTER UPDATE a to b", "as_v: AFTER UPDATE STATEMENT"]
    );
    assert_eq!(
        fired(&mut c, "INSERT INTO t (id, v) VALUES (1, 'c') ON CONFLICT (id) DO UPDATE SET w = 7"),
        ["br_w: BEFORE UPDATE b to b", "ar_w: AFTER UPDATE b to b", "as_w: AFTER UPDATE STATEMENT"]
    );
}

#[test]
fn when_conditions_see_both_versions_of_the_row() {
    let (_db, mut c) = logged();
    c.batch_execute(
        "CREATE TRIGGER br_changed BEFORE UPDATE ON t FOR EACH ROW WHEN (OLD.v IS DISTINCT FROM NEW.v) EXECUTE FUNCTION note();
         CREATE TRIGGER ar_changed AFTER UPDATE ON t FOR EACH ROW WHEN (OLD.v IS DISTINCT FROM NEW.v) EXECUTE FUNCTION note();
         CREATE TRIGGER ar_same AFTER UPDATE ON t FOR EACH ROW WHEN (OLD.v = NEW.v) EXECUTE FUNCTION note();
         CREATE TRIGGER ar_new AFTER INSERT ON t FOR EACH ROW WHEN (NEW.id > 1) EXECUTE FUNCTION note();
         CREATE TRIGGER s_no AFTER UPDATE ON t FOR EACH STATEMENT WHEN (false) EXECUTE FUNCTION note();
         CREATE TRIGGER s_yes AFTER UPDATE ON t FOR EACH STATEMENT WHEN (1 < 2) EXECUTE FUNCTION note()",
    )
    .expect("triggers");
    let upsert = "INSERT INTO t VALUES (1, 'b'), (2, 'n') ON CONFLICT (id) DO UPDATE SET v = excluded.v";
    assert_eq!(
        fired(&mut c, upsert),
        ["br_changed: BEFORE UPDATE a to b", "ar_changed: AFTER UPDATE a to b", "ar_new: AFTER INSERT n", "s_yes: AFTER UPDATE STATEMENT"]
    );
    assert_eq!(fired(&mut c, upsert), ["ar_same: AFTER UPDATE b to b", "ar_same: AFTER UPDATE n to n", "s_yes: AFTER UPDATE STATEMENT"]);
}

/// A BEFORE UPDATE trigger changes the row DO UPDATE stores, after the BEFORE INSERT trigger
/// changed the one it proposed.
#[test]
fn before_triggers_change_the_row_do_update_stores() {
    let (_db, mut c) = logged();
    c.batch_execute(
        "CREATE FUNCTION mark() RETURNS trigger LANGUAGE plpgsql AS $$
           BEGIN NEW.v := NEW.v || '/' || TG_OP; NEW.w := NEW.w + 1; RETURN NEW; END $$;
         CREATE TRIGGER bi BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION mark();
         CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION mark();
         CREATE TRIGGER z AFTER UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note()",
    )
    .expect("triggers");
    let sql = "INSERT INTO t VALUES (1, 'b') ON CONFLICT (id) DO UPDATE SET v = excluded.v RETURNING v, w::text";
    let expected = [["b/INSERT/UPDATE", "1"]];
    assert_eq!(texts(&mut c, sql), expected.map(|r| r.map(|v| Some(v.to_owned())).to_vec()));
    assert_eq!(texts(&mut c, "SELECT v, w::text FROM t"), expected.map(|r| r.map(|v| Some(v.to_owned())).to_vec()));
    assert_eq!(texts(&mut c, "SELECT what FROM log"), [[Some("z: AFTER UPDATE a to b/INSERT/UPDATE".to_owned())]]);
}

/// The row a BEFORE UPDATE trigger skips is not updated, counted or returned, no AFTER ROW
/// trigger fires for it, and a second row for it is no error.
#[test]
fn a_before_update_trigger_skips_the_row() {
    let (_db, mut c) = logged();
    c.batch_execute(
        "CREATE FUNCTION skip() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NULL; END $$;
         CREATE TRIGGER bu BEFORE UPDATE ON t FOR EACH ROW EXECUTE FUNCTION skip();
         CREATE TRIGGER z AFTER INSERT OR UPDATE ON t FOR EACH ROW EXECUTE FUNCTION note();
         CREATE TRIGGER zs AFTER UPDATE ON t FOR EACH STATEMENT EXECUTE FUNCTION note()",
    )
    .expect("triggers");
    let upsert = "INSERT INTO t VALUES (1, 'b'), (1, 'c') ON CONFLICT (id) DO UPDATE SET v = excluded.v";
    assert_eq!(c.execute(upsert, &[]).expect("upsert"), 0);
    assert_eq!(texts(&mut c, &format!("{upsert} RETURNING v")), Vec::<Vec<Option<String>>>::new());
    assert_eq!(texts(&mut c, "SELECT v FROM t"), [[Some("a".to_owned())]]);
    assert_eq!(texts(&mut c, "SELECT DISTINCT what FROM log"), [[Some("zs: AFTER UPDATE STATEMENT".to_owned())]]);
}

/// On a partitioned table the statement-level triggers are its own, once, and the row-level
/// ones the partitions'.
#[test]
fn do_update_through_a_partitioned_table() {
    let (_db, mut c) = logged();
    c.batch_execute(
        "DROP TABLE t;
         CREATE TABLE t (id int PRIMARY KEY, v text, w int DEFAULT 0) PARTITION BY RANGE (id);
         CREATE TABLE t1 PARTITION OF t FOR VALUES FROM (0) TO (10);
         CREATE TABLE t2 PARTITION OF t FOR VALUES FROM (10) TO (20);
         INSERT INTO t VALUES (1, 'a'), (11, 'k');
         CREATE TRIGGER leaf AFTER UPDATE ON t1 FOR EACH STATEMENT EXECUTE FUNCTION note()",
    )
    .expect("partitions");
    every_trigger(&mut c);
    assert_eq!(
        fired(&mut c, "INSERT INTO t VALUES (1, 'b'), (2, 'n') ON CONFLICT (id) DO UPDATE SET v = excluded.v"),
        [
            "bis: BEFORE INSERT STATEMENT",
            "bus: BEFORE UPDATE STATEMENT",
            "bir: BEFORE INSERT b",
            "bur: BEFORE UPDATE a to b",
            "bir: BEFORE INSERT n",
            "aur: AFTER UPDATE a to b",
            "air: AFTER INSERT n",
            "aus: AFTER UPDATE STATEMENT",
            "ais: AFTER INSERT STATEMENT",
        ]
    );
    assert_eq!(
        fired(&mut c, "INSERT INTO t VALUES (11, 'l') ON CONFLICT (id) DO NOTHING"),
        ["bis: BEFORE INSERT STATEMENT", "bir: BEFORE INSERT l", "ais: AFTER INSERT STATEMENT"]
    );
}

/// Parent `p`, whose unique key `g` is generated from `a`, with the row (1, 1, 2), and child `c`.
fn generated_key() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY, a int, g int GENERATED ALWAYS AS (a * 2) STORED UNIQUE);
         CREATE TABLE c (g int REFERENCES p (g));
         INSERT INTO p (id, a) VALUES (1, 1)",
    )
    .expect("schema");
    (db, c)
}

/// Runs `upsert`, which changes the generated key, while another transaction holds a child row
/// of the old key: it waits for that transaction, then fails on the foreign key.
#[track_caller]
fn waits_for_the_child_row(db: &TestDb, child: &mut Client, upsert: &'static str) {
    child.batch_execute("BEGIN; INSERT INTO c VALUES (2)").expect("child");
    let w = spawn(db.connect(), upsert);
    w.assert_waiting(db);
    child.batch_execute("COMMIT").expect("COMMIT");
    assert_eq!(w.outcome(), Err("23503".to_owned()));
    w.join();
    assert_eq!(ints(child, "SELECT p.g FROM p JOIN c USING (g)"), [2]);
}

#[test]
fn do_update_of_a_generated_key_waits_for_a_foreign_key_check() {
    let (db, mut c) = generated_key();
    waits_for_the_child_row(&db, &mut c, "INSERT INTO p (id, a) VALUES (1, 5) ON CONFLICT (id) DO UPDATE SET a = excluded.a RETURNING id");
}

#[test]
fn a_trigger_that_changes_a_generated_key_waits_for_a_foreign_key_check() {
    let (db, mut c) = generated_key();
    c.batch_execute(
        "CREATE FUNCTION five() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := 5; RETURN NEW; END $$;
         CREATE TRIGGER five BEFORE UPDATE ON p FOR EACH ROW EXECUTE FUNCTION five()",
    )
    .expect("trigger");
    waits_for_the_child_row(&db, &mut c, "INSERT INTO p (id, a) VALUES (1, 1) ON CONFLICT (id) DO UPDATE SET a = p.a RETURNING id");
}

/// The generated columns are computed from the row the BEFORE triggers return, not before them.
#[test]
fn a_trigger_can_mend_a_row_its_generated_column_fails_on() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (id int PRIMARY KEY, a int, g int GENERATED ALWAYS AS (10 / a) STORED UNIQUE);
         INSERT INTO q (id, a) VALUES (1, 1);
         CREATE FUNCTION five() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.a := 5; RETURN NEW; END $$;
         CREATE TRIGGER five BEFORE UPDATE ON q FOR EACH ROW EXECUTE FUNCTION five()",
    )
    .expect("schema");
    assert_eq!(ints(&mut c, "INSERT INTO q (id, a) VALUES (1, 2) ON CONFLICT (id) DO UPDATE SET a = 0 RETURNING g"), [2]);
}
