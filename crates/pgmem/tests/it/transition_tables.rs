//! Transition tables (#407): what the corpus (`conformance/ddl/transition_tables.slt`) cannot show,
//! such as COPY, notices and the role that a foreign key's action runs as.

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
