use crate::support::{TestDb, expect_code, setup};
use postgres::Client;

fn view_setup() -> (TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE orders (id int PRIMARY KEY, user_id int NOT NULL, amount int NOT NULL, status text NOT NULL);
         INSERT INTO orders (id, user_id, amount, status) VALUES
           (1, 1, 100, 'paid'),
           (2, 1, 50, 'pending'),
           (3, 2, 200, 'paid'),
           (4, 2, 75, 'paid');",
    )
    .expect("setup");
    (db, c)
}

#[test]
fn create_view_filtering_view() {
    let (_db, mut c) = view_setup();
    c.batch_execute("CREATE VIEW paid_orders AS SELECT * FROM orders WHERE status = 'paid'").expect("CREATE VIEW");
    let ids: Vec<i32> = c.query("SELECT id FROM paid_orders ORDER BY id", &[]).expect("query").iter().map(|r| r.get(0)).collect();
    assert_eq!(ids, vec![1, 3, 4]);
}

#[test]
fn create_view_aggregate_view() {
    let (_db, mut c) = view_setup();
    c.batch_execute(
        "CREATE VIEW user_totals AS
         SELECT user_id, sum(amount)::bigint AS total
         FROM orders WHERE status = 'paid' GROUP BY user_id",
    )
    .expect("CREATE VIEW");
    let rows = c.query("SELECT user_id, total FROM user_totals ORDER BY user_id", &[]).expect("query");
    let got: Vec<(i32, i64)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
    assert_eq!(got, vec![(1, 100), (2, 275)]);
}

#[test]
fn create_view_qualified_reference() {
    let (_db, mut c) = view_setup();
    c.batch_execute("CREATE VIEW paid_orders AS SELECT id, user_id, amount FROM orders WHERE status = 'paid'").expect("CREATE VIEW");
    let n: i64 = c.query_one("SELECT count(*) FROM paid_orders po WHERE po.user_id = 2", &[]).expect("query").get(0);
    assert_eq!(n, 2);
}

#[test]
fn drop_view() {
    let (_db, mut c) = view_setup();
    c.batch_execute("CREATE VIEW v AS SELECT * FROM orders").expect("CREATE VIEW");
    c.batch_execute("DROP VIEW v").expect("DROP VIEW");
    expect_code(c.query("SELECT * FROM v", &[]), "42P01");
    c.batch_execute("DROP VIEW IF EXISTS v").expect("DROP VIEW IF EXISTS");
}

#[test]
fn create_view_conflict_with_table_name() {
    let (_db, mut c) = view_setup();
    expect_code(c.batch_execute("CREATE VIEW orders AS SELECT * FROM orders"), "42P07");
}

/// Tables `app.t` and `other.t` with the same column names and other types, and views made with
/// `app` alone on the `search_path`.
fn views_in_app(c: &mut Client) {
    c.batch_execute(
        "CREATE SCHEMA app;
         CREATE SCHEMA other;
         CREATE TABLE app.t (id int, name varchar(7), price numeric(10,2));
         CREATE TABLE other.t (id text, name bool, price date);
         SET search_path = app;
         CREATE VIEW v AS SELECT id, name, price FROM t;
         CREATE VIEW vv AS SELECT * FROM v;
         CREATE MATERIALIZED VIEW m AS SELECT * FROM t;
         CREATE MATERIALIZED VIEW mvv AS SELECT * FROM vv;
         CREATE VIEW vm AS SELECT * FROM m;",
    )
    .expect("setup");
}

#[test]
fn view_column_types_do_not_depend_on_the_search_path() {
    let (_db, mut c) = setup();
    views_in_app(&mut c);
    for path in ["''", "other, app", "app"] {
        c.batch_execute(&format!("SET search_path = {path}")).expect("set");
        for view in ["v", "vv", "m", "mvv", "vm"] {
            let attributes: String = c
                .query_one(
                    "SELECT string_agg(attname || ' ' || format_type(atttypid, atttypmod), ', ' ORDER BY attnum)
                     FROM pg_attribute WHERE attrelid = ('app.' || $1::text)::regclass AND attnum > 0",
                    &[&view],
                )
                .expect("pg_attribute")
                .get(0);
            assert_eq!(attributes, "id integer, name character varying(7), price numeric(10,2)", "{view} with search_path {path}");
        }
        for view in ["v", "vv", "vm"] {
            let columns: String = c
                .query_one(
                    "SELECT string_agg(concat_ws(' ', data_type, character_maximum_length, numeric_scale), ', ' ORDER BY ordinal_position)
                     FROM information_schema.columns WHERE table_schema = 'app' AND table_name = $1::text",
                    &[&view],
                )
                .expect("information_schema.columns")
                .get(0);
            assert_eq!(columns, "integer 0, character varying 7, numeric 2", "{view} with search_path {path}");
        }
    }
}

#[test]
fn definition_of_a_view_over_a_view_with_another_search_path() {
    let (_db, mut c) = setup();
    views_in_app(&mut c);
    // `app.v` reads `t`, which is `other.t` on the path of `w` and not there on that of `x`.
    c.batch_execute(
        "SET search_path = other;
         CREATE VIEW app.w AS SELECT COALESCE(name, 'q') AS n FROM app.v WHERE price > 3;
         SET search_path = '';
         CREATE VIEW app.x AS SELECT id FROM app.v WHERE name = 'a' AND price > 3;",
    )
    .expect("views");
    let mut definition = |view: &str| -> String {
        let sql = "SELECT regexp_replace(pg_get_viewdef(('app.' || $1::text)::regclass), '\\s+', ' ', 'g')";
        c.query_one(sql, &[&view]).expect("pg_get_viewdef").get(0)
    };
    assert_eq!(definition("w"), " SELECT COALESCE(name, 'q'::character varying) AS n FROM app.v WHERE (price > (3)::numeric);");
    assert_eq!(definition("x"), " SELECT id FROM app.v WHERE (((name)::text = 'a'::text) AND (price > (3)::numeric));");
}

#[test]
fn replacing_a_view_keeps_the_length_and_precision_of_its_columns() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (price numeric(10,2), raw numeric, name varchar(3), long text);
         INSERT INTO t VALUES (1.23, 1.23456, 'abc', 'abcdefgh');
         CREATE VIEW v AS SELECT price, name FROM t;
         CREATE VIEW vv AS SELECT price, name FROM v;",
    )
    .expect("setup");
    for (query, message) in [
        ("SELECT raw AS price, name FROM t", "cannot change data type of view column \"price\" from numeric(10,2) to numeric"),
        ("SELECT price::numeric, name FROM t", "cannot change data type of view column \"price\" from numeric(10,2) to numeric"),
        (
            "SELECT COALESCE(price, 0) AS price, name FROM t",
            "cannot change data type of view column \"price\" from numeric(10,2) to numeric",
        ),
        (
            "SELECT price, name FROM t UNION SELECT raw, name FROM t",
            "cannot change data type of view column \"price\" from numeric(10,2) to numeric",
        ),
        (
            "SELECT price, long::varchar(10) AS name FROM t",
            "cannot change data type of view column \"name\" from character varying(3) to character varying(10)",
        ),
    ] {
        let err = c.batch_execute(&format!("CREATE OR REPLACE VIEW v AS {query}")).expect_err(query);
        let err = err.as_db_error().expect("database error");
        assert_eq!((err.code().code(), err.message()), ("42P16", message), "{query}");
    }
    for query in [
        "SELECT raw::numeric(10,2) AS price, long::varchar(3) AS name FROM t",
        "SELECT price, name FROM (SELECT * FROM t) x",
        "WITH x AS (SELECT * FROM t) SELECT price, name FROM x",
        "SELECT price, name FROM t UNION ALL SELECT price, name FROM t",
        "SELECT (SELECT price FROM t LIMIT 1) AS price, COALESCE(name, name) AS name FROM t",
        "SELECT CASE WHEN raw > 1 THEN price ELSE raw::numeric(10,2) END AS price, name FROM t",
        "SELECT NULLIF(price, 1) AS price, name FROM t",
    ] {
        c.batch_execute(&format!("CREATE OR REPLACE VIEW v AS {query}")).expect(query);
        c.batch_execute("CREATE TABLE k AS SELECT * FROM vv; UPDATE k SET price = price, name = name; DROP TABLE k").expect(query);
    }
}

#[test]
fn definitions_keep_a_cast_that_drops_the_length_or_precision() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (p numeric(10,2) CHECK (p::numeric > 0), n varchar(7));
         CREATE VIEW v AS SELECT p::numeric AS p, n::varchar AS n, p::numeric(10,2) AS same FROM t;",
    )
    .expect("setup");
    let row = c
        .query_one(
            "SELECT pg_get_viewdef('v'::regclass), pg_get_viewdef('v'::regclass, true),
                    (SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 't'::regclass AND contype = 'c')",
            &[],
        )
        .expect("definitions");
    let definitions: Vec<String> = (0..3).map(|i| row.get(i)).collect();
    assert_eq!(definitions[0], " SELECT (p)::numeric AS p,\n    (n)::character varying AS n,\n    p AS same\n   FROM t;");
    assert_eq!(definitions[1], " SELECT p::numeric AS p,\n    n::character varying AS n,\n    p AS same\n   FROM t;");
    assert_eq!(definitions[2], "CHECK (((p)::numeric > (0)::numeric))");
}

#[test]
fn using_columns_have_a_length_or_precision_only_if_both_sides_have_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (k varchar(3), n numeric(10,2), s varchar(3), i int);
         CREATE TABLE b (k varchar(10), n numeric(12,4), s varchar(3), i bigint);
         INSERT INTO a VALUES ('abc', 1.23, 'a', 1);
         INSERT INTO b VALUES ('abc', 1.23, 'b', 1), ('abcdefgh', 1.2345, 'b', 2);
         CREATE VIEW replaced AS SELECT k::varchar AS k, n::numeric AS n FROM a;",
    )
    .expect("setup");
    // The columns of `USING (k)` and `USING (n)` are neither side's; that of `USING (s)` is one side's
    // but for FULL JOIN.
    for (join, s, i) in [("JOIN", "a.s", "b.i"), ("LEFT JOIN", "a.s", "i"), ("RIGHT JOIN", "b.s", "b.i"), ("FULL JOIN", "s", "i")] {
        c.batch_execute(&format!(
            "CREATE VIEW vk AS SELECT k FROM a {join} b USING (k);
             CREATE VIEW vn AS SELECT n FROM a {join} b USING (n);
             CREATE VIEW vs AS SELECT s FROM a {join} b USING (s);
             CREATE VIEW vi AS SELECT i FROM a {join} b USING (i);
             CREATE VIEW natural_k AS SELECT k FROM a NATURAL {join} (SELECT k FROM b) q;
             CREATE TABLE copy AS SELECT vk.k, vn.n FROM vk FULL JOIN vn ON false;
             UPDATE copy SET k = k, n = n;
             CREATE OR REPLACE VIEW replaced AS SELECT k, q.n::numeric AS n FROM a {join} b USING (k) CROSS JOIN (SELECT n FROM a) q;"
        ))
        .expect(join);
        for (view, ty, column) in [
            ("vk", "character varying", "k"),
            ("vn", "numeric", "n"),
            ("vs", "character varying(3)", s),
            ("vi", "bigint", i),
            ("natural_k", "character varying", "k"),
        ] {
            let row = c
                .query_one(
                    "SELECT format_type(atttypid, atttypmod), split_part(pg_get_viewdef(attrelid), E'\n', 1)
                     FROM pg_attribute WHERE attrelid = ($1::text)::regclass AND attnum = 1",
                    &[&view],
                )
                .expect(view);
            assert_eq!((row.get(0), row.get(1)), (ty, format!(" SELECT {column}").as_str()), "{view} with {join}");
        }
        c.batch_execute("DROP TABLE copy; DROP VIEW vk, vn, vs, vi, natural_k").expect("drop");
    }
}

#[test]
fn a_cast_of_an_array_constructor_gives_its_elements_the_length_or_precision() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (n numeric(10,2), k varchar(3), ns numeric(10,2)[], raws numeric[]);
         CREATE VIEW replaced AS SELECT ARRAY[n]::numeric[] AS x FROM t;
         CREATE OR REPLACE VIEW replaced AS SELECT raws AS x FROM t;",
    )
    .expect("setup");
    for (query, ty, definition) in [
        ("ARRAY[n]", "numeric(10,2)[]", "ARRAY[n]"),
        ("ARRAY[n]::numeric[]", "numeric[]", "ARRAY[(n)::numeric]"),
        ("ARRAY[n]::numeric(10,2)[]", "numeric(10,2)[]", "ARRAY[n]"),
        ("ARRAY[n, 1]::numeric(6,1)[]", "numeric(6,1)[]", "ARRAY[(n)::numeric(6,1), (1)::numeric(6,1)]"),
        ("ARRAY[k]::varchar[]", "character varying[]", "ARRAY[(k)::character varying]"),
        ("ARRAY[ARRAY[n]]", "numeric(10,2)[]", "ARRAY[ARRAY[n]]"),
        ("ARRAY[ARRAY[n]]::numeric[]", "numeric[]", "ARRAY[ARRAY[(n)::numeric]]"),
        ("ARRAY[ARRAY[n]]::numeric(6,1)[]", "numeric(6,1)[]", "ARRAY[ARRAY[(n)::numeric(6,1)]]"),
        ("ARRAY[ns]::numeric[]", "numeric[]", "ARRAY[(ns)::numeric[]]"),
        ("ARRAY[]::numeric(10,2)[]", "numeric(10,2)[]", "(ARRAY[]::numeric[])::numeric(10,2)[]"),
    ] {
        c.batch_execute(&format!("CREATE VIEW v AS SELECT {query} AS x FROM t")).expect(query);
        let row = c
            .query_one(
                "SELECT format_type(atttypid, atttypmod), split_part(pg_get_viewdef(attrelid), E'\n', 1)
                 FROM pg_attribute WHERE attrelid = 'v'::regclass AND attnum = 1",
                &[],
            )
            .expect(query);
        assert_eq!((row.get(0), row.get(1)), (ty, format!(" SELECT {definition} AS x").as_str()), "{query}");
        c.batch_execute("DROP VIEW v").expect("drop");
    }
}

/// `format_type` of the first column of `relation`.
fn first_column_type(c: &mut Client, relation: &str) -> String {
    let sql = "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = ($1::text)::regclass AND attnum = 1";
    c.query_one(sql, &[&relation]).expect(relation).get(0)
}

#[test]
fn a_table_made_from_a_join_of_views_has_a_length_only_if_both_sides_have_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (k varchar(3), n numeric(10,2));
         CREATE TABLE b (k varchar(10), n numeric(12,4));
         INSERT INTO a VALUES ('abc', 1.23);
         INSERT INTO b VALUES ('abcdefgh', 1.2345), ('abc', 1.23);
         CREATE VIEW va AS SELECT * FROM a;
         CREATE VIEW vb AS SELECT * FROM b;",
    )
    .expect("setup");
    for join in ["JOIN", "LEFT JOIN", "RIGHT JOIN", "FULL JOIN"] {
        for (from, ty) in [
            (format!("va {join} vb USING (k)"), "character varying"),
            (format!("vb {join} va USING (k)"), "character varying"),
            (format!("a {join} b USING (k)"), "character varying"),
            (format!("va {join} vb USING (k) {join} (SELECT k FROM a) q USING (k)"), "character varying"),
            (format!("(SELECT k FROM va) q NATURAL {join} (SELECT k FROM vb) r"), "character varying"),
            (format!("va {join} a USING (k)"), "character varying(3)"),
            (format!("a {join} (SELECT k FROM va) q USING (k)"), "character varying(3)"),
        ] {
            c.batch_execute(&format!(
                "CREATE TABLE copy AS SELECT k FROM {from};
                 CREATE MATERIALIZED VIEW m AS SELECT k FROM {from};
                 UPDATE copy SET k = k;"
            ))
            .expect(&from);
            assert_eq!(first_column_type(&mut c, "copy"), ty, "table from {from}");
            assert_eq!(first_column_type(&mut c, "m"), ty, "materialized view from {from}");
            c.batch_execute("DROP TABLE copy; DROP MATERIALIZED VIEW m").expect("drop");
        }
        c.batch_execute(&format!(
            "CREATE TABLE copy AS SELECT n FROM va {join} vb USING (n);
             UPDATE copy SET n = n;
             CREATE TABLE from_with AS WITH q AS (SELECT k FROM va) SELECT k FROM a {join} q USING (k);"
        ))
        .expect(join);
        assert_eq!(first_column_type(&mut c, "copy"), "numeric", "{join}");
        assert_eq!(first_column_type(&mut c, "from_with"), "character varying(3)", "{join}");
        c.batch_execute("DROP TABLE copy, from_with").expect("drop");
    }
}

#[test]
fn a_table_made_from_a_cast_that_drops_the_length_or_precision_has_none() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (k varchar(3), n numeric(10,2));
         INSERT INTO a VALUES ('abc', 1.23);
         CREATE VIEW va AS SELECT * FROM a;",
    )
    .expect("setup");
    for (query, ty) in [
        ("SELECT k::varchar FROM va", "character varying"),
        ("SELECT k::varchar::varchar FROM va", "character varying"),
        ("SELECT k::varchar COLLATE \"C\" FROM va", "character varying"),
        ("SELECT CAST(k AS varchar) FROM a", "character varying"),
        ("SELECT k FROM (SELECT k::varchar FROM va) q", "character varying"),
        ("SELECT k::varchar FROM va GROUP BY k::varchar", "character varying"),
        ("SELECT n::numeric FROM va", "numeric"),
        ("SELECT k FROM va", "character varying(3)"),
        ("SELECT k COLLATE \"C\" FROM va", "character varying(3)"),
    ] {
        c.batch_execute(&format!("CREATE TABLE copy AS {query}; CREATE MATERIALIZED VIEW m AS {query}")).expect(query);
        assert_eq!(first_column_type(&mut c, "copy"), ty, "table from {query}");
        assert_eq!(first_column_type(&mut c, "m"), ty, "materialized view from {query}");
        c.batch_execute("DROP TABLE copy; DROP MATERIALIZED VIEW m").expect("drop");
    }
    c.batch_execute("CREATE TABLE copy AS SELECT k::varchar FROM va; INSERT INTO copy VALUES ('abcdefgh')").expect("longer value");
}

#[test]
fn a_cast_of_an_interval_constant_to_interval_drops_its_precision() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (p interval, ps interval[])").expect("setup");
    for (query, ty, definition, column) in [
        ("'1 day'::interval(0)::interval", "interval", "'1 day'::interval", "p"),
        ("(interval(0) '1 day')::interval", "interval", "'1 day'::interval", "p"),
        ("ARRAY['1 day'::interval(0)]::interval[]", "interval[]", "ARRAY['1 day'::interval]", "ps"),
        ("'1 day'::interval(0)", "interval(0)", "'1 day'::interval(0)", "p::interval(0)"),
    ] {
        c.batch_execute(&format!("CREATE VIEW v AS SELECT {query} AS x")).expect(query);
        assert_eq!(first_column_type(&mut c, "v"), ty, "{query}");
        let sql = "SELECT split_part(pg_get_viewdef('v'::regclass), E'\n', 1)";
        let printed: String = c.query_one(sql, &[]).expect(query).get(0);
        assert_eq!(printed.trim_end_matches(';'), format!(" SELECT {definition} AS x"), "{query}");
        c.batch_execute(&format!("CREATE OR REPLACE VIEW v AS SELECT {column} AS x FROM t; DROP VIEW v")).expect(query);
    }
}

#[test]
fn using_a_query_with_the_key_s_length_keeps_the_primary_key() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (k varchar(10) PRIMARY KEY, name text);
         CREATE TABLE b (k varchar(10), s varchar(3), c text);
         CREATE TABLE d (k varchar(10));
         INSERT INTO a VALUES ('abcdefgh', 'x'), ('q', 'y');
         INSERT INTO b VALUES ('abcdefgh', 'abc', 'abcdefgh');
         INSERT INTO d VALUES ('q'), ('abcdefgh');",
    )
    .expect("setup");
    let recursive = "WITH RECURSIVE r AS (SELECT k FROM b UNION SELECT d.k FROM d JOIN r ON r.k = d.k)";
    for (with, q, full) in [
        ("", "(SELECT k FROM b UNION SELECT k FROM d)", true),
        ("", "(SELECT k FROM b UNION ALL (SELECT k FROM d EXCEPT SELECT k FROM d))", true),
        ("", "(SELECT c::varchar(10) AS k FROM b)", true),
        ("", "(VALUES ('abcdefgh'::varchar(10)), ('q'::varchar(10)))", true),
        (recursive, "(SELECT k FROM r)", true),
        ("WITH RECURSIVE r AS (SELECT k FROM b UNION ALL SELECT r.k FROM r WHERE false)", "(SELECT k FROM r)", true),
        ("", "(SELECT varchar(10) 'q')", true),
        // The binder doesn't work these out.
        ("", "(SELECT COALESCE(k, k) AS k FROM b)", false),
        ("", "(SELECT (SELECT max(k)::varchar(10) FROM b) AS k)", false),
        ("", "(SELECT (ARRAY[k])[1] AS k FROM b)", false),
    ] {
        for join in ["JOIN", "LEFT JOIN"] {
            let grouped = c.query(&format!("{with} SELECT k, a.name FROM a {join} {q} q(k) USING (k) GROUP BY k"), &[]);
            assert!(!grouped.expect(q).is_empty(), "{join} {q}");
            c.batch_execute(&format!("CREATE TABLE copy AS {with} SELECT k FROM a {join} {q} q(k) USING (k)")).expect(q);
            assert_eq!(first_column_type(&mut c, "copy"), "character varying(10)", "{join} {q}");
            c.batch_execute("DROP TABLE copy").expect("drop");
        }
        if full {
            c.batch_execute(&format!("CREATE TABLE copy AS {with} SELECT k FROM a FULL JOIN {q} q(k) USING (k)")).expect(q);
            assert_eq!(first_column_type(&mut c, "copy"), "character varying(10)", "FULL JOIN {q}");
            c.batch_execute("DROP TABLE copy").expect("drop");
        }
    }
    // Lengths that differ make a column that isn't the key.
    for q in [
        "(SELECT s FROM b)",
        "(SELECT k FROM b UNION SELECT s FROM b)",
        "(SELECT k::varchar FROM b)",
        "(VALUES ('q'::varchar(10)), ('q'::varchar(3)))",
    ] {
        expect_code(c.query(&format!("SELECT k, a.name FROM a JOIN {q} q(k) USING (k) GROUP BY k"), &[]), "42803");
        c.batch_execute(&format!("CREATE TABLE copy AS SELECT k FROM a FULL JOIN {q} q(k) USING (k); UPDATE copy SET k = k")).expect(q);
        assert_eq!(first_column_type(&mut c, "copy"), "character varying", "{q}");
        c.batch_execute("DROP TABLE copy").expect("drop");
    }
}

/// `CREATE TABLE AS` stores the lengths PostgreSQL's planner finds. Where pgmem can't tell one, it doesn't take
/// the column's missing length for a different one (#628).
#[test]
fn a_using_column_that_create_table_as_stored_without_its_length_is_still_the_key() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (k varchar(10), other varchar(5));
         CREATE TABLE e (k varchar(10) PRIMARY KEY, name text);
         INSERT INTO q VALUES ('a', 'b');
         INSERT INTO e VALUES ('a', 'x');
         CREATE FUNCTION same(x varchar) RETURNS varchar LANGUAGE sql IMMUTABLE AS 'SELECT x';
         CREATE FUNCTION yes() RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT true';
         CREATE FUNCTION second(x varchar, y varchar) RETURNS varchar LANGUAGE sql AS 'SELECT $2';
         CREATE FUNCTION returned(x varchar) RETURNS varchar LANGUAGE sql IMMUTABLE RETURN x;
         CREATE FUNCTION body(x varchar) RETURNS varchar LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN x; END';
         CREATE VIEW v AS SELECT COALESCE(k, NULL) AS k FROM q;
         CREATE TABLE stored AS SELECT same(k) AS k FROM q;
         CREATE VIEW over_stored AS SELECT k FROM stored;
         CREATE TABLE shorter AS SELECT same(other) AS k FROM q;",
    )
    .expect("setup");
    let grouped = "SELECT k, e.name FROM e JOIN t USING (k) GROUP BY k";
    for (create, is_key) in [
        ("CREATE TABLE t AS SELECT same(k) AS k FROM q", true),
        ("CREATE TABLE t AS SELECT same(k)::varchar AS k FROM q", true),
        ("CREATE TABLE t AS SELECT s.k FROM (SELECT COALESCE(k, NULL) AS k FROM q) s", true),
        ("CREATE TABLE t AS WITH s AS (SELECT COALESCE(k, NULL) AS k FROM q) SELECT k FROM s", true),
        ("CREATE TABLE t AS SELECT CASE WHEN true THEN k ELSE other END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN true THEN k END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN k = '' OR 1 = 1 THEN k ELSE other END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN NULL THEN other ELSE k END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN k = '' THEN k WHEN true THEN k ELSE other END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN yes() THEN k ELSE other END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT CASE WHEN NOT yes() THEN other ELSE k END AS k FROM q", true),
        ("CREATE TABLE t AS SELECT s.k FROM (SELECT COALESCE(k, 'x'::varchar(10), other) AS k FROM q) s", true),
        ("CREATE TABLE t AS SELECT COALESCE(k, NULL) AS k FROM q UNION SELECT k FROM q", true),
        ("CREATE TABLE t AS SELECT (SELECT COALESCE(k, NULL) FROM q) AS k", true),
        ("CREATE TABLE t AS SELECT k FROM v", true),
        // What is made from such a column has its length, whether or not the planner looks.
        ("CREATE TABLE t AS SELECT k FROM stored", true),
        ("CREATE TABLE t AS SELECT k FROM stored WITH NO DATA; INSERT INTO t VALUES ('a')", true),
        ("CREATE TABLE t AS SELECT COALESCE(k, k) AS k FROM stored UNION ALL SELECT k FROM q", true),
        ("CREATE TABLE t AS SELECT k FROM over_stored", true),
        ("CREATE MATERIALIZED VIEW t AS SELECT k FROM stored", true),
        ("CREATE TABLE t (LIKE stored); INSERT INTO t VALUES ('a')", true),
        ("CREATE TABLE t AS SELECT same(k) AS k FROM q; ALTER TABLE t ALTER COLUMN k TYPE varchar(10)", true),
        ("CREATE TABLE t AS SELECT second(other, k) AS k FROM q", true),
        ("CREATE TABLE t AS SELECT returned(k) AS k FROM q", true),
        ("CREATE TABLE t AS SELECT public.same(same(k)) AS k FROM q", true),
        // A call that the planner finds to be NULL is left out.
        ("CREATE TABLE t AS SELECT COALESCE(same(NULL::varchar(5)), k) AS k FROM q", true),
        ("CREATE TABLE t AS SELECT COALESCE(k, same(NULL::varchar(5))) AS k FROM q", true),
        ("CREATE TABLE t AS SELECT COALESCE(NULLIF(same('a'), 'a')::varchar(5), k) AS k FROM q", true),
        // PostgreSQL finds another length (#655).
        ("CREATE TABLE t AS SELECT CASE WHEN true THEN other ELSE k END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN false THEN k ELSE other END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT same(other) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT public.same(same(other)) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT second(k, other) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT returned(other) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN true THEN same(other) ELSE k END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT s.k FROM (SELECT COALESCE(other, NULL) AS k FROM q) s", false),
        ("CREATE TABLE t AS SELECT k FROM shorter", false),
        ("CREATE TABLE t (LIKE shorter)", false),
        // PostgreSQL finds no length either.
        ("CREATE TABLE t AS SELECT COALESCE(same(other), k) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT COALESCE(k, '') AS k FROM q", false),
        ("CREATE TABLE t AS SELECT COALESCE(k, NULL, '') AS k FROM q", false),
        ("CREATE TABLE t AS SELECT COALESCE(k, other) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT COALESCE(same(k), '') AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN k = 'a' THEN k ELSE '' END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN k = 'a' THEN k END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN same(k) = 'a' THEN k ELSE other END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT CASE WHEN k = 'a' THEN other WHEN true THEN k END AS k FROM q", false),
        ("CREATE TABLE t AS SELECT same(k) AS k FROM q; ALTER TABLE t ALTER COLUMN k TYPE varchar", false),
        ("CREATE TABLE t AS SELECT same(k) AS k FROM q WITH NO DATA", false),
        ("CREATE TABLE t AS SELECT k::varchar AS k FROM q", false),
        ("CREATE TABLE t AS SELECT k::varchar AS k FROM stored", false),
        ("CREATE TABLE t AS SELECT s.k FROM (SELECT k::varchar AS k FROM q) s", false),
        ("CREATE TABLE t AS SELECT COALESCE(k, NULL) AS k FROM q UNION ALL SELECT k FROM q", false),
        ("CREATE TABLE t AS SELECT COALESCE(k, NULL) AS k FROM q UNION SELECT k::varchar FROM q", false),
        ("CREATE TABLE t AS SELECT k FROM q UNION SELECT other FROM q", false),
        ("CREATE TABLE t AS SELECT body(k) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT max(k) AS k FROM q", false),
        ("CREATE TABLE t AS SELECT (ARRAY[same(k)])[1] AS k FROM q", false),
        ("CREATE TABLE t AS SELECT f.k FROM q, LATERAL same(q.k) f(k)", false),
    ] {
        c.batch_execute("BEGIN").expect("begin");
        c.batch_execute(create).expect(create);
        if is_key {
            for from in ["e JOIN t", "e LEFT JOIN t", "t RIGHT JOIN e", "e JOIN (SELECT k FROM t) t"] {
                let sql = format!("SELECT k, e.name FROM {from} USING (k) GROUP BY k");
                let rows = c.query(&sql, &[]).unwrap_or_else(|e| panic!("{create}; {sql}: {e:?}"));
                let rows: Vec<(&str, &str)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
                assert_eq!(rows, [("a", "x")], "{create}; {sql}");
            }
        } else {
            expect_code(c.query(grouped, &[]), "42803");
        }
        c.batch_execute("ROLLBACK").expect("rollback");
    }
    // The other length can be that of the key.
    c.batch_execute("CREATE TABLE five (k varchar(5) PRIMARY KEY, name text); INSERT INTO five VALUES ('b', 'y')").expect("five");
    let row = c.query_one("SELECT k, five.name FROM five JOIN shorter USING (k) GROUP BY k", &[]).expect("the same length");
    assert_eq!((row.get(0), row.get(1)), ("b", "y"));
    // A join in a query, and one in a trigger function with a transition table of such a column.
    expect_code(c.query("SELECT k, e.name FROM e JOIN (SELECT COALESCE(k, NULL) AS k FROM q) t USING (k) GROUP BY k", &[]), "42803");
    c.batch_execute(
        "CREATE FUNCTION joins() RETURNS trigger LANGUAGE plpgsql AS
             'BEGIN PERFORM k, e.name FROM e JOIN added USING (k) GROUP BY k; RETURN NULL; END';
         CREATE TRIGGER tr AFTER INSERT ON stored REFERENCING NEW TABLE AS added EXECUTE FUNCTION joins();
         INSERT INTO stored VALUES ('a');",
    )
    .expect("trigger");
}

/// PostgreSQL's planner loses the length again where it doesn't pull a subquery up, or computes the call. The
/// column that `CREATE TABLE AS` then stores without one is itself the merged column (#655).
#[test]
fn a_using_column_stored_from_a_subquery_that_is_not_pulled_up_is_still_the_key() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (k varchar(10), other varchar(5));
         CREATE TABLE e (k varchar(10) PRIMARY KEY, name text);
         INSERT INTO q VALUES ('b', 'b');
         INSERT INTO e VALUES ('b', 'x');
         CREATE FUNCTION same(x varchar) RETURNS varchar LANGUAGE sql IMMUTABLE AS 'SELECT x';
         CREATE FUNCTION changing(x varchar) RETURNS varchar LANGUAGE sql VOLATILE AS 'SELECT x';
         CREATE VIEW grouped AS SELECT same(other) AS k FROM q GROUP BY 1;
         CREATE VIEW barrier WITH (security_barrier) AS SELECT same(other) AS k FROM q;
         CREATE VIEW plain AS SELECT same(other) AS k FROM q;",
    )
    .expect("setup");
    let keyed = "ALTER TABLE t ADD PRIMARY KEY (k); ALTER TABLE t ADD n int";
    let grouped = "SELECT k, t.n FROM t JOIN e USING (k) GROUP BY k";
    for (query, is_key) in [
        ("SELECT s.k FROM (SELECT same(other) AS k, count(*) FROM q GROUP BY 1) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT DISTINCT same(other) AS k FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q ORDER BY 1) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q LIMIT 1) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q OFFSET 0) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q FOR UPDATE) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k, row_number() OVER () FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k, generate_series(1, 1) FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k, random() FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT same(other) AS k, (SELECT random()) FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (SELECT changing(other) AS k FROM q) s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM (WITH z AS (SELECT 1) SELECT same(other) AS k FROM q, z) s JOIN q ON s.k = q.other", true),
        ("SELECT z.k FROM (SELECT s.k FROM (SELECT same(other) AS k FROM q GROUP BY 1) s JOIN q ON s.k = q.other) z", true),
        ("WITH s AS MATERIALIZED (SELECT same(other) AS k FROM q) SELECT k FROM s", true),
        ("WITH s AS (SELECT same(other) AS k FROM q) SELECT a.k FROM s a JOIN s b USING (k)", true),
        ("SELECT s.k FROM grouped s JOIN q ON s.k = q.other", true),
        ("SELECT s.k FROM barrier s JOIN q ON s.k = q.other", true),
        // The planner computes the call: the constant has no length.
        ("SELECT same('b'::varchar(5)) AS k FROM q", true),
        ("SELECT same(same('b'::varchar(5))) AS k FROM q", true),
        // It pulls these up.
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q) s JOIN q ON s.k = q.other", false),
        ("SELECT s.k FROM (SELECT same(other) AS k FROM q WHERE random() < 2) s JOIN q ON s.k = q.other", false),
        ("SELECT s.k FROM q LEFT JOIN (SELECT same(other) AS k FROM q) s ON s.k = q.other", false),
        ("SELECT s.k FROM plain s JOIN q ON s.k = q.other", false),
        ("SELECT same(other) AS k FROM q GROUP BY 1", false),
    ] {
        c.batch_execute("BEGIN").expect("begin");
        c.batch_execute(&format!("CREATE TABLE t AS {query}; {keyed}")).expect(query);
        if is_key {
            let row = c.query_one(grouped, &[]).unwrap_or_else(|e| panic!("{query}: {e:?}"));
            assert_eq!((row.get(0), row.get(1)), ("b", None::<i32>), "{query}");
        } else {
            expect_code(c.query(grouped, &[]), "42803");
        }
        c.batch_execute("ROLLBACK").expect("rollback");
    }
}

#[test]
fn a_using_column_whose_length_or_type_differs_leaves_the_others_alone() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (extra int, id int PRIMARY KEY, code varchar(3), name text);
         CREATE TABLE b (id int PRIMARY KEY, code varchar(10), more int);
         CREATE TABLE d (id int, code text);
         INSERT INTO a VALUES (7, 1, 'abc', 'x'), (8, 2, 'q', 'y');
         INSERT INTO b VALUES (1, 'abc', 5), (2, 'abcdefgh', 6);
         INSERT INTO d VALUES (1, 'abc');",
    )
    .expect("setup");
    for query in [
        "SELECT id, a.name FROM a JOIN b USING (id, code) GROUP BY id",
        "SELECT id, a.name FROM a JOIN b USING (code, id) GROUP BY id",
        "SELECT id, a.name FROM a NATURAL JOIN b GROUP BY id",
        "SELECT id, a.name FROM b RIGHT JOIN a USING (id, code) WHERE id = 1 GROUP BY id",
        "SELECT id, a.name FROM a LEFT JOIN b USING (id, code) WHERE id = 1 GROUP BY id",
        "SELECT id, a.name FROM a JOIN d USING (id, code) GROUP BY id",
        "SELECT id, max(a.name) FROM a JOIN b USING (id, code) GROUP BY a.id",
        "SELECT a.id, max(a.name) FROM a JOIN b USING (id, code) GROUP BY id",
        "SELECT DISTINCT id, a.name FROM a JOIN b USING (id, code) ORDER BY a.id",
    ] {
        let rows = c.query(query, &[]).expect(query);
        let rows: Vec<(i32, &str)> = rows.iter().map(|r| (r.get(0), r.get(1))).collect();
        assert_eq!(rows, [(1, "x")], "{query}");
    }
    // The column whose length differs is neither side's own.
    expect_code(c.query("SELECT code, a.id FROM a JOIN b USING (id, code) GROUP BY code, a.code", &[]), "42803");
    expect_code(c.query("SELECT a.code FROM a JOIN b USING (id, code) GROUP BY code", &[]), "42803");
    // `*` has the USING columns first, in the order written.
    for (using, columns) in [("id, code", ["id", "code", "extra", "name", "more"]), ("code, id", ["code", "id", "extra", "name", "more"])] {
        let query = format!("SELECT * FROM a JOIN b USING ({using})");
        let row = c.query_one(&query, &[]).expect(&query);
        assert_eq!(row.columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), columns, "{query}");
        assert_eq!((row.get("id"), row.get("code"), row.get("extra"), row.get("more")), (1, "abc", 7, 5), "{query}");
        for column in row.columns() {
            assert_eq!(column.table_oid().is_none(), column.name() == "code", "{query}: {}", column.name());
        }
    }
    // Unlike a FULL JOIN's.
    expect_code(c.query("SELECT id, a.name FROM a FULL JOIN b USING (id, code) GROUP BY id", &[]), "42803");
}

#[test]
fn a_cast_made_with_create_cast_applies_the_length_or_precision() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('abcdefgh');
         CREATE TYPE tone AS ENUM ('abcdefgh');
         CREATE TYPE pair AS (n numeric);
         CREATE FUNCTION tone_name(tone) RETURNS varchar LANGUAGE sql AS 'SELECT $1::text::varchar';
         CREATE FUNCTION pair_numeric(pair) RETURNS numeric LANGUAGE sql AS 'SELECT $1.n';
         CREATE CAST (mood AS varchar) WITH INOUT AS ASSIGNMENT;
         CREATE CAST (tone AS varchar) WITH FUNCTION tone_name(tone) AS ASSIGNMENT;
         CREATE CAST (pair AS numeric) WITH FUNCTION pair_numeric(pair) AS ASSIGNMENT;
         CREATE DOMAIN short AS varchar(3);
         CREATE TABLE x (m mood, t tone, p pair);
         INSERT INTO x VALUES ('abcdefgh', 'abcdefgh', ROW(1.2345));
         CREATE TABLE narrow (s varchar(3));",
    )
    .expect("setup");
    for (cast, ty, value) in [
        ("m::varchar(3)", "character varying(3)", "abc"),
        ("t::varchar(3)", "character varying(3)", "abc"),
        ("p::numeric(6,1)", "numeric(6,1)", "1.2"),
        ("m::short", "short", "abc"),
        ("m::varchar", "character varying", "abcdefgh"),
        ("t::varchar", "character varying", "abcdefgh"),
        ("p::numeric", "numeric", "1.2345"),
    ] {
        c.batch_execute(&format!("CREATE TABLE copy AS SELECT {cast} AS s FROM x; UPDATE copy SET s = s")).expect(cast);
        assert_eq!(first_column_type(&mut c, "copy"), ty, "{cast}");
        let stored: String = c.query_one("SELECT s::text FROM copy", &[]).expect(cast).get(0);
        assert_eq!(stored, value, "{cast}");
        c.batch_execute("DROP TABLE copy").expect("drop");
    }
    // An assignment doesn't cut the value.
    expect_code(c.batch_execute("INSERT INTO narrow SELECT m FROM x"), "22001");
    expect_code(c.batch_execute("INSERT INTO narrow SELECT t FROM x"), "22001");
}

#[test]
fn a_merged_using_column_is_grouped_with_the_columns_it_is_made_of() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int PRIMARY KEY, k varchar(3), n int);
         CREATE TABLE b (id int, k varchar(10), n bigint);
         CREATE TABLE plain (id int PRIMARY KEY, k varchar);
         CREATE TABLE one (o int);
         INSERT INTO a VALUES (1, 'abc', 5);
         INSERT INTO b VALUES (1, 'abc', 5);
         INSERT INTO plain VALUES (1, 'abc');
         INSERT INTO one VALUES (1);",
    )
    .expect("setup");
    for query in [
        // The primary key determines the column.
        "SELECT k FROM a JOIN b USING (id, k) GROUP BY id",
        "SELECT k FROM a JOIN b USING (id, k) GROUP BY id HAVING k > 'a' ORDER BY k",
        "SELECT (SELECT k) FROM a JOIN b USING (id, k) GROUP BY id",
        "SELECT k FROM a LEFT JOIN b USING (k) GROUP BY a.k",
        "SELECT k FROM a RIGHT JOIN b USING (k) GROUP BY b.k",
        "SELECT k FROM a FULL JOIN b USING (k) GROUP BY a.k, b.k",
        // Right of another join, the columns are further along the row.
        "SELECT k FROM one CROSS JOIN (a JOIN b USING (k)) GROUP BY a.k",
        "SELECT k FROM one, a JOIN b USING (k) GROUP BY a.k",
        "SELECT (SELECT max(k) || '' FROM one) FROM one x, a JOIN b USING (k) GROUP BY a.k",
        // The side without a length is the column.
        "SELECT plain.k FROM b JOIN plain USING (k) GROUP BY k",
        "SELECT DISTINCT k FROM b JOIN plain USING (k) ORDER BY plain.k",
        "SELECT k FROM b JOIN plain USING (k) GROUP BY plain.id",
    ] {
        let rows = c.query(query, &[]).expect(query);
        assert_eq!(rows.iter().map(|r| r.get(0)).collect::<Vec<&str>>(), ["abc"], "{query}");
    }
    let n: i64 = c.query_one("SELECT n FROM a JOIN b USING (n) GROUP BY b.n", &[]).expect("bigint side").get(0);
    assert_eq!(n, 5);
    for (query, column) in [
        ("SELECT k FROM a FULL JOIN b USING (k) GROUP BY a.k", "b.k"),
        ("SELECT a.k FROM a JOIN b USING (k) GROUP BY k", "a.k"),
        ("SELECT k FROM one CROSS JOIN (a JOIN b USING (k)) GROUP BY b.k", "a.k"),
        ("SELECT n FROM a JOIN b USING (n) GROUP BY a.n", "b.n"),
    ] {
        let error = c.query(query, &[]).expect_err(query);
        let message = error.as_db_error().expect(query).message().to_owned();
        assert_eq!(message, format!("column \"{column}\" must appear in the GROUP BY clause or be used in an aggregate function"));
    }
}

#[test]
fn a_join_s_alias_keeps_what_its_using_columns_are_made_of() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (id int PRIMARY KEY, k varchar(3), n numeric(5,2), name text);
         CREATE TABLE b (id int, k varchar(10), n numeric(8,2), more int);
         CREATE TABLE plain (id int PRIMARY KEY, k varchar);
         CREATE TABLE target (id int, k text);
         INSERT INTO a VALUES (1, 'abc', 1.25, 'x');
         INSERT INTO b VALUES (1, 'abc', 1.25, 5);
         INSERT INTO plain VALUES (1, 'abc');
         INSERT INTO target VALUES (1, 'old');",
    )
    .expect("setup");
    for query in [
        "SELECT z.k FROM (a JOIN b USING (id, k)) AS z GROUP BY z.id",
        "SELECT k, count(*) FROM (a LEFT JOIN b USING (id, k)) AS z GROUP BY id",
        "SELECT k FROM (SELECT z.* FROM (a NATURAL JOIN (SELECT id, k FROM b) s) AS z GROUP BY z.id) q",
        "SELECT z.k FROM (b RIGHT JOIN a USING (id, k)) AS z GROUP BY z.id HAVING z.k > 'a' ORDER BY z.k",
        "SELECT z.key FROM (a JOIN b USING (id, k)) AS z(i, key) GROUP BY z.i",
        "SELECT (SELECT z.k) FROM (a JOIN b USING (id, k)) AS z GROUP BY z.id",
        // The alias is joined again, on either side, or has an alias around it.
        "SELECT z.k FROM plain CROSS JOIN (a JOIN b USING (id, k)) AS z GROUP BY z.id",
        "SELECT z.k FROM (a JOIN b USING (id, k)) AS z JOIN plain USING (id) GROUP BY z.id",
        "SELECT y.k FROM ((a JOIN b USING (id, k)) AS z JOIN (SELECT id FROM plain) p USING (id)) AS y GROUP BY y.id",
    ] {
        let rows = c.query(query, &[]).expect(query);
        assert_eq!(rows.iter().map(|r| r.get(0)).collect::<Vec<&str>>(), ["abc"], "{query}");
    }
    // No name or `*` finds the columns the alias doesn't show.
    let row = c.query_one("SELECT * FROM (a JOIN b USING (id, k)) AS z(id, key)", &[]).expect("star");
    assert_eq!(row.columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), ["id", "key", "n", "name", "n", "more"]);
    expect_code(c.query("SELECT k FROM (a JOIN b USING (id, k)) AS z(id, key)", &[]), "42703");
    expect_code(c.query("SELECT a.k FROM (a JOIN b USING (id, k)) AS z", &[]), "42P01");
    // `id` is no table's own column here, and `more` determines nothing.
    expect_code(c.query("SELECT z.k FROM (a FULL JOIN b USING (id, k)) AS z GROUP BY z.id", &[]), "42803");
    expect_code(c.query("SELECT z.k FROM (a JOIN b USING (id, k)) AS z GROUP BY z.more", &[]), "42803");
    // An UPDATE's row has the target's columns before the join's.
    let update = "UPDATE target SET k = z.k::varchar FROM (a JOIN b USING (id, k)) AS z WHERE z.id = target.id RETURNING target.k";
    assert_eq!(c.query_one(update, &[]).expect(update).get::<_, &str>(0), "abc");
    let update = "UPDATE target SET k = a.k::varchar || a.name FROM a JOIN b USING (id, k) WHERE a.id = target.id RETURNING target.k";
    assert_eq!(c.query_one(update, &[]).expect(update).get::<_, &str>(0), "abcx");
}

#[test]
fn a_cast_that_takes_the_length_away_is_the_merged_using_column() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE a (k varchar(3), n numeric(5,2), i int);
         CREATE TABLE b (k varchar(10), n numeric(8,2), i bigint);
         INSERT INTO a VALUES ('abc', 1.25, 7);
         INSERT INTO b VALUES ('abc', 1.25, 7);",
    )
    .expect("setup");
    for (query, value) in [
        ("SELECT (a.k::varchar)::text, count(*) FROM a JOIN b USING (k) GROUP BY k", "abc"),
        ("SELECT k::text, count(*) FROM a JOIN b USING (k) GROUP BY a.k::varchar", "abc"),
        ("SELECT (a.k::varchar)::text FROM a JOIN b USING (k) GROUP BY a.k", "abc"),
        ("SELECT (b.k::varchar)::text FROM a RIGHT JOIN b USING (k) GROUP BY k", "abc"),
        ("SELECT (a.n::numeric)::text FROM a LEFT JOIN b USING (n) GROUP BY n", "1.25"),
        ("SELECT (a.i::bigint)::text FROM a LEFT JOIN b USING (i) GROUP BY i", "7"),
        ("SELECT max(k) FROM a JOIN b USING (k) GROUP BY k HAVING a.k::varchar = 'abc' ORDER BY a.k::varchar", "abc"),
    ] {
        assert_eq!(c.query_one(query, &[]).expect(query).get::<_, &str>(0), value, "{query}");
    }
    for query in [
        "SELECT a.k FROM a JOIN b USING (k) GROUP BY k",
        "SELECT a.k FROM a JOIN b USING (k) GROUP BY a.k::varchar",
        "SELECT b.k::varchar FROM a JOIN b USING (k) GROUP BY k",
        "SELECT a.k::varchar FROM a FULL JOIN b USING (k) GROUP BY k",
    ] {
        expect_code(c.query(query, &[]), "42803");
    }
}

#[test]
fn a_stored_column_made_by_coalesce_or_case_joins_like_its_source() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (k varchar(10), n numeric(8,2), other varchar(5));
         CREATE TABLE e (k varchar(10) PRIMARY KEY, n numeric(8,2), name text);
         INSERT INTO q VALUES ('abc', 1.25, 'abc');
         INSERT INTO e VALUES ('abc', 1.25, 'x');",
    )
    .expect("setup");
    for (query, ty) in [
        ("SELECT COALESCE(x.k, y.k) AS k FROM q x FULL JOIN q y ON x.k = y.k", "character varying(10)"),
        ("SELECT CASE WHEN n > 0 THEN k ELSE k END AS k FROM q", "character varying(10)"),
        ("SELECT (SELECT k FROM q) AS k", "character varying(10)"),
        ("SELECT (ARRAY[k])[1] AS k FROM q", "character varying(10)"),
        ("SELECT GREATEST(k, k) AS k FROM q", "character varying(10)"),
        ("SELECT s.* FROM (SELECT COALESCE(k, k) AS k FROM q) s", "character varying(10)"),
        ("WITH s AS (SELECT COALESCE(k, k) AS k FROM q) SELECT k FROM s UNION SELECT k FROM q", "character varying(10)"),
        // The lengths differ.
        ("SELECT COALESCE(k, other) AS k FROM q", "character varying"),
        ("SELECT CASE WHEN n > 0 THEN k ELSE other END AS k FROM q", "character varying"),
    ] {
        c.batch_execute(&format!(
            "CREATE TABLE t AS {query};
             CREATE MATERIALIZED VIEW m AS {query};
             UPDATE t SET k = k;"
        ))
        .expect(query);
        for relation in ["t", "m"] {
            assert_eq!(first_column_type(&mut c, relation), ty, "{relation}: {query}");
            if ty != "character varying" {
                let name = format!("SELECT k, e.name FROM e JOIN {relation} USING (k) GROUP BY k");
                assert_eq!(c.query_one(&name, &[]).expect(query).get::<_, &str>(1), "x", "{relation}: {query}");
                let count = format!("SELECT e.k, count(*) FROM e JOIN {relation} USING (k) GROUP BY k");
                assert_eq!(c.query_one(&count, &[]).expect(query).get::<_, i64>(1), 1, "{relation}: {query}");
            }
        }
        c.batch_execute("DROP TABLE t; DROP MATERIALIZED VIEW m").expect("drop");
    }
    c.batch_execute("CREATE TABLE t AS SELECT COALESCE(n, n) AS n FROM q").expect("numeric");
    assert_eq!(first_column_type(&mut c, "t"), "numeric(8,2)");
    c.query_one("SELECT n, count(*) FROM e JOIN t USING (n) GROUP BY e.n", &[]).expect("numeric key");
    // The planner leaves out a constant NULL before the table gets its columns.
    for query in ["COALESCE(k, NULL)", "COALESCE(NULL, NULL::varchar, k)", "CASE WHEN n > 0 THEN COALESCE(k, NULL) ELSE k END"] {
        c.batch_execute(&format!(
            "DROP TABLE t; CREATE TABLE t AS SELECT {query} AS k FROM q; CREATE TABLE empty AS SELECT {query} AS k FROM q WITH NO DATA"
        ))
        .expect(query);
        assert_eq!(first_column_type(&mut c, "t"), "character varying(10)", "{query}");
        assert_eq!(first_column_type(&mut c, "empty"), "character varying", "{query} WITH NO DATA");
        let name: String = c.query_one("SELECT k, e.name FROM e JOIN t USING (k) GROUP BY k", &[]).expect(query).get(1);
        assert_eq!(name, "x", "{query}");
        c.batch_execute("DROP TABLE empty").expect("drop");
    }
}

/// The planner puts the constant that a column of a subquery is in the place of the column before it folds a
/// `CASE` or `COALESCE` (#656).
#[test]
fn a_using_column_from_a_case_on_a_subquery_s_constant_is_still_the_key() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE q (k varchar(10), other varchar(5));
         CREATE TABLE e (k varchar(10) PRIMARY KEY, name text);
         INSERT INTO q VALUES ('a', 'a');
         INSERT INTO e VALUES ('a', 'x');
         CREATE FUNCTION yes() RETURNS bool LANGUAGE sql IMMUTABLE AS 'SELECT true';
         CREATE VIEW constant AS SELECT true AS b, k, other FROM q;
         CREATE VIEW barrier WITH (security_barrier) AS SELECT true AS b, k, other FROM q;",
    )
    .expect("setup");
    for (query, is_key) in [
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s", true),
        ("SELECT CASE WHEN s.b THEN other ELSE k END AS k FROM (SELECT false AS b, k, other FROM q) s", true),
        ("SELECT CASE WHEN s.b THEN other ELSE k END AS k FROM (SELECT NULL::bool AS b, k, other FROM q) s", true),
        ("SELECT CASE WHEN s.b THEN k END AS k FROM (SELECT 1 = 1 OR k = '' AS b, k FROM q) s", true),
        ("SELECT CASE s.n WHEN 1 THEN k ELSE other END AS k FROM (SELECT 1 AS n, k, other FROM q) s", true),
        ("SELECT CASE WHEN s.n + 1 = 2 AND s.b THEN k ELSE other END AS k FROM (SELECT 1 AS n, true AS b, k, other FROM q) s", true),
        (
            "SELECT CASE WHEN r.c THEN k ELSE other END AS k FROM (SELECT NOT s.b AS c, k, other FROM (SELECT false AS b, k, other FROM q) s) r",
            true,
        ),
        (
            "SELECT CASE WHEN r.b THEN k ELSE other END AS k FROM (SELECT * FROM (SELECT true AS b, k, other FROM q WHERE k <> '') s) r",
            true,
        ),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM q, (SELECT true AS b) s", true),
        ("SELECT CASE WHEN s.b THEN q.k ELSE other END AS k FROM (SELECT true AS b, k FROM q) s LEFT JOIN q ON true", true),
        ("SELECT CASE WHEN j.b THEN j.k ELSE j.other END AS k FROM (q CROSS JOIN (SELECT true AS b) s) j", true),
        ("SELECT CASE WHEN b THEN k ELSE other END AS k FROM constant", true),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT yes() AS b, k, other FROM q) s", true),
        ("SELECT COALESCE(s.n, k) AS k FROM (SELECT NULL::varchar AS n, k FROM q) s", true),
        ("SELECT (SELECT CASE WHEN s.b THEN s.k ELSE s.other END) AS k FROM (SELECT true AS b, k, other FROM q) s", true),
        (
            "SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY CASE WHEN s.b THEN k ELSE other END",
            true,
        ),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY 1, s.b", true),
        ("SELECT CASE WHEN true OR s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY s.b, k, other", true),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM q, LATERAL (SELECT true AS b WHERE q.k <> '') s", true),
        // A GROUP BY item is folded by itself, however it is written (#715).
        (
            "SELECT CASE WHEN b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY CASE WHEN s.b THEN s.k ELSE s.other END",
            true,
        ),
        (
            "SELECT CASE WHEN true THEN CASE WHEN b THEN k ELSE other END END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY b, CASE WHEN s.b THEN k ELSE other END",
            true,
        ),
        ("SELECT CASE WHEN 1 = 1 THEN k ELSE other END AS k FROM q GROUP BY 1, 1 = 1", true),
        ("SELECT CASE WHEN 1 = 1 OR 2 = 2 THEN k ELSE other END AS k FROM q GROUP BY 1 = 1, k, other", true),
        ("SELECT CASE 1 WHEN 1 THEN k ELSE other END AS k FROM q GROUP BY 1 = 1, k, other", true),
        ("SELECT (SELECT CASE WHEN 1 = 1 THEN q.k ELSE q.other END) AS k FROM q GROUP BY 1 = 1, k, other", true),
        // A NULL is no item that is a NULL of another type (#757).
        ("SELECT COALESCE(NULL, k) AS k FROM q GROUP BY NULL::int, k", true),
        ("SELECT CASE WHEN NULL THEN other ELSE k END AS k FROM q GROUP BY NULL::int, k, other", true),
        // `COLLATE` over an item that folding leaves out (#757).
        (
            "SELECT CASE WHEN true THEN k ELSE CASE WHEN b THEN k ELSE other END END COLLATE \"C\" AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY k, CASE WHEN s.b THEN s.k ELSE s.other END",
            true,
        ),
        // PostgreSQL finds another length.
        ("SELECT CASE WHEN s.b THEN other ELSE k END AS k FROM (SELECT true AS b, k, other FROM q) s", false),
        // It finds none: no constant, the side of an outer join that may have no row, a subquery it doesn't pull up.
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT k <> '' AS b, k, other FROM q) s", false),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM q LEFT JOIN (SELECT true AS b) s ON true", false),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b) s RIGHT JOIN q ON true", false),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q LIMIT 1) s", false),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT DISTINCT true AS b, k, other FROM q) s", false),
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other, random() FROM q) s", false),
        (
            "SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT bool_and(true) AS b, max(k)::varchar(10) AS k, max(other)::varchar(5) AS other FROM q) s",
            false,
        ),
        (
            "SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q UNION ALL SELECT true, k, other FROM q) s",
            false,
        ),
        ("SELECT CASE WHEN b THEN k ELSE other END AS k FROM barrier", false),
        // PostgreSQL 18 reads a grouped column from its group (16 finds the constant).
        ("SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY s.b, k, other", false),
        (
            "SELECT CASE WHEN NOT s.b THEN other ELSE k END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY NOT s.b, k, other",
            false,
        ),
        ("SELECT COALESCE(s.n, k) AS k FROM (SELECT NULL::varchar AS n, k FROM q) s GROUP BY s.n, k", false),
        (
            "SELECT (SELECT CASE WHEN s.b THEN s.k ELSE s.other END) AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY s.b, k, other",
            false,
        ),
        (
            "SELECT CASE WHEN s.b THEN k ELSE other END AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY GROUPING SETS ((s.b, k, other), (k, other))",
            false,
        ),
        // So it does a condition, or a part of one, that is a GROUP BY item (#715).
        ("SELECT CASE WHEN 1 = 1 THEN k ELSE other END AS k FROM q GROUP BY 1 = 1, k, other", false),
        ("SELECT CASE WHEN NOT 1 = 2 THEN k ELSE other END AS k FROM q GROUP BY 1 = 2, k, other", false),
        ("SELECT CASE WHEN 1 = 1 THEN k ELSE other END AS k, 1 = 1 AS c FROM q GROUP BY 2, k, other", false),
        ("SELECT CASE WHEN 1 = 1 THEN k ELSE other END AS k, 1 = 1 AS c FROM q GROUP BY c, k, other", false),
        ("SELECT COALESCE(NULL::varchar, k) AS k FROM q GROUP BY NULL::varchar, k", false),
        ("SELECT COALESCE(NULL, k) AS k FROM q GROUP BY NULL::varchar, k", false),
        ("SELECT CASE WHEN NULL THEN other ELSE k END AS k FROM q GROUP BY NULL::bool, k, other", false),
        (
            "SELECT CASE WHEN true THEN CASE WHEN b THEN k ELSE other END ELSE k END COLLATE \"C\" AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY k, CASE WHEN s.b THEN s.k ELSE s.other END",
            false,
        ),
        (
            "SELECT CASE WHEN b THEN k ELSE other END COLLATE \"C\" AS k FROM (SELECT true AS b, k, other FROM q) s GROUP BY CASE WHEN s.b THEN s.k ELSE s.other END",
            false,
        ),
    ] {
        c.batch_execute(&format!("CREATE TABLE t AS {query}")).expect(query);
        let grouped = c.query("SELECT k, e.name FROM e JOIN t USING (k) GROUP BY k", &[]);
        if is_key {
            assert_eq!(grouped.expect(query)[0].get::<_, &str>(1), "x", "{query}");
        } else {
            assert!(grouped.is_err(), "{query}");
            expect_code(grouped, "42803");
        }
        c.batch_execute("DROP TABLE t").expect("drop");
    }
}

/// A NULL is a GROUP BY item only if it is converted as the item is, whether the conversions are written or not
/// (#818). PostgreSQL 18 leaves out any other NULL of a `COALESCE`.
#[test]
fn a_null_is_a_group_by_item_only_with_the_same_conversions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE q (n numeric(10,2), k varchar(10), o varchar(5))").expect("setup");
    for (value, item, ty) in [
        ("COALESCE(NULL::int, n)", "NULL::int::numeric", "numeric"),
        ("COALESCE(NULL::int::numeric, n)", "NULL::int::numeric", "numeric"),
        ("COALESCE(NULL::int::int, n)", "NULL::int::numeric", "numeric"),
        ("COALESCE(NULL::int::bigint, n)", "NULL::int::bigint::numeric", "numeric"),
        ("COALESCE(NULL, n)", "NULL::numeric", "numeric"),
        // The item is what is converted.
        ("COALESCE(NULL::int, n)", "NULL::int", "numeric"),
        ("COALESCE(NULL::int::numeric, n)", "NULL::int", "numeric"),
        ("COALESCE(NULL::int::bigint, n)", "NULL::int", "numeric"),
        ("COALESCE(NULL::numeric(5,1), n)", "NULL::numeric", "numeric"),
        ("CASE WHEN NULL::int::bool THEN o ELSE k END", "NULL::int, k, o", "character varying"),
        // Other conversions.
        ("COALESCE(NULL::int, n)", "NULL::numeric", "numeric(10,2)"),
        ("COALESCE(NULL::int, n)", "NULL::bigint::numeric", "numeric(10,2)"),
        ("COALESCE(NULL::int, n)", "NULL::numeric::int", "numeric(10,2)"),
        ("COALESCE(NULL, n)", "NULL::int::numeric", "numeric(10,2)"),
        ("COALESCE(NULL::numeric, n)", "NULL::int::numeric", "numeric(10,2)"),
        ("COALESCE(NULL::numeric, n)", "NULL::numeric(5,1)", "numeric(10,2)"),
        ("COALESCE(NULL::int::bigint::numeric, n)", "NULL::int::numeric", "numeric(10,2)"),
        ("COALESCE(NULL::varchar, k)", "NULL::text::varchar, k", "character varying(10)"),
        ("CASE WHEN NULL::bool THEN o ELSE k END", "NULL::int::bool, k, o", "character varying(10)"),
    ] {
        let query = format!("SELECT {value} AS c FROM q GROUP BY {item}, n");
        c.batch_execute(&format!("CREATE TABLE made AS {query}")).expect(&query);
        assert_eq!(first_column_type(&mut c, "made"), ty, "{query}");
        c.batch_execute("DROP TABLE made").expect("drop");
    }
}

/// The planner folds a `CASE` whose condition is constant, and `CREATE TABLE AS` with data stores the length or
/// precision of the result it leaves (#650).
#[test]
fn a_table_made_from_a_constant_case_keeps_the_length_or_precision_of_the_result() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE q (k varchar(10), p numeric(8,3), o varchar(5)); INSERT INTO q VALUES ('abcd', 12345.678, 'xy')")
        .expect("setup");
    for (expr, ty) in [
        ("CASE WHEN true THEN p END", "numeric(8,3)"),
        ("CASE WHEN true THEN k ELSE o END", "character varying(10)"),
        ("CASE WHEN false THEN k ELSE o END", "character varying(5)"),
        ("CASE WHEN NULL THEN k ELSE o END", "character varying(5)"),
        ("CASE 1 WHEN 1 THEN k ELSE o END", "character varying(10)"),
        ("CASE WHEN k = '' OR 1 = 1 THEN p END", "numeric(8,3)"),
        ("CASE WHEN k = 'q' THEN k WHEN true THEN k ELSE o END", "character varying(10)"),
        ("COALESCE(CASE WHEN true THEN p END, NULL)", "numeric(8,3)"),
        ("CASE WHEN true THEN NULL ELSE p END", "numeric"),
        ("CASE WHEN k = 'q' THEN p END", "numeric"),
        ("CASE WHEN k = 'q' THEN o WHEN true THEN k END", "character varying"),
    ] {
        c.batch_execute(&format!("CREATE TABLE made AS SELECT {expr} AS c FROM q; UPDATE made SET c = c")).expect(expr);
        assert_eq!(first_column_type(&mut c, "made"), ty, "{expr}");
        c.batch_execute("DROP TABLE made").expect("drop");
    }
    for create in [
        "CREATE TABLE made AS SELECT CASE WHEN true THEN p END AS c FROM q WITH NO DATA",
        "CREATE TABLE made AS SELECT CASE WHEN true THEN p END AS c FROM q UNION ALL SELECT p FROM q",
        "CREATE VIEW made AS SELECT CASE WHEN true THEN p END AS c FROM q",
        "CREATE MATERIALIZED VIEW made AS SELECT CASE WHEN true THEN p END AS c FROM q",
    ] {
        c.batch_execute(&format!("BEGIN; {create}")).expect(create);
        assert_eq!(first_column_type(&mut c, "made"), "numeric", "{create}");
        c.batch_execute("ROLLBACK").expect("rollback");
    }
}

/// #683: a missing `ELSE` is an untyped `NULL`, and a comparison with a bare `NULL` is a null test.
#[test]
fn definitions_print_a_missing_else_and_a_distinct_null_without_the_column_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE TYPE pair AS (a int, b mood);
         CREATE DOMAIN whole AS int;
         CREATE DOMAIN checked AS pair;
         CREATE TABLE u (id int, m mood, p pair, i whole, d checked);",
    )
    .expect("schema");
    for (expr, want) in [
        ("CASE WHEN true THEN i END", "CASE WHEN true THEN (i)::integer ELSE NULL::integer END"),
        ("CASE WHEN true THEN d END", "CASE WHEN true THEN (d)::pair ELSE NULL::pair END"),
        ("CASE WHEN true THEN i ELSE NULL END", "CASE WHEN true THEN (i)::integer ELSE NULL::integer END"),
        ("CASE WHEN true THEN i ELSE i END", "CASE WHEN true THEN i ELSE i END"),
        ("CASE WHEN true THEN NULL END", "CASE WHEN true THEN NULL::text ELSE NULL::text END"),
        ("m IS DISTINCT FROM NULL", "(m IS NOT NULL)"),
        ("m IS NOT DISTINCT FROM NULL", "(m IS NULL)"),
        ("NULL IS DISTINCT FROM m", "(m IS NOT NULL)"),
        ("m IS DISTINCT FROM (NULL)", "(m IS NOT NULL)"),
        ("i IS DISTINCT FROM NULL", "(i IS NOT NULL)"),
        ("NOT m IS DISTINCT FROM NULL", "(NOT (m IS NOT NULL))"),
        ("m IS DISTINCT FROM NULL::mood", "(m IS DISTINCT FROM NULL::mood)"),
        // A null test of a composite value would test its fields.
        ("p IS DISTINCT FROM NULL", "(p IS DISTINCT FROM NULL)"),
        ("NULL IS NOT DISTINCT FROM p", "(p IS NOT DISTINCT FROM NULL)"),
        ("d IS DISTINCT FROM NULL", "(d IS DISTINCT FROM NULL)"),
        ("u IS DISTINCT FROM NULL", "(u.* IS DISTINCT FROM NULL)"),
        ("ROW(id, m) IS DISTINCT FROM NULL", "(ROW(id, m) IS DISTINCT FROM NULL)"),
        ("p IS NOT NULL", "(p IS NOT NULL)"),
        ("(m, id) IS DISTINCT FROM (NULL, 1)", "((m IS DISTINCT FROM NULL::mood) OR (id IS DISTINCT FROM 1))"),
    ] {
        c.batch_execute(&format!("CREATE VIEW v AS SELECT {expr} AS x FROM u")).expect(expr);
        let sql = "SELECT regexp_replace(pg_get_viewdef('v'::regclass), '\\s+', ' ', 'g')";
        let printed: String = c.query_one(sql, &[]).expect("pg_get_viewdef").get(0);
        assert_eq!(printed, format!(" SELECT {want} AS x FROM u;"), "{expr}");
        c.batch_execute("DROP VIEW v").expect("drop");
    }
}

/// Without an `ELSE`, a `CASE` over a domain has the domain's base type, in the view as in its definition.
#[test]
fn a_view_of_a_case_without_else_over_a_domain_is_replaced_by_its_own_definition() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('ok', 'sad');
         CREATE DOMAIN whole AS int CHECK (VALUE > 0);
         CREATE DOMAIN feeling AS mood;
         CREATE DOMAIN short AS varchar(5);
         CREATE TABLE u (i whole, f feeling, s short);
         INSERT INTO u VALUES (1, 'ok', 'abc');",
    )
    .expect("schema");
    for (expr, want) in [
        ("CASE WHEN true THEN i END", "integer"),
        ("CASE i WHEN 1 THEN i WHEN 2 THEN i END", "integer"),
        ("CASE WHEN true THEN f END", "mood"),
        ("CASE WHEN true THEN s END", "character varying"),
        ("CASE WHEN true THEN i ELSE NULL END", "integer"),
        ("CASE WHEN true THEN i ELSE i END", "whole"),
    ] {
        c.batch_execute(&format!("CREATE VIEW v AS SELECT {expr} AS x FROM u")).expect(expr);
        let column = "SELECT format_type(atttypid, atttypmod) FROM pg_attribute WHERE attrelid = 'v'::regclass AND attname = 'x'";
        let ty: String = c.query_one(column, &[]).expect("type of x").get(0);
        assert_eq!(ty, want, "{expr}");
        let printed: String = c.query_one("SELECT pg_get_viewdef('v'::regclass)", &[]).expect("pg_get_viewdef").get(0);
        c.batch_execute(&format!("CREATE OR REPLACE VIEW v AS {printed}")).expect(&printed);
        let ty: String = c.query_one(column, &[]).expect("type of x").get(0);
        assert_eq!(ty, want, "{expr}, printed as {printed}");
        c.batch_execute("DROP VIEW v").expect("drop");
    }
}

/// A FROM clause with a NATURAL JOIN is analyzed twice for its text, the subqueries in it once: the time does not
/// double with each level (#687).
#[test]
fn the_text_of_nested_natural_joins_takes_no_exponential_time() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE j1 (id int, a int); CREATE TABLE j2 (id int, b int); SET statement_timeout = '60s'").expect("setup");
    let mut query = "SELECT 1 AS id, 2 AS a".to_owned();
    for _ in 0..24 {
        query = format!("SELECT k.id, k.a FROM (({query}) s JOIN j2 USING (id)) k NATURAL JOIN j1");
    }
    c.batch_execute(&format!("CREATE VIEW nested AS {query}")).expect("CREATE VIEW");
    let text: String = c.query_one("SELECT pg_get_viewdef('nested'::regclass)", &[]).expect("pg_get_viewdef").get(0);
    assert_eq!(text.matches("(id, a, b)").count(), 24, "{text}");
}

/// The same holds when an unnamed `USING` join merges a column into neither input's and another column of the query
/// has its name: a FULL JOIN, or a LEFT JOIN to a wider type (#727).
#[test]
fn the_text_of_nested_using_joins_takes_no_exponential_time() {
    let (_db, mut c) = setup();
    let tables = "CREATE TABLE j1 (id int, a int); CREATE TABLE j2 (id int, b int); CREATE TABLE j3 (id bigint, c int)";
    c.batch_execute(&format!("{tables}; SET statement_timeout = '60s'")).expect("setup");
    for join in ["FULL JOIN j1", "LEFT JOIN j3"] {
        let mut query = "SELECT 1 AS id, 2 AS a".to_owned();
        for _ in 0..24 {
            query = format!("SELECT s.id, s.a FROM ({query}) s {join} USING (id) CROSS JOIN j2");
        }
        c.batch_execute(&format!("CREATE VIEW nested AS {query}")).expect("CREATE VIEW");
        let text: String = c.query_one("SELECT pg_get_viewdef('nested'::regclass)", &[]).expect("pg_get_viewdef").get(0);
        assert_eq!(text.matches("(id_1, b)").count(), 24, "{text}");
        c.batch_execute("DROP VIEW nested").expect("DROP VIEW");
    }
}

/// `(s).col` and `(s).*` go by the column aliases of the FROM item, also in a stored query whose table then changes (#712).
#[test]
fn fields_of_a_row_go_by_the_column_aliases_of_its_item() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE al (k text, p int, o text); INSERT INTO al VALUES ('was k', 1, 'was o')").expect("setup");
    let row = c.query_one("SELECT (s).o, (s).k, (s).*, (s::al).o FROM al s(o, p, k)", &[]).expect("aliases");
    let names: Vec<&str> = row.columns().iter().map(|c| c.name()).collect();
    assert_eq!(names, ["o", "k", "o", "p", "k", "o"]);
    for (i, value) in [(0, "was k"), (1, "was o"), (2, "was k"), (4, "was o"), (5, "was k")] {
        assert_eq!(row.get::<_, &str>(i), value, "column {i}");
    }
    let e = c.query_one("SELECT (s).k FROM al s(x)", &[]).expect_err("the item calls it x");
    let e = e.as_db_error().expect("a server error");
    assert_eq!((e.code().code(), e.message()), ("42703", "column s.k does not exist"));

    c.batch_execute(
        "CREATE VIEW alv AS SELECT (s).o, (s).k FROM al s(o, p, k);
         ALTER TABLE al RENAME k TO q; ALTER TABLE al RENAME o TO k; ALTER TABLE al ADD COLUMN o text DEFAULT 'new'",
    )
    .expect("a view, and other names for the columns it reads");
    let row = c.query_one("SELECT o, k FROM alv", &[]).expect("the view");
    assert_eq!((row.get::<_, &str>(0), row.get::<_, &str>(1)), ("was k", "was o"));
    let e = c.batch_execute("ALTER TABLE al DROP COLUMN q").expect_err("the view reads it");
    assert_eq!(e.code().map(|c| c.code()), Some("2BP01"));
}

/// A view keeps the conversions its casts had when it was made (#773).
#[test]
fn view_keeps_its_casts() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE mood AS ENUM ('low', 'high');
         CREATE FUNCTION to_mood(text) RETURNS mood LANGUAGE sql IMMUTABLE AS $$ SELECT 'high'::mood $$;
         CREATE VIEW before AS SELECT 'low'::text::mood::text AS m, x::mood::text AS x FROM (VALUES ('low'::text)) q(x);
         CREATE CAST (text AS mood) WITH FUNCTION to_mood(text) AS ASSIGNMENT;
         CREATE VIEW after AS SELECT 'low'::text::mood::text AS m, x::mood::text AS x FROM (VALUES ('low'::text)) q(x);",
    )
    .expect("setup");
    let read = |c: &mut Client, view: &str| -> (String, String) {
        let row = c.query_one(&format!("SELECT m, x FROM {view}"), &[]).expect(view);
        (row.get(0), row.get(1))
    };
    let both = |s: &str| (s.to_owned(), s.to_owned());
    assert_eq!(read(&mut c, "before"), both("low"));
    assert_eq!(read(&mut c, "after"), both("high"));
    c.batch_execute("DROP CAST (text AS mood)").expect("DROP CAST");
    assert_eq!(read(&mut c, "before"), both("low"));
    assert_eq!(read(&mut c, "after"), both("high"));
    // The view calls the function still.
    expect_code(c.batch_execute("DROP FUNCTION to_mood(text)"), "2BP01");
}
