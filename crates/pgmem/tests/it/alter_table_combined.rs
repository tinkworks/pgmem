//! `ALTER {TABLE | INDEX | VIEW | MATERIALIZED VIEW}` attribute actions and `CLUSTER`: what the
//! conformance corpus (`ddl/alter_table_combined`, `index_statistics`, `cluster`) does not show:
//! command tags, DETAIL and HINT, error positions, privileges and locks.

use crate::support::{RawConn, expect_code, message, setup, texts};
use postgres::error::ErrorPosition;

fn position(e: &postgres::Error) -> Option<u32> {
    match e.as_db_error()?.position()? {
        ErrorPosition::Original(p) => Some(*p),
        ErrorPosition::Internal { .. } => None,
    }
}

#[test]
fn command_tags_name_the_statement() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int); CREATE INDEX i ON t ((a + 1));
         CREATE MATERIALIZED VIEW m AS SELECT 1 AS a",
    )
    .expect("setup");
    let mut raw = RawConn::connect(&db, &mut c);
    let (tags, _) = raw.simple_query(
        "ALTER INDEX i ALTER COLUMN 1 SET STATISTICS 5;
         ALTER TABLE i ALTER COLUMN 1 SET STATISTICS 5;
         ALTER MATERIALIZED VIEW m ALTER COLUMN a SET STATISTICS 5;
         ALTER VIEW IF EXISTS nope ALTER COLUMN a SET STATISTICS 5;
         CLUSTER t_nope ON t",
    );
    assert_eq!(tags, ["ALTER INDEX", "ALTER TABLE", "ALTER MATERIALIZED VIEW", "ALTER VIEW"]);
}

#[test]
fn wrong_relation_kinds_have_a_detail_or_hint() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int); CREATE INDEX i ON t (a, (a + 1)); CREATE VIEW v AS SELECT 1 AS a;
         CREATE MATERIALIZED VIEW m AS SELECT 1 AS a",
    )
    .expect("setup");
    for (sql, kind) in [
        ("ALTER TABLE v ALTER COLUMN a SET STORAGE plain", "views"),
        ("ALTER MATERIALIZED VIEW m ADD COLUMN b int", "materialized views"),
        ("ALTER INDEX i SET UNLOGGED", "indexes"),
    ] {
        let e = expect_code(c.batch_execute(sql), "42809");
        let detail = e.as_db_error().and_then(|d| d.detail()).map(str::to_owned);
        assert_eq!(detail, Some(format!("This operation is not supported for {kind}.")), "{sql}");
    }
    let e = expect_code(c.batch_execute("ALTER INDEX i ALTER COLUMN 1 SET STATISTICS 5"), "0A000");
    assert_eq!(message(&e), "cannot alter statistics on non-expression column \"a\" of index \"i\"");
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("Alter statistics on table column instead."));
}

#[test]
fn errors_point_at_the_action() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (a int, b text)").expect("setup");
    for (sql, code, at) in [
        ("ALTER TABLE t ADD c int, ALTER b SET STATISTICS 4 ADD d int", "42601", "ADD d"),
        ("ALTER TABLE t ALTER b SET STATISTICS 4, RENAME TO u", "42601", "RENAME"),
        ("ALTER TABLE t ALTER COLUMN 0 SET STATISTICS 4", "22023", "0 SET"),
        ("ALTER TABLE t ALTER COLUMN 70000 TYPE int", "42601", "TYPE"),
        ("CREATE TABLE u (a text COMPRESSION pglz STORAGE plain)", "42601", "STORAGE"),
    ] {
        let e = expect_code(c.batch_execute(sql), code);
        let want = sql.find(at).and_then(|i| u32::try_from(i + 1).ok());
        assert_eq!(position(&e), want, "{sql}: {}", message(&e));
    }
}

/// CLUSTER needs MAINTAIN on the table, checked after its kind and before its index.
#[test]
fn cluster_needs_maintain() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int PRIMARY KEY); CREATE VIEW v AS SELECT 1 AS a; CREATE INDEX i ON t ((a + 1));
         BEGIN; CREATE ROLE atc_joe; SET LOCAL ROLE atc_joe",
    )
    .expect("setup");
    for (sql, code, text) in [
        ("CLUSTER t USING nope", "42501", "permission denied for table t"),
        ("CLUSTER v", "42809", "\"v\" is not a table or materialized view"),
        ("ALTER INDEX i ALTER COLUMN 1 SET STATISTICS 5", "42501", "must be owner of index i"),
        ("ALTER VIEW t ALTER COLUMN a SET STATISTICS 5", "42501", "must be owner of table t"),
    ] {
        c.batch_execute("SAVEPOINT s").expect("savepoint");
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), text, "{sql}");
        c.batch_execute("ROLLBACK TO s").expect("rollback to");
    }
    c.batch_execute("RESET ROLE; GRANT MAINTAIN ON t TO atc_joe; SET LOCAL ROLE atc_joe; CLUSTER t USING t_pkey; ROLLBACK")
        .expect("with MAINTAIN");
}

/// MAINTAIN on a partitioned table doesn't cover its partitions: those the role may not cluster
/// are skipped with a warning, level by level.
#[test]
fn cluster_skips_partitions_without_maintain() {
    let (db, mut c) = setup();
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query(
        "CREATE ROLE atc_part;
         CREATE TABLE h (a int) PARTITION BY RANGE (a);
         CREATE TABLE h3 PARTITION OF h FOR VALUES FROM (20) TO (30);
         CREATE TABLE h2 PARTITION OF h FOR VALUES FROM (10) TO (20) PARTITION BY RANGE (a);
         CREATE TABLE h21 PARTITION OF h2 FOR VALUES FROM (10) TO (15);
         CREATE TABLE h1 PARTITION OF h FOR VALUES FROM (0) TO (10);
         CREATE INDEX hi ON h (a);
         GRANT MAINTAIN ON h, h1 TO atc_part",
    );
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    let set = raw.query("SET ROLE atc_part");
    assert!(set.errors.is_empty(), "{:?}", set.errors);
    let r = raw.query("CLUSTER h USING hi");
    // A role is global on a server, so it goes before anything can fail.
    let cleanup = raw.query("RESET ROLE; DROP OWNED BY atc_part; DROP ROLE atc_part");
    assert!(cleanup.errors.is_empty(), "{:?}", cleanup.errors);
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(r.notices, ["permission denied to cluster \"h3\", skipping it", "permission denied to cluster \"h21\", skipping it"]);
    let clustered = texts(&mut c, "SELECT indexrelid::regclass::text FROM pg_index WHERE indisclustered ORDER BY 1");
    assert_eq!(clustered, vec![vec![Some("h1_a_idx".to_owned())]]);
}

#[test]
fn cluster_and_index_statistics_lock_what_postgres_locks() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE lk (a int PRIMARY KEY); CREATE INDEX lk_e ON lk ((a + 1))").expect("setup");
    let mut locks = |sql: &str, mode: &str| -> Vec<String> {
        c.batch_execute(&format!("BEGIN; {sql}")).expect(sql);
        let rows = texts(
            &mut c,
            &format!(
                "SELECT relation::regclass::text FROM pg_locks WHERE pid = pg_backend_pid() AND locktype = 'relation'
                 AND mode = '{mode}' AND relation::regclass::text LIKE 'lk%' ORDER BY 1"
            ),
        );
        c.batch_execute("ROLLBACK").expect("rollback");
        rows.into_iter().filter_map(|mut r| r.remove(0)).collect()
    };
    assert_eq!(locks("CLUSTER lk USING lk_pkey", "AccessExclusiveLock"), ["lk", "lk_e", "lk_pkey"]);
    assert_eq!(locks("ALTER INDEX lk_e ALTER COLUMN 1 SET STATISTICS 5", "ShareUpdateExclusiveLock"), ["lk_e"]);
}
