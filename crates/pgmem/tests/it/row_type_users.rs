//! What the conformance corpus does not record about row types and the statements around them
//! (#286): DETAIL and HINT, error positions, and the notices of `DROP ... CASCADE`.

use crate::support::{RawConn, expect_code, message, setup};
use postgres::error::ErrorPosition;

fn detail(e: &postgres::Error) -> &str {
    e.as_db_error().and_then(|d| d.detail()).unwrap_or("")
}

/// Runs `sql`, which must fail with `code`: its message and the text at the error's position.
fn failure(c: &mut postgres::Client, sql: &str, code: &str) -> (String, String) {
    let e = expect_code(c.simple_query(sql), code);
    let at = match e.as_db_error().and_then(|d| d.position()) {
        Some(ErrorPosition::Original(p)) => sql.chars().skip(usize::try_from(*p).unwrap_or(1) - 1).collect(),
        _ => "no position".to_owned(),
    };
    (message(&e), at)
}

#[test]
fn drop_view_lists_the_users_of_its_row_type() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE VIEW v AS SELECT 1 AS a;
         CREATE TABLE t (id int, x v, y v[]);
         CREATE DOMAIN d AS v;
         CREATE TYPE ct AS (f v);
         CREATE VIEW w AS SELECT a FROM v",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP VIEW v"), "2BP01");
    assert_eq!(message(&e), "cannot drop view v because other objects depend on it");
    assert_eq!(
        detail(&e),
        "column y of table t depends on type v[]\n\
         column x of table t depends on type v\n\
         type d depends on type v\n\
         column f of composite type ct depends on type v\n\
         view w depends on view v"
    );
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(
        raw.query("DROP VIEW v CASCADE").notices,
        ["drop cascades to 5 other objects\n\
             drop cascades to column y of table t\n\
             drop cascades to column x of table t\n\
             drop cascades to type d\n\
             drop cascades to column f of composite type ct\n\
             drop cascades to view w"]
    );
}

#[test]
fn drop_table_lists_policies_and_views_together() {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (a int);
         CREATE TABLE o (b int);
         CREATE POLICY p1 ON o USING (EXISTS (SELECT 1 FROM t));
         CREATE VIEW v1 AS SELECT a FROM t;
         CREATE VIEW v2 AS SELECT a FROM v1;
         CREATE POLICY p2 ON o USING (EXISTS (SELECT 1 FROM t))",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP TABLE t"), "2BP01");
    assert_eq!(
        detail(&e),
        "policy p1 on table o depends on table t\n\
         view v1 depends on table t\n\
         view v2 depends on view v1\n\
         policy p2 on table o depends on table t"
    );
    let mut raw = RawConn::connect(&db, &mut c);
    assert_eq!(
        raw.query("DROP TABLE t CASCADE").notices,
        ["drop cascades to 4 other objects\n\
             drop cascades to policy p1 on table o\n\
             drop cascades to view v1\n\
             drop cascades to view v2\n\
             drop cascades to policy p2 on table o"]
    );
    c.batch_execute("CREATE TABLE t (a int); CREATE POLICY p1 ON o USING (EXISTS (SELECT 1 FROM t))").expect("again");
    assert_eq!(raw.query("DROP TABLE t CASCADE").notices, ["drop cascades to policy p1 on table o"]);
}

#[test]
fn drop_type_of_a_view_names_the_view() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE VIEW v AS SELECT 1 AS a; CREATE TYPE pt AS (x int)").expect("setup");
    for (sql, hint) in [
        ("DROP TYPE v", "You can drop view v instead."),
        ("DROP TYPE v[]", "You can drop type v instead."),
        ("DROP TYPE pt[]", "You can drop type pt instead."),
    ] {
        let e = expect_code(c.batch_execute(sql), "2BP01");
        assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some(hint), "{sql}");
    }
}

#[test]
fn errors_in_array_items_point_at_the_item() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE zpoint AS (x int, y int)").expect("setup");
    let invalid = "invalid input syntax for type integer: \"a\"".to_owned();
    for (sql, at) in [
        ("SELECT ARRAY[ROW(1,'a')]::zpoint[]", "'a')]::zpoint[]"),
        ("SELECT ARRAY[ROW(1,2),ROW(1,'a')]::zpoint[]", "'a')]::zpoint[]"),
        ("SELECT ARRAY[ARRAY[ROW(1,'a')]]::zpoint[]", "'a')]]::zpoint[]"),
        ("SELECT CAST(ARRAY[ROW(1,'a')] AS zpoint[])", "'a')] AS zpoint[])"),
        ("SELECT ARRAY['a']::int[]", "'a']::int[]"),
    ] {
        assert_eq!(failure(&mut c, sql, "22P02"), (invalid.clone(), at.to_owned()), "{sql}");
    }
    for (sql, at) in [
        ("SELECT ARRAY[ROW(1,2,3)]::zpoint[]", "ROW(1,2,3)]::zpoint[]"),
        ("SELECT ARRAY[ROW(1,date '2020-01-01')]::zpoint[]", "'2020-01-01')]::zpoint[]"),
    ] {
        assert_eq!(failure(&mut c, sql, "42846"), ("cannot cast type record to zpoint".to_owned(), at.to_owned()), "{sql}");
    }
}

#[test]
fn errors_in_subscripted_targets_have_positions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE pt AS (x int); CREATE TABLE t (id int, pts pt[], arr int[])").expect("setup");
    let target = "pts[1].x = ";
    for (value, code, text, at_value) in [
        ("'zz'", "22P02", "invalid input syntax for type integer: \"zz\"", true),
        ("true", "42804", "subfield \"x\" is of type integer but expression is of type boolean", false),
        ("DEFAULT", "0A000", "cannot set an array element to DEFAULT", false),
    ] {
        let sql = format!("UPDATE t SET {target}{value}");
        let at = if at_value { value.to_owned() } else { format!("{target}{value}") };
        assert_eq!(failure(&mut c, &sql, code), (text.to_owned(), at), "{sql}");
    }
    let sql = "UPDATE t SET id = 1, arr[1] = true WHERE id = 1";
    let text = "subscripted assignment to \"arr\" requires type integer but expression is of type boolean";
    assert_eq!(failure(&mut c, sql, "42804"), (text.to_owned(), "arr[1] = true WHERE id = 1".to_owned()));
}

#[test]
fn parameters_in_subscripted_targets_take_the_element_type() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE pt AS (x int, s text); CREATE TABLE t (id int, pts pt[]); INSERT INTO t VALUES (1)").expect("setup");
    let n = c.execute("UPDATE t SET pts[$1].x = $2, pts[$1].s = $3 WHERE id = $4", &[&2i32, &7i32, &"q", &1i32]).expect("update");
    assert_eq!(n, 1);
    let row = c.query_one("SELECT (pts[2]).x, (pts[2]).s FROM t", &[]).expect("select");
    assert_eq!((row.get::<_, i32>(0), row.get::<_, String>(1)), (7, "q".to_owned()));
}

/// Runs `setup`, checks that `drop` fails with `detail` and that with CASCADE it reports
/// `notice` in one notice.
fn assert_cascade(setup_sql: &str, drop: &str, detail_lines: &[&str], notice: &[&str]) {
    let (db, mut c) = setup();
    c.batch_execute(setup_sql).expect("setup");
    let e = expect_code(c.batch_execute(drop), "2BP01");
    assert_eq!(detail(&e).lines().collect::<Vec<_>>(), detail_lines, "{drop}");
    let notices = RawConn::connect(&db, &mut c).query(&format!("{drop} CASCADE")).notices;
    assert_eq!(notices.len(), 1, "{drop}: {notices:?}");
    let dropped: Vec<&str> =
        notices[0].lines().filter_map(|l| l.strip_prefix("drop cascades to ")).filter(|l| !l.ends_with("other objects")).collect();
    assert_eq!(dropped, notice, "{drop}");
}

#[test]
fn every_cascade_reports_the_users_of_view_row_types() {
    assert_cascade(
        "CREATE SEQUENCE s; CREATE VIEW v AS SELECT nextval('s'::regclass) AS n; CREATE TABLE u (x v, y int)",
        "DROP SEQUENCE s",
        &["view v depends on sequence s", "column x of table u depends on type v"],
        &["view v", "column x of table u"],
    );
    assert_cascade(
        "CREATE TABLE t (a int, k int); CREATE VIEW v AS SELECT a FROM t; CREATE VIEW w AS SELECT a FROM v; CREATE TABLE u (x v, y int, z w[])",
        "ALTER TABLE t DROP COLUMN a",
        &[
            "view v depends on column a of table t",
            "column x of table u depends on type v",
            "view w depends on view v",
            "column z of table u depends on type w[]",
        ],
        &["view v", "column x of table u", "view w", "column z of table u"],
    );
    assert_cascade(
        "CREATE TYPE en AS ENUM ('a'); CREATE TABLE t (e en, k int); CREATE VIEW v AS SELECT e FROM t; CREATE TABLE u (x v, y int)",
        "DROP TYPE en",
        &["column e of table t depends on type en", "view v depends on column e of table t", "column x of table u depends on type v"],
        &["column e of table t", "view v", "column x of table u"],
    );
    assert_cascade(
        "CREATE SCHEMA sc; CREATE VIEW sc.v AS SELECT 1 AS a; CREATE TABLE sc.t (a int); \
         CREATE TABLE u (x sc.v, z sc.t[], y int); CREATE VIEW w AS SELECT a FROM sc.t",
        "DROP SCHEMA sc",
        &[
            "view sc.v depends on schema sc",
            "column x of table u depends on type sc.v",
            "table sc.t depends on schema sc",
            "column z of table u depends on type sc.t[]",
            "view w depends on table sc.t",
        ],
        &["view sc.v", "column x of table u", "table sc.t", "column z of table u", "view w"],
    );
}

#[test]
fn policies_on_children_go_with_them_unreported() {
    assert_cascade(
        "CREATE TABLE p (a int); CREATE TABLE c (b int) INHERITS (p); CREATE TABLE g () INHERITS (c); CREATE VIEW v AS SELECT b FROM c; \
         CREATE POLICY pol ON g USING (EXISTS (SELECT 1 FROM p)); CREATE TABLE u (x c, y int)",
        "DROP TABLE p",
        &["table c depends on table p", "column x of table u depends on type c", "table g depends on table c", "view v depends on table c"],
        &["table c", "column x of table u", "table g", "view v"],
    );
}

#[test]
fn dependents_are_listed_after_everything_they_depend_on() {
    let views = "CREATE TABLE m (a int, z int); CREATE VIEW mv1 AS SELECT a FROM m; CREATE VIEW mv2 AS SELECT a FROM m; \
                 CREATE VIEW mv3 AS SELECT * FROM mv1 UNION SELECT * FROM mv2";
    let all = ["view mv1", "view mv2", "view mv3"];
    assert_cascade(
        views,
        "DROP TABLE m",
        &["view mv1 depends on table m", "view mv2 depends on table m", "view mv3 depends on view mv2"],
        &all,
    );
    assert_cascade(
        views,
        "ALTER TABLE m DROP COLUMN a",
        &["view mv1 depends on column a of table m", "view mv2 depends on column a of table m", "view mv3 depends on view mv2"],
        &all,
    );
    assert_cascade(
        "CREATE VIEW r AS SELECT 1 AS a; CREATE VIEW mv1 AS SELECT a FROM r; CREATE VIEW mv2 AS SELECT a FROM r; \
         CREATE VIEW mv3 AS SELECT mv1.a FROM mv1, mv2",
        "DROP VIEW r",
        &["view mv1 depends on view r", "view mv2 depends on view r", "view mv3 depends on view mv2"],
        &all,
    );
    assert_cascade(
        "CREATE TYPE c AS (f int, g int); CREATE TABLE t (x c); CREATE VIEW mv1 AS SELECT (x).f FROM t; \
         CREATE VIEW mv2 AS SELECT (x).f FROM t; CREATE VIEW mv3 AS SELECT mv1.f FROM mv1, mv2",
        "ALTER TYPE c DROP ATTRIBUTE f",
        &[
            "view mv1 depends on column f of composite type c",
            "view mv2 depends on column f of composite type c",
            "view mv3 depends on view mv2",
        ],
        &all,
    );
    // The sequence a column owns is not reported, but what reads it is.
    assert_cascade(
        "CREATE TABLE t (id serial, a int); CREATE VIEW mv1 AS SELECT a FROM t; \
         CREATE VIEW mv2 AS SELECT nextval('t_id_seq'::regclass) AS n; CREATE VIEW mv3 AS SELECT mv1.a FROM mv1, mv2",
        "DROP TABLE t",
        &["view mv2 depends on sequence t_id_seq", "view mv1 depends on table t", "view mv3 depends on view mv1"],
        &["view mv2", "view mv1", "view mv3"],
    );
}

#[test]
fn a_schema_lists_each_outside_user_once() {
    assert_cascade(
        "CREATE SCHEMA app; CREATE TABLE app.t1 (a int); CREATE TABLE app.t2 (a int); \
         CREATE FUNCTION app.f(int) RETURNS bool LANGUAGE sql AS 'SELECT true'; CREATE TABLE o (x int); \
         CREATE POLICY p1 ON o USING (EXISTS (SELECT 1 FROM app.t1) AND EXISTS (SELECT 1 FROM app.t2)); \
         CREATE POLICY p2 ON o USING (app.f(x)); CREATE VIEW v AS SELECT t1.a FROM app.t1, app.t2; \
         CREATE POLICY inside ON app.t1 USING (app.f(a))",
        "DROP SCHEMA app",
        &[
            "table app.t1 depends on schema app",
            "table app.t2 depends on schema app",
            "policy p1 on table o depends on table app.t2",
            "view v depends on table app.t2",
            "function app.f(integer) depends on schema app",
            "policy p2 on table o depends on function app.f(integer)",
        ],
        &["table app.t1", "table app.t2", "policy p1 on table o", "view v", "function app.f(integer)", "policy p2 on table o"],
    );
}

#[test]
fn dropping_a_column_reports_policies_and_views_together() {
    assert_cascade(
        "CREATE TABLE t (a int, b int); CREATE VIEW v AS SELECT a FROM t; CREATE POLICY p ON t USING (a > 0); \
         CREATE VIEW v2 AS SELECT a FROM v",
        "ALTER TABLE t DROP COLUMN a",
        &["view v depends on column a of table t", "view v2 depends on view v", "policy p on table t depends on column a of table t"],
        &["view v", "view v2", "policy p on table t"],
    );
}

// What depends on a dropped column goes with the users of its row type, in one report.
#[test]
fn a_dropped_columns_materialized_views_have_row_types_too() {
    assert_cascade(
        "CREATE TABLE t (a int, b int); CREATE MATERIALIZED VIEW mv AS SELECT a FROM t; CREATE VIEW w AS SELECT a FROM mv; \
         CREATE TABLE u (x mv, y int, z w); CREATE MATERIALIZED VIEW ux AS SELECT x FROM u",
        "ALTER TABLE t DROP COLUMN a",
        &[
            "materialized view mv depends on column a of table t",
            "column x of table u depends on type mv",
            "materialized view ux depends on column x of table u",
            "view w depends on materialized view mv",
            "column z of table u depends on type w",
        ],
        &["materialized view mv", "column x of table u", "materialized view ux", "view w", "column z of table u"],
    );
    assert_cascade(
        "CREATE TYPE en AS ENUM ('a'); CREATE TABLE t (e en UNIQUE, k int); CREATE MATERIALIZED VIEW mv AS SELECT e FROM t; \
         CREATE TABLE u (x mv, y int)",
        "DROP TYPE en",
        &[
            "column e of table t depends on type en",
            "materialized view mv depends on column e of table t",
            "column x of table u depends on type mv",
        ],
        &["column e of table t", "materialized view mv", "column x of table u"],
    );
}
