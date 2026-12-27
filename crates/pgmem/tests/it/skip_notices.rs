//! The NOTICE, with its SQLSTATE, of each statement that `IF [NOT] EXISTS` turns into a no-op.
//! The conformance corpus records no notices.

use crate::support::{RawConn, expect_code, message, setup};

/// Runs each statement and compares its NOTICEs, as (SQLSTATE, message).
#[track_caller]
fn check(raw: &mut RawConn, cases: &[(&str, &[(&str, &str)])]) {
    for (sql, want) in cases {
        let r = raw.query(sql);
        assert!(r.errors.is_empty(), "{sql}: {:?}", r.errors);
        let got: Vec<_> = r.notice_codes.iter().map(String::as_str).zip(r.notices.iter().map(String::as_str)).collect();
        assert_eq!(got, *want, "{sql}");
    }
}

#[test]
fn create_if_not_exists() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int, n int);
         CREATE VIEW v AS SELECT 1 AS a;
         CREATE SEQUENCE s;
         CREATE INDEX i ON t (id);
         CREATE SCHEMA sc;
         CREATE STATISTICS st ON id, n FROM t;
         CREATE COLLATION co FROM \"C\";
         CREATE TYPE e AS ENUM ('a');
         CREATE TYPE ct AS (a int);
         CREATE TABLE tt OF ct;
         CREATE TABLE p (id int) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    check(
        &mut raw,
        &[
            ("CREATE TABLE IF NOT EXISTS t (id int)", &[("42P07", "relation \"t\" already exists, skipping")]),
            ("CREATE TABLE IF NOT EXISTS v (id int)", &[("42P07", "relation \"v\" already exists, skipping")]),
            ("CREATE TABLE IF NOT EXISTS t AS SELECT 1", &[("42P07", "relation \"t\" already exists, skipping")]),
            ("CREATE TABLE IF NOT EXISTS tt OF ct", &[("42P07", "relation \"tt\" already exists, skipping")]),
            ("CREATE TABLE IF NOT EXISTS p1 PARTITION OF p FOR VALUES IN (1)", &[("42P07", "relation \"p1\" already exists, skipping")]),
            ("CREATE SEQUENCE IF NOT EXISTS s", &[("42P07", "relation \"s\" already exists, skipping")]),
            ("CREATE INDEX IF NOT EXISTS i ON t (id)", &[("42P07", "relation \"i\" already exists, skipping")]),
            ("CREATE INDEX CONCURRENTLY IF NOT EXISTS i ON t (id)", &[("42P07", "relation \"i\" already exists, skipping")]),
            ("CREATE SCHEMA IF NOT EXISTS sc", &[("42P06", "schema \"sc\" already exists, skipping")]),
            ("CREATE EXTENSION IF NOT EXISTS plpgsql", &[("42710", "extension \"plpgsql\" already exists, skipping")]),
            ("CREATE STATISTICS IF NOT EXISTS st ON id, n FROM t", &[("42710", "statistics object \"st\" already exists, skipping")]),
            ("CREATE COLLATION IF NOT EXISTS co FROM \"C\"", &[("42710", "collation \"co\" already exists, skipping")]),
            ("ALTER TYPE e ADD VALUE IF NOT EXISTS 'a'", &[("42710", "enum label \"a\" already exists, skipping")]),
        ],
    );
}

#[test]
fn alter_table_if_exists() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int, n int);
         CREATE TABLE par (a int);
         CREATE TABLE chi (b int, CONSTRAINT cc CHECK (b > 0)) INHERITS (par);
         CREATE TABLE p (id int) PARTITION BY LIST (id);
         CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1)",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    let nope = ("00000", "column \"nope\" of relation \"t\" does not exist, skipping");
    let id = ("42701", "column \"id\" of relation \"t\" already exists, skipping");
    let b = ("00000", "column \"b\" of relation \"par\" does not exist, skipping");
    let cc = ("00000", "constraint \"cc\" of relation \"par\" does not exist, skipping");
    check(
        &mut raw,
        &[
            ("ALTER TABLE t ADD COLUMN IF NOT EXISTS id int", &[id]),
            ("ALTER TABLE t DROP COLUMN IF EXISTS nope", &[nope]),
            ("ALTER TABLE t ADD COLUMN IF NOT EXISTS id int, DROP COLUMN IF EXISTS nope CASCADE", &[nope, id]),
            (
                "ALTER TABLE t DROP CONSTRAINT IF EXISTS nope",
                &[("00000", "constraint \"nope\" of relation \"t\" does not exist, skipping")],
            ),
            ("ALTER TABLE t DROP COLUMN IF EXISTS n", &[]),
            ("ALTER TABLE t DROP COLUMN IF EXISTS n", &[("00000", "column \"n\" of relation \"t\" does not exist, skipping")]),
            // What only a child has stays, and the child sends no NOTICE of its own.
            ("ALTER TABLE par DROP COLUMN IF EXISTS b", &[b]),
            ("ALTER TABLE ONLY par DROP COLUMN IF EXISTS b", &[b]),
            ("ALTER TABLE par DROP CONSTRAINT IF EXISTS cc", &[cc]),
            ("ALTER TABLE p DROP COLUMN IF EXISTS zz", &[("00000", "column \"zz\" of relation \"p\" does not exist, skipping")]),
            ("ALTER TABLE p DROP CONSTRAINT IF EXISTS zz", &[("00000", "constraint \"zz\" of relation \"p\" does not exist, skipping")]),
            // DROP EXPRESSION does visit the children.
            (
                "ALTER TABLE par ALTER COLUMN a DROP EXPRESSION IF EXISTS",
                &[
                    ("00000", "column \"a\" of relation \"par\" is not a generated column, skipping"),
                    ("00000", "column \"a\" of relation \"chi\" is not a generated column, skipping"),
                ],
            ),
            (
                "ALTER TABLE p ALTER COLUMN id DROP EXPRESSION IF EXISTS",
                &[
                    ("00000", "column \"id\" of relation \"p\" is not a generated column, skipping"),
                    ("00000", "column \"id\" of relation \"p1\" is not a generated column, skipping"),
                ],
            ),
            (
                "ALTER TABLE t ALTER COLUMN id DROP IDENTITY IF EXISTS",
                &[("00000", "column \"id\" of relation \"t\" is not an identity column, skipping")],
            ),
        ],
    );
    for sql in ["ALTER TABLE t DROP COLUMN IF EXISTS ctid", "ALTER TABLE t DROP COLUMN ctid"] {
        assert_eq!(message(&expect_code(c.batch_execute(sql), "0A000")), "cannot drop system column \"ctid\"", "{sql}");
    }
}

#[test]
fn drop_if_exists() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    check(
        &mut raw,
        &[
            ("DROP TABLE IF EXISTS nope", &[("00000", "table \"nope\" does not exist, skipping")]),
            ("DROP SCHEMA IF EXISTS nope", &[("00000", "schema \"nope\" does not exist, skipping")]),
            ("DROP STATISTICS IF EXISTS nope", &[("00000", "statistics object \"nope\" does not exist, skipping")]),
            ("DROP DATABASE IF EXISTS skip_nope", &[("00000", "database \"skip_nope\" does not exist, skipping")]),
            ("ALTER INDEX IF EXISTS nope RENAME TO n", &[("00000", "relation \"nope\" does not exist, skipping")]),
            ("ALTER TABLE IF EXISTS nope SET SCHEMA public", &[("00000", "relation \"nope\" does not exist, skipping")]),
        ],
    );
}
