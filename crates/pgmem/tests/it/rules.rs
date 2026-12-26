//! Rewrite rules: what the corpus (`ddl/rules.slt`) cannot record, checked against PostgreSQL 18, and
//! that pgmem refuses the statements it would have to rewrite.

use crate::support::{TestDb, expect_code, message, setup, text_value, texts};
use std::io::Write;

const SETUP: &str = "CREATE TABLE t (a int PRIMARY KEY, b text, z int);
     CREATE TABLE log (a int, msg text);
     CREATE VIEW v AS SELECT a, b FROM t;
     CREATE FUNCTION f(int) RETURNS int LANGUAGE sql AS 'SELECT $1';
     CREATE TYPE mood AS ENUM ('sad', 'ok');
     CREATE TABLE moods (m mood);
     CREATE SEQUENCE sq;
     CREATE RULE r1 AS ON INSERT TO t WHERE f(new.z) > 1 DO INSERT INTO log VALUES (new.a, 'ins');
     CREATE RULE r2 AS ON INSERT TO t DO INSERT INTO moods VALUES ('sad');
     CREATE RULE r3 AS ON INSERT TO t DO SELECT nextval('sq');
     CREATE RULE r4 AS ON INSERT TO v DO INSTEAD INSERT INTO log VALUES (new.a);
     CREATE VIEW vl AS SELECT a FROM log;
     CREATE RULE r5 AS ON INSERT TO vl DO INSTEAD NOTHING;
     CREATE RULE r6 AS ON INSERT TO t DO SELECT * FROM vl";

/// (message, DETAIL, HINT) of the error `sql` fails with.
fn failure(c: &mut postgres::Client, sql: &str, code: &str) -> (String, Option<String>, Option<String>) {
    let e = expect_code(c.batch_execute(sql), code);
    let db = e.as_db_error();
    (message(&e), db.and_then(|d| d.detail()).map(str::to_owned), db.and_then(|d| d.hint()).map(str::to_owned))
}

#[test]
fn a_drop_lists_the_rules_in_the_way() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    for (sql, detail) in [
        (
            "DROP TABLE log",
            "rule r1 on table t depends on table log\nrule r4 on view v depends on table log\n\
             view vl depends on table log\nrule r6 on table t depends on view vl",
        ),
        ("DROP TABLE t", "view v depends on table t"),
        ("DROP FUNCTION f(int)", "rule r1 on table t depends on function f(integer)"),
        ("DROP TYPE mood", "column m of table moods depends on type mood\nrule r2 on table t depends on type mood"),
        ("DROP SEQUENCE sq", "rule r3 on table t depends on sequence sq"),
        ("ALTER TABLE t DROP COLUMN z", "rule r1 on table t depends on column z of table t"),
        ("ALTER TABLE log DROP COLUMN msg", "rule r1 on table t depends on column msg of table log"),
    ] {
        assert_eq!(failure(&mut c, sql, "2BP01").1.as_deref(), Some(detail), "{sql}");
    }
    let (_, detail, _) = failure(&mut c, "ALTER TABLE t ALTER COLUMN z TYPE bigint", "0A000");
    assert_eq!(detail.as_deref(), Some("rule r1 on table t depends on column \"z\""));
    c.batch_execute("DROP TYPE mood CASCADE; DROP TABLE log CASCADE").expect("cascade");
    assert_eq!(text_value(&mut c, "SELECT string_agg(rulename, ',') FROM pg_rules WHERE tablename = 't'").as_deref(), Some("r3"));
}

#[test]
fn errors_carry_details_and_hints() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    let mut check = |sql: &str, code: &str, detail: Option<&str>, hint: Option<&str>| {
        let (_, d, h) = failure(&mut c, sql, code);
        assert_eq!((d.as_deref(), h.as_deref()), (detail, hint), "{sql}");
    };
    check("CREATE RULE r AS ON INSERT TO sq DO NOTHING", "42809", Some("This operation is not supported for sequences."), None);
    check(
        "CREATE RULE r AS ON INSERT TO t WHERE old.a > 1 DO NOTHING",
        "42P01",
        Some("There is an entry for table \"old\", but it cannot be referenced from this part of the query."),
        None,
    );
    check(
        "CREATE RULE r AS ON INSERT TO v DO INSTEAD INSERT INTO log VALUES (1) RETURNING msg, a",
        "42P17",
        Some("RETURNING list entry has type text, but column has type integer."),
        None,
    );
    check(
        "CREATE OR REPLACE RULE \"_RETURN\" AS ON SELECT TO v DO INSTEAD SELECT a, b AS c FROM t",
        "42P17",
        Some("SELECT target entry is named \"c\"."),
        None,
    );
    check("DROP RULE \"_RETURN\" ON v", "2BP01", None, Some("You can drop view v instead."));
    check(
        "CREATE TABLE n (a int); CREATE RULE n1 AS ON INSERT TO n DO INSTEAD NOTHING; INSERT INTO n VALUES (1) RETURNING a",
        "0A000",
        None,
        Some("You need an unconditional ON INSERT DO INSTEAD rule with a RETURNING clause."),
    );
}

#[test]
fn copy_fires_no_rules() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE n (a int); CREATE RULE n1 AS ON INSERT TO n DO INSTEAD NOTHING").expect("setup");
    assert_eq!(c.execute("INSERT INTO n VALUES (1)", &[]).expect("insert"), 0);
    let mut w = c.copy_in("COPY n FROM STDIN").expect("copy");
    w.write_all(b"5\n6\n").expect("rows");
    assert_eq!(w.finish().expect("finish"), 2);
    // A failed COPY leaves nothing behind that would exempt the next statement.
    let mut w = c.copy_in("COPY n FROM STDIN").expect("copy");
    w.write_all(b"x\n").expect("rows");
    w.finish().expect_err("bad row");
    assert_eq!(c.execute("INSERT INTO n VALUES (1)", &[]).expect("insert"), 0);
    assert_eq!(texts(&mut c, "SELECT a FROM n ORDER BY a"), [[Some("5".to_owned())], [Some("6".to_owned())]]);
}

/// COPY fires neither the rules of the partitioned table it names nor those of the partitions the
/// rows go to, and a rule with an action on a partition does not stop a statement on its parent.
#[test]
fn rules_of_partitions_do_not_apply_to_their_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE p (a int) PARTITION BY LIST (a);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1); CREATE TABLE p2 PARTITION OF p FOR VALUES IN (2, 3);
         CREATE TABLE log (a int);
         CREATE RULE r1 AS ON INSERT TO p1 DO INSTEAD NOTHING;
         CREATE RULE r2 AS ON INSERT TO p2 DO ALSO INSERT INTO log VALUES (new.a);
         CREATE RULE r3 AS ON UPDATE TO p2 DO ALSO INSERT INTO log VALUES (new.a);
         CREATE RULE r4 AS ON DELETE TO p2 DO ALSO INSERT INTO log VALUES (old.a)",
    )
    .expect("setup");
    let mut w = c.copy_in("COPY p FROM STDIN").expect("copy");
    w.write_all(b"1\n1\n2\n").expect("rows");
    assert_eq!(w.finish().expect("finish"), 3);
    assert_eq!(c.execute("INSERT INTO p VALUES (1), (2)", &[]).expect("insert"), 2);
    // Two rows move from p1 to p2.
    assert_eq!(c.execute("UPDATE p SET a = 3 WHERE a = 1 AND ctid <> '(0,1)'", &[]).expect("update"), 2);
    assert_eq!(c.execute("DELETE FROM p WHERE a = 2", &[]).expect("delete"), 2);
    let rows: Vec<Option<String>> = texts(&mut c, "SELECT a FROM p ORDER BY a").into_iter().flatten().collect();
    assert_eq!(rows, ["1", "3", "3"].map(|v| Some(v.to_owned())));
    assert_eq!(text_value(&mut c, "SELECT count(*) FROM log").as_deref(), Some("0"));
}

/// pgmem does not rewrite statements: silently leaving a rule out would be worse than an error.
#[test]
fn statements_a_rule_would_rewrite_are_refused() {
    let db = TestDb::pgmem();
    let mut c = db.connect();
    c.batch_execute(
        "CREATE TABLE t (a int); CREATE TABLE log (a int); CREATE VIEW v AS SELECT a FROM t;
         CREATE VIEW over AS SELECT a FROM t; CREATE VIEW twice AS SELECT a FROM over;
         CREATE RULE audit AS ON INSERT TO t DO ALSO INSERT INTO log VALUES (new.a);
         CREATE RULE keep AS ON DELETE TO t WHERE old.a > 5 DO INSTEAD NOTHING;
         CREATE RULE vi AS ON INSERT TO v DO INSTEAD INSERT INTO t VALUES (new.a)",
    )
    .expect("setup");
    for (sql, text) in [
        ("INSERT INTO t VALUES (1)", "INSERT on \"t\" fires rule \"audit\", which is not supported by pgmem"),
        ("WITH w AS (INSERT INTO t VALUES (1)) SELECT 1", "INSERT on \"t\" fires rule \"audit\", which is not supported by pgmem"),
        ("DELETE FROM t", "DELETE on \"t\" fires rule \"keep\", which is not supported by pgmem"),
        ("INSERT INTO twice VALUES (1)", "INSERT on \"t\" fires rule \"audit\", which is not supported by pgmem"),
        ("INSERT INTO v VALUES (1)", "INSERT on \"v\" fires rule \"vi\", which is not supported by pgmem"),
    ] {
        assert_eq!(failure(&mut c, sql, "0A000").0, text, "{sql}");
    }
    c.batch_execute("UPDATE t SET a = 2; ALTER TABLE t DISABLE RULE audit; INSERT INTO t VALUES (1)").expect("no rule fires");
}

#[test]
fn a_rule_is_kept_when_another_session_creates_a_table() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t1 (a int)").expect("setup");
    let mut other = db.connect();
    let mut txn = c.transaction().expect("begin");
    txn.batch_execute("CREATE RULE r AS ON INSERT TO t1 DO NOTHING").expect("rule");
    other.batch_execute("CREATE TABLE t2 (a int)").expect("table");
    txn.commit().expect("commit");
    let found =
        "SELECT (SELECT count(*) FROM pg_rules WHERE rulename = 'r') || ' ' || (SELECT count(*) FROM pg_class WHERE relname = 't2')";
    assert_eq!(text_value(&mut other, found).as_deref(), Some("1 1"));
}
