//! DDL in two open transactions about one object (#404): whether the second waits for the first, and how it
//! ends. `GRANT` updates the row of its object in `pg_class` or `pg_type` under a lock that few statements
//! conflict with, a column of a composite type locks the type's relation, and a constraint added to a domain
//! is not checked against tables that are not committed yet.

use crate::row_lock_waits::spawn_simple as spawn;
use crate::support::{TestDb, setup, sqlstate};
use postgres::Client;
use std::time::Duration;

const SETUP: &str = "CREATE SCHEMA sc; CREATE TYPE co AS (a int, b int); CREATE TYPE outside AS (x co); CREATE DOMAIN dom AS int; \
    CREATE TABLE t (i int PRIMARY KEY, j int); CREATE INDEX tj ON t (j); INSERT INTO t VALUES (1, 1); \
    CREATE TABLE u (i int PRIMARY KEY); CREATE VIEW v AS SELECT i, j FROM t; CREATE SEQUENCE s; \
    CREATE TABLE par (i int) PARTITION BY LIST (i); CREATE TABLE part (i int); \
    CREATE FUNCTION f(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 1'; \
    CREATE FUNCTION fc() RETURNS co LANGUAGE sql AS 'SELECT ROW(1, 2)::co'; \
    CREATE FUNCTION trig() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
    CREATE TABLE own (i int); CREATE SEQUENCE os OWNED BY own.i; \
    ALTER TABLE t ADD CONSTRAINT unchecked CHECK (i > 0) NOT VALID";

/// B runs `b_sql` while A's transaction, which ran `a_sql`, is open, and commits after it. Returns whether B
/// waited for A, and how its statement or COMMIT ended.
fn run_both(level: &str, a_sql: &str, b_sql: &'static str) -> (bool, Result<(), String>, TestDb, Client) {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(SETUP).expect("setup");
    b.batch_execute(&format!("BEGIN ISOLATION LEVEL {level}; SELECT 1")).expect("B begins");
    a.batch_execute("BEGIN").and_then(|()| a.batch_execute(a_sql)).unwrap_or_else(|e| panic!("A `{a_sql}`: {e}"));
    let w = spawn(b, b_sql);
    let early = w.outcome_within(Duration::from_millis(150));
    a.batch_execute("COMMIT").expect("A commits");
    let waited = early.is_none();
    let end = early.unwrap_or_else(|| w.outcome()).map(|_| ());
    let commit = w.join().batch_execute("COMMIT").map_err(|e| sqlstate(&e));
    (waited, end.and(commit), db, a)
}

/// (A's statement, B's, whether B waits, B's SQLSTATE or "")
type Pair = (&'static str, &'static str, bool, &'static str);

fn check(pairs: &[Pair]) {
    for (a, b, waits, code) in pairs {
        for level in ["READ COMMITTED", "REPEATABLE READ"] {
            let (waited, end, _db, _c) = run_both(level, a, b);
            let end = end.err().unwrap_or_default();
            assert_eq!((waited, end.as_str()), (*waits, *code), "{level}, A `{a}`, B `{b}`");
        }
    }
}

const GRANT: &str = "GRANT SELECT ON t TO PUBLIC";
const GRANT_ALL: &str = "GRANT SELECT ON ALL TABLES IN SCHEMA public TO PUBLIC";

/// A stronger lock keeps `GRANT` out: it looks for the table again after the wait.
#[test]
fn a_grant_and_ddl_that_locks_the_table_wait_for_each_other() {
    check(&[
        ("ALTER TABLE t ADD k int", GRANT, true, ""),
        (GRANT, "ALTER TABLE t ADD k int", true, ""),
        ("ALTER TABLE t ENABLE ROW LEVEL SECURITY", GRANT, true, ""),
        ("CREATE POLICY p ON t", GRANT, true, ""),
        (GRANT, "DROP INDEX tj", true, ""),
        ("ALTER TABLE t RENAME TO t9", GRANT, true, "42P01"),
        ("DROP TABLE t CASCADE", GRANT, true, "42P01"),
        (GRANT, "DROP TABLE t CASCADE", true, ""),
        ("ALTER SEQUENCE s RENAME TO s9", "GRANT USAGE ON SEQUENCE s TO PUBLIC", true, "42P01"),
        ("ALTER SCHEMA sc RENAME TO sd", "GRANT USAGE ON SCHEMA sc TO PUBLIC", true, "3F000"),
        (GRANT, "INSERT INTO t VALUES (2, 2)", false, ""),
        (GRANT, "CREATE VIEW n AS SELECT * FROM t", false, ""),
    ]);
}

/// Under a weaker lock both update the row of the table, and the second fails.
#[test]
fn a_grant_and_ddl_that_updates_the_row_of_the_table() {
    check(&[
        ("CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trig()", GRANT, true, "XX000"),
        (GRANT, "CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trig()", true, "XX000"),
        ("CREATE TABLE n (i int REFERENCES t)", GRANT, true, "XX000"),
        (GRANT, "ALTER TABLE t ADD FOREIGN KEY (j) REFERENCES u NOT VALID", true, "XX000"),
        ("CREATE TABLE n () INHERITS (t)", GRANT, true, "XX000"),
        ("ALTER TABLE par ATTACH PARTITION part FOR VALUES IN (1)", "GRANT SELECT ON par TO PUBLIC", true, "XX000"),
        (GRANT, "ALTER TABLE t SET (fillfactor = 50)", true, "XX000"),
        ("ALTER TABLE t ALTER j SET STATISTICS 5", "GRANT SELECT (j) ON t TO PUBLIC", true, "XX000"),
        ("GRANT SELECT (j) ON t TO PUBLIC", "ALTER TABLE t ALTER j SET STATISTICS 5", true, "XX000"),
        // These do not update it.
        ("ALTER TABLE t ALTER j SET STATISTICS 5", GRANT, false, ""),
        (GRANT, "ALTER TABLE t VALIDATE CONSTRAINT unchecked", false, ""),
        (GRANT, "CREATE STATISTICS st ON i, j FROM t", false, ""),
        (GRANT, "COMMENT ON TABLE t IS 'x'", false, ""),
    ]);
}

/// The table has a trigger, so its row stays as it is.
#[test]
fn a_grant_and_a_second_trigger_do_not_wait() {
    let first = "CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trig()";
    let (db, mut a) = setup();
    a.batch_execute(SETUP).and_then(|()| a.batch_execute(first)).expect("setup");
    a.batch_execute("BEGIN; CREATE TRIGGER h BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION trig()").expect("A");
    let w = spawn(db.connect(), GRANT);
    assert_eq!(w.outcome(), Ok(vec![]));
    a.batch_execute("COMMIT").expect("A commits");
}

/// An index is counted in the row of its table in place: that waits for a `GRANT`, but not the other way around.
#[test]
fn an_index_build_waits_for_a_grant() {
    check(&[
        (GRANT, "CREATE INDEX n ON t (i)", true, ""),
        ("CREATE INDEX n ON t (i)", GRANT, false, ""),
        (GRANT, "REINDEX INDEX tj", true, ""),
        (GRANT, "REINDEX TABLE t", true, ""),
        ("REINDEX TABLE t", GRANT, false, ""),
        (GRANT, "ANALYZE t", true, ""),
    ]);
}

/// `ALL TABLES IN SCHEMA` locks no table, so it meets every statement at the rows.
#[test]
fn a_grant_on_all_tables_locks_none() {
    check(&[
        ("ALTER TABLE t ADD k int", GRANT_ALL, true, "XX000"),
        (GRANT_ALL, "ALTER TABLE t ADD k int", true, "XX000"),
        ("DROP TABLE t CASCADE", GRANT_ALL, true, "XX000"),
        (GRANT_ALL, "DROP TABLE t CASCADE", true, "XX000"),
        (GRANT_ALL, "ALTER TABLE t RENAME TO t9", true, "XX000"),
        ("CREATE OR REPLACE VIEW v AS SELECT i, j, 1 AS k FROM t", GRANT_ALL, true, "XX000"),
        (GRANT_ALL, "ALTER TABLE t OWNER TO pg_monitor", true, "XX000"),
        (GRANT_ALL, "CREATE TABLE n (i int)", false, ""),
        ("COMMENT ON TABLE t IS 'x'", GRANT_ALL, false, ""),
    ]);
}

#[test]
fn reindex_and_analyze_lock_the_table() {
    check(&[
        ("REINDEX INDEX tj", "ALTER TABLE t ADD k int", true, ""),
        ("REINDEX TABLE t", "INSERT INTO t VALUES (2, 2)", true, ""),
        ("ALTER TABLE t RENAME TO t9", "REINDEX TABLE t", true, "42P01"),
        ("DROP INDEX tj", "REINDEX INDEX tj", true, "42P01"),
        ("ALTER TABLE t RENAME TO t9", "ANALYZE t", true, "42P01"),
        ("REINDEX INDEX tj", "SELECT j FROM t WHERE i = 1", true, ""),
    ]);
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    c.batch_execute("BEGIN; REINDEX TABLE t").expect("REINDEX");
    let locks = "SELECT string_agg(concat(relation::regclass, ' ', mode), ', ' ORDER BY relation::regclass::text COLLATE \"C\") FROM pg_locks \
        WHERE pid = pg_backend_pid() AND relation IN ('t'::regclass, 't_pkey'::regclass, 'tj'::regclass)";
    let locks: String = c.query_one(locks, &[]).expect("pg_locks").get(0);
    assert_eq!(locks, "t ShareLock, t_pkey AccessExclusiveLock, tj AccessExclusiveLock");
}

/// What a statement changes under a lock that lets others read the table breaks none of the definitions over it.
/// These failed at COMMIT with 40001.
#[test]
fn definitions_over_a_table_and_changes_that_leave_its_columns_alone_both_commit() {
    for change in [
        "ALTER TABLE t ALTER j SET STATISTICS 5",
        "ALTER TABLE t VALIDATE CONSTRAINT unchecked",
        "ALTER TABLE t ADD FOREIGN KEY (j) REFERENCES u NOT VALID",
    ] {
        for definition in [
            "CREATE VIEW n AS SELECT * FROM t",
            "CREATE OR REPLACE VIEW v AS SELECT i, j, 1 AS k FROM t",
            "CREATE FUNCTION n() RETURNS bigint LANGUAGE sql BEGIN ATOMIC SELECT count(j) FROM t; END",
            "CREATE TABLE n (r t)",
            "CREATE POLICY n ON par USING (EXISTS (SELECT 1 FROM t WHERE j = 1))",
        ] {
            check(&[(change, definition, false, ""), (definition, change, false, "")]);
        }
    }
}

/// A column of a composite or row type locks its relation, so it and a change of the attributes wait for each
/// other; the values stored by then get the new ones.
#[test]
fn a_new_column_and_a_change_of_its_composite_type_wait_for_each_other() {
    check(&[
        ("ALTER TYPE co ADD ATTRIBUTE x int", "CREATE TABLE n (v co)", true, ""),
        ("ALTER TYPE co ADD ATTRIBUTE x int", "CREATE TABLE n (v co[])", true, ""),
        ("ALTER TYPE co DROP ATTRIBUTE b", "CREATE TABLE n (v outside)", true, ""),
        ("ALTER TYPE co ADD ATTRIBUTE x int", "ALTER TABLE u ADD v co", true, ""),
        ("ALTER TYPE co ADD ATTRIBUTE x int", "CREATE VIEW n AS SELECT NULL::co AS v", true, ""),
        ("ALTER TYPE co ADD ATTRIBUTE x int", "CREATE TYPE n AS (v co)", true, ""),
        ("CREATE TABLE n (v co)", "ALTER TYPE co DROP ATTRIBUTE b", true, ""),
        ("CREATE TABLE n (v co)", "ALTER TYPE co RENAME TO renamed", true, ""),
        ("ALTER TABLE t ADD k int", "CREATE TABLE n (v t)", true, ""),
        ("CREATE TABLE n (v t)", "ALTER TABLE t ADD k int", true, ""),
        // Only the column's own type counts, not what a function takes.
        ("ALTER TYPE co ADD ATTRIBUTE x int", "CREATE FUNCTION n(co) RETURNS int LANGUAGE sql AS 'SELECT 1'", false, ""),
    ]);
    for (create, change, expected) in [
        ("CREATE TABLE n (v co); INSERT INTO n VALUES (ROW(1, 2))", "ALTER TYPE co ADD ATTRIBUTE x int", "(1,2,)"),
        ("CREATE TABLE n (v co); INSERT INTO n VALUES (ROW(1, 2))", "ALTER TYPE co DROP ATTRIBUTE a", "(2)"),
        ("CREATE TABLE n (v t); INSERT INTO n VALUES (ROW(1, 2))", "ALTER TABLE t ADD k int", "(1,2,)"),
    ] {
        let (waited, end, _db, mut c) = run_both("READ COMMITTED", create, change);
        assert_eq!((waited, end), (true, Ok(())), "A `{create}`, B `{change}`");
        let stored: String = c.query_one("SELECT v::text FROM n", &[]).expect("n").get(0);
        assert_eq!(stored, expected, "A `{create}`, B `{change}`");
    }
}

/// A constraint added to a domain is not checked against a table that another transaction has not committed.
/// One of the two failed at COMMIT with 40001.
#[test]
fn a_new_column_and_a_constraint_added_to_its_domain_both_commit() {
    const ADD: &str = "ALTER DOMAIN dom ADD CHECK (VALUE > 0)";
    const CREATE: &str = "CREATE TABLE n (v dom); INSERT INTO n VALUES (-1)";
    for level in ["READ COMMITTED", "REPEATABLE READ", "SERIALIZABLE"] {
        for (a, b) in [(ADD, CREATE), (CREATE, ADD), (ADD, "CREATE TABLE n (v dom)"), ("CREATE TABLE n (v dom)", ADD)] {
            let (waited, end, _db, mut c) = run_both(level, a, b);
            assert_eq!((waited, end), (false, Ok(())), "{level}, A `{a}`, B `{b}`");
            // It holds for the rows that come later.
            let late = c.batch_execute("INSERT INTO n VALUES (-2)").map_err(|e| sqlstate(&e));
            assert_eq!(late, Err("23514".to_owned()), "{level}, A `{a}`, B `{b}`");
        }
    }
}

/// The name of a constraint is chosen before the wait.
#[test]
fn two_constraints_of_one_name_for_a_domain() {
    let named = "ALTER DOMAIN dom ADD CONSTRAINT q CHECK (VALUE > 0)";
    check(&[
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "ALTER DOMAIN dom ADD CHECK (VALUE > 1)", true, "23505"),
        (named, "ALTER DOMAIN dom ADD CONSTRAINT q CHECK (VALUE > 1)", true, "23505"),
        (named, "ALTER DOMAIN dom ADD CONSTRAINT r CHECK (VALUE > 1)", true, ""),
    ]);
}

#[test]
fn changes_of_a_type_row_wait_and_fail() {
    check(&[
        ("ALTER DOMAIN dom SET DEFAULT 1", "ALTER DOMAIN dom SET DEFAULT 2", true, "XX000"),
        ("ALTER DOMAIN dom RENAME TO d2", "ALTER DOMAIN dom SET DEFAULT 2", true, "XX000"),
        ("ALTER DOMAIN dom SET DEFAULT 1", "GRANT USAGE ON DOMAIN dom TO PUBLIC", true, "XX000"),
        ("GRANT USAGE ON TYPE co TO PUBLIC", "ALTER TYPE co RENAME TO renamed", true, "XX000"),
        ("ALTER TYPE co SET SCHEMA sc", "ALTER TYPE co SET SCHEMA sc", true, "XX000"),
    ]);
    // Attributes and constraints are not in the row. (pgmem waits, PostgreSQL does not.)
    for (a, b) in [
        ("ALTER TYPE co ADD ATTRIBUTE x int", "GRANT USAGE ON TYPE co TO PUBLIC"),
        ("GRANT USAGE ON TYPE co TO PUBLIC", "ALTER TYPE co DROP ATTRIBUTE b"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "GRANT USAGE ON DOMAIN dom TO PUBLIC"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "ALTER DOMAIN dom SET DEFAULT 2"),
    ] {
        assert_eq!(run_both("READ COMMITTED", a, b).1, Ok(()), "A `{a}`, B `{b}`");
    }
}

/// `CREATE OR REPLACE` keeps new uses of the function out until it commits, and waits for those there are.
#[test]
fn a_replaced_function_and_new_uses_of_it_wait_for_each_other() {
    const REPLACE: &str = "CREATE OR REPLACE FUNCTION f(int) RETURNS int IMMUTABLE LANGUAGE sql AS 'SELECT 2'";
    check(&[
        (REPLACE, "CREATE VIEW n AS SELECT f(1)", true, ""),
        ("CREATE VIEW n AS SELECT f(1)", REPLACE, true, ""),
        (REPLACE, "CREATE TABLE n (i int DEFAULT f(1))", true, ""),
        ("CREATE INDEX n ON t (f(j))", REPLACE, true, ""),
        // A call locks nothing.
        (REPLACE, "SELECT f(1)", false, ""),
    ]);
}

/// Values inside others are not checked against a new constraint, so it is refused; it and a new column that has
/// them wait for each other.
#[test]
fn a_constraint_and_a_new_column_with_the_domain_inside_wait_for_each_other() {
    let row = "ALTER TABLE u ADD d dom; INSERT INTO u VALUES (1, 1); CREATE DOMAIN over_u AS u; CREATE DOMAIN list AS dom[]; \
        CREATE DOMAIN over_list AS list; CREATE TYPE has_list AS (x over_list); CREATE TYPE dom_range AS RANGE (subtype = dom)";
    for (a, b, code) in [
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r u); INSERT INTO n VALUES (ROW(1, -1))", "23514"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r u); INSERT INTO n VALUES (ROW(1, 1))", ""),
        ("CREATE TABLE n (r u)", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
        ("CREATE TABLE n (r u)", "ALTER DOMAIN dom SET NOT NULL", "0A000"),
        // The same through a domain over the row type.
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r over_u); INSERT INTO n VALUES (ROW(1, -1))", "23514"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r over_u); INSERT INTO n VALUES (ROW(1, 1))", ""),
        ("CREATE TABLE n (r over_u)", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
        ("CREATE TABLE n (r over_u)", "ALTER DOMAIN dom SET NOT NULL", "0A000"),
        // Arrays and ranges of the domain, and what has those.
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r dom[])", ""),
        ("CREATE TABLE n (r dom[])", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r over_list)", ""),
        ("CREATE TABLE n (r over_list)", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r has_list)", ""),
        ("CREATE TABLE n (r has_list)", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
        ("ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "CREATE TABLE n (r dom_range)", ""),
        ("CREATE TABLE n (r dom_range)", "ALTER DOMAIN dom ADD CHECK (VALUE > 0)", "0A000"),
    ] {
        let (db, mut first) = setup();
        let mut second = db.connect();
        first.batch_execute(SETUP).and_then(|()| first.batch_execute(row)).expect("setup");
        first.batch_execute("BEGIN").and_then(|()| first.batch_execute(a)).expect("A");
        second.batch_execute("BEGIN").expect("B begins");
        let w = spawn(second, b);
        assert!(w.outcome_within(Duration::from_millis(150)).is_none(), "A `{a}`, B `{b}` does not wait");
        first.batch_execute("COMMIT").expect("A commits");
        let end = w.outcome().map(|_| ());
        let end = end.and(w.join().batch_execute("COMMIT").map_err(|e| sqlstate(&e)));
        assert_eq!(end.err().unwrap_or_default(), code, "A `{a}`, B `{b}`");
    }
}

/// A definition that reads an attribute keeps the type's relation from being altered. One that comes second waits before it looks for the attribute.
#[test]
fn a_definition_that_reads_an_attribute_and_a_change_of_its_type_wait_for_each_other() {
    const RENAME: &str = "ALTER TYPE co RENAME ATTRIBUTE a TO z";
    const DROP: &str = "ALTER TYPE co DROP ATTRIBUTE a";
    const OTHER: &str = "ALTER TYPE co RENAME ATTRIBUTE b TO y";
    for read in [
        "CREATE VIEW n AS SELECT (NULL::co).a",
        "CREATE FUNCTION n(c co) RETURNS int LANGUAGE sql RETURN (c).a",
        "CREATE DOMAIN n AS co CHECK ((value).a > 0)",
        "CREATE INDEX n ON u (((NULL::co).a + i))",
        "ALTER TABLE u ADD CONSTRAINT n CHECK ((NULL::co).a > i)",
        "CREATE POLICY n ON u USING ((NULL::co).a = i)",
        "CREATE STATISTICS n ON i, ((NULL::co).a) FROM u",
        "CREATE TRIGGER n BEFORE INSERT ON u FOR EACH ROW WHEN ((NULL::co).a = 1) EXECUTE FUNCTION trig()",
        "CREATE RULE n AS ON INSERT TO u WHERE (NULL::co).a = 1 DO ALSO NOTHING",
        "CREATE TABLE n (x co CHECK ((x).a > 0))",
        "CREATE SCHEMA n CREATE VIEW v AS SELECT (NULL::co).a",
        "DO $$BEGIN CREATE VIEW n AS SELECT (NULL::co).a; END$$",
    ] {
        check(&[(RENAME, read, true, "42703"), (DROP, read, true, "42703"), (OTHER, read, true, "")]);
        check(&[(OTHER, read, true, ""), (read, OTHER, true, ""), (read, DROP, true, "2BP01")]);
    }
    check(&[
        // Nothing is read.
        ("CREATE VIEW n AS SELECT count(*) FROM fc()", RENAME, false, ""),
        // A row type.
        ("ALTER TABLE u RENAME i TO z", "CREATE VIEW n AS SELECT (NULL::u).i", true, "42703"),
        ("CREATE VIEW n AS SELECT (NULL::u).i", "ALTER TABLE u ADD k int", true, ""),
        // The name is another attribute's by then, or the type's name is gone after it was looked up.
        ("ALTER TYPE co RENAME ATTRIBUTE a TO z; ALTER TYPE co RENAME ATTRIBUTE b TO a", "CREATE VIEW n AS SELECT (NULL::co).a", true, ""),
        ("ALTER TYPE co RENAME TO co2", "CREATE VIEW n AS SELECT (NULL::co).a", true, ""),
    ]);
}

/// A statement that starts over because of changed attributes leaves nothing of its first attempt: no sequence, row,
/// notice, object or lock, and what the transaction did before it stays.
#[test]
fn a_definition_that_starts_over_is_undone_first() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(SETUP).expect("setup");
    b.batch_execute("BEGIN; CREATE TABLE mine (i int); INSERT INTO mine VALUES (1); INSERT INTO u VALUES (5)").expect("B");
    a.batch_execute("BEGIN; ALTER TYPE co RENAME ATTRIBUTE b TO y").expect("A");
    let w = spawn(
        b,
        "DO $$BEGIN \
            INSERT INTO mine VALUES (2); \
            CREATE TABLE n (id serial PRIMARY KEY, x co DEFAULT ROW(3, 4), CHECK ((x).a > 0)); \
            ALTER TABLE mine ADD s serial, ADD CHECK ((ROW(i, 2)::co).a > 0); \
            INSERT INTO n DEFAULT VALUES; \
         END$$",
    );
    assert_eq!(w.outcome_within(Duration::from_millis(150)), None, "B waits");
    a.batch_execute("COMMIT").expect("A commits");
    w.outcome().expect("B");
    let mut b = w.join();
    let count = |c: &mut Client, sql: &str| c.query_one(sql, &[]).unwrap_or_else(|e| panic!("{sql}: {e}")).get::<_, i64>(0);
    b.batch_execute("COMMIT").expect("B commits");
    assert_eq!(count(&mut a, "SELECT count(*) FROM pg_class WHERE relkind = 'S' AND relname NOT IN ('s', 'os')"), 2);
    assert_eq!(count(&mut a, "SELECT sum(i * 10 + s) FROM mine"), 33);
    assert_eq!(count(&mut a, "SELECT sum(id * 100 + (x).a * 10 + (x).y) FROM n"), 134);
    assert_eq!(count(&mut a, "SELECT count(*) FROM u"), 1);
}

/// The attempt that was undone had created a table: the transaction keeps no lock on it.
#[test]
fn an_undone_attempt_leaves_no_lock() {
    let (db, mut a) = setup();
    let mut b = db.connect();
    a.batch_execute(SETUP).expect("setup");
    b.batch_execute("BEGIN").expect("B");
    a.batch_execute("BEGIN; ALTER TYPE co RENAME ATTRIBUTE b TO y").expect("A");
    let w = spawn(b, "CREATE TABLE n (id serial PRIMARY KEY, x co, CHECK ((x).a > 0))");
    assert_eq!(w.outcome_within(Duration::from_millis(150)), None, "B waits");
    a.batch_execute("COMMIT").expect("A commits");
    w.outcome().expect("B");
    let mut b = w.join();
    let sql = "SELECT count(*) FROM pg_locks l WHERE locktype = 'relation' AND pid = pg_backend_pid() \
        AND NOT EXISTS (SELECT FROM pg_class WHERE oid = l.relation)";
    assert_eq!(b.query_one(sql, &[]).expect("locks").get::<_, i64>(0), 0);
}

/// A definition locks the relations its constants name. Dropping one failed at COMMIT with 40001, or the definition did.
#[test]
fn a_dropped_sequence_and_a_new_use_of_it_wait_for_each_other() {
    for create in [
        "CREATE VIEW n AS SELECT nextval('s')",
        "CREATE VIEW n AS SELECT 's'::regclass",
        "CREATE TABLE n (i int DEFAULT nextval('s'))",
        "ALTER TABLE u ALTER i SET DEFAULT nextval('s')",
        "ALTER TABLE t ADD n bigint DEFAULT nextval('s')",
        "CREATE DOMAIN n AS bigint DEFAULT nextval('s')",
        "CREATE POLICY n ON u USING (nextval('s') > 0)",
        "CREATE FUNCTION n() RETURNS bigint LANGUAGE sql RETURN nextval('s')",
        "CREATE RULE n AS ON INSERT TO u DO ALSO SELECT nextval('s')",
    ] {
        check(&[
            ("DROP SEQUENCE s", create, true, "42704"),
            (create, "DROP SEQUENCE s", true, "2BP01"),
            (create, "DROP SEQUENCE s CASCADE", true, ""),
            (create, "ALTER SEQUENCE s RENAME TO s2", true, ""),
            ("ALTER SEQUENCE s RENAME TO s2", create, true, ""),
        ]);
    }
}

/// An owned sequence goes with its column or table. Other changes of it don't touch the table.
#[test]
fn an_owned_sequence_and_a_new_use_of_it() {
    const CREATE: &str = "CREATE TABLE n (i int DEFAULT nextval('os'))";
    const DEFAULT: &str = "ALTER TABLE own ALTER i SET DEFAULT nextval('os')";
    check(&[
        ("DROP TABLE own", CREATE, true, "42704"),
        (CREATE, "DROP TABLE own", true, "2BP01"),
        (CREATE, "DROP TABLE own CASCADE", true, ""),
        ("ALTER TABLE own DROP COLUMN i", CREATE, true, "42704"),
        (CREATE, "ALTER TABLE own DROP COLUMN i", true, "2BP01"),
        ("ALTER SEQUENCE os INCREMENT 5", DEFAULT, false, ""),
        (DEFAULT, "ALTER SEQUENCE os INCREMENT 5", false, ""),
    ]);
}
