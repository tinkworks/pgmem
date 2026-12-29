//! What Describe says of a result column besides its name and type: its type modifier and the table
//! column it is, which drivers read precision, scale and nullability from (#464).

use crate::support::setup;
use postgres::Client;

const SCHEMA: &str = "CREATE DOMAIN dom AS varchar(7);
    CREATE TYPE pair AS (p numeric(6,1), q varchar(3));
    CREATE TABLE m (n numeric(10,2), v varchar(5), a numeric(8,3)[], i int, d dom, c pair, b char(4), j jsonb);
    CREATE TABLE o (n numeric(10,2), v varchar(9), k int);
    CREATE VIEW w AS SELECT i, n AS wn, upper(v) AS u FROM m;
    CREATE VIEW twice AS SELECT i AS k, n AS x, n AS y, n + 1 AS c FROM m;
    CREATE FUNCTION fp() RETURNS pair LANGUAGE sql AS 'SELECT 1::numeric, ''x''::varchar'";

/// `typmod` or `typmod table.attnum` of each result column of `sql`.
fn described(c: &mut Client, sql: &str) -> String {
    let statement = c.prepare(sql).expect(sql);
    let mut out = Vec::new();
    for column in statement.columns() {
        let typmod = column.type_modifier();
        out.push(match column.table_oid() {
            Some(oid) => {
                let table: String = c.query_one("SELECT relname::text FROM pg_class WHERE oid = $1", &[&oid]).expect("relname").get(0);
                format!("{typmod} {table}.{}", column.column_id().unwrap_or(0))
            }
            None => typmod.to_string(),
        });
    }
    out.join(", ")
}

fn check(cases: &[(&str, &str)]) {
    let (_db, mut c) = setup();
    c.batch_execute(SCHEMA).expect("schema");
    for (sql, expected) in cases {
        assert_eq!(described(&mut c, sql), *expected, "{sql}");
    }
}

#[test]
fn casts() {
    check(&[
        ("SELECT 1.5::numeric(10,2), 'x'::varchar(5)", "655366, 9"),
        // A cast to what the column is already is the column; one that takes the modifier away is not.
        ("SELECT n::numeric(10,2), v::varchar(5), i::int, d::dom FROM m", "655366 m.1, 9 m.2, -1 m.4, 11 m.5"),
        ("SELECT n::numeric, n::numeric(5,1), v::text, b::bpchar, i::int8, d::varchar FROM m", "-1, 327685, -1, -1, -1, -1"),
        (
            "SELECT ARRAY[1.5]::numeric(6,2)[], ARRAY[n]::numeric(10,2)[], ARRAY[]::numeric(4,1)[], a::numeric[] FROM m",
            "393222, 655366, 262149, -1",
        ),
        ("SELECT v COLLATE \"C\", (v), n + 1, min(n) OVER () FROM m", "9, 9 m.2, -1, -1"),
        ("SELECT '1 day'::interval(2), interval '1' day, varchar(3) 'abc'", "2147418114, 589823, 7"),
        ("SELECT $1::varchar(5), $1::text::varchar(4)", "9, 8"),
    ]);
}

#[test]
fn with_queries() {
    check(&[
        ("WITH x AS (SELECT n FROM m) SELECT n FROM x", "655366 m.1"),
        ("WITH a AS (SELECT v FROM m), b(z) AS (SELECT v AS q FROM a) SELECT y.zz FROM b AS y(zz)", "9 m.2"),
        ("WITH x AS (SELECT n FROM m) SELECT x.*, (SELECT n FROM x LIMIT 1) FROM x", "655366 m.1, 655366"),
        ("WITH x AS (INSERT INTO m (n, v) VALUES (1, 'x') RETURNING v, n AS nn, n + 1) SELECT * FROM x", "9 m.2, 655366 m.1, -1"),
        ("WITH x AS (SELECT v FROM m) INSERT INTO o (v) SELECT v FROM x RETURNING v", "13 o.2"),
        ("WITH RECURSIVE r AS (SELECT n, i FROM m UNION ALL SELECT n, i + 1 FROM r WHERE i < 3) SELECT * FROM r", "655366, -1"),
    ]);
}

#[test]
fn derived_tables_and_views() {
    check(&[
        ("SELECT s.n FROM (SELECT n FROM m) s", "655366 m.1"),
        ("SELECT s.*, s FROM (SELECT v AS vv, i + 1, n FROM m) s", "9 m.2, -1, 655366 m.1, -1"),
        ("SELECT n, count(*) FROM (SELECT n FROM m ORDER BY i LIMIT 3) s GROUP BY n", "655366 m.1, -1"),
        ("SELECT l.k, l.nn FROM m, LATERAL (SELECT m.v AS k, n AS nn) l", "9 m.2, 655366 m.1"),
        ("SELECT s.n FROM (SELECT n FROM m) s LEFT JOIN o ON true", "655366 m.1"),
        ("SELECT n, k FROM (SELECT n FROM m) s JOIN o USING (n)", "655366 m.1, -1 o.3"),
        ("SELECT n FROM (SELECT n FROM m) s FULL JOIN o USING (n)", "655366"),
        ("SELECT x.n, x.k FROM ((SELECT n FROM m) s CROSS JOIN (SELECT k FROM o) t) x", "655366 m.1, -1 o.3"),
        ("SELECT x.ct FROM (SELECT ctid AS ct FROM m) x", "-1 m.-1"),
        ("SELECT * FROM (VALUES (1::numeric(4,1), 'a'::varchar(3)), (2::numeric(4,1), 'b')) t(x, y)", "262149, -1"),
        // A view's column is the view's, not that of the table it reads.
        ("SELECT * FROM w", "-1 w.1, 655366 w.2, -1 w.3"),
        ("SELECT z.wn FROM (SELECT * FROM w) z", "655366 w.2"),
        ("UPDATE w SET wn = 1 RETURNING wn, i", "655366 w.2, -1 w.1"),
        ("DELETE FROM m USING (SELECT v AS sv FROM o) s RETURNING s.sv, m.n", "13 o.2, 655366 m.1"),
    ]);
}

/// The view's columns, whatever they stand for in the row of the table written.
#[test]
fn writes_through_a_view() {
    check(&[
        ("UPDATE w SET wn = 1 RETURNING *", "-1 w.1, 655366 w.2, -1 w.3"),
        ("UPDATE w SET wn = 1 RETURNING w.u, u || 'x', wn::numeric(10,2), wn::numeric", "-1 w.3, -1, 655366 w.2, -1"),
        ("UPDATE w SET wn = 1 RETURNING coalesce(wn, wn), (SELECT wn), u COLLATE \"C\"", "655366, 655366, -1"),
        ("UPDATE w SET wn = 1 RETURNING (w).wn, (w).u, w", "655366 w.2, -1 w.3, -1 w.0"),
        ("INSERT INTO w (i) VALUES (1) RETURNING wn, u", "655366 w.2, -1 w.3"),
        ("DELETE FROM w USING o RETURNING w.wn, o.v, w.*", "655366 w.2, 13 o.2, -1 w.1, 655366 w.2, -1 w.3"),
        // A view that shows a column twice.
        ("UPDATE twice SET k = 1 RETURNING x, y, c", "655366 twice.2, 655366 twice.3, -1 twice.4"),
        ("UPDATE twice SET k = 1 RETURNING (twice).x, (twice).y, (twice).c", "655366 twice.2, 655366 twice.3, -1 twice.4"),
        ("UPDATE twice AS t SET k = 1 RETURNING t.y, (t).y, (SELECT (t).y)", "655366 twice.3, 655366 twice.3, 655366"),
        ("WITH q AS (UPDATE twice SET k = 1 RETURNING x, (twice).y) SELECT * FROM q", "655366 twice.2, 655366 twice.3"),
    ]);
}

#[test]
fn set_operations() {
    check(&[
        ("SELECT n FROM m UNION ALL SELECT n FROM m", "655366"),
        ("SELECT v FROM m EXCEPT SELECT v FROM m", "9"),
        ("SELECT v FROM m INTERSECT SELECT v FROM o", "-1"),
        ("SELECT n FROM m UNION SELECT NULL", "-1"),
        ("SELECT s.n, s.v FROM (SELECT n, v FROM m UNION ALL SELECT n, v FROM m) s", "655366, 9"),
        ("SELECT coalesce(n, n) FROM m UNION SELECT (SELECT n FROM m)", "655366"),
    ]);
}

#[test]
fn scalar_and_array_subqueries() {
    check(&[
        ("SELECT (SELECT v FROM m LIMIT 1)", "9"),
        ("SELECT (SELECT m.v), (SELECT s.n FROM (SELECT m.n) s), (SELECT d FROM m) FROM m", "9, 655366, 11"),
        ("SELECT ARRAY(SELECT n FROM m), (SELECT n FROM m UNION SELECT 1), EXISTS (SELECT n FROM m)", "655366, -1, -1"),
        ("UPDATE m SET n = 1 RETURNING (SELECT v FROM o LIMIT 1), coalesce(n, n)", "13, 655366"),
    ]);
}

#[test]
fn expressions_whose_parts_agree() {
    check(&[
        (
            "SELECT CASE WHEN i = 1 THEN n ELSE n END, CASE WHEN i = 1 THEN n END, CASE WHEN i = 1 THEN n ELSE 0 END FROM m",
            "655366, -1, -1",
        ),
        ("SELECT coalesce(n, 1::numeric(10,2)), coalesce(n, 0), coalesce(v, 'x'), coalesce(n) FROM m", "655366, -1, -1, 655366"),
        ("SELECT greatest(n, n), least(v, v), nullif(n, 0), nullif(b, b), nullif(v, 'x') FROM m", "655366, 9, 655366, 8, -1"),
        ("SELECT ARRAY[n, n], ARRAY[n, 1], ARRAY[[v], [v]], ARRAY[a, a] FROM m", "655366, -1, 9, 524295"),
        ("SELECT a, a[1], a[1:2], j['a'] FROM m", "524295 m.3, 524295, 524295, -1"),
        // Not what the last part has.
        ("SELECT upper(v), abs(n), n IS NULL, n BETWEEN n AND n, ROW(n) FROM m", "-1, -1, -1, -1, -1"),
    ]);
}

/// The modifier of the `RETURNING` type.
#[test]
fn sql_json_query_functions() {
    check(&[
        (
            "SELECT JSON_VALUE('{\"a\":1.5}', '$.a' RETURNING numeric(5,2)), JSON_QUERY('\"ab\"', '$' RETURNING varchar(5) OMIT QUOTES)",
            "327686, 9",
        ),
        (
            "SELECT JSON_VALUE(j, '$.a' RETURNING varchar(5) DEFAULT 'x' ON EMPTY DEFAULT 'y' ON ERROR), JSON_QUERY(j, '$' RETURNING char(4)) FROM m",
            "9, 8",
        ),
        (
            "SELECT JSON_VALUE(j, '$.a'), JSON_VALUE(j, '$.a' RETURNING numeric), JSON_QUERY(j, '$.a'), JSON_EXISTS(j, '$.a') FROM m",
            "-1, -1, -1, -1",
        ),
        // Not what an argument has.
        ("SELECT JSON_VALUE(j, '$.a' PASSING n AS x), JSON_QUERY(j, '$.a' PASSING v AS x) FROM m", "-1, -1"),
        (
            "SELECT JSON_VALUE(j, '$.a' RETURNING numeric(5,2))::numeric(5,2), JSON_VALUE(j, '$.a' RETURNING numeric(5,2)) + 1 FROM m",
            "327686, -1",
        ),
        ("SELECT s.x FROM (SELECT JSON_VALUE(j, '$.a' RETURNING numeric(5,2)) AS x FROM m) s", "327686"),
        ("SELECT coalesce(JSON_VALUE(j, '$.a' RETURNING numeric(10,2)), n) FROM m", "655366"),
    ]);
}

/// A view and `CREATE TABLE AS` store the modifiers that Describe gives.
#[test]
fn stored_modifiers_of_json_and_row_fields() {
    let (_db, mut c) = setup();
    c.batch_execute(SCHEMA).expect("schema");
    let query = "SELECT JSON_VALUE(j, '$.a' RETURNING numeric(5,2)) AS a, JSON_QUERY(j, '$' RETURNING char(4)) AS b,
        JSON_QUERY(j, '$' RETURNING numeric(4,1)) AS c, (ROW(n::numeric(5,1))).f1 AS d FROM m";
    c.batch_execute(&format!("CREATE VIEW jv AS {query}; CREATE TABLE jt AS {query}")).expect("create");
    assert_eq!(described(&mut c, query), "327686, 8, 262149, 327685");
    assert_eq!(described(&mut c, "SELECT * FROM jv"), "327686 jv.1, 8 jv.2, 262149 jv.3, 327685 jv.4");
    assert_eq!(described(&mut c, "SELECT * FROM jt"), "327686 jt.1, 8 jt.2, 262149 jt.3, 327685 jt.4");
}

/// The modifier of the item, whatever it is.
#[test]
fn fields_of_row_constructors() {
    check(&[
        ("SELECT (ROW(n::numeric(5,1))).f1, (ROW(n::numeric(5,1))).* FROM m", "327685, 327685"),
        ("SELECT (ROW(n, v, i, n + 1, v::varchar(2))).* FROM m", "655366, 9, -1, -1, 6"),
        ("SELECT (ROW(1, v::varchar(2))).f2, (ROW(v::varchar(2), 1)).f2, ((n, b::char(2))).f2 FROM m", "6, -1, 6"),
        ("SELECT (ROW(coalesce(n, n), (SELECT v FROM m), a[1], (c).q)).* FROM m", "655366, 9, 524295, 7"),
        // The row bound last is another one.
        ("SELECT (ROW(v, ROW(n), (ROW(b, n)).f1)).* FROM m", "9, -1, 8"),
        ("SELECT (ROW(v, ROW(n), (ROW(b, n)).f1)).f1 FROM m", "9"),
        ("SELECT (ROW(n, v)::pair).p, (ROW(n, v)::pair).* FROM m", "393221, 393221, 7"),
        ("UPDATE m SET n = 1 RETURNING (ROW(v, n::numeric(5,1))).f2, (ROW(v, n)).f1", "327685, 9"),
    ]);
}

#[test]
fn fields_and_whole_rows() {
    check(&[
        ("SELECT (c).p, (c).q, (fp()).q, (ROW(n, v)).f1 FROM m", "393221, 7, 7, 655366"),
        ("SELECT (c).*, (ARRAY[c])[1] FROM m", "393221, 7, -1"),
        ("SELECT * FROM fp()", "393221, 7"),
        // A field of a table's row is the column.
        ("SELECT (o).v, (o).* FROM o", "13 o.2, 655366 o.1, 13 o.2, -1 o.3"),
        ("SELECT (w).wn FROM w", "655366 w.2"),
        ("SELECT ctid, tableoid FROM o", "-1 o.-1, -1 o.-6"),
        ("SELECT o FROM o", "-1 o.0"),
        ("SELECT x.r, (x.r).n FROM (SELECT o AS r FROM o) x", "-1 o.0, 655366"),
    ]);
}
