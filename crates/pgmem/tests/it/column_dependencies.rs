//! ALTER TABLE ... DROP COLUMN and what depends on the column, or on the copies inheritance
//! children and partitions lose with it: one error or one notice for everything (#271).

use crate::support::{RawConn, TestDb, expect_code, message, setup, texts};
use postgres::Client;

const SEVERAL: &str = "cannot drop desired object(s) because other objects depend on them";

/// `ALTER TABLE {alter}` is refused with this message and DETAIL; with CASCADE it reports the same
/// objects in one notice.
fn refused_then_cascades(db: &TestDb, c: &mut Client, alter: &str, msg: &str, lines: &[&str]) {
    let e = expect_code(c.batch_execute(&format!("ALTER TABLE {alter}")), "2BP01");
    assert_eq!(message(&e), msg);
    let detail = e.as_db_error().expect("db error");
    assert_eq!(detail.detail(), Some(lines.join("\n").as_str()));
    assert_eq!(detail.hint(), Some("Use DROP ... CASCADE to drop the dependent objects too."));
    let members: Vec<String> =
        lines.iter().map(|l| format!("drop cascades to {}", l.split(" depends on ").next().unwrap_or_default())).collect();
    let notice = match members.as_slice() {
        [one] => one.clone(),
        _ => format!("drop cascades to {} other objects\n{}", members.len(), members.join("\n")),
    };
    let mut raw = RawConn::connect(db, c);
    let r = raw.query(&format!("ALTER TABLE {alter} CASCADE"));
    assert!(r.errors.is_empty(), "{alter}: {:?}", r.errors);
    assert_eq!(r.notices, [notice]);
}

fn invalid_definition(c: &mut Client, sql: &str, msg: &str) {
    let e = expect_code(c.batch_execute(sql), "42P16");
    assert_eq!(message(&e), msg, "{sql}");
}

fn count(c: &mut Client, sql: &str) -> String {
    texts(c, &format!("SELECT count(*)::text FROM {sql}"))[0][0].clone().unwrap_or_default()
}

#[test]
fn inheritance_children_lose_the_column_too() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ip (id int PRIMARY KEY, v int, w int);
         CREATE TABLE ic () INHERITS (ip);
         CREATE TABLE ref (r int REFERENCES ip);
         CREATE VIEW iv AS SELECT v FROM ip;
         CREATE VIEW icv AS SELECT v FROM ic;
         CREATE VIEW icw AS SELECT w FROM ic;",
    )
    .expect("setup");
    // ONLY drops one column.
    let e = expect_code(c.batch_execute("ALTER TABLE ONLY ip DROP COLUMN id"), "2BP01");
    assert_eq!(message(&e), "cannot drop column id of table ip because other objects depend on it");
    refused_then_cascades(
        &db,
        &mut c,
        "ip DROP COLUMN id",
        SEVERAL,
        &["constraint ref_r_fkey on table ref depends on column id of table ip"],
    );
    refused_then_cascades(
        &db,
        &mut c,
        "ip DROP COLUMN v",
        SEVERAL,
        &["view iv depends on column v of table ip", "view icv depends on column v of table ic"],
    );
    refused_then_cascades(&db, &mut c, "ip DROP COLUMN w", SEVERAL, &["view icw depends on column w of table ic"]);
    assert_eq!(count(&mut c, "pg_constraint WHERE conrelid = 'ref'::regclass AND contype = 'f'"), "0");
}

// A child that also declares the column keeps it, and what depends on its copy.
#[test]
fn child_keeping_the_column() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a1 (x int, y int);
         CREATE TABLE a2 (x int) INHERITS (a1);
         CREATE VIEW a1v AS SELECT x FROM a1;
         CREATE VIEW a2v AS SELECT x FROM a2;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "a1 DROP COLUMN x",
        "cannot drop column x of table a1 because other objects depend on it",
        &["view a1v depends on column x of table a1"],
    );
    assert_eq!(count(&mut c, "a2v"), "0");
}

#[test]
fn diamond_of_children() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE d1 (x int, y int);
         CREATE TABLE d2 () INHERITS (d1);
         CREATE TABLE d3 () INHERITS (d1);
         CREATE TABLE d4 () INHERITS (d2, d3);
         CREATE VIEW d4v AS SELECT x FROM d4;
         CREATE VIEW d2v AS SELECT x FROM d2;
         CREATE VIEW d3v AS SELECT x FROM d3;
         CREATE VIEW d1v AS SELECT x FROM d1;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "d1 DROP COLUMN x",
        SEVERAL,
        &[
            "view d1v depends on column x of table d1",
            "view d3v depends on column x of table d3",
            "view d4v depends on column x of table d4",
            "view d2v depends on column x of table d2",
        ],
    );
    assert_eq!(count(&mut c, "pg_attribute WHERE attrelid = 'd4'::regclass AND attname = 'x'"), "0");
}

#[test]
fn views_and_foreign_keys_share_a_notice() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (id int PRIMARY KEY, z int);
         CREATE VIEW qv AS SELECT id FROM q;
         CREATE TABLE qr (r int REFERENCES q);
         CREATE VIEW qw AS SELECT id FROM q;
         CREATE VIEW qvv AS SELECT * FROM qv;
         CREATE MATERIALIZED VIEW qm AS SELECT id FROM q;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "q DROP COLUMN id",
        "cannot drop column id of table q because other objects depend on it",
        &[
            "view qv depends on column id of table q",
            "view qvv depends on view qv",
            "constraint qr_r_fkey on table qr depends on column id of table q",
            "view qw depends on column id of table q",
            "materialized view qm depends on column id of table q",
        ],
    );
    assert_eq!(count(&mut c, "pg_class WHERE relname IN ('qv', 'qw', 'qvv', 'qm')"), "0");
    c.batch_execute("INSERT INTO qr VALUES (42)").expect("no foreign key left");
}

#[test]
fn generated_columns_triggers_and_policies() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE tr (a int, b int, g int GENERATED ALWAYS AS (a) STORED);
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER trg BEFORE UPDATE OF a ON tr FOR EACH ROW EXECUTE FUNCTION tf();
         CREATE POLICY pl ON tr USING (a > 0);
         CREATE VIEW trv AS SELECT a, g FROM tr;
         CREATE VIEW trg_only AS SELECT g FROM tr;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "tr DROP COLUMN a",
        "cannot drop column a of table tr because other objects depend on it",
        &[
            "column g of table tr depends on column a of table tr",
            "view trg_only depends on column g of table tr",
            "trigger trg on table tr depends on column a of table tr",
            "policy pl on table tr depends on column a of table tr",
            "view trv depends on column a of table tr",
        ],
    );
    assert_eq!(count(&mut c, "pg_attribute WHERE attrelid = 'tr'::regclass AND attnum > 0 AND NOT attisdropped"), "1");
}

#[test]
fn default_drawing_from_the_columns_sequence() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE s1 (a serial, b int);
         CREATE TABLE s2 () INHERITS (s1);
         CREATE TABLE s3 (z int DEFAULT nextval('s1_a_seq'));",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "s1 DROP COLUMN a",
        SEVERAL,
        &["default value for column z of table s3 depends on sequence s1_a_seq"],
    );
    c.batch_execute("INSERT INTO s3 DEFAULT VALUES").expect("no default left");
}

// Partitions' copies of a foreign key or trigger go with the original, unreported.
#[test]
fn partitions_lose_the_column_too() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE pp (a int, b int, z int, PRIMARY KEY (a, b)) PARTITION BY LIST (a);
         CREATE TABLE pp1 PARTITION OF pp FOR VALUES IN (1);
         CREATE TABLE pp2 PARTITION OF pp FOR VALUES IN (2);
         CREATE TABLE ppc (x int, y int, FOREIGN KEY (x, y) REFERENCES pp);
         CREATE TABLE r (id int PRIMARY KEY, z int);
         CREATE TABLE fp (a int, r int REFERENCES r) PARTITION BY LIST (a);
         CREATE TABLE fp1 PARTITION OF fp FOR VALUES IN (1);
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER tt BEFORE UPDATE ON pp FOR EACH ROW WHEN (NEW.z > 0) EXECUTE FUNCTION tf();
         CREATE VIEW v1 AS SELECT z FROM pp1;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "pp DROP COLUMN b",
        SEVERAL,
        &["constraint ppc_x_y_fkey on table ppc depends on column b of table pp1"],
    );
    refused_then_cascades(
        &db,
        &mut c,
        "pp DROP COLUMN z",
        SEVERAL,
        &["trigger tt on table pp depends on column z of table pp", "view v1 depends on column z of table pp1"],
    );
    refused_then_cascades(
        &db,
        &mut c,
        "r DROP COLUMN id",
        "cannot drop column id of table r because other objects depend on it",
        &["constraint fp_r_fkey on table fp depends on column id of table r"],
    );
    assert_eq!(count(&mut c, "pg_trigger WHERE tgname = 'tt'"), "0");
    assert_eq!(count(&mut c, "pg_constraint WHERE conname = 'fp_r_fkey'"), "0");
}

#[test]
fn partition_key_columns_stay() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE pk (id int, lo text, z int, w int) PARTITION BY RANGE (id, lower(lo));
         CREATE TABLE pk1 PARTITION OF pk FOR VALUES FROM (0, 'a') TO (10, 'b') PARTITION BY LIST (z);
         CREATE TABLE pk2 PARTITION OF pk1 FOR VALUES IN (1);
         CREATE VIEW pkv AS SELECT id FROM pk;",
    )
    .expect("setup");
    let part_of =
        |column: &str, rel: &str| format!("cannot drop column \"{column}\" because it is part of the partition key of relation \"{rel}\"");
    invalid_definition(&mut c, "ALTER TABLE pk DROP COLUMN id", &part_of("id", "pk"));
    invalid_definition(&mut c, "ALTER TABLE pk DROP COLUMN IF EXISTS id CASCADE", &part_of("id", "pk"));
    invalid_definition(&mut c, "ALTER TABLE pk DROP COLUMN lo", &part_of("lo", "pk"));
    // The key of a partition below.
    invalid_definition(&mut c, "ALTER TABLE pk DROP COLUMN z", &part_of("z", "pk1"));
    invalid_definition(
        &mut c,
        "ALTER TABLE ONLY pk DROP COLUMN w",
        "cannot drop column from only the partitioned table when partitions exist",
    );
    c.batch_execute("ALTER TABLE pk DROP COLUMN w").expect("not in a key");
    assert_eq!(count(&mut c, "pkv"), "0");
}

#[test]
fn drop_type_cascade_reports_the_columns_dependents() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE en AS ENUM ('a');
         CREATE TABLE te (e en, z int, g text GENERATED ALWAYS AS (CASE WHEN e IS NULL THEN 'n' END) STORED);
         CREATE VIEW tev AS SELECT e, z FROM te;
         CREATE TABLE tk (e en PRIMARY KEY);
         CREATE TABLE tkc (e en REFERENCES tk);",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("DROP TYPE en CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(
        r.notices,
        ["drop cascades to 5 other objects\ndrop cascades to column e of table te\ndrop cascades to column g of table te\n\
          drop cascades to view tev\ndrop cascades to column e of table tk\ndrop cascades to column e of table tkc"]
    );
}
