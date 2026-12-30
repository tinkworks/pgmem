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

// A partition copies its parent's default, which goes with the parent.
#[test]
fn partitions_of_a_dropped_table_do_not_keep_a_sequence() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE TABLE x (id serial);
         CREATE TABLE p (k int, i int DEFAULT nextval('x_id_seq')) PARTITION BY LIST (k);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1) PARTITION BY LIST (k);
         CREATE TABLE a.p11 PARTITION OF p1 DEFAULT",
    )
    .expect("setup");
    c.batch_execute("BEGIN; DROP TABLE x, p; ROLLBACK; BEGIN; DROP TABLE p, x; ROLLBACK").expect("together");
    let line = |table: &str| format!("default value for column i of table {table} depends on sequence x_id_seq");
    let all = [line("p"), line("p1"), line("a.p11")].join("\n");
    assert_eq!(refused(&mut c, "DROP TABLE x", "table x"), all);

    // With CASCADE they are not listed either.
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("DROP TABLE x, p CASCADE");
    assert!(r.errors.is_empty() && r.notices.is_empty(), "{:?} {:?}", r.errors, r.notices);
}

#[test]
fn drop_schema_and_drop_owned_take_partitions_with_their_defaults() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SCHEMA b; CREATE SEQUENCE a.s;
         CREATE TABLE a.p (k int, i int DEFAULT nextval('a.s')) PARTITION BY LIST (k);
         CREATE TABLE b.p1 PARTITION OF a.p DEFAULT",
    )
    .expect("setup");
    let detail = refused(&mut c, "DROP SCHEMA a", "schema a");
    assert_eq!(detail, "sequence a.s depends on schema a\ntable a.p depends on schema a");

    // The partition has another owner.
    c.batch_execute(
        "DROP ROLE IF EXISTS sd_owner; CREATE ROLE sd_owner; CREATE TABLE x (id serial);
         CREATE TABLE p (k int, i int DEFAULT nextval('x_id_seq')) PARTITION BY LIST (k); CREATE TABLE p1 PARTITION OF p DEFAULT;
         ALTER TABLE x OWNER TO sd_owner; ALTER TABLE ONLY p OWNER TO sd_owner",
    )
    .expect("setup");
    let dropped = c.batch_execute("DROP OWNED BY sd_owner");
    // A role is global on a server, so it goes before anything can fail.
    c.batch_execute("DROP OWNED BY sd_owner CASCADE; DROP ROLE sd_owner").expect("cleanup");
    dropped.expect("the partition goes with its parent");
    assert!(!exists(&mut c, "p1"));
}

#[test]
fn dependents_are_named_with_quotes() {
    let (_db, mut c) = setup();
    c.batch_execute(r#"CREATE TABLE "Q t" ("Id" serial); CREATE VIEW "V w" AS SELECT nextval('"Q t_Id_seq"')"#).expect("setup");
    let line = r#"view "V w" depends on sequence "Q t_Id_seq""#;
    assert_eq!(refused(&mut c, r#"ALTER TABLE "Q t" DROP COLUMN "Id""#, r#"column Id of table "Q t""#), line);
    assert_eq!(refused(&mut c, r#"DROP TABLE "Q t""#, r#"table "Q t""#), line);
}

#[test]
fn views_over_a_partition_keep_its_parent() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SCHEMA b; CREATE TABLE a.p (k int) PARTITION BY LIST (k);
         CREATE TABLE b.p1 PARTITION OF a.p FOR VALUES IN (1) PARTITION BY LIST (k); CREATE TABLE b.p2 PARTITION OF b.p1 DEFAULT;
         CREATE VIEW b.v AS SELECT * FROM b.p2; CREATE MATERIALIZED VIEW m AS SELECT * FROM b.p1; CREATE TABLE o (a int)",
    )
    .expect("setup");
    let users = "view b.v depends on table b.p2\nmaterialized view m depends on table b.p1";
    assert_eq!(refused(&mut c, "DROP TABLE a.p", "table a.p"), users);
    assert_eq!(refused(&mut c, "DROP SCHEMA a", "schema a"), format!("table a.p depends on schema a\n{users}"));
    let e = expect_code(c.batch_execute("DROP TABLE o, a.p"), "2BP01");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(users));
    c.batch_execute("DROP SCHEMA a CASCADE").expect("cascade");
    assert!(!exists(&mut c, "b.p1") && !exists(&mut c, "b.p2") && !exists(&mut c, "b.v") && !exists(&mut c, "m"));
}

// A foreign key to a partition, and a column of its row type, are found whichever command drops the
// parent, also when the partition is in another schema or has another owner.
#[test]
fn what_uses_a_partition_goes_with_its_parent() {
    let (_db, mut c) = setup();
    let users = "column c of table w depends on type b.p1\nconstraint z_k_fkey on table z depends on table b.p1";
    for (sql, what, first) in [
        ("DROP TABLE a.p", "table a.p", ""),
        ("DROP SCHEMA a", "schema a", "table a.p depends on schema a\n"),
        ("DROP OWNED BY parent_owner", "table a.p", ""),
    ] {
        c.batch_execute(
            "BEGIN;
             CREATE ROLE parent_owner; CREATE ROLE partition_owner; CREATE SCHEMA a; CREATE SCHEMA b;
             CREATE TABLE a.p (k int PRIMARY KEY) PARTITION BY LIST (k); CREATE TABLE b.p1 PARTITION OF a.p DEFAULT;
             ALTER TABLE a.p OWNER TO parent_owner; ALTER TABLE b.p1 OWNER TO partition_owner;
             CREATE TABLE z (k int REFERENCES b.p1); CREATE TABLE w (k int, c b.p1);
             SAVEPOINT s",
        )
        .expect("setup");
        assert_eq!(refused(&mut c, sql, what), format!("{first}{users}"), "{sql}");
        c.batch_execute(&format!("ROLLBACK TO s; {sql} CASCADE; INSERT INTO z VALUES (1); INSERT INTO w VALUES (1)"))
            .unwrap_or_else(|e| panic!("{sql} CASCADE: {e:?}"));
        assert!(!exists(&mut c, "b.p1"), "{sql}");
        c.batch_execute("ROLLBACK").expect("rollback");
    }
}

// PostgreSQL refuses it: the view would depend on a sequence that depends on the view.
#[test]
fn a_materialized_view_owns_no_sequence() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int); CREATE SEQUENCE s; CREATE MATERIALIZED VIEW m AS SELECT a, nextval('s') AS n FROM t")
        .expect("setup");
    for sql in ["ALTER SEQUENCE s OWNED BY m.n", "CREATE SEQUENCE s2 OWNED BY m.n"] {
        let e = expect_code(c.batch_execute(sql), "42809");
        assert_eq!(message(&e), "sequence cannot be owned by relation \"m\"");
        assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("This operation is not supported for materialized views."));
    }
    assert_eq!(refused(&mut c, "DROP TABLE t", "table t"), "materialized view m depends on table t");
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
         ALTER TABLE t ADD COLUMN e serial CHECK (e <= currval('t_e_seq')),
                       ADD COLUMN f int GENERATED ALWAYS AS IDENTITY CHECK (f <= currval('public.t_f_seq') AND e > 0);
         INSERT INTO t DEFAULT VALUES;
         CREATE TABLE l (LIKE t INCLUDING IDENTITY, z int DEFAULT nextval('l_g_seq'));
         CREATE TABLE r (id serial, y int DEFAULT nextval('r_id_seq'));
         ALTER SEQUENCE r_id_seq RENAME TO renamed;
         INSERT INTO r DEFAULT VALUES",
    )
    .expect("own sequences");
    assert_eq!(
        texts(&mut c, "SELECT count(*)::text, count(DISTINCT y)::text FROM t"),
        vec![vec![Some("3".to_owned()), Some("3".to_owned())]]
    );
}

// The same through a parent table, whose children get the column with its CHECK.
#[test]
fn an_added_columns_check_names_its_sequence_in_the_children() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int); CREATE TABLE kid () INHERITS (t);
         INSERT INTO t VALUES (1); INSERT INTO kid VALUES (2);
         ALTER TABLE t ADD COLUMN b serial CHECK (b <= currval('t_b_seq'));
         INSERT INTO kid VALUES (3);
         CREATE TABLE p (a int) PARTITION BY LIST (a); CREATE TABLE p1 PARTITION OF p DEFAULT;
         ALTER TABLE p ADD COLUMN b serial CHECK (b <= currval('p_b_seq'));
         INSERT INTO p VALUES (1)",
    )
    .expect("added to the children");
    assert_eq!(texts(&mut c, "SELECT count(DISTINCT b)::text FROM t"), [[Some("3".to_owned())]]);
}

// A temporary table's sequences are found through the `pg_temp` alias too, also when the table is
// the session's first; and any table's with the database's name in front.
#[test]
fn own_sequences_through_pg_temp_and_the_databases_name() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TEMP TABLE c (id serial, y int DEFAULT nextval('pg_temp.c_id_seq'), z int DEFAULT nextval('c_id_seq'),
                              CHECK (id <= currval('pg_temp.c_id_seq')));
         INSERT INTO c DEFAULT VALUES;
         ALTER TABLE c ADD COLUMN b serial CHECK (b <= currval('pg_temp.c_b_seq'));
         INSERT INTO c DEFAULT VALUES",
    )
    .expect("pg_temp");
    let db = texts(&mut c, "SELECT quote_ident(current_database())")[0][0].clone().expect("name");
    c.batch_execute(&format!("CREATE TABLE q (id serial, y int DEFAULT nextval('{db}.public.q_id_seq')); INSERT INTO q DEFAULT VALUES"))
        .expect("with the database's name");
    assert_eq!(texts(&mut c, "SELECT count(DISTINCT y)::text FROM c"), [[Some("2".to_owned())]]);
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

// A statement binds every default of its table. One that names a sequence or table that was
// dropped or moved with its schema or owner must not fail the statements that don't use it.
#[test]
fn stale_defaults_do_not_fail_statements_that_skip_them() {
    let (_db, mut c) = setup();
    for (relation, default) in [
        ("SEQUENCE a.s", "int DEFAULT nextval('a.s')"),
        ("SEQUENCE a.s", "regclass DEFAULT 'a.s'::regclass"),
        ("TABLE a.s ()", "regclass DEFAULT 'a.s'"),
    ] {
        for change in
            ["DROP SCHEMA a CASCADE", "ALTER SCHEMA a RENAME TO b", "ALTER TABLE a.s SET SCHEMA b", "DROP OWNED BY seq_owner CASCADE"]
        {
            let kind = relation.split(' ').next().expect("kind");
            let sql = format!(
                "BEGIN;
                 CREATE ROLE seq_owner; CREATE SCHEMA a; CREATE {relation}; ALTER {kind} a.s OWNER TO seq_owner;
                 CREATE TABLE parent (k int PRIMARY KEY);
                 CREATE TABLE t (id {default}, x int, k int DEFAULT 7 REFERENCES parent ON DELETE SET DEFAULT);
                 INSERT INTO parent VALUES (1), (7); INSERT INTO t VALUES (1, 1, 1);
                 {schema_b}
                 {change};
                 UPDATE t SET x = 2;
                 INSERT INTO t VALUES (2, 2, 1);
                 MERGE INTO t USING (VALUES (2), (3)) v(x) ON t.x = v.x
                   WHEN MATCHED THEN UPDATE SET x = 5 WHEN NOT MATCHED THEN INSERT VALUES (3, v.x, 1);
                 DELETE FROM parent WHERE k = 1;
                 ALTER TABLE t ADD CONSTRAINT x_id UNIQUE (id);
                 CREATE TABLE copied (LIKE t INCLUDING ALL);
                 CREATE TABLE child () INHERITS (t);
                 CREATE TABLE child_x (x int DEFAULT 3) INHERITS (t);
                 ALTER TABLE t ALTER COLUMN id TYPE bigint",
                schema_b = if change.ends_with("SET SCHEMA b") { "CREATE SCHEMA b;" } else { "" },
            );
            c.batch_execute(&sql).unwrap_or_else(|e| panic!("{change}, {default}: {e:?}"));
            assert_eq!(
                texts(&mut c, "SELECT x::text, k::text FROM t ORDER BY x"),
                [["3", "7"], ["5", "7"], ["5", "7"]].map(|r| r.map(|v| Some(v.to_owned())).to_vec()),
                "{change}, {default}"
            );
            c.batch_execute("ROLLBACK").expect("rollback");
        }
    }
}

// The same for the other expressions a table or view stores: what copies, reads or checks them
// again must not look up the relation a constant named when it was stored.
#[test]
fn stale_constants_in_stored_expressions_do_not_fail_other_statements() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SEQUENCE a.s;
         CREATE DOMAIN d AS int CHECK (VALUE > 0 OR 'a.s'::regclass IS NULL);
         CREATE TABLE t (x int, r regclass, CONSTRAINT r_s CHECK (x > 0 OR r = 'a.s'::regclass),
                         g bool GENERATED ALWAYS AS (x > 0 OR r = 'a.s'::regclass) STORED);
         CREATE INDEX ON t (x) WHERE x > 0 OR r = 'a.s'::regclass;
         CREATE VIEW v AS SELECT x, nextval('a.s') AS n FROM t WHERE x > 1;
         CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER before_row BEFORE INSERT ON t FOR EACH ROW
           WHEN (NEW.x > 0 OR NEW.r = 'a.s'::regclass) EXECUTE FUNCTION f();
         CREATE TRIGGER after_row AFTER INSERT OR UPDATE ON t FOR EACH ROW
           WHEN (NEW.x > 0 OR NEW.r = 'a.s'::regclass) EXECUTE FUNCTION f();
         CREATE FUNCTION ret(x bigint) RETURNS bigint LANGUAGE sql
           RETURN CASE WHEN x > 0 THEN x ELSE nextval('a.s') END;
         CREATE FUNCTION atomic(x bigint) RETURNS bigint LANGUAGE sql
           BEGIN ATOMIC SELECT CASE WHEN x > 0 THEN x ELSE nextval('a.s'::regclass) END; END;
         SET search_path = a, public;
         CREATE FUNCTION public.on_path(x bigint) RETURNS bigint LANGUAGE sql
           RETURN CASE WHEN x > 0 THEN x ELSE nextval('s') END;
         SET search_path = public;
         SELECT on_path(1);
         ALTER SCHEMA a RENAME TO b;
         SELECT ret(1), atomic(1), on_path(1);
         INSERT INTO t (x) VALUES (1);
         UPDATE t SET x = 1;
         CREATE TABLE copied (LIKE t INCLUDING ALL);
         CREATE TABLE child () INHERITS (t);
         CREATE TABLE columns (LIKE v);
         CREATE TABLE with_d (v d);
         INSERT INTO with_d VALUES (1);
         ALTER TABLE t ADD COLUMN y int",
    )
    .expect("statements over stale constants");
    assert!(texts(&mut c, "SELECT x::text FROM v").is_empty());
}

// A stored function body or trigger condition is not analyzed again for the privilege check of
// a role that is no superuser: columns and functions are checked, stale constants are not.
#[test]
fn stale_constants_in_stored_expressions_do_not_affect_privilege_checks() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "BEGIN;
         CREATE ROLE stale_reader; CREATE SCHEMA a; CREATE SEQUENCE a.s;
         CREATE TABLE t (x bigint, y int); INSERT INTO t VALUES (1, 1);
         GRANT SELECT (x) ON t TO stale_reader;
         CREATE TABLE w (x int); GRANT INSERT ON w TO stale_reader;
         CREATE FUNCTION g() RETURNS bigint LANGUAGE sql RETURN 1;
         CREATE FUNCTION column_only() RETURNS bigint LANGUAGE sql
           BEGIN ATOMIC SELECT CASE WHEN x > 0 THEN x ELSE nextval('a.s') END FROM t; END;
         CREATE FUNCTION other_column() RETURNS bigint LANGUAGE sql
           BEGIN ATOMIC SELECT CASE WHEN y > 0 THEN y ELSE nextval('a.s') END FROM t; END;
         CREATE FUNCTION calls_g(x bigint) RETURNS bigint LANGUAGE sql
           RETURN CASE WHEN x > 0 THEN g() ELSE nextval('a.s') END;
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN RETURN NEW; END $$;
         CREATE TRIGGER tr BEFORE INSERT ON w FOR EACH ROW
           WHEN (CASE WHEN NEW.x > 0 THEN g() ELSE nextval('a.s') END > 0) EXECUTE FUNCTION tf();
         REVOKE EXECUTE ON FUNCTION g() FROM PUBLIC;
         ALTER SCHEMA a RENAME TO b;
         SET LOCAL ROLE stale_reader",
    )
    .expect("setup");
    assert_eq!(texts(&mut c, "SELECT column_only()::text"), [[Some("1".to_owned())]]);
    for (sql, denied) in [
        ("SELECT other_column()", "permission denied for table t"),
        ("SELECT calls_g(1)", "permission denied for function g"),
        ("INSERT INTO w VALUES (1)", "permission denied for function g"),
    ] {
        c.batch_execute("SAVEPOINT s").expect("savepoint");
        let e = expect_code(c.batch_execute(sql), "42501");
        assert_eq!(message(&e), denied, "{sql}");
        c.batch_execute("ROLLBACK TO s").expect("rollback");
    }
    c.batch_execute("ROLLBACK").expect("rollback");
}

// The statements of a stored body that are bound in parts: a write through a view with an
// INSTEAD OF trigger, and the RETURNING list of an INSERT into a partitioned table.
#[test]
fn stale_constants_in_stored_writes_do_not_fail_them() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SEQUENCE a.s;
         CREATE TABLE t (x bigint); CREATE VIEW v AS SELECT x FROM t;
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN INSERT INTO t VALUES (NEW.x); RETURN NEW; END $$;
         CREATE TRIGGER tr INSTEAD OF INSERT ON v FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE TABLE p (x bigint) PARTITION BY RANGE (x); CREATE TABLE p1 PARTITION OF p DEFAULT;
         CREATE FUNCTION through_view(n bigint) RETURNS void LANGUAGE sql
           BEGIN ATOMIC INSERT INTO v SELECT CASE WHEN n > 0 THEN n ELSE nextval('a.s') END; END;
         CREATE FUNCTION into_partition(n bigint) RETURNS bigint LANGUAGE sql
           BEGIN ATOMIC INSERT INTO p VALUES (n) RETURNING CASE WHEN x > 0 THEN x ELSE nextval('a.s') END; END;
         ALTER SCHEMA a RENAME TO b;
         SELECT through_view(1)",
    )
    .expect("write through the view");
    assert_eq!(texts(&mut c, "SELECT x::text FROM t"), [[Some("1".to_owned())]]);
    assert_eq!(texts(&mut c, "SELECT into_partition(2)::text"), [[Some("2".to_owned())]]);
}

/// The same in policies and in the defaults of omitted arguments.
#[test]
fn stale_constants_in_policies_and_argument_defaults_do_not_fail_statements() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "BEGIN;
         CREATE ROLE stale_policy_user; CREATE SCHEMA a; CREATE SEQUENCE a.s;
         CREATE TABLE t (x bigint, r regclass);
         CREATE POLICY p ON t USING (x > 0 OR r = 'a.s'::regclass) WITH CHECK (x > 0 OR r = 'a.s'::regclass);
         ALTER TABLE t ENABLE ROW LEVEL SECURITY;
         GRANT SELECT, INSERT ON t TO stale_policy_user;
         CREATE FUNCTION f(x bigint DEFAULT CASE WHEN true THEN 5 ELSE nextval('a.s') END) RETURNS bigint LANGUAGE sql RETURN x;
         CREATE PROCEDURE pr(x bigint DEFAULT CASE WHEN true THEN 5 ELSE nextval('a.s') END) LANGUAGE sql
           AS $$ INSERT INTO t VALUES (x) $$;
         ALTER SCHEMA a RENAME TO b;
         SET LOCAL ROLE stale_policy_user;
         INSERT INTO t VALUES (1);
         CALL pr()",
    )
    .expect("statements over stale constants");
    assert_eq!(texts(&mut c, "SELECT f()::text"), [[Some("5".to_owned())]]);
    assert_eq!(texts(&mut c, "SELECT x::text FROM t ORDER BY x"), [[Some("1".to_owned())], [Some("5".to_owned())]]);
    c.batch_execute("ROLLBACK").expect("rollback");
}

// A function body written as a string is analyzed when it runs, constants included.
#[test]
fn a_string_body_must_name_a_relation_when_it_runs() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SEQUENCE s;
         CREATE FUNCTION f(x bigint) RETURNS bigint LANGUAGE sql AS $$ SELECT CASE WHEN x > 0 THEN x ELSE nextval('s') END $$;
         SELECT f(1);
         DROP SEQUENCE s",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("SELECT f(1)"), "42P01");
    assert_eq!(message(&e), "relation \"s\" does not exist");
}

// Actions run by kind, not in the order written: a constraint can name the sequence of a column
// added before or after it, also when the owner is no superuser and the table has children.
#[test]
fn an_added_constraint_names_the_sequence_of_an_added_column() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "BEGIN;
         CREATE ROLE seq_table_owner; CREATE SCHEMA o AUTHORIZATION seq_table_owner;
         SET LOCAL ROLE seq_table_owner; SET LOCAL search_path = o;
         CREATE TABLE t (a int); CREATE TABLE kid () INHERITS (t);
         ALTER TABLE t ADD CONSTRAINT k CHECK (a > 0 OR 't_b_seq'::regclass IS NOT NULL), ADD COLUMN b serial;
         ALTER TABLE t ADD COLUMN d serial, ADD CONSTRAINT l CHECK (a > 0 OR 't_d_seq'::regclass IS NOT NULL);
         INSERT INTO kid VALUES (0)",
    )
    .expect("in either order");
    let e = expect_code(c.batch_execute("ALTER TABLE t ADD CONSTRAINT m CHECK (a > 0 OR 'nope'::regclass IS NOT NULL)"), "42P01");
    assert_eq!(message(&e), "relation \"nope\" does not exist");
    c.batch_execute("ROLLBACK").expect("rollback");
}

// A constant naming the table's own sequence follows it when it is renamed.
#[test]
fn own_sequence_constants_follow_a_rename() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id serial, r regclass DEFAULT 't_id_seq', CHECK (r = 't_id_seq'::regclass));
         ALTER TABLE t ADD COLUMN b serial CHECK (b > 0 AND 't_b_seq'::regclass IS NOT NULL);
         ALTER SEQUENCE t_id_seq RENAME TO one; ALTER SEQUENCE t_b_seq RENAME TO two;
         INSERT INTO t DEFAULT VALUES",
    )
    .expect("renamed");
    assert_eq!(texts(&mut c, "SELECT r::text FROM t"), [[Some("one".to_owned())]]);
}

// A CREATE TABLE whose expressions name its own row type can name its own sequences too.
#[test]
fn own_row_type_and_own_sequence_in_one_table() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE z (id serial, x int, CHECK (ROW(z.*::z, 1) IS NOT NULL), CHECK (x <> 0 OR 'z_id_seq'::regclass IS NOT NULL));
         INSERT INTO z (x) VALUES (5)",
    )
    .expect("own type and sequence");
    assert_eq!(texts(&mut c, "SELECT id::text, x::text FROM z"), [[Some("1".to_owned()), Some("5".to_owned())]]);
}

// The catalogs type a view's columns whatever the session's search_path, also once the
// sequence has moved.
#[test]
fn catalogs_type_the_columns_of_views_over_sequences() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE SEQUENCE a.s; SET search_path = a;
         CREATE VIEW v AS SELECT nextval('s') AS n, 's'::regclass AS r;
         SET search_path = public",
    )
    .expect("view");
    for schema in ["a", "b"] {
        if schema == "b" {
            c.batch_execute("ALTER SCHEMA a RENAME TO b").expect("rename");
        }
        assert_eq!(
            texts(
                &mut c,
                &format!(
                    "SELECT data_type::text FROM information_schema.columns WHERE table_schema = '{schema}' ORDER BY ordinal_position"
                )
            ),
            [[Some("bigint".to_owned())], [Some("regclass".to_owned())]],
            "{schema}"
        );
        assert_eq!(
            texts(
                &mut c,
                &format!(
                    "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = '{schema}.v'::regclass ORDER BY attnum"
                )
            ),
            [[Some("bigint".to_owned())], [Some("regclass".to_owned())]],
            "{schema}"
        );
    }
}

/// Defaults elsewhere and materialized views are listed with the other dependents of a dropped
/// table or schema.
#[test]
fn defaults_and_materialized_views_go_with_tables_and_schemas() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA a; CREATE TABLE a.t (id serial, x int); CREATE TABLE u (z int DEFAULT nextval('a.t_id_seq'));
         CREATE MATERIALIZED VIEW m AS SELECT x FROM a.t; CREATE VIEW over_m AS SELECT x FROM m;
         CREATE TABLE p (id serial, k int) PARTITION BY LIST (k); CREATE TABLE p1 PARTITION OF p DEFAULT;
         CREATE SEQUENCE p1_seq OWNED BY p1.k; CREATE VIEW on_p1 AS SELECT nextval('p1_seq')",
    )
    .expect("setup");
    let users = "default value for column z of table u depends on sequence a.t_id_seq\n\
                 materialized view m depends on table a.t\nview over_m depends on materialized view m";
    assert_eq!(refused(&mut c, "DROP TABLE a.t", "table a.t"), users);
    assert_eq!(refused(&mut c, "DROP SCHEMA a", "schema a"), format!("table a.t depends on schema a\n{users}"));
    assert_eq!(refused(&mut c, "DROP TABLE p", "table p"), "view on_p1 depends on sequence p1_seq");

    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("DROP SCHEMA a CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.notices.len(), 1, "{:?}", r.notices);
    assert!(r.notices[0].starts_with("drop cascades to 4 other objects"), "{:?}", r.notices);
    assert!(!exists(&mut c, "m") && !exists(&mut c, "over_m"));
    c.batch_execute("INSERT INTO u DEFAULT VALUES").expect("the default is gone");
    assert_eq!(texts(&mut c, "SELECT z::text FROM u"), vec![vec![None]]);
}
