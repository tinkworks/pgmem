//! Transition tables (#407): what the corpus (`conformance/ddl/transition_tables.slt`) cannot show,
//! such as COPY, notices and the role that a foreign key's action runs as.

use crate::row_lock_waits::{ints, spawn};
use crate::support::{RawConn, TestDb, expect_code, setup, text_value};
use postgres::Client;
use std::io::Write as _;

/// Table `t`, whose trigger reports its new rows.
fn reporting() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int PRIMARY KEY);
         CREATE FUNCTION report() RETURNS trigger LANGUAGE plpgsql AS $$ DECLARE r record; BEGIN
           FOR r IN SELECT id FROM new_rows ORDER BY id LOOP RAISE NOTICE 'row %', r.id; END LOOP;
           RETURN NULL;
         END $$;
         CREATE TRIGGER report AFTER INSERT ON t REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION report()",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn each_statement_has_its_own_rows() {
    let (db, mut c) = reporting();
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.query("BEGIN; INSERT INTO t VALUES (2), (1)").notices, ["row 1", "row 2"]);
    assert_eq!(raw.query("INSERT INTO t VALUES (3)").notices, ["row 3"]);
    assert_eq!(raw.query("INSERT INTO t VALUES (3)").errors, ["23505"]);
    assert_eq!(raw.query("ROLLBACK; INSERT INTO t VALUES (4)").notices, ["row 4"]);
    assert_eq!(raw.pipeline(&["INSERT INTO t VALUES (5)", "INSERT INTO t VALUES (6)"]).notices, ["row 5", "row 6"]);
}

#[test]
fn copy_fills_the_new_table() {
    let (_db, mut c) = reporting();
    c.batch_execute(
        "CREATE TABLE seen (total bigint);
         CREATE FUNCTION add() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO seen SELECT sum(id) FROM new_rows; RETURN NULL; END $$;
         CREATE TRIGGER total AFTER INSERT ON t REFERENCING NEW TABLE AS new_rows FOR EACH STATEMENT EXECUTE FUNCTION add()",
    )
    .expect("setup");
    let mut w = c.copy_in("COPY t FROM STDIN").expect("copy starts");
    w.write_all(b"1\n2\n39\n").expect("rows sent");
    w.finish().expect("copy ends");
    assert_eq!(text_value(&mut c, "SELECT string_agg(total::text, ',') FROM seen").as_deref(), Some("42"));
}

/// The rows of a trigger that itself changes the table are those of its own statement; the outer
/// trigger's stay as they were.
#[test]
fn nested_statements_do_not_mix_their_rows() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int);
         CREATE FUNCTION nest() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF pg_trigger_depth() < 3 THEN INSERT INTO t SELECT id * 10 FROM n; END IF;
           RAISE NOTICE '%: %', pg_trigger_depth(), (SELECT string_agg(id::text, ',' ORDER BY id) FROM n);
           RETURN NULL;
         END $$;
         CREATE TRIGGER nest AFTER INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION nest()",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(raw.query("INSERT INTO t VALUES (1), (2)").notices, ["3: 100,200", "2: 10,20", "1: 1,2"]);
}

/// A role needs no privilege on a transition table, nor on a table of the same name that it hides.
#[test]
fn transition_tables_need_no_privilege() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int); CREATE TABLE old_rows (secret int);
         CREATE FUNCTION chk() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF (SELECT sum(id) FROM old_rows) > 5 THEN PERFORM secret FROM public.old_rows; END IF;
           RETURN NULL;
         END $$;
         CREATE TRIGGER chk AFTER DELETE ON t REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION chk();
         DROP ROLE IF EXISTS transition_reader; CREATE ROLE transition_reader;
         GRANT ALL ON t TO transition_reader; INSERT INTO t VALUES (4), (9); SET ROLE transition_reader",
    )
    .expect("setup");
    let small = c.execute("DELETE FROM t WHERE id = 4", &[]);
    let large = c.execute("DELETE FROM t WHERE id = 9", &[]);
    c.batch_execute("RESET ROLE; DROP OWNED BY transition_reader; DROP ROLE transition_reader").expect("clean up");
    assert_eq!(small.expect("reads the transition table"), 1);
    expect_code(large, "42501");
}

/// A foreign key's action fires the triggers of the referencing table: the BEFORE ones inside the
/// key's own trigger, all of them as the owner of the table.
#[test]
fn foreign_key_actions_fire_triggers_as_the_owner() {
    let (db, mut c) = setup();
    c.batch_execute(
        "DROP ROLE IF EXISTS transition_owner; CREATE ROLE transition_owner;
         CREATE TABLE parent (id int PRIMARY KEY);
         CREATE TABLE child (id int, parent int REFERENCES parent ON DELETE CASCADE);
         CREATE FUNCTION who() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           RAISE NOTICE '% % % %', tg_when, tg_level, pg_trigger_depth(), current_user = 'transition_owner';
           RETURN old;
         END $$;
         CREATE FUNCTION gone() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           RAISE NOTICE 'gone: %', (SELECT string_agg(id::text, ',' ORDER BY id) FROM old_rows);
           RETURN NULL;
         END $$;
         CREATE TRIGGER a BEFORE DELETE ON child FOR EACH STATEMENT EXECUTE FUNCTION who();
         CREATE TRIGGER b BEFORE DELETE ON child FOR EACH ROW EXECUTE FUNCTION who();
         CREATE TRIGGER c AFTER DELETE ON child FOR EACH ROW EXECUTE FUNCTION who();
         CREATE TRIGGER d AFTER DELETE ON child REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION gone();
         ALTER TABLE parent OWNER TO transition_owner; ALTER TABLE child OWNER TO transition_owner;
         INSERT INTO parent VALUES (1), (2); INSERT INTO child VALUES (10, 1), (11, 2), (12, 2)",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    let notices = raw.query("DELETE FROM parent").notices;
    drop(raw);
    c.batch_execute("DROP OWNED BY transition_owner; DROP ROLE transition_owner").expect("clean up");
    let row = |when: &str, depth: i32| format!("{when} ROW {depth} t");
    let mut expected = vec!["BEFORE STATEMENT 2 t".to_owned()];
    expected.extend((0..3).map(|_| row("BEFORE", 2)));
    expected.extend((0..3).map(|_| row("AFTER", 1)));
    expected.push("gone: 10,11,12".to_owned());
    assert_eq!(notices, expected);
}

/// TRUNCATE never means a transition table, so the privilege on the table of that name counts.
#[test]
fn truncate_in_a_trigger_function_needs_the_privilege() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int); CREATE TABLE old_rows (secret int); INSERT INTO old_rows VALUES (1);
         CREATE FUNCTION wipe() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN TRUNCATE old_rows; RETURN NULL; END $$;
         CREATE TRIGGER wipe AFTER DELETE ON t REFERENCING OLD TABLE AS old_rows FOR EACH STATEMENT EXECUTE FUNCTION wipe();
         DROP ROLE IF EXISTS transition_truncater; CREATE ROLE transition_truncater;
         GRANT ALL ON t TO transition_truncater; INSERT INTO t VALUES (4); SET ROLE transition_truncater",
    )
    .expect("setup");
    let refused = c.execute("DELETE FROM t", &[]);
    c.batch_execute("RESET ROLE; DROP OWNED BY transition_truncater; DROP ROLE transition_truncater").expect("clean up");
    expect_code(refused, "42501");
    assert_eq!(ints(&mut c, "SELECT secret FROM old_rows"), [1]);
}

/// An action finds rows committed after its statement's snapshot: a BEFORE trigger that does not
/// change them is no reason to fail with 27000.
#[test]
fn a_foreign_key_action_fires_triggers_for_rows_newer_than_the_snapshot() {
    for (action, body, left) in [("CASCADE", "RETURN old", vec![]), ("SET NULL", "RETURN new", vec![10, 11])] {
        let (db, mut c) = setup();
        c.batch_execute(&format!(
            "CREATE TABLE par (id int PRIMARY KEY);
             CREATE TABLE ch (id int, pid int REFERENCES par ON DELETE {action});
             CREATE FUNCTION pass() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN {body}; END $$;
             CREATE TRIGGER pass BEFORE UPDATE OR DELETE ON ch FOR EACH ROW EXECUTE FUNCTION pass();
             INSERT INTO par VALUES (1); INSERT INTO ch VALUES (10, 1)"
        ))
        .expect("setup");
        c.batch_execute("BEGIN; INSERT INTO ch VALUES (11, 1)").expect("holds the parent row");
        let delete = spawn(db.connect(), "DELETE FROM par RETURNING id");
        delete.assert_waiting(&db);
        c.batch_execute("COMMIT").expect("commit");
        assert_eq!(delete.outcome(), Ok(vec![1]), "{action}");
        delete.join();
        assert_eq!(ints(&mut c, "SELECT id FROM ch WHERE pid IS NULL ORDER BY id"), left, "{action}");
        assert_eq!(ints(&mut c, "SELECT count(*)::int FROM ch"), [i32::try_from(left.len()).expect("small")], "{action}");
    }
}

/// The row a BEFORE trigger returns during an action has all its changed foreign keys checked.
#[test]
fn a_foreign_key_action_checks_what_a_before_trigger_writes() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE par (id int PRIMARY KEY); CREATE TABLE other (id int PRIMARY KEY);
         CREATE TABLE ch (pid int REFERENCES par ON DELETE SET NULL ON UPDATE CASCADE, oid int CONSTRAINT ch_other REFERENCES other);
         CREATE FUNCTION redirect() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           IF old.oid = 1 THEN new.pid := 999; ELSIF old.oid = 2 THEN new.oid := 999; ELSE new.pid := 5; END IF;
           RETURN new;
         END $$;
         CREATE TRIGGER redirect BEFORE UPDATE ON ch FOR EACH ROW EXECUTE FUNCTION redirect();
         INSERT INTO par VALUES (1), (2), (3), (5); INSERT INTO other VALUES (1), (2), (3);
         INSERT INTO ch VALUES (1, 1), (2, 2), (3, 3)",
    )
    .expect("setup");
    for (id, constraint) in [(1, "ch_pid_fkey"), (2, "ch_other")] {
        for sql in [format!("DELETE FROM par WHERE id = {id}"), format!("UPDATE par SET id = 10 WHERE id = {id}")] {
            let e = expect_code(c.execute(&sql, &[]), "23503");
            assert_eq!(e.as_db_error().and_then(|e| e.constraint()), Some(constraint), "{sql}");
        }
    }
    assert_eq!(c.execute("DELETE FROM par WHERE id = 3", &[]).expect("5 is a parent"), 1);
    assert_eq!(ints(&mut c, "SELECT pid FROM ch ORDER BY oid"), [1, 2, 5]);

    // A deferred key is checked at COMMIT.
    c.batch_execute("ALTER TABLE ch ALTER CONSTRAINT ch_other DEFERRABLE INITIALLY DEFERRED; BEGIN; DELETE FROM par WHERE id = 2")
        .expect("not checked yet");
    expect_code(c.batch_execute("COMMIT"), "23503");
}

/// Keys are checked once all actions are done: a row can follow one parent before another does.
#[test]
fn foreign_key_actions_check_keys_after_all_of_them() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE top (id int PRIMARY KEY); CREATE TABLE mid (id int PRIMARY KEY);
         CREATE TABLE low (id int REFERENCES top ON UPDATE CASCADE);
         ALTER TABLE low ADD FOREIGN KEY (id) REFERENCES mid ON UPDATE CASCADE;
         ALTER TABLE mid ADD FOREIGN KEY (id) REFERENCES top ON UPDATE CASCADE;
         INSERT INTO top VALUES (1); INSERT INTO mid VALUES (1); INSERT INTO low VALUES (1);
         UPDATE top SET id = 2",
    )
    .expect("all three follow");
    assert_eq!(ints(&mut c, "SELECT low.id FROM low JOIN mid USING (id) JOIN top USING (id)"), [2]);
}

/// Keys are checked once all of the statement is done, not after each partition, `WITH` query or
/// leaf of a `MERGE`: until then a row can have followed one parent only.
#[test]
fn foreign_key_actions_check_keys_after_the_whole_statement() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE node (tenant int, id int, PRIMARY KEY (tenant, id)) PARTITION BY LIST (id);
         CREATE TABLE node1 PARTITION OF node FOR VALUES IN (1);
         CREATE TABLE node2 PARTITION OF node FOR VALUES IN (2);
         CREATE TABLE edge (tenant int, src int, dst int,
           FOREIGN KEY (tenant, src) REFERENCES node ON UPDATE CASCADE,
           FOREIGN KEY (tenant, dst) REFERENCES node ON UPDATE CASCADE);
         INSERT INTO node VALUES (1, 1), (1, 2); INSERT INTO edge VALUES (1, 1, 2);
         CREATE TABLE a (id int PRIMARY KEY); CREATE TABLE b (id int PRIMARY KEY);
         CREATE TABLE c (id int REFERENCES a ON UPDATE CASCADE REFERENCES b ON UPDATE CASCADE);
         INSERT INTO a VALUES (1); INSERT INTO b VALUES (1); INSERT INTO c VALUES (1)",
    )
    .expect("setup");
    c.batch_execute("UPDATE node SET tenant = 2").expect("both partitions change");
    assert_eq!(ints(&mut c, "SELECT tenant FROM edge"), [2]);
    c.batch_execute("MERGE INTO node USING (VALUES (3)) v (tenant) ON true WHEN MATCHED THEN UPDATE SET tenant = v.tenant")
        .expect("both leaves change");
    assert_eq!(ints(&mut c, "SELECT tenant FROM edge"), [3]);
    c.batch_execute("WITH u AS (UPDATE a SET id = 2) UPDATE b SET id = 2").expect("both parents change");
    assert_eq!(ints(&mut c, "SELECT id FROM c"), [2]);

    // A parent that the statement leaves behind still fails it.
    expect_code(c.batch_execute("UPDATE b SET id = 3"), "23503");
    expect_code(c.batch_execute("WITH u AS (UPDATE a SET id = 4) UPDATE b SET id = 5"), "23503");
    assert_eq!(ints(&mut c, "SELECT id FROM c"), [2]);
}

/// `SET DEFAULT` updates a row whose other parent is gone already, by an action whose own cascade to
/// the row is still queued.
#[test]
fn set_default_leaves_other_keys_to_the_end_of_the_statement() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE top (id int PRIMARY KEY);
         CREATE TABLE mid (id int PRIMARY KEY, top_id int REFERENCES top ON DELETE CASCADE);
         CREATE TABLE low (mid_id int REFERENCES mid ON DELETE CASCADE,
                           top_id int REFERENCES top ON DELETE SET DEFAULT);
         INSERT INTO top VALUES (1); INSERT INTO mid VALUES (1, 1); INSERT INTO low VALUES (1, 1);
         CREATE TABLE utop (id int PRIMARY KEY);
         CREATE TABLE umid (id int PRIMARY KEY REFERENCES utop ON UPDATE CASCADE);
         CREATE TABLE ulow (mid_id int REFERENCES umid ON UPDATE CASCADE,
                            top_id int DEFAULT 9 REFERENCES utop ON UPDATE SET DEFAULT);
         INSERT INTO utop VALUES (1), (9); INSERT INTO umid VALUES (1); INSERT INTO ulow VALUES (1, 1)",
    )
    .expect("setup");
    c.batch_execute("DELETE FROM top").expect("the cascade deletes the row");
    assert_eq!(ints(&mut c, "SELECT mid_id FROM low"), [0_i32; 0]);
    c.batch_execute("UPDATE utop SET id = 2 WHERE id = 1").expect("the cascade updates the row");
    assert_eq!(ints(&mut c, "SELECT mid_id FROM ulow UNION ALL SELECT top_id FROM ulow"), [2, 9]);

    // The default has no parent row, or is the key that is gone.
    expect_code(c.batch_execute("ALTER TABLE ulow ALTER top_id SET DEFAULT 5; DELETE FROM ulow; INSERT INTO ulow VALUES (NULL, 9); UPDATE utop SET id = 3 WHERE id = 9"), "23503");
    expect_code(c.batch_execute("ALTER TABLE ulow ALTER top_id SET DEFAULT 9; DELETE FROM ulow; INSERT INTO ulow VALUES (NULL, 9); UPDATE utop SET id = 3 WHERE id = 9"), "23503");
}

/// The row that an action pointed at a missing parent is replaced by a trigger before the statement
/// ends: the check of the action's version is skipped, that of the trigger's must not be.
#[test]
fn a_key_set_by_an_action_is_checked_when_a_trigger_updates_the_row_again() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (id int PRIMARY KEY);
         CREATE TABLE c (id int DEFAULT 99 REFERENCES p ON DELETE SET DEFAULT, n int DEFAULT 0, k int UNIQUE DEFAULT 1);
         CREATE TABLE d (id int REFERENCES p ON DELETE CASCADE);
         CREATE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN UPDATE c SET n = n + 1; RETURN old; END';
         CREATE TRIGGER t BEFORE DELETE ON d FOR EACH ROW EXECUTE FUNCTION bump();
         INSERT INTO p VALUES (1); INSERT INTO c VALUES (1); INSERT INTO d VALUES (1)",
    )
    .expect("setup");
    for update in [
        "UPDATE c SET n = n + 1",
        "INSERT INTO c VALUES (NULL, 0, 1) ON CONFLICT (k) DO UPDATE SET n = c.n + 1",
        "MERGE INTO c USING (VALUES (1)) v (k) ON c.k = v.k WHEN MATCHED THEN UPDATE SET n = c.n + 1",
    ] {
        c.batch_execute(&format!(
            "CREATE OR REPLACE FUNCTION bump() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN {update}; RETURN old; END'"
        ))
        .expect("function");
        expect_code(c.batch_execute("DELETE FROM p"), "23503");
    }

    // A deferred key: the check waits for COMMIT, whichever version of the row is there then.
    c.batch_execute("ALTER TABLE c ALTER CONSTRAINT c_id_fkey DEFERRABLE INITIALLY DEFERRED; BEGIN; DELETE FROM p").expect("deferred");
    assert_eq!(ints(&mut c, "SELECT id FROM c UNION ALL SELECT n FROM c"), [99, 1]);
    expect_code(c.batch_execute("COMMIT"), "23503");

    // The key that a BEFORE trigger writes during SET NULL.
    c.batch_execute(
        "ALTER TABLE c DROP CONSTRAINT c_id_fkey, ADD FOREIGN KEY (id) REFERENCES p ON DELETE SET NULL;
         CREATE FUNCTION other() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN new.id := coalesce(new.id, 98); RETURN new; END';
         CREATE TRIGGER t BEFORE UPDATE OF id ON c FOR EACH ROW EXECUTE FUNCTION other()",
    )
    .expect("setup");
    expect_code(c.batch_execute("DELETE FROM p"), "23503");

    // With a parent for the new key, all of it succeeds.
    c.batch_execute("INSERT INTO p VALUES (98); DELETE FROM p WHERE id = 1").expect("the key has a parent");
    assert_eq!(ints(&mut c, "SELECT id FROM c UNION ALL SELECT n FROM c"), [98, 1]);
}

/// The columns of table `name`, with their types.
fn column_types(c: &mut Client, name: &str) -> String {
    let sql = "SELECT string_agg(attname || ' ' || format_type(atttypid, atttypmod), ', ' ORDER BY attnum)
               FROM pg_attribute WHERE attrelid = $1::text::regclass AND attnum > 0";
    c.query_one(sql, &[&name]).expect("pg_attribute").get(0)
}

#[test]
fn create_table_as_takes_the_lengths_of_a_transition_table_that_hides_a_table() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (k varchar(10), p numeric(8,3)); CREATE TABLE n (k varchar(3), p numeric(4,1));
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           CREATE TABLE plain AS SELECT k, p FROM n;
           CREATE TABLE star AS SELECT * FROM n;
           CREATE TABLE aliased AS SELECT x.k AS a, x.p AS b FROM n AS x;
           CREATE TABLE computed AS SELECT COALESCE(k, NULL) AS k, CASE WHEN k > 'b' THEN p ELSE p END AS p FROM n;
           CREATE TABLE nested AS SELECT (SELECT max(s.k) FROM n s) AS m, (SELECT s.k FROM n s LIMIT 1) AS k, d.p FROM (SELECT p FROM n) d;
           CREATE TABLE united AS SELECT k FROM n UNION ALL SELECT k FROM n;
           CREATE TABLE no_data AS SELECT k, p FROM n WITH NO DATA;
           CREATE TABLE qualified AS SELECT k, p FROM public.n;
           CREATE TABLE own_with AS WITH n AS (SELECT 'a'::varchar(5) AS k) SELECT k FROM n;
           CREATE TABLE around_with AS WITH w AS (SELECT k FROM n) SELECT k FROM w;
           CREATE VIEW v AS SELECT k, p FROM n;
           RETURN NULL;
         END $$;
         CREATE TRIGGER tr AFTER INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION f();
         INSERT INTO t VALUES ('abcdefgh', 12345.678)",
    )
    .expect("insert");
    for (table, types) in [
        ("plain", "k character varying(10), p numeric(8,3)"),
        ("star", "k character varying(10), p numeric(8,3)"),
        ("aliased", "a character varying(10), b numeric(8,3)"),
        ("computed", "k character varying(10), p numeric(8,3)"),
        ("nested", "m text, k character varying(10), p numeric(8,3)"),
        ("united", "k character varying(10)"),
        ("no_data", "k character varying(10), p numeric(8,3)"),
        // These don't read the transition table.
        ("qualified", "k character varying(3), p numeric(4,1)"),
        ("own_with", "k character varying(5)"),
        ("v", "k character varying(3), p numeric(4,1)"),
        ("around_with", "k character varying(10)"),
    ] {
        assert_eq!(column_types(&mut c, table), types, "{table}");
    }
    // The rows fit the columns they are in.
    c.batch_execute("UPDATE plain SET k = k, p = p").expect("update");
}

/// `(n).*` has the columns of the transition table, not those of the table it hides, which has the same types in
/// another order (#650).
#[test]
fn a_row_star_over_a_transition_table_that_hides_a_table_has_its_columns() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a varchar(10), b varchar(3)); CREATE TABLE n (b varchar(3), a varchar(10));
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN
           CREATE TABLE star AS SELECT (n).* FROM n;
           CREATE TABLE nested AS SELECT s.* FROM (SELECT (x).* FROM n x) s;
           CREATE TABLE no_data AS SELECT (n).* FROM n WITH NO DATA;
           CREATE TABLE qualified AS SELECT (n).* FROM public.n;
           CREATE VIEW v AS SELECT (n).* FROM n;
           RETURN NULL;
         END $$;
         CREATE TRIGGER tr AFTER INSERT ON t REFERENCING NEW TABLE AS n FOR EACH STATEMENT EXECUTE FUNCTION f();
         INSERT INTO t VALUES ('abcdefgh', 'xyz')",
    )
    .expect("insert");
    let (added, hidden) = ("a character varying(10), b character varying(3)", "b character varying(3), a character varying(10)");
    for (table, types) in [("star", added), ("nested", added), ("no_data", added), ("qualified", hidden), ("v", hidden)] {
        assert_eq!(column_types(&mut c, table), types, "{table}");
    }
    c.batch_execute("UPDATE star SET a = a, b = b").expect("the values fit");
}
