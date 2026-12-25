//! What pgjdbc sends that other clients don't: the catalog queries of `DatabaseMetaData`, calls
//! with `void` parameters for OUT arguments, and cancel requests from a query timeout. The
//! driver itself runs in `clients/jdbc`.

use crate::support::{expect_code, message, setup, texts};
use postgres::types::Type;
use std::time::{Duration, Instant};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<String> {
    let text = |r: Vec<Option<String>>| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect::<Vec<_>>().join("|");
    texts(c, sql).into_iter().map(text).collect()
}

#[test]
fn pg_expandarray() {
    let (_db, mut c) = setup();
    let f = "information_schema._pg_expandarray";
    assert_eq!(rows(&mut c, &format!("SELECT * FROM {f}(ARRAY['a', NULL, 'c'])")), ["a|1", "NULL|2", "c|3"]);
    assert_eq!(rows(&mut c, &format!("SELECT x, n FROM {f}('5 6'::int2vector)")), ["5|1", "6|2"]);
    assert!(rows(&mut c, &format!("SELECT * FROM {f}('{{}}'::int[])")).is_empty());
    assert!(rows(&mut c, &format!("SELECT * FROM {f}(NULL::int[])")).is_empty());
    assert_eq!(rows(&mut c, &format!("SELECT {f}(ARRAY[7, 8])")), ["(7,1)", "(8,2)"]);
    assert_eq!(rows(&mut c, &format!("SELECT ({f}(ARRAY[7, 8])).n")), ["1", "2"]);
    assert_eq!(rows(&mut c, &format!("SELECT (k).x, (k).n FROM (SELECT {f}(ARRAY[7, 8]) AS k) s ORDER BY 2 DESC")), ["8|2", "7|1"]);
    assert_eq!(rows(&mut c, &format!("SELECT pg_typeof({f}(ARRAY[1]))")), ["record"]);
    let e = expect_code(c.simple_query(&format!("SELECT (k).z FROM (SELECT {f}(ARRAY[7]) AS k) s")), "42703");
    assert_eq!(message(&e), "could not identify column \"z\" in record data type");
    // The function is not on the search path.
    expect_code(c.simple_query("SELECT _pg_expandarray(ARRAY[1])"), "42883");
}

#[test]
fn qualified_operator_before_any_and_all() {
    let (_db, mut c) = setup();
    let sql = "SELECT 3 OPERATOR(pg_catalog.=) ANY (ARRAY[1, 3]), 3 OPERATOR(<) ALL (ARRAY[4, 3]),
        'ab' OPERATOR(pg_catalog.~~) SOME (ARRAY['a%']), 1 + 2 OPERATOR(pg_catalog.=) ANY (SELECT 3)";
    assert_eq!(rows(&mut c, sql), ["t|f|t|t"]);
}

/// The FROM list of `getExportedKeys`: the conditions after the array subscripts must narrow the
/// join too, or it holds every pair of columns of the database.
#[test]
fn conditions_after_an_array_subscript_narrow_the_join() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE author (id int PRIMARY KEY, a int, b int, c int);
         CREATE TABLE book (author_id int REFERENCES author, editor_id int REFERENCES author, title text)",
    )
    .expect("setup");
    let start = Instant::now();
    let got = rows(
        &mut c,
        "SELECT pka.attname, fka.attname, pos.n, pkic.relname
         FROM pg_namespace pkn, pg_class pkc, pg_attribute pka, pg_namespace fkn, pg_class fkc, pg_attribute fka,
              pg_constraint con, generate_series(1, 32) pos(n), pg_class pkic
         WHERE pkn.oid = pkc.relnamespace AND pkc.oid = pka.attrelid AND pka.attnum = con.confkey[pos.n]
           AND con.confrelid = pkc.oid AND fkn.oid = fkc.relnamespace AND fkc.oid = fka.attrelid
           AND fka.attnum = con.conkey[pos.n] AND con.conrelid = fkc.oid AND con.contype = 'f'
           AND (pkic.relkind = 'i' OR pkic.relkind = 'I') AND pkic.oid = con.conindid
           AND pkn.nspname OPERATOR(pg_catalog.=) 'public' AND pkc.relname OPERATOR(pg_catalog.=) 'author'
         ORDER BY fkn.nspname, fkc.relname, con.conname, pos.n",
    );
    assert_eq!(got, ["id|author_id|1|author_pkey", "id|editor_id|1|author_pkey"]);
    assert!(start.elapsed() < Duration::from_secs(20), "{:?}", start.elapsed());
}

#[test]
fn type_and_function_visibility() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA app; CREATE TYPE app.mood AS ENUM ('ok'); CREATE TYPE here AS ENUM ('ok'); CREATE TYPE text AS (a int);
         CREATE TABLE app.tab (id int); CREATE FUNCTION app.f() RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION g() RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("setup");
    let types = "SELECT typname, pg_type_is_visible(oid) FROM pg_type
        WHERE typname IN ('mood', '_mood', 'here', 'tab', 'int4') OR typname = 'text' AND typnamespace = 'public'::regnamespace ORDER BY 1";
    assert_eq!(rows(&mut c, types), ["_mood|f", "here|t", "int4|t", "mood|f", "tab|f", "text|f"]);
    let functions = "SELECT proname, pg_function_is_visible(oid) FROM pg_proc WHERE proname IN ('f', 'g') ORDER BY 1";
    assert_eq!(rows(&mut c, functions), ["f|f", "g|t"]);
    assert_eq!(rows(&mut c, "SELECT pg_type_is_visible(99999999), pg_function_is_visible(99999999)"), ["NULL|NULL"]);
    c.batch_execute("SET search_path = app").expect("path");
    assert_eq!(rows(&mut c, types), ["_mood|t", "here|f", "int4|t", "mood|t", "tab|t", "text|f"]);
    assert_eq!(rows(&mut c, functions), ["f|t", "g|f"]);
}

#[test]
fn table_function_columns_are_arguments() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION tf(k int) RETURNS TABLE (x int, y text) LANGUAGE sql AS $$ SELECT k, 'y' $$;
         CREATE FUNCTION so(a int, OUT b int, OUT c text) RETURNS SETOF record LANGUAGE sql AS $$ SELECT 1, 'x' $$;
         CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
    )
    .expect("setup");
    assert_eq!(
        rows(
            &mut c,
            "SELECT proname, typname, proargmodes, proargnames, proallargtypes, pg_get_function_result(p.oid)
             FROM pg_proc p JOIN pg_type t ON t.oid = prorettype WHERE proname IN ('tf', 'so', 'tr') ORDER BY 1"
        ),
        [
            "so|record|{i,o,o}|{a,b,c}|{23,23,25}|SETOF record",
            "tf|record|{i,t,t}|{k,x,y}|{23,23,25}|TABLE(x integer, y text)",
            "tr|trigger|NULL|NULL|NULL|trigger",
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT parameter_name, parameter_mode, ordinal_position FROM information_schema.parameters
             WHERE specific_name LIKE 'tf%' ORDER BY 3"
        ),
        ["k|IN|1", "x|OUT|2", "y|OUT|3"]
    );
}

#[test]
fn out_parameters_are_columns_in_from() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION split(v text, OUT l text, OUT r int) LANGUAGE plpgsql AS $$ BEGIN l := upper(v); r := length(v); END $$;
         CREATE FUNCTION one(a int, OUT b int) LANGUAGE sql AS 'SELECT a'",
    )
    .expect("setup");
    let r = c.query("SELECT * FROM split('abc') AS result", &[]).expect("split");
    assert_eq!(r[0].columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), ["l", "r"]);
    assert_eq!((r[0].get::<_, String>(0), r[0].get::<_, i32>(1)), ("ABC".to_owned(), 3));
    assert_eq!(rows(&mut c, "SELECT p, q, o FROM split('abc') WITH ORDINALITY AS s(p, q, o)"), ["ABC|3|1"]);
    assert_eq!(rows(&mut c, "SELECT x.v, s.* FROM (VALUES ('a'), ('bb')) x(v), split(x.v) s"), ["a|A|1", "bb|BB|2"]);
    assert_eq!(rows(&mut c, "SELECT split('abc')"), ["(ABC,3)"]);
    // One OUT parameter names the column, whatever the alias.
    assert_eq!(rows(&mut c, "SELECT result.b FROM one(1) AS result"), ["1"]);
    // JDBC sends a `void` parameter for each OUT argument.
    let s = c.prepare_typed("SELECT * FROM split($1, $2, $3) AS result", &[Type::TEXT, Type::VOID, Type::VOID]).expect("void");
    assert_eq!(s.columns().len(), 2);
    let s = c.prepare_typed("SELECT one($1, $2)", &[Type::VOID, Type::INT4]).expect("void in the select list");
    assert_eq!(s.columns().len(), 1);
}

/// The alias of a function in FROM is the function's value: `makeWholeRowVar`.
#[test]
fn an_alias_of_a_function_is_its_value() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE ct AS (p int, q text);
         CREATE FUNCTION one(a int, OUT b int) LANGUAGE sql AS 'SELECT a';
         CREATE FUNCTION io(INOUT b int) LANGUAGE sql AS 'SELECT b';
         CREATE FUNCTION d1() RETURNS ct LANGUAGE plpgsql AS $$ BEGIN RETURN ROW(1, 'x')::ct; END $$",
    )
    .expect("setup");
    // A scalar, whatever its column is called.
    assert_eq!(rows(&mut c, "SELECT r + 1, r, r.b, pg_typeof(r) FROM one(1) r"), ["2|1|1|integer"]);
    assert_eq!(rows(&mut c, "SELECT sum(r) FROM one(4) r WHERE r = 4"), ["4"]);
    assert_eq!(rows(&mut c, "SELECT x + r, (SELECT r * 2) FROM (VALUES (1), (2)) v(x), one(x) r"), ["2|2", "4|4"]);
    assert_eq!(rows(&mut c, "SELECT io, r FROM io(3), one(5) r(z)"), ["3|5"]);
    assert_eq!(rows(&mut c, "SELECT g, pg_typeof(g) FROM generate_series(1, 2) g(x)"), ["1|integer", "2|integer"]);
    // A named composite type, also from an array's elements.
    assert_eq!(rows(&mut c, "SELECT (x).p, x, pg_typeof(x), x.q FROM d1() x"), ["1|(1,x)|ct|x"]);
    assert_eq!(rows(&mut c, "SELECT (d1).q FROM d1()"), ["x"]);
    assert_eq!(rows(&mut c, "SELECT (u).q, pg_typeof(u) FROM unnest(ARRAY[ROW(1, 'k')::ct]) u"), ["k|ct"]);
    assert_eq!(rows(&mut c, "SELECT * FROM d1() x JOIN d1() y USING (p) WHERE x = y"), ["1|x|x"]);
    let s = c.prepare("SELECT (x).* FROM d1() x").expect("star");
    assert_eq!(s.columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), ["p", "q"]);
    // The side an outer join has no row for is null, not a row of nulls.
    assert_eq!(rows(&mut c, "SELECT r, x, x IS NULL FROM one(1) r LEFT JOIN d1() x ON false"), ["1|NULL|t"]);
    // With ordinality it is a record.
    assert_eq!(rows(&mut c, "SELECT r, pg_typeof(r) FROM one(1) WITH ORDINALITY r"), ["(1,1)|record"]);
    assert_eq!(rows(&mut c, "SELECT x, pg_typeof(x) FROM d1() WITH ORDINALITY x"), ["(1,x,1)|record"]);
}

#[test]
fn unnamed_out_parameters() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION u1(OUT int) LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION u2(a int, OUT int, OUT text) LANGUAGE sql AS $$ SELECT a, 't'::text $$;
         CREATE FUNCTION u3(a int, OUT int, OUT text) RETURNS SETOF record LANGUAGE sql AS $$ SELECT a, 't'::text $$;
         CREATE FUNCTION u4(a int, OUT x int, OUT text) LANGUAGE sql AS $$ SELECT a, 't'::text $$",
    )
    .expect("setup");
    // One takes the alias or the function's name; several are numbered among themselves.
    assert_eq!(rows(&mut c, "SELECT z.z, z + 1 FROM u1() z"), ["1|2"]);
    for (from, names) in [
        ("u1()", &["u1"][..]),
        ("u1() z", &["z"]),
        ("u2(1)", &["column1", "column2"]),
        ("u3(1)", &["column1", "column2"]),
        ("u4(1)", &["x", "column2"]),
    ] {
        let s = c.prepare(&format!("SELECT * FROM {from}")).expect(from);
        assert_eq!(s.columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), names, "{from}");
    }
}

/// At READ COMMITTED a statement in a block sees what others committed since the last one.
#[test]
fn a_prepared_statement_in_a_block_meets_another_sessions_ddl() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE r1 (id int); INSERT INTO r1 VALUES (1); PREPARE p AS SELECT * FROM r1").expect("setup");
    let mut other = db.connect();
    let star = c.prepare("SELECT * FROM r1").expect("star");
    let changed = |r: Result<u64, postgres::Error>| {
        assert_eq!(message(&expect_code(r, "0A000")), "cached plan must not change result type");
    };

    c.batch_execute("BEGIN; SELECT 1").expect("begin");
    other.batch_execute("ALTER TABLE r1 ADD COLUMN x int").expect("add");
    changed(c.execute(&star, &[]));
    c.batch_execute("ROLLBACK; BEGIN; SELECT 1").expect("begin again");
    other.batch_execute("ALTER TABLE r1 ADD COLUMN y int").expect("add another");
    changed(c.batch_execute("EXECUTE p").map(|()| 0));
    c.batch_execute("ROLLBACK; BEGIN; SELECT 1").expect("and again");
    // Prepared in the block, it has the columns it will return.
    other.batch_execute("ALTER TABLE r1 DROP COLUMN y").expect("drop");
    let now = c.prepare("SELECT * FROM r1").expect("prepare in the block");
    assert_eq!(now.columns().len(), 2);
    assert_eq!(c.query(&now, &[]).expect("run").len(), 1);
    // The query's lock on the table ends with the block.
    c.batch_execute("ROLLBACK; BEGIN; SELECT 1").expect("last block");
    other.batch_execute("ALTER TABLE r1 DROP COLUMN x").expect("drop");
    assert_eq!(c.query(&star, &[]).expect("as before").len(), 1);
    c.batch_execute("ROLLBACK").expect("rollback");
}

#[test]
fn a_prepared_statement_keeps_its_result_columns() {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int, name text); INSERT INTO t VALUES (1, 'a')").expect("setup");
    let mut other = db.connect();
    let star = c.prepare("SELECT * FROM t").expect("star");
    let name = c.prepare("SELECT name FROM t").expect("name");
    let returning = c.prepare("INSERT INTO t (id) VALUES (2) RETURNING *").expect("returning");
    c.batch_execute("PREPARE p AS SELECT * FROM t").expect("PREPARE");
    let changed = |r: Result<u64, postgres::Error>| {
        assert_eq!(message(&expect_code(r, "0A000")), "cached plan must not change result type");
    };

    other.batch_execute("ALTER TABLE t ADD COLUMN n int").expect("add");
    changed(c.execute(&star, &[]));
    changed(c.execute(&returning, &[]));
    changed(c.batch_execute("EXECUTE p").map(|()| 0));
    assert_eq!(c.query(&name, &[]).expect("unaffected").len(), 1);
    // With the columns it was prepared with, it works again.
    other.batch_execute("ALTER TABLE t DROP COLUMN n").expect("drop");
    assert_eq!(c.query(&star, &[]).expect("as before").len(), 1);
    // DDL of the session's own, not committed.
    let mut txn = c.transaction().expect("begin");
    txn.batch_execute("ALTER TABLE t ALTER COLUMN id TYPE bigint").expect("type");
    changed(txn.execute(&star, &[]));
    txn.rollback().expect("rollback");
    assert_eq!(c.query(&star, &[]).expect("rolled back").len(), 1);
    // The search path finds another table.
    c.batch_execute("CREATE SCHEMA s; CREATE TABLE s.t (z int); SET search_path = s").expect("path");
    changed(c.execute(&star, &[]));
    c.batch_execute("RESET search_path").expect("reset");
    other.batch_execute("DROP TABLE t").expect("drop table");
    expect_code(c.execute(&star, &[]), "42P01");
}

/// `pg_get_viewdef` prints every column of a function in `FROM`, so that its text makes the same view.
#[test]
fn a_view_over_a_function_prints_its_columns() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE pair AS (p int, q text);
         CREATE FUNCTION one(a int, OUT b int) LANGUAGE sql AS 'SELECT a';
         CREATE FUNCTION two(a int, OUT b int, OUT c text) LANGUAGE sql AS $$ SELECT a, 'x'::text $$;
         CREATE FUNCTION unnamed(OUT int, OUT text) LANGUAGE sql AS $$ SELECT 1, 'z'::text $$;
         CREATE FUNCTION typed() RETURNS pair LANGUAGE plpgsql AS $$ BEGIN RETURN ROW(1, 'x')::pair; END $$;
         CREATE FUNCTION tab(a int) RETURNS TABLE (x int, y text) LANGUAGE sql AS $$ SELECT a, 't'::text $$;
         CREATE FUNCTION plain(a int) RETURNS int LANGUAGE sql AS 'SELECT a';
         CREATE FUNCTION maybe(b bool) RETURNS pair LANGUAGE plpgsql AS $$ BEGIN IF b THEN RETURN ROW(1, 'x')::pair; END IF; RETURN NULL; END $$;
         CREATE FUNCTION lookup(k text) RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE TYPE wide AS (p bigint, q varchar(3));
         CREATE TABLE item (id int, name text); INSERT INTO item VALUES (1, 'a'), (2, NULL);
         CREATE FUNCTION same(i item) RETURNS item LANGUAGE plpgsql AS 'BEGIN RETURN i; END';
         CREATE FUNCTION tags(i item) RETURNS SETOF text LANGUAGE plpgsql AS 'BEGIN RETURN NEXT i.name; RETURN NEXT i.id; END'",
    )
    .expect("setup");
    // The query, the FROM clause it prints, and the columns of the view.
    let cases = [
        ("SELECT * FROM two(1)", "two(1) two(b, c)", "b,c"),
        ("SELECT * FROM two(1) WITH ORDINALITY", "two(1) WITH ORDINALITY two(b, c, ordinality)", "b,c,ordinality"),
        ("SELECT * FROM two(1) z(m)", "two(1) z(m, c)", "m,c"),
        ("SELECT z.c, z.b FROM two(1) z", "two(1) z(b, c)", "c,b"),
        ("SELECT r + 1 AS k, r.b FROM one(1) r", "one(1) r(b)", "k,b"),
        ("SELECT sum(r) AS s FROM one(1) r", "one(1) r(b)", "s"),
        ("SELECT * FROM one(1) WITH ORDINALITY", "one(1) WITH ORDINALITY one(b, ordinality)", "b,ordinality"),
        ("SELECT * FROM unnamed()", "unnamed() unnamed(column1, column2)", "column1,column2"),
        ("SELECT * FROM typed()", "typed() typed(p, q)", "p,q"),
        ("SELECT * FROM tab(1)", "tab(1) tab(x, y)", "x,y"),
        ("SELECT * FROM tab(1) WITH ORDINALITY z(a, b, c)", "tab(1) WITH ORDINALITY z(a, b, c)", "a,b,c"),
        ("SELECT * FROM plain(1) z", "plain(1) z(z)", "z"),
        ("SELECT g + 1 AS h FROM generate_series(1, 2) g(x)", "generate_series(1, 2) g(x)", "h"),
        ("SELECT * FROM unnest(ARRAY[ROW(1, 'k')::pair])", "unnest(ARRAY[ROW(1, 'k'::text)::pair]) unnest(p, q)", "p,q"),
        (
            "SELECT * FROM information_schema._pg_expandarray(ARRAY[3, 4])",
            "information_schema._pg_expandarray(ARRAY[3, 4]) _pg_expandarray(x, n)",
            "x,n",
        ),
        ("SELECT t.a, z.* FROM (VALUES (1)) t(a) LEFT JOIN LATERAL two(t.a) z ON true", "LATERAL two(t.a) z(b, c) ON (true))", "a,b,c"),
        // Arguments from a user function, and from a CTE.
        ("SELECT * FROM (SELECT lookup('k') AS id) s, LATERAL two(s.id)", "two(s.id) two(b, c)", "id,b,c"),
        ("WITH c AS (SELECT 1 AS x) SELECT * FROM two((SELECT max(x) FROM c))", ") two(b, c)", "b,c"),
        // The whole row of an item, also of an inner one that is printed under another name.
        (
            "SELECT u.p, EXISTS (SELECT 1 FROM maybe(false) u WHERE u IS DISTINCT FROM ROW(NULL::int, NULL::text)::pair) AS e FROM maybe(true) u",
            "(u_1.* IS DISTINCT FROM ",
            "p,e",
        ),
        ("SELECT t.id, (SELECT count(t) FROM item t WHERE t.id = 1) AS n FROM item t", "SELECT count(t_1.*) AS count", "id,n"),
        ("SELECT u AS w, u.q FROM typed() u ORDER BY u", "typed() u(p, q)\n  ORDER BY u.*", "w,q"),
        ("SELECT t FROM item t WHERE t = t ORDER BY t.id", "SELECT t.*::item AS t\n   FROM item t\n  WHERE (t.* = t.*)", "t"),
        ("SELECT ROW(1, 'k')::wide AS r", "ROW((1)::bigint, 'k'::character varying(3))::wide AS r", "r"),
        // Where `t.*` would be the item's columns, the whole row has its type.
        ("SELECT id FROM item t WHERE (t, 1) IS NOT NULL", "WHERE (ROW(t.*::item, 1) IS NOT NULL)", "id"),
        ("SELECT t.id, x.a FROM item t, LATERAL (VALUES (t, 1)) x(a, b)", "( VALUES (t.*::item,1)) x(a, b)", "id,a"),
        ("SELECT count(q.s) AS n FROM (SELECT s FROM (SELECT 1 AS a, 2 AS b) s) q", "SELECT s.*::record AS s", "n"),
        ("WITH c AS (SELECT 1 AS a) SELECT count(q.c) AS n FROM (SELECT c FROM c) q", "SELECT c.*::record AS c", "n"),
        ("SELECT count(q.f) AS n FROM (SELECT f FROM two(1) f) q", "SELECT f.*::record AS f", "n"),
        // Pretty mode prints no parentheses around these operators.
        ("SELECT t || 'x'::text AS k FROM item t", "SELECT (t.* || 'x'::text) AS k", "k"),
        ("SELECT length(t || 'x'::text) AS k FROM item t", "SELECT length((t.* || 'x'::text)) AS k", "k"),
        // The whole row as the argument of a function in FROM.
        ("SELECT t.id, x.x FROM item t, LATERAL tags(t) x", "LATERAL tags(t.*) x(x)", "id,x"),
        (
            "SELECT t.id, x.n FROM item t LEFT JOIN LATERAL tags(t.*) WITH ORDINALITY x(x, n) ON true",
            "tags(t.*) WITH ORDINALITY x(x, n)",
            "id,n",
        ),
        ("SELECT t.id, x.name FROM item t, LATERAL same(t) x", "LATERAL same(t.*) x(id, name)", "id,name"),
        ("SELECT t.id, x.x FROM item t, tags(t) x", "tags(t.*) x(x)", "id,x"),
        (
            "SELECT t.id, x.name FROM item t, LATERAL jsonb_populate_record(t, '{\"id\": 9}'::jsonb) x",
            "LATERAL jsonb_populate_record(t.*, '{\"id\": 9}'::jsonb) x(id, name)",
            "id,name",
        ),
    ];
    let columns = "SELECT string_agg(attname, ',' ORDER BY attnum) FROM pg_attribute WHERE attnum > 0 AND attrelid = ";
    for (query, from, names) in cases {
        c.batch_execute(&format!("CREATE VIEW v AS {query}")).expect(query);
        let def = rows(&mut c, "SELECT pg_get_viewdef('v')").remove(0);
        assert!(def.contains(from), "{query}: {def}");
        assert_eq!(rows(&mut c, &format!("{columns}'v'::regclass")), [names], "{query}");
        for def in [def, rows(&mut c, "SELECT pg_get_viewdef('v', true)").remove(0)] {
            c.batch_execute(&format!("CREATE VIEW again AS {def}")).unwrap_or_else(|e| panic!("{query}: {def}: {e:?}"));
            assert_eq!(rows(&mut c, &format!("{columns}'again'::regclass")), [names], "{def}");
            assert_eq!(rows(&mut c, "SELECT * FROM v"), rows(&mut c, "SELECT * FROM again"), "{def}");
            c.batch_execute("DROP VIEW again").expect("drop");
        }
        c.batch_execute("DROP VIEW v").expect("drop");
    }
}

#[test]
fn a_whole_row_with_a_star() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE item (id int, name text); INSERT INTO item VALUES (1, 'a'), (2, NULL)").expect("setup");
    assert_eq!(rows(&mut c, "SELECT count(t.*), array_agg(t.* ORDER BY t.*) FROM item t"), [r#"2|{"(1,a)","(2,)"}"#]);
    assert_eq!(
        rows(&mut c, "SELECT t.*::text, t.* = t, coalesce(t.*, NULL) FROM item t WHERE t.* IS DISTINCT FROM NULL ORDER BY t.*"),
        ["(1,a)|t|(1,a)", "(2,)|t|(2,)"]
    );
    // As a select item it is still the columns.
    assert_eq!(rows(&mut c, "SELECT t.*, t.id FROM item t ORDER BY id"), ["1|a|1", "2|NULL|2"]);
    expect_code(c.simple_query("SELECT count(nope.*) FROM item t"), "42P01");
    // It is the row even where a column has the table's name, and is named after the table.
    c.batch_execute("CREATE TABLE tag (tag text, n int); INSERT INTO tag VALUES (NULL, 1)").expect("setup");
    assert_eq!(rows(&mut c, "SELECT tag.* IS NULL, tag.*::text, tag.* = tag.* FROM tag"), ["f|(,1)|t"]);
    let named = c.prepare("SELECT x.*::text, x.*::record FROM tag x").expect("prepare");
    assert_eq!(named.columns().iter().map(postgres::Column::name).collect::<Vec<_>>(), ["x", "x"]);
}

/// In an expression stored on a table, and in a trigger's `WHEN`, the whole row has the table's row type.
#[test]
fn a_whole_row_in_a_stored_expression_prints_with_its_type() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE item (id int, name text);
         CREATE FUNCTION ok(i item) RETURNS bool LANGUAGE plpgsql IMMUTABLE AS 'BEGIN RETURN i.id > 0; END';
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END';
         ALTER TABLE item ADD CONSTRAINT c1 CHECK (ok(item)), ADD CONSTRAINT c2 CHECK (ROW(item, 1) IS NOT NULL);
         CREATE INDEX item_ok ON item (ok(item));
         CREATE TRIGGER t1 BEFORE UPDATE ON item FOR EACH ROW WHEN (ok(NEW)) EXECUTE FUNCTION tf();
         CREATE TRIGGER t2 BEFORE UPDATE ON item FOR EACH ROW WHEN (ROW(NEW, 1) IS NOT NULL) EXECUTE FUNCTION tf()",
    )
    .expect("setup");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conrelid = 'item'::regclass ORDER BY conname"),
        ["CHECK (ok(item.*))", "CHECK ((ROW(item.*::item, 1) IS NOT NULL))"]
    );
    assert_eq!(rows(&mut c, "SELECT pg_get_indexdef('item_ok'::regclass, 1, false)"), ["ok(item.*)"]);
    let when = "SELECT substring(pg_get_triggerdef(oid) FROM 'WHEN (.*) EXECUTE') FROM pg_trigger WHERE tgrelid = 'item'::regclass ORDER BY tgname";
    assert_eq!(rows(&mut c, when), ["(ok(new.*))", "((ROW(new.*::item, 1) IS NOT NULL))"]);
}

/// The expressions of a CREATE TABLE can name the row type of the table it makes; its columns cannot.
#[test]
fn a_new_table_knows_its_row_type() {
    let (_db, mut c) = setup();
    let printed = "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE contype = 'c' AND conrelid = 'z'::regclass";
    c.batch_execute("CREATE TABLE z (id int, name text, CHECK (ROW(z, 1) IS NOT NULL))").expect("create");
    let def = rows(&mut c, printed);
    assert_eq!(def, ["CHECK ((ROW(z.*::z, 1) IS NOT NULL))"]);
    c.batch_execute(&format!("DROP TABLE z; CREATE TABLE z (id int, name text, {})", def[0])).expect("create from the printed CHECK");
    assert_eq!(rows(&mut c, printed), def);
    c.batch_execute("INSERT INTO z VALUES (1, 'a'); DROP TABLE z").expect("insert");

    c.batch_execute(
        "CREATE TABLE z (id int CHECK ((z::z).id > 0), d int DEFAULT ('(1,7,)'::z).d, g bool GENERATED ALWAYS AS (NULL::z IS NULL) STORED);
         INSERT INTO z (id) VALUES (1)",
    )
    .expect("column constraints");
    assert_eq!(rows(&mut c, "SELECT * FROM z"), ["1|7|t"]);
    expect_code(c.batch_execute("INSERT INTO z (id) VALUES (0)"), "23514");
    expect_code(c.batch_execute("CREATE TABLE y (id int, inner_row y)"), "42704");

    // Another table of that name, further down the search path or ahead of the new one.
    c.batch_execute(
        "CREATE SCHEMA s;
         SET search_path = s, public;
         CREATE TABLE z (n int, CHECK (ROW(z.*::z, 1) IS NOT NULL));
         RESET search_path;
         INSERT INTO s.z VALUES (1);
         DROP TABLE z;
         SET search_path = s, public",
    )
    .expect("the new table's type, not public.z's");
    expect_code(c.batch_execute("CREATE TABLE public.z (id int, name text, CHECK (z::z IS NOT NULL))"), "42846");
}

#[test]
fn a_cast_to_record() {
    let (_db, mut c) = setup();
    assert_eq!(
        rows(&mut c, "SELECT ROW(1, 'a')::record, NULL::pg_catalog.record, ARRAY[ROW(1, 2)]::record[]"),
        [r#"(1,a)|NULL|{"(1,2)"}"#]
    );
    expect_code(c.simple_query("SELECT 1::record"), "42846");
}

/// A function's NULL composite is a row of NULLs as the item's whole row; the empty side of an
/// outer join has none.
#[test]
fn a_null_composite_from_a_function_is_a_row() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE pair AS (p int, q text);
         CREATE FUNCTION nothing() RETURNS pair LANGUAGE plpgsql AS 'BEGIN RETURN NULL; END'",
    )
    .expect("setup");
    let array = "unnest(ARRAY[ROW(1, 'k')::pair, NULL]) u";
    assert_eq!(rows(&mut c, &format!("SELECT count(u) FROM {array}")), ["2"]);
    let whole = "SELECT u, to_json(u), u IS DISTINCT FROM NULL";
    assert_eq!(rows(&mut c, &format!("{whole} FROM {array} WHERE p IS NULL")), [r#"(,)|{"p":null,"q":null}|t"#]);
    assert_eq!(rows(&mut c, &format!("{whole} FROM nothing() u")), [r#"(,)|{"p":null,"q":null}|t"#]);
    assert_eq!(rows(&mut c, &format!("{whole} FROM (VALUES (1)) t LEFT JOIN {array} ON false")), ["NULL|NULL|f"]);
    // IS NULL looks at the fields, so that row is NULL and is not NOT NULL.
    for (test, count) in [("IS NULL", "1"), ("IS NOT NULL", "0")] {
        assert_eq!(rows(&mut c, &format!("SELECT count(*) FROM nothing() u WHERE u {test}")), [count], "{test}");
        assert_eq!(rows(&mut c, &format!("SELECT count(*) FROM {array} WHERE u {test}")), ["1"], "{test}");
    }
}

#[test]
fn is_null_on_a_row_looks_at_its_fields() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE item (id int, name text); INSERT INTO item VALUES (1, 'a'), (2, NULL), (NULL, NULL)").expect("setup");
    assert_eq!(rows(&mut c, "SELECT id, t IS NULL, t IS NOT NULL FROM item t ORDER BY id"), ["1|f|t", "2|f|f", "NULL|t|f"]);
    assert_eq!(
        rows(
            &mut c,
            "SELECT ROW(NULL, NULL) IS NULL, NOT ROW(1, NULL) IS NULL, ROW(1, NULL) IS NOT NULL, ROW(ROW(NULL, NULL), NULL) IS NULL"
        ),
        ["t|t|f|f"]
    );
    assert_eq!(rows(&mut c, "SELECT count(*) FROM (SELECT 1) s LEFT JOIN item t ON false WHERE t IS NULL"), ["1"]);
}

#[test]
fn anonymous_records_are_one_type_to_a_prepared_statement() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE ra (a int[]); INSERT INTO ra VALUES ('{7}')").expect("setup");
    c.batch_execute("PREPARE p AS SELECT information_schema._pg_expandarray(a) FROM ra").expect("PREPARE");
    c.batch_execute("ALTER TABLE ra ALTER a TYPE bigint[]").expect("alter");
    assert_eq!(rows(&mut c, "EXECUTE p"), ["(7,1)"]);
}

#[test]
fn a_cancel_request_ends_pg_sleep() {
    let (_db, mut c) = setup();
    let token = c.cancel_token();
    let sleeper = std::thread::spawn(move || c.simple_query("SELECT pg_sleep(60)").map(|_| ()));
    // A request that comes before the statement has started cancels nothing: ask until it ends.
    let start = Instant::now();
    while !sleeper.is_finished() {
        assert!(start.elapsed() < Duration::from_secs(30), "still asleep");
        std::thread::sleep(Duration::from_millis(50));
        token.cancel_query(postgres::NoTls).expect("cancel");
    }
    let r = sleeper.join().expect("join");
    assert_eq!(message(&expect_code(r, "57014")), "canceling statement due to user request");
}
