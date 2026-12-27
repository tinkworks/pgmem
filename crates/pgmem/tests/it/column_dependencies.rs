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

// A view depends on the columns it reads, not on others of the same name.
#[test]
fn same_column_name_in_two_joined_tables() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE o (id int, name text);
         CREATE TABLE c (id int, name text);
         INSERT INTO o VALUES (1, 'o');
         INSERT INTO c VALUES (1, 'c');
         CREATE MATERIALIZED VIEW m AS SELECT o.id, c.name FROM o JOIN c ON c.id = o.id;
         CREATE MATERIALIZED VIEW m_star AS SELECT c.* FROM o JOIN c ON c.id = o.id;
         CREATE MATERIALIZED VIEW m_sub AS SELECT o.id, (SELECT name FROM c LIMIT 1) FROM o;
         CREATE MATERIALIZED VIEW m_lateral AS SELECT o.id, q.name FROM o, LATERAL (SELECT c.name FROM c WHERE c.id = o.id) q;
         CREATE MATERIALIZED VIEW m_order AS SELECT o.id, c.name FROM o JOIN c ON c.id = o.id ORDER BY name;
         CREATE MATERIALIZED VIEW m_row AS SELECT row_to_json(o) AS j FROM o;
         CREATE VIEW v AS WITH q AS (SELECT name FROM c) SELECT o.id, q.name FROM o, q;
         ALTER TABLE o DROP COLUMN name;",
    )
    .expect("nothing reads o.name");
    c.batch_execute("REFRESH MATERIALIZED VIEW m").expect("still there");
    assert_eq!(texts(&mut c, "SELECT id::text, name FROM m"), [[Some("1".to_owned()), Some("c".to_owned())]]);
}

// An unqualified name in a subquery is the column of its own FROM item, whatever kind of item it
// is, before it is one of the outer table.
#[test]
fn a_subquerys_output_columns_hide_the_outer_tables() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE pair AS (l int, r int);
         CREATE FUNCTION two(OUT f1 int, OUT f2 int) LANGUAGE sql AS 'SELECT 1, 2';
         CREATE TABLE o (id int, tags jsonb, pairs pair[], key text, value text, ordinality int, l int, f2 int, renamed int, n int, \"coalesce\" text);
         INSERT INTO o VALUES (1, '[\"a\", \"b\"]', '{\"(3,4)\"}');
         CREATE MATERIALIZED VIEW m AS
           SELECT id, (SELECT string_agg(value, ',') FROM jsonb_array_elements_text(o.tags)) AS t FROM o;
         CREATE VIEW v AS SELECT id, (SELECT string_agg(value, ',') FROM jsonb_array_elements_text(o.tags)) AS t FROM o;
         CREATE MATERIALIZED VIEW m_each AS SELECT id, (SELECT max(key || value) FROM jsonb_each_text(o.tags -> 5)) FROM o;
         CREATE MATERIALIZED VIEW m_nested AS
           SELECT id, coalesce((SELECT max(q.w) FROM (SELECT value AS w FROM jsonb_array_elements_text(o.tags)) q), '') AS t FROM o;
         CREATE MATERIALIZED VIEW m_ordinality AS
           SELECT id, (SELECT max(ordinality) FROM jsonb_array_elements_text(o.tags) WITH ORDINALITY) AS t FROM o;
         CREATE MATERIALIZED VIEW m_alias AS SELECT id, (SELECT max(renamed) FROM generate_series(1, 2) AS g (renamed)) AS t FROM o;
         CREATE MATERIALIZED VIEW m_unnest AS SELECT id, (SELECT max(l) FROM unnest(o.pairs)) AS t FROM o;
         CREATE MATERIALIZED VIEW m_out AS SELECT id, (SELECT f2 FROM two()) AS t FROM o;
         CREATE MATERIALIZED VIEW m_recursive AS
           SELECT id, (WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT n + 1 FROM r WHERE n < 3) SELECT max(n) FROM r) AS t FROM o;
         CREATE MATERIALIZED VIEW m_expression AS
           SELECT id, (SELECT \"coalesce\" FROM (SELECT coalesce(NULL, 'z')) q) AS t FROM o;
         ALTER TABLE o DROP COLUMN key, DROP COLUMN value, DROP COLUMN ordinality, DROP COLUMN l, DROP COLUMN f2,
           DROP COLUMN renamed, DROP COLUMN n, DROP COLUMN \"coalesce\";",
    )
    .expect("no view reads these columns of o");
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        texts(
            &mut c,
            "SELECT m.t, v.t, m_nested.t, m_ordinality.t::text, m_alias.t::text, m_unnest.t::text, m_out.t::text, m_recursive.t::text,
               m_expression.t
             FROM m, v, m_nested, m_ordinality, m_alias, m_unnest, m_out, m_recursive, m_expression"
        ),
        [[some("a,b"), some("a,b"), some("b"), some("2"), some("2"), some("3"), some("2"), some("3"), some("z")]]
    );
    // The function's argument is still a column of the table.
    let e = expect_code(c.batch_execute("ALTER TABLE o DROP COLUMN pairs"), "2BP01");
    assert_eq!(e.as_db_error().expect("db error").detail(), Some("materialized view m_unnest depends on column pairs of table o"));
}

// The system catalogs, `(row).*` and a CTE with a short column list have columns of their own too.
#[test]
fn a_subquerys_system_relations_hide_the_outer_tables() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE pair AS (l int, r int);
         CREATE TABLE o (id int, tbl text, p pair, table_name text, relname text, nspname text, renamed text, l int, w int, g int);
         INSERT INTO o VALUES (1, 'o', '(3,4)', 'x', 'x', 'x', 'x', 9, 9, 9);
         CREATE MATERIALIZED VIEW m_information AS
           SELECT id, (SELECT count(*) FROM information_schema.columns WHERE table_name = o.tbl) AS n FROM o;
         CREATE VIEW v_information AS
           SELECT id, (SELECT count(*) FROM information_schema.columns WHERE table_name = o.tbl) AS n FROM o;
         CREATE MATERIALIZED VIEW m_class AS SELECT id, (SELECT count(*) FROM pg_class WHERE relname = o.tbl) AS n FROM o;
         CREATE MATERIALIZED VIEW m_qualified AS
           SELECT id, (SELECT count(*) FROM pg_catalog.pg_namespace WHERE nspname = 'public') AS n FROM o;
         CREATE MATERIALIZED VIEW m_alias AS
           SELECT id, (SELECT count(*) FROM pg_namespace AS s (a, renamed) WHERE renamed = 'public') AS n FROM o;
         CREATE MATERIALIZED VIEW m_fields AS SELECT id, (SELECT max(l) FROM (SELECT (o.p).*) q) AS n FROM o;
         CREATE MATERIALIZED VIEW m_cte AS SELECT id, (WITH q (a) AS (SELECT 1, 2 AS w) SELECT w FROM q) AS n FROM o;
         ALTER TABLE o DROP COLUMN table_name, DROP COLUMN relname, DROP COLUMN nspname, DROP COLUMN renamed, DROP COLUMN l,
           DROP COLUMN w;",
    )
    .expect("no view reads these columns of o");
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        texts(
            &mut c,
            "SELECT m_class.n::text, m_qualified.n::text, m_alias.n::text, m_fields.n::text, m_cte.n::text
             FROM m_class, m_qualified, m_alias, m_fields, m_cte"
        ),
        [[some("1"), some("1"), some("1"), some("3"), some("2")]]
    );
    // The other side of the comparison is a column of the table.
    let e = expect_code(c.batch_execute("ALTER TABLE o DROP COLUMN tbl"), "2BP01");
    assert_eq!(
        e.as_db_error().expect("db error").detail(),
        Some(
            "materialized view m_information depends on column tbl of table o\n\
             view v_information depends on column tbl of table o\n\
             materialized view m_class depends on column tbl of table o"
        )
    );
}

// A bare name in GROUP BY is a column of the query's own FROM, then an output column, and only then a
// column of an outer query.
#[test]
fn group_by_an_output_name_an_outer_table_has() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE o (id int, k int);
         CREATE TABLE i (a int, b int);
         INSERT INTO o VALUES (1, 7);
         INSERT INTO i VALUES (1, 1), (2, 1), (3, 2);
         CREATE MATERIALIZED VIEW m AS
           SELECT id, (SELECT string_agg(q.k || ':' || q.n, ',' ORDER BY q.k) FROM (SELECT b + 10 AS k, count(*) AS n FROM i GROUP BY k) q) AS t
           FROM o;
         CREATE MATERIALIZED VIEW m_nested AS SELECT id, ARRAY(SELECT b * 2 AS k FROM i GROUP BY k ORDER BY k)::text AS t FROM o;",
    )
    .expect("setup");
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(texts(&mut c, "SELECT m.t, m_nested.t FROM m, m_nested"), [[some("11:2,12:1"), some("{2,4}")]]);
    // A column of FROM comes before the output column.
    assert_eq!(texts(&mut c, "SELECT count(*)::text FROM (SELECT 0 AS b FROM i GROUP BY b) q"), [[some("2")]]);
    // A name that is neither is the outer query's.
    assert_eq!(texts(&mut c, "SELECT (SELECT count(*) FROM i GROUP BY k)::text FROM o"), [[some("3")]]);
    // Nor is it the column of a policy's table.
    c.batch_execute("CREATE POLICY p ON o USING (id IN (SELECT count(*) FROM (SELECT b * 2 AS k FROM i GROUP BY k) q))").expect("policy");
    c.batch_execute("ALTER TABLE o DROP COLUMN k").expect("neither the views nor the policy read it");
}

#[test]
fn a_star_leaves_out_columns_added_later() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE s (id int, a int);
         CREATE VIEW sv AS SELECT * FROM s;
         CREATE MATERIALIZED VIEW sm AS SELECT 1 AS one, s.* FROM s;
         CREATE TABLE s2 (id int, z int);
         CREATE TABLE s3 (k int);
         CREATE VIEW merged AS SELECT * FROM s2 JOIN s USING (id);
         CREATE VIEW nested AS SELECT * FROM (SELECT * FROM s3 x NATURAL JOIN s3 y) q, s;
         CREATE VIEW aliased AS SELECT * FROM (s2 JOIN s USING (id)) AS j (k);
         ALTER TABLE s ADD COLUMN later int;
         ALTER TABLE s DROP COLUMN later;",
    )
    .expect("no view reads the new column");
    refused_then_cascades(
        &db,
        &mut c,
        "s DROP COLUMN a",
        "cannot drop column a of table s because other objects depend on it",
        &[
            "view sv depends on column a of table s",
            "materialized view sm depends on column a of table s",
            "view merged depends on column a of table s",
            "view nested depends on column a of table s",
            "view aliased depends on column a of table s",
        ],
    );
}

// The `*` of a view stands for the columns of its creation, whichever table gained one since.
#[test]
fn a_star_is_fixed_when_the_view_is_created() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int, x int);
         CREATE TABLE b (id2 int, z int);
         CREATE TABLE n (id int, y int);
         CREATE VIEW base AS SELECT 1 AS one;
         CREATE VIEW two AS SELECT * FROM a, b;
         CREATE MATERIALIZED VIEW m_two AS SELECT * FROM a, b;
         CREATE MATERIALIZED VIEW m_then AS SELECT *, 1 AS one FROM a;
         CREATE MATERIALIZED VIEW m_sub AS SELECT q.id FROM (SELECT * FROM a) q;
         CREATE MATERIALIZED VIEW m_cte AS WITH q AS (SELECT * FROM a) SELECT q.id FROM q;
         CREATE MATERIALIZED VIEW m_union AS SELECT * FROM a UNION ALL SELECT * FROM b;
         CREATE MATERIALIZED VIEW m_exists AS SELECT 1 AS one WHERE EXISTS (SELECT * FROM a);
         CREATE MATERIALIZED VIEW m_natural AS SELECT a.x FROM a NATURAL JOIN n;
         CREATE MATERIALIZED VIEW m_name AS SELECT z FROM a, b;
         CREATE VIEW over_view AS SELECT * FROM base, b;
         ALTER TABLE a ADD COLUMN later int, ADD COLUMN y int, ADD COLUMN z int;
         CREATE OR REPLACE VIEW base AS SELECT 1 AS one, 2 AS two;",
    )
    .expect("setup");
    let columns = "SELECT d.refobjid::regclass::text, a.attname::text FROM pg_depend d
         JOIN pg_rewrite r ON r.oid = d.objid JOIN pg_attribute a ON a.attrelid = d.refobjid AND a.attnum = d.refobjsubid
         WHERE d.classid = 'pg_rewrite'::regclass AND d.refobjsubid > 0 AND r.ev_class = 'two'::regclass ORDER BY 1, 2";
    let shown: Vec<String> = texts(&mut c, columns).into_iter().map(|r| r.into_iter().flatten().collect::<Vec<_>>().join(".")).collect();
    assert_eq!(shown, ["a.id", "a.x", "b.id2", "b.z"]);

    let e = expect_code(c.batch_execute("ALTER TABLE b DROP COLUMN z"), "2BP01");
    let detail = e.as_db_error().and_then(|e| e.detail()).unwrap_or_default().to_owned();
    let mut found: Vec<&str> = detail.lines().filter_map(|l| l.split(" depends on ").next()?.rsplit(' ').next()).collect();
    found.sort_unstable();
    assert_eq!(found, ["m_name", "m_two", "m_union", "over_view", "two"]);
    expect_code(c.batch_execute("ALTER TABLE b ALTER COLUMN z TYPE text"), "0A000");

    c.batch_execute("ALTER TABLE a DROP COLUMN later, DROP COLUMN y, DROP COLUMN z").expect("no view reads the new columns");
    c.batch_execute("ALTER TABLE b DROP COLUMN z CASCADE").expect("drops the views");
    assert_eq!(count(&mut c, "pg_class WHERE relname IN ('m_name', 'm_two', 'm_union', 'over_view', 'two')"), "0");
    assert_eq!(count(&mut c, "pg_class WHERE relname IN ('m_then', 'm_sub', 'm_cte', 'm_exists', 'm_natural')"), "5");
}

// CREATE OR REPLACE VIEW expands the `*` again.
#[test]
fn a_replaced_view_reads_the_columns_added_since() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int);
         CREATE VIEW v AS SELECT * FROM a;
         ALTER TABLE a ADD COLUMN later int;
         CREATE OR REPLACE VIEW v AS SELECT * FROM a;",
    )
    .expect("setup");
    expect_code(c.batch_execute("ALTER TABLE a DROP COLUMN later"), "2BP01");
}

#[test]
fn every_way_a_view_reads_a_column() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE u (id int, name text, a int);
         CREATE TABLE c (id int, name text);
         CREATE MATERIALIZED VIEW u1 AS SELECT id FROM u JOIN c USING (id, name);
         CREATE MATERIALIZED VIEW u2 AS SELECT c.id FROM u NATURAL JOIN c;
         CREATE MATERIALIZED VIEW u3 AS SELECT u.id FROM u WHERE EXISTS (SELECT 1 FROM c WHERE c.name = u.name);
         CREATE MATERIALIZED VIEW u4 AS SELECT x.q FROM u AS x (p, q);
         CREATE MATERIALIZED VIEW u5 AS SELECT (u).name FROM u;
         CREATE MATERIALIZED VIEW u6 AS SELECT (u).* FROM u;
         CREATE MATERIALIZED VIEW u7 AS SELECT j.n FROM (u JOIN c ON u.id = c.id) AS j (i, n);
         CREATE MATERIALIZED VIEW u8 AS SELECT j.name FROM (c JOIN u USING (id, name)) AS j;
         CREATE MATERIALIZED VIEW u9 AS SELECT id FROM c WHERE id = ANY (SELECT u.id FROM u WHERE name <> '');
         CREATE MATERIALIZED VIEW w1 AS SELECT DISTINCT ON (u.name) u.id FROM u;
         CREATE MATERIALIZED VIEW w2 AS SELECT u.id FROM u ORDER BY name;
         CREATE MATERIALIZED VIEW w3 AS SELECT q.id FROM (SELECT * FROM u) q;
         CREATE VIEW w4 AS SELECT count(*) OVER (PARTITION BY name) FROM u;
         CREATE VIEW w5 AS SELECT 1 AS one FROM public.u WHERE public.u.name = '';",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("ALTER TABLE u DROP COLUMN name"), "2BP01");
    let detail = e.as_db_error().and_then(|e| e.detail()).unwrap_or_default().to_owned();
    let mut found: Vec<&str> = detail.lines().filter_map(|l| l.split(" depends on ").next()?.rsplit(' ').next()).collect();
    found.sort_unstable();
    assert_eq!(found, ["u1", "u2", "u3", "u4", "u5", "u6", "u7", "u8", "u9", "w1", "w2", "w3", "w4", "w5"]);
    let mut raw = RawConn::connect(&db, &mut c);
    let r = raw.query("ALTER TABLE u DROP COLUMN name CASCADE");
    assert!(r.errors.is_empty(), "{:?}", r.errors);
    assert_eq!(count(&mut c, "pg_class WHERE relkind = 'm'"), "0");
}

#[test]
fn update_of_trigger_follows_a_renamed_column() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int, z int);
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         CREATE TRIGGER trg BEFORE UPDATE OF a, z ON t FOR EACH ROW EXECUTE FUNCTION tf();
         ALTER TABLE t RENAME COLUMN a TO b;",
    )
    .expect("setup");
    assert_eq!(
        texts(&mut c, "SELECT pg_get_triggerdef(oid) FROM pg_trigger WHERE tgname = 'trg'")[0][0].as_deref(),
        Some("CREATE TRIGGER trg BEFORE UPDATE OF b, z ON public.t FOR EACH ROW EXECUTE FUNCTION tf()")
    );
    refused_then_cascades(
        &db,
        &mut c,
        "t DROP COLUMN b",
        "cannot drop column b of table t because other objects depend on it",
        &["trigger trg on table t depends on column b of table t"],
    );
    assert_eq!(count(&mut c, "pg_trigger WHERE tgname = 'trg'"), "0");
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

// A view's `regclass` constant makes it depend on the sequence the column owns.
#[test]
fn views_naming_the_columns_sequence() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q1 (a serial, b int);
         CREATE TABLE q2 (z int DEFAULT nextval('q1_a_seq'));
         CREATE VIEW qv AS SELECT 'q1_a_seq'::regclass AS s;
         CREATE VIEW qw AS SELECT s FROM qv;
         CREATE MATERIALIZED VIEW qm AS SELECT 'q1_a_seq'::regclass AS s;",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "q1 DROP COLUMN a",
        "cannot drop column a of table q1 because other objects depend on it",
        &[
            "default value for column z of table q2 depends on sequence q1_a_seq",
            "view qv depends on sequence q1_a_seq",
            "view qw depends on view qv",
            "materialized view qm depends on sequence q1_a_seq",
        ],
    );
    assert_eq!(count(&mut c, "pg_class WHERE relname IN ('qv', 'qw', 'qm', 'q1_a_seq')"), "0");
}

#[test]
fn policies_reading_the_columns_sequence() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE ps1 (id serial, b int);
         CREATE TABLE ps2 (x int);
         CREATE POLICY p ON ps2 USING (x < (SELECT last_value FROM ps1_id_seq));
         CREATE POLICY own ON ps1 USING (b < (SELECT last_value FROM ps1_id_seq));",
    )
    .expect("setup");
    refused_then_cascades(
        &db,
        &mut c,
        "ps1 DROP COLUMN id",
        "cannot drop column id of table ps1 because other objects depend on it",
        &["policy p on table ps2 depends on sequence ps1_id_seq", "policy own on table ps1 depends on sequence ps1_id_seq"],
    );
    assert_eq!(count(&mut c, "pg_policy WHERE polname IN ('p', 'own')"), "0");
    assert_eq!(count(&mut c, "pg_class WHERE relname = 'ps1_id_seq'"), "0");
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
