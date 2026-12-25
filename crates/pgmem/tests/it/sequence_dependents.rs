//! What depends on a sequence: views and defaults block dropping it, with its column or table
//! too; and `regclass` constants resolve when a statement stores them (#257).

use crate::support::{RawConn, expect_code, message, setup, texts};
use postgres::Client;

/// Runs `sql`, which must be refused with 2BP01 `cannot drop <what> because ...`; its DETAIL.
fn refused(c: &mut Client, sql: &str, what: &str) -> String {
    let e = expect_code(c.batch_execute(sql), "2BP01");
    assert_eq!(message(&e), format!("cannot drop {what} because other objects depend on it"), "{sql}");
    e.as_db_error().and_then(|d| d.detail()).unwrap_or_default().to_owned()
}

fn exists(c: &mut Client, relation: &str) -> bool {
    c.query_one("SELECT to_regclass($1) IS NOT NULL", &[&relation]).expect("to_regclass").get(0)
}

#[test]
fn views_depend_on_the_sequences_they_name() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id serial, x int);
         CREATE VIEW v AS SELECT nextval('t_id_seq') AS n;
         CREATE VIEW over_v AS SELECT n FROM v;
         CREATE VIEW both_v AS SELECT x FROM t WHERE x < (SELECT currval('t_id_seq'::regclass));
         CREATE VIEW reads AS SELECT last_value FROM t_id_seq;
         CREATE MATERIALIZED VIEW mv AS SELECT 't_id_seq'::regclass AS s;",
    )
    .expect("setup");
    let on_sequence = "view v depends on sequence t_id_seq\nview over_v depends on view v\n\
                       view both_v depends on sequence t_id_seq\nview reads depends on sequence t_id_seq\n\
                       materialized view mv depends on sequence t_id_seq";
    assert_eq!(refused(&mut c, "ALTER TABLE t DROP COLUMN id", "column id of table t"), on_sequence);
    assert_eq!(
        refused(&mut c, "DROP SEQUENCE t_id_seq", "sequence t_id_seq"),
        format!("default value for column id of table t depends on sequence t_id_seq\n{on_sequence}")
    );
    // both_v reads the table itself.
    assert_eq!(
        refused(&mut c, "DROP TABLE t", "table t"),
        "view v depends on sequence t_id_seq\nview over_v depends on view v\nview reads depends on sequence t_id_seq\n\
         materialized view mv depends on sequence t_id_seq\nview both_v depends on table t"
    );
    assert!(exists(&mut c, "t_id_seq"));

    for (sql, first) in [
        ("ALTER TABLE t DROP COLUMN id CASCADE", "drop cascades to 5 other objects\ndrop cascades to view v\n"),
        ("DROP TABLE t CASCADE", "drop cascades to 5 other objects\ndrop cascades to view v\n"),
        ("DROP SEQUENCE t_id_seq CASCADE", "drop cascades to 6 other objects\ndrop cascades to default value for column id of table t\n"),
    ] {
        let mut raw = RawConn::connect(&db, &mut c);
        raw.query("BEGIN");
        let r = raw.query(sql);
        assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
        assert_eq!(r.notices.len(), 1, "{sql}: {:?}", r.notices);
        assert!(r.notices[0].starts_with(first), "{sql}: {:?}", r.notices);
        raw.query("ROLLBACK");
    }
    c.batch_execute("DROP TABLE t CASCADE").expect("cascade");
    for gone in ["t_id_seq", "v", "over_v", "both_v", "reads", "mv"] {
        assert!(!exists(&mut c, gone), "{gone}");
    }
}

#[test]
fn drop_identity_keeps_a_used_sequence() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int GENERATED ALWAYS AS IDENTITY); CREATE VIEW v AS SELECT nextval('t_id_seq')").expect("setup");
    let detail = refused(&mut c, "ALTER TABLE t ALTER id DROP IDENTITY", "sequence t_id_seq");
    assert_eq!(detail, "view v depends on sequence t_id_seq");
    c.batch_execute("INSERT INTO t DEFAULT VALUES; DROP VIEW v; ALTER TABLE t ALTER id DROP IDENTITY").expect("without the view");
    assert!(!exists(&mut c, "t_id_seq"));
}

#[test]
fn drop_table_with_its_sequence_used_elsewhere() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id serial, y int DEFAULT nextval('t_id_seq'));
         CREATE TABLE u (z int DEFAULT nextval('t_id_seq'));
         CREATE TABLE other (a int)",
    )
    .expect("setup");
    let line = "default value for column z of table u depends on sequence t_id_seq";
    assert_eq!(refused(&mut c, "DROP TABLE t", "table t"), line);
    let e = expect_code(c.batch_execute("DROP TABLE t, other"), "2BP01");
    assert_eq!(message(&e), "cannot drop desired object(s) because other objects depend on them");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(line));
    // Dropped together, in either order, nothing is left depending on it.
    c.batch_execute("BEGIN; DROP TABLE t, u; ROLLBACK; BEGIN; DROP TABLE u, t; ROLLBACK").expect("together");
    c.batch_execute("DROP TABLE t CASCADE; INSERT INTO u DEFAULT VALUES").expect("cascade");
    assert_eq!(texts(&mut c, "SELECT z::text FROM u"), vec![vec![None]]);
    assert!(!exists(&mut c, "t_id_seq"));

    // Defaults of the table itself, its children and its partitions go with it.
    c.batch_execute(
        "CREATE TABLE own (id serial, y int DEFAULT nextval('own_id_seq')); DROP TABLE own;
         CREATE TABLE p (id serial, k int) PARTITION BY LIST (k); CREATE TABLE p1 PARTITION OF p DEFAULT; DROP TABLE p;
         CREATE TABLE par (id serial); CREATE TABLE kid () INHERITS (par)",
    )
    .expect("own defaults");
    assert_eq!(refused(&mut c, "DROP TABLE par", "table par"), "table kid depends on table par");
}

// Names follow the search path the view or default was created under, not the session's.
#[test]
fn sequence_dependents_in_other_schemas() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SCHEMA b; CREATE SEQUENCE a.s; CREATE SEQUENCE b.s; SET search_path = a, public;
         CREATE VIEW va AS SELECT pg_catalog.nextval('s'); CREATE TABLE ta (i int DEFAULT nextval('S'));
         SET search_path = b, public; DROP SEQUENCE s",
    )
    .expect("b.s has no dependents");
    assert_eq!(
        refused(&mut c, "DROP SEQUENCE a.s", "sequence a.s"),
        "view a.va depends on sequence a.s\ndefault value for column i of table a.ta depends on sequence a.s"
    );
    // A text argument is converted when the default runs: no dependency.
    c.batch_execute("CREATE SEQUENCE late; CREATE TABLE lt (i int DEFAULT nextval('late'::text)); DROP SEQUENCE late").expect("text");
}

#[test]
fn stored_regclass_constants_must_name_a_relation() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE TABLE p (a int) PARTITION BY LIST (a)").expect("setup");
    for sql in [
        "CREATE TABLE c (id int DEFAULT nextval('s'))",
        "CREATE TABLE c (id int DEFAULT nextval('s'::regclass))",
        "CREATE TABLE c (id int DEFAULT 1 + setval('s', 1))",
        "CREATE TABLE c (id regclass DEFAULT 's')",
        "CREATE TABLE c (id int CHECK (id > currval('s')))",
        "CREATE TABLE c PARTITION OF p (a DEFAULT nextval('s')) DEFAULT",
        "CREATE VIEW c AS SELECT nextval('s')",
        "CREATE MATERIALIZED VIEW c AS SELECT nextval('s') WITH NO DATA",
        "ALTER TABLE t ADD COLUMN b int DEFAULT nextval('s')",
        "ALTER TABLE t ALTER COLUMN a SET DEFAULT nextval('s')",
        "SELECT CASE WHEN true THEN 1 ELSE nextval('s') END",
    ] {
        let e = expect_code(c.batch_execute(sql), "42P01");
        assert_eq!(message(&e), "relation \"s\" does not exist", "{sql}");
    }
    let e = expect_code(c.batch_execute("CREATE TABLE c (id int DEFAULT nextval('nos.s'))"), "42P01");
    assert_eq!(message(&e), "relation \"nos.s\" does not exist");
    assert!(!exists(&mut c, "c"));
    c.batch_execute("CREATE TABLE c (id int DEFAULT nextval('s'::text))").expect("resolved when it runs");
    expect_code(c.batch_execute("INSERT INTO c DEFAULT VALUES"), "42P01");
}

// The sequences of the table's own serial and identity columns exist before its expressions
// are analyzed, whatever the columns' order.
#[test]
fn defaults_can_name_the_tables_own_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (y int DEFAULT nextval('t_id_seq'), id serial, g int GENERATED ALWAYS AS IDENTITY,
                         w int DEFAULT nextval('public.t_g_seq'), CHECK (y <> currval('t_id_seq') + 100));
         INSERT INTO t DEFAULT VALUES;
         ALTER TABLE t ADD COLUMN b serial, ADD COLUMN d int DEFAULT nextval('t_b_seq');
         INSERT INTO t DEFAULT VALUES;
         CREATE TABLE r (id serial, y int DEFAULT nextval('r_id_seq'));
         ALTER SEQUENCE r_id_seq RENAME TO renamed;
         INSERT INTO r DEFAULT VALUES",
    )
    .expect("own sequences");
    assert_eq!(
        texts(&mut c, "SELECT count(*)::text, count(DISTINCT y)::text FROM t"),
        vec![vec![Some("2".to_owned()), Some("2".to_owned())]]
    );
}

#[test]
fn drop_column_if_exists_notice() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int, x int); CREATE TABLE kid (nope int) INHERITS (t);
         CREATE TABLE p (a int) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p DEFAULT",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("ALTER TABLE t DROP COLUMN IF EXISTS nope, DROP COLUMN IF EXISTS x, DROP COLUMN IF EXISTS nada CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.notices,
        ["column \"nope\" of relation \"t\" does not exist, skipping", "column \"nada\" of relation \"t\" does not exist, skipping"]
    );
    assert_eq!(
        raw.query("ALTER TABLE p DROP COLUMN IF EXISTS nope").notices,
        ["column \"nope\" of relation \"p\" does not exist, skipping"]
    );
}
