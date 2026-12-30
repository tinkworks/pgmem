//! CREATE / ALTER / DROP STATISTICS, COLLATION and EVENT TRIGGER and CREATE / DROP CAST, checked
//! against PostgreSQL 18.

use crate::support::{expect_code, message, setup, texts};

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

const STATS_TABLE: &str = "CREATE SCHEMA s1; CREATE TABLE s1.t (a int, b int, c text, d int[], f json)";

#[test]
fn create_statistics_catalog_rows() {
    let (_db, mut c) = setup();
    c.batch_execute(STATS_TABLE).expect("table");
    c.batch_execute(
        "CREATE STATISTICS s1.st1 (ndistinct, dependencies, mcv) ON a, b FROM s1.t;
         CREATE STATISTICS s1.st2 (mcv, ndistinct) ON a, b, c FROM s1.t;
         CREATE STATISTICS s1.st3 ON a, (a + b), c FROM s1.t;
         CREATE STATISTICS s1.st4 (dependencies) ON (a + b), (a * b) FROM s1.t;
         CREATE STATISTICS s1.st5 ON (a + b) FROM s1.t;
         CREATE STATISTICS s1.st6 ON c, a FROM s1.t",
    )
    .expect("create");
    assert_eq!(
        rows(
            &mut c,
            "SELECT stxname, stxrelid::regclass::text, stxnamespace::regnamespace::text, stxowner = (SELECT oid FROM pg_roles WHERE rolname = current_user), stxkeys, \
             stxstattarget, stxkind::text FROM pg_statistic_ext ORDER BY stxname"
        ),
        [
            ["st1", "s1.t", "s1", "t", "1 2", "NULL", "{d,f,m}"],
            ["st2", "s1.t", "s1", "t", "1 2 3", "NULL", "{d,m}"],
            ["st3", "s1.t", "s1", "t", "1 3", "NULL", "{d,f,m,e}"],
            ["st4", "s1.t", "s1", "t", "", "NULL", "{f,e}"],
            ["st5", "s1.t", "s1", "t", "", "NULL", "{e}"],
            ["st6", "s1.t", "s1", "t", "1 3", "NULL", "{d,f,m}"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_get_statisticsobjdef(oid), pg_get_statisticsobjdef_columns(oid), pg_get_statisticsobjdef_expressions(oid)::text \
             FROM pg_statistic_ext ORDER BY stxname"
        ),
        [
            ["CREATE STATISTICS s1.st1 ON a, b FROM s1.t", "a, b", "NULL"],
            ["CREATE STATISTICS s1.st2 (ndistinct, mcv) ON a, b, c FROM s1.t", "a, b, c", "NULL"],
            ["CREATE STATISTICS s1.st3 ON a, c, (a + b) FROM s1.t", "a, c, (a + b)", "{\"(a + b)\"}"],
            ["CREATE STATISTICS s1.st4 (dependencies) ON (a + b), (a * b) FROM s1.t", "(a + b), (a * b)", "{\"(a + b)\",\"(a * b)\"}"],
            ["CREATE STATISTICS s1.st5 ON (a + b) FROM s1.t", "(a + b)", "{\"(a + b)\"}"],
            ["CREATE STATISTICS s1.st6 ON a, c FROM s1.t", "a, c", "NULL"],
        ]
    );
    assert_eq!(rows(&mut c, "SELECT pg_get_statisticsobjdef(0) IS NULL, pg_get_statisticsobjdef_columns(0) IS NULL"), [["t", "t"]]);
}

#[test]
fn statistics_expression_forms_and_unnamed() {
    let (_db, mut c) = setup();
    c.batch_execute(STATS_TABLE).expect("table");
    c.batch_execute(
        "CREATE STATISTICS s1.x1 ON lower(c), a FROM s1.t;
         CREATE STATISTICS s1.x2 ON (c || 'x'), (a::text), (- b) FROM s1.t;
         CREATE STATISTICS ON c, (a + b), a FROM s1.t;
         CREATE STATISTICS ON b, a FROM s1.t;
         CREATE STATISTICS ON b, a FROM s1.t;
         CREATE STATISTICS ON lower(c), a FROM s1.t",
    )
    .expect("create");
    assert_eq!(
        rows(&mut c, "SELECT stxname, pg_get_statisticsobjdef_columns(oid) FROM pg_statistic_ext ORDER BY stxname"),
        [
            ["t_b_a_stat", "a, b"],
            ["t_b_a_stat1", "a, b"],
            ["t_c_expr_a_stat", "a, c, (a + b)"],
            ["t_expr_a_stat", "a, lower(c)"],
            ["x1", "a, lower(c)"],
            ["x2", "(c || 'x'::text), (a::text), (- b)"],
        ]
    );
    // The statistics name is always schema-qualified; the table is, off the search path.
    c.batch_execute("SET search_path = s1; CREATE STATISTICS x3 ON a, b FROM t").expect("create on search path");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_statisticsobjdef(oid) FROM pg_statistic_ext WHERE stxname = 'x3'"),
        [["CREATE STATISTICS s1.x3 ON a, b FROM t"]]
    );
}

#[test]
fn create_statistics_errors() {
    let (_db, mut c) = setup();
    c.batch_execute(STATS_TABLE).expect("table");
    c.batch_execute("CREATE STATISTICS s1.dup ON a, b FROM s1.t").expect("create");
    let mut check = |sql: &str, code: &str, msg: &str| {
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), msg, "{sql}");
    };
    check("CREATE STATISTICS s1.dup ON a, b FROM s1.t", "42710", "statistics object \"dup\" already exists");
    check("CREATE STATISTICS s1.e ON a FROM s1.t", "42P17", "extended statistics require at least 2 columns");
    check("CREATE STATISTICS s1.e ON a, a FROM s1.t", "42701", "duplicate column name in statistics definition");
    check("CREATE STATISTICS s1.e ON (a + b), (a + b) FROM s1.t", "42701", "duplicate expression in statistics definition");
    check("CREATE STATISTICS s1.e (foo) ON a, b FROM s1.t", "42601", "unrecognized statistics kind \"foo\"");
    check("CREATE STATISTICS s1.e ON a, zz FROM s1.t", "42703", "column \"zz\" does not exist");
    check("CREATE STATISTICS s1.e ON a, b FROM s1.nosuch", "42P01", "relation \"s1.nosuch\" does not exist");
    check("CREATE STATISTICS s1.e ON a, ctid FROM s1.t", "0A000", "statistics creation on system columns is not supported");
    check(
        "CREATE STATISTICS s1.e ON a, f FROM s1.t",
        "0A000",
        "column \"f\" cannot be used in statistics because its type json has no default btree operator class",
    );
    check(
        "CREATE STATISTICS s1.e ON a, (f -> 'x') FROM s1.t",
        "0A000",
        "expression cannot be used in multivariate statistics because its type json has no default btree operator class",
    );
    check(
        "CREATE STATISTICS s1.e (ndistinct) ON (a + 1) FROM s1.t",
        "0A000",
        "when building statistics on a single expression, statistics kinds may not be specified",
    );
    check("CREATE STATISTICS s1.e ON a, b FROM s1.t, s1.t", "0A000", "only a single relation is allowed in CREATE STATISTICS");
    check("CREATE STATISTICS s1.e ON a, b, a, b, a, b, a, b, (a + 1) FROM s1.t", "54011", "cannot have more than 8 columns in statistics");
    c.batch_execute("CREATE VIEW s1.v AS SELECT 1 a, 2 b").expect("view");
    let e = expect_code(c.batch_execute("CREATE STATISTICS s1.e ON a, b FROM s1.v"), "42809");
    assert_eq!(message(&e), "cannot define statistics for relation \"v\"");
    // IF NOT EXISTS skips; a statistics object may share its table's name.
    c.batch_execute("CREATE STATISTICS IF NOT EXISTS s1.dup ON a, b FROM s1.t; CREATE STATISTICS s1.t ON a, b FROM s1.t").expect("skip");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_statistic_ext"), [["2"]]);
}

#[test]
fn alter_comment_and_drop_statistics() {
    let (_db, mut c) = setup();
    c.batch_execute(STATS_TABLE).expect("table");
    c.batch_execute("CREATE SCHEMA s2; CREATE STATISTICS s1.a1 ON a, b FROM s1.t; CREATE STATISTICS s1.a2 ON a, b FROM s1.t")
        .expect("create");
    c.batch_execute("ALTER STATISTICS s1.a1 RENAME TO a1r; ALTER STATISTICS s1.a1r SET SCHEMA s2").expect("rename and move");
    c.batch_execute("ALTER STATISTICS s2.a1r SET STATISTICS 100").expect("target");
    assert_eq!(
        rows(&mut c, "SELECT stxname, stxnamespace::regnamespace::text, stxstattarget FROM pg_statistic_ext ORDER BY stxname"),
        [["a1r", "s2", "100"], ["a2", "s1", "NULL"]]
    );
    c.batch_execute("ALTER STATISTICS s2.a1r SET STATISTICS -1").expect("default target");
    assert_eq!(rows(&mut c, "SELECT stxstattarget FROM pg_statistic_ext WHERE stxname = 'a1r'"), [["NULL"]]);
    let e = expect_code(c.batch_execute("ALTER STATISTICS s2.a1r SET STATISTICS -2"), "22023");
    assert_eq!(message(&e), "statistics target -2 is too low");
    let e = expect_code(c.batch_execute("ALTER STATISTICS s1.a2 RENAME TO a2"), "42710");
    assert_eq!(message(&e), "statistics object \"a2\" already exists in schema \"s1\"");
    let e = expect_code(c.batch_execute("ALTER STATISTICS s1.nosuch RENAME TO x"), "42704");
    assert_eq!(message(&e), "statistics object \"s1.nosuch\" does not exist");
    c.batch_execute("ALTER STATISTICS IF EXISTS s1.nosuch SET STATISTICS 1").expect("if exists");
    c.batch_execute("DROP ROLE IF EXISTS statsowner; CREATE ROLE statsowner; ALTER STATISTICS s1.a2 OWNER TO statsowner").expect("owner");
    assert_eq!(
        rows(&mut c, "SELECT (SELECT rolname FROM pg_roles WHERE oid = stxowner) FROM pg_statistic_ext WHERE stxname = 'a2'"),
        [["statsowner"]]
    );
    c.batch_execute("COMMENT ON STATISTICS s1.a2 IS 'hello'").expect("comment");
    assert_eq!(rows(&mut c, "SELECT obj_description(oid, 'pg_statistic_ext') FROM pg_statistic_ext WHERE stxname = 'a2'"), [["hello"]]);
    let e = expect_code(c.batch_execute("DROP STATISTICS s1.nosuch"), "42704");
    assert_eq!(message(&e), "statistics object \"s1.nosuch\" does not exist");
    c.batch_execute("DROP STATISTICS IF EXISTS s1.nosuch, s2.a1r; DROP STATISTICS s1.a2 CASCADE").expect("drop");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_statistic_ext"), [["0"]]);
    c.batch_execute("DROP ROLE statsowner").expect("drop role");
}

#[test]
fn statistics_follow_their_table_and_columns() {
    let (_db, mut c) = setup();
    c.batch_execute(STATS_TABLE).expect("table");
    c.batch_execute(
        "CREATE STATISTICS s1.k1 ON a, b, c FROM s1.t;
         CREATE STATISTICS s1.k2 ON a, (b + 1) FROM s1.t;
         CREATE STATISTICS s1.k3 ON a, c FROM s1.t",
    )
    .expect("create");
    c.batch_execute("ALTER TABLE s1.t RENAME COLUMN b TO bb").expect("rename");
    assert_eq!(
        rows(&mut c, "SELECT stxname, pg_get_statisticsobjdef_columns(oid) FROM pg_statistic_ext ORDER BY stxname"),
        [["k1", "a, bb, c"], ["k2", "a, (bb + 1)"], ["k3", "a, c"]]
    );
    // Dropping a column drops every statistics object that reads it.
    c.batch_execute("ALTER TABLE s1.t DROP COLUMN bb").expect("drop column");
    assert_eq!(rows(&mut c, "SELECT stxname FROM pg_statistic_ext ORDER BY stxname"), [["k3"]]);
    // psql's \d footer reads them.
    assert_eq!(
        rows(
            &mut c,
            "SELECT stxrelid::regclass::text, stxnamespace::regnamespace::text AS nsp, stxname, pg_get_statisticsobjdef_columns(oid), \
             'd' = any(stxkind), 'f' = any(stxkind), 'm' = any(stxkind), stxstattarget FROM pg_statistic_ext \
             WHERE stxrelid = 's1.t'::regclass ORDER BY nsp, stxname"
        ),
        [["s1.t", "s1", "k3", "a, c", "t", "t", "t", "NULL"]]
    );
    c.batch_execute("DROP TABLE s1.t").expect("drop table");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_statistic_ext"), [["0"]]);
}

const CAST_SETUP: &str = "CREATE TYPE mood AS ENUM ('sad', 'ok');
    CREATE DOMAIN pos AS int CHECK (VALUE > 0);
    CREATE TYPE pt AS (x int, y int);
    CREATE FUNCTION mood_to_int(m mood) RETURNS int LANGUAGE sql AS 'select case m when ''sad'' then 0 else 1 end';
    CREATE FUNCTION int_to_mood(i int) RETURNS mood LANGUAGE sql AS 'select case i when 0 then ''sad''::mood else ''ok''::mood end';
    CREATE FUNCTION pt_text(p pt) RETURNS text LANGUAGE sql AS 'select (p).x || '','' || (p).y'";

#[test]
fn create_cast_applies_and_lists_in_pg_cast() {
    let (_db, mut c) = setup();
    c.batch_execute(CAST_SETUP).expect("setup");
    c.batch_execute(
        "CREATE CAST (mood AS int) WITH FUNCTION mood_to_int(mood);
         CREATE CAST (int AS mood) WITH FUNCTION int_to_mood(int) AS ASSIGNMENT;
         CREATE CAST (pt AS text) WITH FUNCTION pt_text(pt) AS IMPLICIT",
    )
    .expect("create casts");
    assert_eq!(rows(&mut c, "SELECT 'ok'::mood::int, 0::mood, (1, 2)::pt::text, 1::mood::text"), [["1", "sad", "1,2", "ok"]]);
    c.batch_execute("CREATE TABLE ct (m mood); INSERT INTO ct VALUES (1)").expect("assignment cast");
    assert_eq!(rows(&mut c, "SELECT m::text FROM ct"), [["ok"]]);
    let e = expect_code(c.batch_execute("SELECT 'ok'::mood = 1"), "42883");
    assert!(message(&e).starts_with("operator does not exist"), "{}", message(&e));
    assert_eq!(
        rows(
            &mut c,
            "SELECT oid >= 16384, castsource::regtype::text, casttarget::regtype::text, castfunc::regproc::text, castcontext, castmethod \
             FROM pg_cast WHERE oid >= 16384 ORDER BY oid"
        ),
        [
            ["t", "mood", "integer", "mood_to_int", "e", "f"],
            ["t", "integer", "mood", "int_to_mood", "a", "f"],
            ["t", "pt", "text", "pt_text", "i", "f"],
        ]
    );
    // The builtin rows are there too.
    assert_eq!(
        rows(
            &mut c,
            "SELECT castfunc <> 0, castcontext, castmethod FROM pg_cast WHERE castsource = 'int4'::regtype AND casttarget = 'int8'::regtype"
        ),
        [["t", "i", "f"]]
    );
}

/// A user's cast converts to a domain over its target type, and arrays element by element (#544).
#[test]
fn create_cast_serves_domains_and_arrays() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE a AS ENUM ('low', 'high');
         CREATE TYPE b AS ENUM ('low', 'mid');
         CREATE DOMAIN db AS b;
         CREATE DOMAIN dlow AS b CHECK (VALUE = 'low');
         CREATE FUNCTION a_to_b(a) RETURNS b LANGUAGE sql IMMUTABLE AS
           $$ SELECT CASE $1 WHEN 'low'::a THEN 'low'::b ELSE 'mid'::b END $$",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("SELECT ARRAY['low','high']::a[]::b[]"), "42846");
    assert_eq!(message(&e), "cannot cast type a[] to b[]");
    c.batch_execute("CREATE CAST (a AS b) WITH FUNCTION a_to_b(a)").expect("cast");
    assert_eq!(rows(&mut c, "SELECT 'high'::a::b, 'high'::a::db"), [["mid", "mid"]]);
    assert_eq!(
        rows(&mut c, "SELECT ARRAY['low','high']::a[]::b[], '{high}'::a[]::db[], '[0:1]={low,NULL}'::a[]::b[]"),
        [["{low,mid}", "{mid}", "[0:1]={low,mid}"]]
    );
    // An array that only the running statement knows.
    let text: String = c.query_one("SELECT ($1::text::a[]::b[])::text", &[&"{{low},{high}}"]).expect("parameter").get(0);
    assert_eq!(text, "{{low},{mid}}");
    let e = expect_code(c.batch_execute("SELECT '{low,high}'::a[]::dlow[]"), "23514");
    assert_eq!(message(&e), "value for domain dlow violates check constraint \"dlow_check\"");
    // It is an explicit cast.
    c.batch_execute("CREATE TABLE t (y db, ys b[])").expect("table");
    let e = expect_code(c.batch_execute("INSERT INTO t (ys) VALUES ('{low}'::a[])"), "42804");
    assert_eq!(message(&e), "column \"ys\" is of type b[] but expression is of type a[]");
    let e = expect_code(c.batch_execute("INSERT INTO t (y) VALUES ('low'::a)"), "42804");
    assert_eq!(message(&e), "column \"y\" is of type db but expression is of type a");
}

#[test]
fn create_cast_inout_and_binary() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE pt AS (x int, y int)").expect("type");
    c.batch_execute("CREATE CAST (varchar AS pt) WITH INOUT AS ASSIGNMENT; CREATE CAST (bigint AS pt) WITH INOUT").expect("inout");
    assert_eq!(rows(&mut c, "SELECT castmethod, castcontext FROM pg_cast WHERE oid >= 16384 ORDER BY oid"), [["i", "a"], ["i", "e"]]);
    assert_eq!(rows(&mut c, "SELECT '(1,2)'::varchar::pt::text"), [["(1,2)"]]);
    let e = expect_code(c.batch_execute("SELECT 5::bigint::pt"), "22P02");
    assert_eq!(message(&e), "malformed record literal: \"5\"");
}

#[test]
fn create_cast_errors() {
    let (_db, mut c) = setup();
    c.batch_execute(CAST_SETUP).expect("setup");
    c.batch_execute(
        "CREATE FUNCTION two(a int, b int) RETURNS int LANGUAGE sql AS 'select 1';
         CREATE FUNCTION setof_pt(i int) RETURNS SETOF pt LANGUAGE sql AS 'select (1,2)::pt';
         CREATE FUNCTION ident(i int) RETURNS int LANGUAGE sql AS 'select i';
         CREATE CAST (mood AS int) WITH FUNCTION mood_to_int(mood)",
    )
    .expect("functions");
    let mut check = |sql: &str, code: &str, msg: &str| {
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(message(&e), msg, "{sql}");
    };
    check("CREATE CAST (mood AS int) WITH FUNCTION mood_to_int(mood)", "42710", "cast from type mood to type integer already exists");
    check("CREATE CAST (oid AS int) WITHOUT FUNCTION", "42710", "cast from type oid to type integer already exists");
    check(
        "CREATE CAST (int AS int) WITH FUNCTION mood_to_int(mood)",
        "42P17",
        "argument of cast function must match or be binary-coercible from source data type",
    );
    check("CREATE CAST (int AS int) WITH FUNCTION ident(int)", "42P17", "source data type and target data type are the same");
    check("CREATE CAST (int AS int) WITHOUT FUNCTION", "42P17", "source data type and target data type are the same");
    check(
        "CREATE CAST (bigint AS pt) WITH FUNCTION ident(int)",
        "42P17",
        "argument of cast function must match or be binary-coercible from source data type",
    );
    check(
        "CREATE CAST (int AS pt) WITH FUNCTION ident(int)",
        "42P17",
        "return data type of cast function must match or be binary-coercible to target data type",
    );
    check("CREATE CAST (int AS pt) WITH FUNCTION setof_pt(int)", "42P17", "cast function must not return a set");
    check("CREATE CAST (mood AS mood) WITHOUT FUNCTION", "42P17", "enum data types are not binary-compatible");
    check("CREATE CAST (int AS pos) WITHOUT FUNCTION", "42P17", "domain data types must not be marked binary-compatible");
    check("CREATE CAST (pt AS int[]) WITHOUT FUNCTION", "42P17", "source and target data types are not physically compatible");
    check("CREATE CAST (int AS void) WITHOUT FUNCTION", "42809", "target data type void is a pseudo-type");
    check("CREATE CAST (bigint AS nosuchtype) WITHOUT FUNCTION", "42704", "type \"nosuchtype\" does not exist");
    check("CREATE CAST (int AS pt) WITH FUNCTION nosuch(int)", "42883", "function nosuch(integer) does not exist");
}

#[test]
fn drop_cast_and_dependencies() {
    let (_db, mut c) = setup();
    c.batch_execute(CAST_SETUP).expect("setup");
    c.batch_execute("CREATE CAST (int AS mood) WITH FUNCTION int_to_mood(int); COMMENT ON CAST (int AS mood) IS 'c'").expect("cast");
    assert_eq!(
        rows(
            &mut c,
            "SELECT obj_description(oid, 'pg_cast') FROM pg_cast WHERE castsource = 'int4'::regtype AND casttarget = 'mood'::regtype"
        ),
        [["c"]]
    );
    let e = expect_code(c.batch_execute("DROP FUNCTION int_to_mood(int)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function int_to_mood(integer) because other objects depend on it");
    let e = expect_code(c.batch_execute("DROP TYPE mood"), "2BP01");
    assert_eq!(message(&e), "cannot drop type mood because other objects depend on it");
    c.batch_execute("DROP CAST (int AS mood)").expect("drop");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_cast WHERE oid >= 16384"), [["0"]]);
    let e = expect_code(c.batch_execute("DROP CAST (int AS mood)"), "42704");
    assert_eq!(message(&e), "cast from type integer to type mood does not exist");
    c.batch_execute("DROP CAST IF EXISTS (int AS mood)").expect("if exists");
    let e = expect_code(c.batch_execute("DROP CAST (oid AS int)"), "2BP01");
    assert_eq!(message(&e), "cannot drop cast from oid to integer because it is required by the database system");
    // CASCADE paths take the cast with them.
    c.batch_execute("CREATE CAST (int AS mood) WITH FUNCTION int_to_mood(int)").expect("cast again");
    c.batch_execute("DROP FUNCTION int_to_mood(int) CASCADE").expect("cascade function");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_cast WHERE oid >= 16384"), [["0"]]);
    c.batch_execute("CREATE CAST (pt AS text) WITH FUNCTION pt_text(pt)").expect("cast again");
    c.batch_execute("DROP TYPE pt CASCADE").expect("cascade type");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_cast WHERE oid >= 16384"), [["0"]]);
}

/// Default statistics names are shortened like makeObjectName: the `stat` label is kept.
#[test]
fn long_statistics_names() {
    let (_db, mut c) = setup();
    let s = "s".repeat(60);
    let (a, b) = ("a".repeat(36), "b".repeat(45));
    c.batch_execute(&format!(
        "CREATE TABLE {s} (x int, y int); CREATE STATISTICS ON x, y FROM {s}; CREATE STATISTICS ON x, y FROM {s};
         CREATE TABLE t ({a} int, {b} int); CREATE STATISTICS ON {a}, {b} FROM t; CREATE STATISTICS ON {a}, {b} FROM t"
    ))
    .expect("create");
    let mut got: Vec<String> = rows(&mut c, "SELECT stxname FROM pg_statistic_ext").into_iter().map(|mut r| r.remove(0)).collect();
    got.sort();
    let mut want = vec![
        format!("{}_x_y_stat", &s[..54]),
        format!("{}_x_y_stat1", &s[..53]),
        format!("t_{a}_{}_stat", &b[..19]),
        format!("t_{a}_{}_stat1", &b[..18]),
    ];
    want.sort();
    assert_eq!(got, want);
}

#[test]
fn pg_cast_builtin_rows_and_object_addresses() {
    let (_db, mut c) = setup();
    assert_eq!(
        rows(
            &mut c,
            "SELECT count(*), count(*) FILTER (WHERE castcontext = 'e'), count(*) FILTER (WHERE castcontext = 'a'), \
             count(*) FILTER (WHERE castcontext = 'i'), count(*) FILTER (WHERE castmethod = 'b'), count(*) FILTER (WHERE castmethod = 'i') \
             FROM pg_cast"
        ),
        [["235", "41", "77", "117", "64", "5"]]
    );
    assert_eq!(rows(&mut c, "SELECT count(*) FROM (SELECT * FROM pg_cast) s"), [["235"]]);
    assert_eq!(
        rows(
            &mut c,
            "SELECT oid, castsource::regtype, casttarget::regtype, castfunc::regprocedure, castcontext, castmethod FROM pg_cast \
             WHERE oid IN (10000, 10002, 10004) ORDER BY oid"
        ),
        [
            ["10000", "bigint", "smallint", "int2(bigint)", "a", "f"],
            ["10002", "bigint", "real", "float4(bigint)", "i", "f"],
            ["10004", "bigint", "numeric", "\"numeric\"(bigint)", "i", "f"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_describe_object('pg_cast'::regclass, c.oid, 0), i.type, i.identity, a.object_names::text, a.object_args::text \
             FROM pg_cast c, pg_identify_object('pg_cast'::regclass, c.oid, 0) i, pg_identify_object_as_address('pg_cast'::regclass, c.oid, 0) a \
             WHERE c.oid IN (10014, 10131) ORDER BY c.oid"
        ),
        [
            ["cast from integer to numeric", "cast", "(integer AS numeric)", "{integer}", "{numeric}"],
            [
                "cast from \"char\" to text",
                "cast",
                "(pg_catalog.\"char\" AS pg_catalog.text)",
                "{\"pg_catalog.\\\"char\\\"\"}",
                "{pg_catalog.text}"
            ],
        ]
    );
    // Domains and enums get no pg_cast rows; CREATE CAST adds them with user OIDs.
    c.batch_execute(
        "CREATE TYPE feel AS ENUM ('a'); CREATE DOMAIN posint AS int CHECK (VALUE > 0);
         CREATE CAST (feel AS text) WITH INOUT AS ASSIGNMENT",
    )
    .expect("types");
    assert_eq!(
        rows(&mut c, "SELECT count(*) FROM pg_cast WHERE casttarget = 'posint'::regtype OR castsource = 'posint'::regtype"),
        [["0"]]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_describe_object('pg_cast'::regclass, c.oid, 0), i.identity FROM pg_cast c, pg_identify_object('pg_cast'::regclass, c.oid, 0) i \
             WHERE c.castsource = 'feel'::regtype"
        ),
        [["cast from feel to text", "(public.feel AS pg_catalog.text)"]]
    );
    assert_eq!(rows(&mut c, "SELECT pg_describe_object('pg_cast'::regclass, 1, 0) IS NULL"), [["t"]]);
}

/// DROP FUNCTION's cast dependency names the cast types and the function signature as
/// `format_type_be` does: qualified when off the search path, bare when visible.
#[test]
fn drop_function_cast_dependency_detail() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA cs;
         CREATE TYPE cs.ty AS ENUM ('a');
         CREATE FUNCTION cs.fn(cs.ty) RETURNS int LANGUAGE sql AS 'select 1';
         CREATE CAST (cs.ty AS int) WITH FUNCTION cs.fn(cs.ty)",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP FUNCTION cs.fn(cs.ty)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function cs.fn(cs.ty) because other objects depend on it");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("cast from cs.ty to integer depends on function cs.fn(cs.ty)"));
    c.batch_execute("SET search_path = cs, public").expect("search_path");
    let e = expect_code(c.batch_execute("DROP FUNCTION cs.fn(cs.ty)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function fn(ty) because other objects depend on it");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("cast from ty to integer depends on function fn(ty)"));
    c.batch_execute("DROP FUNCTION cs.fn(cs.ty) CASCADE").expect("cascade");
}

/// Builtin casts can be commented on (their `pg_cast` row has an OID) and `format_procedure`
/// separates multiple argument types with `,` without a space in DROP FUNCTION errors/detail.
#[test]
fn builtin_cast_comments_and_multi_arg_function_dependency_detail() {
    let (_db, mut c) = setup();
    c.batch_execute("COMMENT ON CAST (oid AS int) IS 'builtin cast'").expect("comment builtin cast");
    assert_eq!(
        rows(
            &mut c,
            "SELECT pg_describe_object('pg_cast'::regclass, oid, 0), obj_description(oid, 'pg_cast') FROM pg_cast \
             WHERE castsource = 'oid'::regtype AND casttarget = 'int4'::regtype"
        ),
        [["cast from oid to integer", "builtin cast"]]
    );
    c.batch_execute(
        "CREATE SCHEMA rs;
         CREATE FUNCTION rs.mf(integer, text) RETURNS text LANGUAGE sql AS 'select $2';
         CREATE TABLE dt (c text DEFAULT rs.mf(1, 'x'));
         CREATE TYPE rs.ct AS ENUM ('a');
         CREATE FUNCTION rs.cfn(rs.ct, integer) RETURNS int LANGUAGE sql AS 'select $2';
         CREATE CAST (rs.ct AS int) WITH FUNCTION rs.cfn(rs.ct, integer)",
    )
    .expect("setup functions");
    let e = expect_code(c.batch_execute("DROP FUNCTION rs.mf(integer, text)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function rs.mf(integer,text) because other objects depend on it");
    assert_eq!(
        e.as_db_error().and_then(|d| d.detail()),
        Some("default value for column c of table dt depends on function rs.mf(integer,text)")
    );
    let e = expect_code(c.batch_execute("DROP FUNCTION rs.cfn(rs.ct, integer)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function rs.cfn(rs.ct,integer) because other objects depend on it");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("cast from rs.ct to integer depends on function rs.cfn(rs.ct,integer)"));
    c.batch_execute("SET search_path = rs, public").expect("search_path");
    let e = expect_code(c.batch_execute("DROP FUNCTION rs.cfn(rs.ct, integer)"), "2BP01");
    assert_eq!(message(&e), "cannot drop function cfn(ct,integer) because other objects depend on it");
    assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some("cast from ct to integer depends on function cfn(ct,integer)"));
    c.batch_execute("DROP FUNCTION rs.mf(integer, text) CASCADE; DROP FUNCTION rs.cfn(rs.ct, integer) CASCADE").expect("cleanup");
}

/// The DETAIL and HINT of a database error.
fn detail_and_hint(e: &postgres::Error) -> (Option<&str>, Option<&str>) {
    let d = e.as_db_error();
    (d.and_then(|d| d.detail()), d.and_then(|d| d.hint()))
}

/// Everything that can use a collation, in the order PostgreSQL lists it.
#[test]
fn dropping_a_collation_lists_and_takes_what_uses_it() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION s.ci (provider = icu, locale = 'und-u-ks-level2', deterministic = false);
         CREATE TABLE t (a text COLLATE s.ci, b text, CHECK (b COLLATE s.ci > 'a'));
         CREATE INDEX ta ON t (a);
         CREATE INDEX tb ON t (b COLLATE s.ci);
         CREATE VIEW v AS SELECT b COLLATE s.ci AS q FROM t;
         CREATE VIEW over_v AS SELECT q FROM v;
         CREATE DOMAIN d AS text COLLATE s.ci;
         CREATE TABLE t2 (x d, y text);
         ALTER TABLE t2 ALTER y SET DEFAULT lower('X' COLLATE s.ci);
         CREATE TYPE co AS (f text COLLATE s.ci, g int);
         CREATE TYPE rg AS RANGE (subtype = text, collation = s.ci);
         CREATE FUNCTION g(z text DEFAULT 'q' COLLATE s.ci) RETURNS text LANGUAGE sql AS 'SELECT z';
         CREATE MATERIALIZED VIEW mv AS SELECT y COLLATE s.ci AS yy FROM t2;
         CREATE POLICY p ON t2 USING (y COLLATE s.ci = 'x')",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP COLLATION s.ci"), "2BP01");
    assert_eq!(message(&e), "cannot drop collation s.ci because other objects depend on it");
    let users = "column a of table t depends on collation s.ci
constraint t_b_check on table t depends on collation s.ci
index tb depends on collation s.ci
view v depends on collation s.ci
view over_v depends on view v
type d depends on collation s.ci
column x of table t2 depends on collation s.ci
default value for column y of table t2 depends on collation s.ci
column f of composite type co depends on collation s.ci
type rg depends on collation s.ci
function g(text) depends on collation s.ci
materialized view mv depends on collation s.ci
policy p on table t2 depends on collation s.ci";
    let sorted = |s: &str| {
        let mut lines: Vec<String> = s.lines().map(str::to_owned).collect();
        lines.sort();
        lines
    };
    let (detail, hint) = detail_and_hint(&e);
    assert_eq!(sorted(detail.unwrap_or_default()), sorted(users));
    assert_eq!(hint, Some("Use DROP ... CASCADE to drop the dependent objects too."));
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    let (detail, _) = detail_and_hint(&e);
    assert_eq!(sorted(detail.unwrap_or_default()), sorted(&format!("collation s.ci depends on schema s\n{users}")));

    let left =
        "SELECT relname FROM pg_class WHERE relnamespace = 'public'::regnamespace AND relkind IN ('r', 'v', 'm', 'i', 'c') ORDER BY 1";
    let columns = "SELECT attrelid::regclass::text, attname FROM pg_attribute WHERE attrelid IN ('t'::regclass, 't2'::regclass, 'co'::regclass) \
                   AND attnum > 0 AND NOT attisdropped ORDER BY 1, attnum";
    for drop in ["DROP COLLATION s.ci CASCADE", "DROP SCHEMA s CASCADE"] {
        c.batch_execute(&format!("BEGIN; {drop}")).expect(drop);
        assert_eq!(rows(&mut c, left), [["co"], ["t"], ["t2"]], "{drop}");
        assert_eq!(rows(&mut c, columns), [["co", "g"], ["t", "b"], ["t2", "y"]], "{drop}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_type WHERE typname IN ('d', 'rg')"), [["0"]], "{drop}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_proc WHERE proname = 'g'"), [["0"]], "{drop}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_policy"), [["0"]], "{drop}");
        assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_attrdef WHERE adrelid = 't2'::regclass"), [["0"]], "{drop}");
        c.batch_execute("ROLLBACK").expect("rollback");
    }
    assert_eq!(rows(&mut c, "SELECT collname FROM pg_collation WHERE collnamespace = 's'::regnamespace"), [["ci"]]);
}

#[test]
fn drop_owned_drops_collations_and_event_triggers() {
    let (db, mut c) = setup();
    let role = format!("coll_owner_{}", std::process::id());
    c.batch_execute(&format!(
        "CREATE ROLE {role} SUPERUSER;
         CREATE FUNCTION evt() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END';
         CREATE COLLATION theirs (locale = 'C');
         CREATE COLLATION unused (locale = 'C');
         CREATE TABLE uses (a text COLLATE theirs, b int);
         CREATE TYPE pair AS (x text COLLATE unused, y int);
         CREATE EVENT TRIGGER et ON sql_drop EXECUTE FUNCTION evt();
         ALTER COLLATION theirs OWNER TO {role};
         ALTER COLLATION unused OWNER TO {role};
         ALTER TYPE pair OWNER TO {role};
         ALTER EVENT TRIGGER et OWNER TO {role}"
    ))
    .expect("setup");
    let e = expect_code(c.batch_execute(&format!("DROP OWNED BY {role}")), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some("column a of table uses depends on collation theirs"));
    c.batch_execute(&format!("DROP OWNED BY {role} CASCADE")).expect("cascade");
    assert_eq!(
        rows(&mut c, "SELECT attname FROM pg_attribute WHERE attrelid = 'uses'::regclass AND attnum > 0 AND NOT attisdropped"),
        [["b"]]
    );
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_event_trigger"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_type WHERE typname = 'pair'"), [["0"]]);
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_collation WHERE collname IN ('theirs', 'unused')"), [["0"]]);
    c.batch_execute(&format!("DROP ROLE {role}")).expect("the role owns nothing any more");
    drop(db);
}

#[test]
fn collation_option_errors_carry_details() {
    let (_db, mut c) = setup();
    for (sql, detail) in [
        ("CREATE COLLATION x (locale = 'C', lc_collate = 'C')", "LOCALE cannot be specified together with LC_COLLATE or LC_CTYPE."),
        ("CREATE COLLATION x (from = \"C\", locale = 'C')", "FROM cannot be specified together with any other options."),
    ] {
        let e = expect_code(c.batch_execute(sql), "42601");
        assert_eq!(message(&e), "conflicting or redundant options");
        assert_eq!(detail_and_hint(&e).0, Some(detail));
    }
}

#[test]
fn event_trigger_errors_carry_details_and_hints() {
    let (_db, mut c) = setup();
    let role = format!("evt_plain_{}", std::process::id());
    c.batch_execute(&format!(
        "CREATE ROLE {role};
         CREATE FUNCTION evt() RETURNS event_trigger LANGUAGE plpgsql AS 'BEGIN END';
         CREATE EVENT TRIGGER a ON ddl_command_start EXECUTE FUNCTION evt();
         CREATE EVENT TRIGGER \"B b\" ON ddl_command_end EXECUTE FUNCTION evt()"
    ))
    .expect("setup");
    let users = "event trigger a depends on function evt()\nevent trigger B b depends on function evt()";
    let e = expect_code(c.batch_execute("DROP FUNCTION evt()"), "2BP01");
    assert_eq!(detail_and_hint(&e), (Some(users), Some("Use DROP ... CASCADE to drop the dependent objects too.")));
    let e = expect_code(c.batch_execute("DROP SCHEMA public"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(format!("function evt() depends on schema public\n{users}").as_str()));
    let e = expect_code(c.batch_execute(&format!("ALTER EVENT TRIGGER a OWNER TO {role}")), "42501");
    assert_eq!(detail_and_hint(&e).1, Some("The owner of an event trigger must be a superuser."));
    c.batch_execute(&format!("SET ROLE {role}")).expect("set role");
    let e = expect_code(c.batch_execute("CREATE EVENT TRIGGER x ON login EXECUTE FUNCTION evt()"), "42501");
    assert_eq!(detail_and_hint(&e).1, Some("Must be superuser to create an event trigger."));
    c.batch_execute(&format!("RESET ROLE; DROP FUNCTION evt() CASCADE; DROP ROLE {role}")).expect("cleanup");
    assert_eq!(rows(&mut c, "SELECT count(*) FROM pg_event_trigger"), [["0"]]);
}

/// Only what stays behind is listed: not what goes with the schema's tables, nor what another
/// dropped schema holds.
#[test]
fn dropping_schemas_lists_only_outside_users_of_a_collation() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE SCHEMA s2;
         CREATE COLLATION s.ci (provider = icu, locale = 'und', deterministic = false);
         CREATE FUNCTION tf() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN new; END';
         CREATE TABLE s.t (y text);
         ALTER TABLE s.t ALTER y SET DEFAULT lower('X' COLLATE s.ci);
         CREATE TRIGGER tz BEFORE INSERT ON s.t FOR EACH ROW WHEN (new.y COLLATE s.ci > 'a') EXECUTE FUNCTION tf();
         CREATE TABLE o (q text COLLATE s.ci)",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    assert_eq!(
        detail_and_hint(&e).0,
        Some("collation s.ci depends on schema s\ncolumn q of table o depends on collation s.ci\ntable s.t depends on schema s")
    );
    c.batch_execute("CREATE TABLE s2.t (z text COLLATE s.ci); CREATE DOMAIN s2.d AS text CHECK (value COLLATE s.ci > 'a')").expect("s2");
    let e = expect_code(c.batch_execute("DROP SCHEMA s, s2"), "2BP01");
    let detail = detail_and_hint(&e).0.unwrap_or_default();
    assert!(detail.contains("column q of table o depends on collation s.ci"), "{detail}");
    assert!(!detail.contains("s2.t depends on collation") && !detail.contains("d_check"), "{detail}");
    c.batch_execute("DROP SCHEMA s, s2 CASCADE").expect("cascade");
    assert_eq!(
        rows(&mut c, "SELECT count(*) FROM pg_attribute WHERE attrelid = 'o'::regclass AND attnum > 0 AND NOT attisdropped"),
        [["0"]]
    );
}

/// A partition's index goes with the partitioned table's index, which is the one listed.
#[test]
fn dropping_a_collation_takes_partitioned_indexes_with_their_partitions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION s.ci (provider = icu, locale = 'und', deterministic = false);
         CREATE TABLE pt (a text, b int, c int) PARTITION BY LIST (b);
         CREATE TABLE pt1 PARTITION OF pt FOR VALUES IN (1) PARTITION BY LIST (c);
         CREATE TABLE pt11 PARTITION OF pt1 FOR VALUES IN (1);
         CREATE TABLE pt2 PARTITION OF pt FOR VALUES IN (2);
         CREATE INDEX pti ON pt (a COLLATE s.ci);
         CREATE INDEX own ON pt2 (lower(a) COLLATE s.ci)",
    )
    .expect("setup");
    let users = "index pti depends on collation s.ci\nindex own depends on collation s.ci";
    let e = expect_code(c.batch_execute("DROP COLLATION s.ci"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(users));
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(format!("collation s.ci depends on schema s\n{users}").as_str()));
    let left = "SELECT relname FROM pg_class WHERE relnamespace = 'public'::regnamespace ORDER BY 1";
    for drop in ["DROP COLLATION s.ci CASCADE", "DROP SCHEMA s CASCADE"] {
        c.batch_execute(&format!("BEGIN; {drop}")).expect(drop);
        assert_eq!(rows(&mut c, left), [["pt"], ["pt1"], ["pt11"], ["pt2"]], "{drop}");
        c.batch_execute("INSERT INTO pt VALUES ('x', 1, 1), ('x', 2, 1); ROLLBACK").expect("the partitions still work");
    }
}

/// What depends on a column that goes with a collation goes too, also through a generated column.
#[test]
fn dropping_a_collation_takes_what_reads_its_columns() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION s.ci (provider = icu, locale = 'und', deterministic = false);
         CREATE TABLE p (id int, a text COLLATE s.ci UNIQUE, g text COLLATE \"C\" GENERATED ALWAYS AS (a || 'x') STORED);
         CREATE TABLE f (x text COLLATE \"C\", y text COLLATE s.ci REFERENCES p (a));
         CREATE VIEW va AS SELECT a FROM p;
         CREATE VIEW vg AS SELECT g FROM p;
         CREATE POLICY po ON p USING (a = 'x')",
    )
    .expect("setup");
    let users = "column a of table p depends on collation s.ci\n\
                 column g of table p depends on column a of table p\n\
                 view vg depends on column g of table p\n\
                 view va depends on column a of table p\n\
                 policy po on table p depends on column a of table p\n\
                 column y of table f depends on collation s.ci";
    let e = expect_code(c.batch_execute("DROP COLLATION s.ci"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(users));
    let left =
        "SELECT c.relname, a.attname FROM pg_class c JOIN pg_attribute a ON a.attrelid = c.oid AND a.attnum > 0 AND NOT a.attisdropped
                WHERE c.relnamespace = 'public'::regnamespace ORDER BY 1, 2";
    for drop in ["DROP COLLATION s.ci CASCADE", "DROP SCHEMA s CASCADE"] {
        c.batch_execute(&format!("BEGIN; {drop}")).expect(drop);
        assert_eq!(rows(&mut c, left), [["f", "x"], ["p", "id"]], "{drop}");
        assert!(rows(&mut c, "SELECT polname::text FROM pg_policy").is_empty(), "{drop}");
        c.batch_execute("INSERT INTO p VALUES (1); INSERT INTO f VALUES ('x'); ROLLBACK").expect("the tables still work");
    }
}

/// What uses several of a schema's objects is listed once.
#[test]
fn dropping_a_schema_lists_each_user_once() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION s.ci (provider = icu, locale = 'und');
         CREATE TABLE s.t (a text COLLATE s.ci);
         CREATE VIEW w AS SELECT a FROM s.t",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    assert_eq!(
        detail_and_hint(&e).0,
        Some("collation s.ci depends on schema s\ntable s.t depends on schema s\nview w depends on table s.t")
    );
    c.batch_execute(
        "CREATE COLLATION s.late (provider = icu, locale = 'und');
         CREATE TABLE o (a text);
         CREATE INDEX oi ON o (a COLLATE s.ci, (a || a) COLLATE s.late)",
    )
    .expect("an index with two of the schema's collations");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    let detail = detail_and_hint(&e).0.unwrap_or_default();
    assert_eq!(detail.matches("index oi").count(), 1, "{detail}");
    assert!(detail.ends_with("collation s.late depends on schema s\nindex oi depends on collation s.late"), "{detail}");
}

/// A domain's default is a stored expression like a CHECK: what it names is a dependency.
#[test]
fn a_domain_default_depends_on_what_it_names() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE COLLATION ci (provider = icu, locale = 'und', deterministic = false);
         CREATE FUNCTION f() RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT ''x''::text';
         CREATE TYPE mood AS ENUM ('a', 'b');
         CREATE DOMAIN dd AS text;
         ALTER DOMAIN dd SET DEFAULT lower('X' COLLATE ci);
         CREATE DOMAIN df AS text DEFAULT f();
         CREATE DOMAIN dm AS mood DEFAULT 'a'::mood;
         CREATE TABLE t (id int, x dd)",
    )
    .expect("setup");
    let needs = "SELECT objid::regtype::text, pg_describe_object(refclassid, refobjid, refobjsubid) FROM pg_depend
                 WHERE classid = 'pg_type'::regclass AND deptype = 'n' AND refclassid <> 'pg_namespace'::regclass
                   AND objid IN ('dd'::regtype, 'df'::regtype, 'dm'::regtype) ORDER BY 1, 2";
    assert_eq!(rows(&mut c, needs), [["dd", "collation ci"], ["df", "function f()"], ["dm", "type mood"], ["dm", "type mood"]]);
    let e = expect_code(c.batch_execute("DROP COLLATION ci"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some("type dd depends on collation ci\ncolumn x of table t depends on type dd"));
    c.batch_execute("BEGIN; DROP COLLATION ci CASCADE; INSERT INTO t VALUES (1)").expect("the table still works");
    assert_eq!(rows(&mut c, "SELECT to_regtype('dd')::text, t::text FROM t"), [["NULL", "(1)"]]);
    c.batch_execute("ROLLBACK; ALTER DOMAIN dd DROP DEFAULT; DROP COLLATION ci").expect("no user is left");
}

/// `DROP OWNED` is not refused because of parts of what it drops itself, and lists what depends
/// on several of the role's objects once.
#[test]
fn drop_owned_ignores_parts_of_the_roles_types() {
    let (_db, mut c) = setup();
    let role = format!("coll_owner_{}", std::process::id());
    c.batch_execute(&format!(
        "CREATE ROLE {role};
         CREATE COLLATION theirs (provider = icu, locale = 'und');
         CREATE DOMAIN checked AS text CHECK (value COLLATE theirs > 'a');
         ALTER COLLATION theirs OWNER TO {role};
         ALTER DOMAIN checked OWNER TO {role}",
    ))
    .expect("setup");
    c.batch_execute(&format!("BEGIN; DROP OWNED BY {role}")).expect("the CHECK goes with its domain");
    assert_eq!(rows(&mut c, "SELECT to_regtype('checked')::text, to_regcollation('theirs')::text"), [["NULL", "NULL"]]);
    c.batch_execute(
        "ROLLBACK;
         ALTER DOMAIN checked SET DEFAULT lower('X' COLLATE theirs);
         CREATE TABLE o (q checked, z text COLLATE theirs, n int);
         CREATE VIEW ov AS SELECT q FROM o",
    )
    .expect("users of both");
    let e = expect_code(c.batch_execute(&format!("DROP OWNED BY {role}")), "2BP01");
    assert_eq!(message(&e), "cannot drop desired object(s) because other objects depend on them");
    let users = "column z of table o depends on collation theirs\n\
                 column q of table o depends on type checked\n\
                 view ov depends on column q of table o";
    assert_eq!(detail_and_hint(&e).0, Some(users));
    c.batch_execute(&format!("DROP OWNED BY {role} CASCADE; INSERT INTO o VALUES (1); DROP TABLE o; DROP ROLE {role}")).expect("cascade");
}

/// A schema's domain and the collation it has share their users.
#[test]
fn dropping_a_schema_lists_the_columns_of_its_domains_once() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION s.ci (provider = icu, locale = 'und');
         CREATE DOMAIN s.d AS text COLLATE s.ci;
         CREATE TABLE o (q s.d);
         CREATE VIEW w AS SELECT q FROM o;
         CREATE DOMAIN d2 AS s.d;
         CREATE TABLE o2 (z d2, zz s.d[], k text COLLATE s.ci, kk s.d COLLATE s.ci);
         CREATE TYPE co AS (a s.d, b text COLLATE s.ci)",
    )
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    let users = "collation s.ci depends on schema s\n\
                 column k of table o2 depends on collation s.ci\n\
                 column b of composite type co depends on collation s.ci\n\
                 type s.d depends on schema s\n\
                 column zz of table o2 depends on type s.d[]\n\
                 column q of table o depends on type s.d\n\
                 view w depends on column q of table o\n\
                 type d2 depends on type s.d\n\
                 column z of table o2 depends on type d2\n\
                 column kk of table o2 depends on type s.d\n\
                 column a of composite type co depends on type s.d";
    assert_eq!(detail_and_hint(&e).0, Some(users));
}

/// A view can read a column of its own row type: what it takes along is followed once.
#[test]
fn dropping_what_a_view_over_its_own_row_type_reads() {
    let (_db, mut c) = setup();
    let role = format!("loop_owner_{}", std::process::id());
    c.batch_execute(&format!(
        "CREATE ROLE {role};
         CREATE SCHEMA s;
         CREATE TABLE s.t (x int);
         CREATE VIEW v AS SELECT x FROM s.t;
         CREATE TABLE u (r v);
         CREATE OR REPLACE VIEW v AS SELECT x, (SELECT count(r) FROM u) AS n FROM s.t;
         CREATE SCHEMA s2;
         CREATE DOMAIN s2.d AS int;
         CREATE TABLE o (q s2.d);
         CREATE VIEW v2 AS SELECT q FROM o;
         CREATE TABLE u2 (r v2);
         CREATE OR REPLACE VIEW v2 AS SELECT q, (SELECT count(r) FROM u2) AS n FROM o;
         ALTER DOMAIN s2.d OWNER TO {role}",
    ))
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    let users = "table s.t depends on schema s\nview v depends on table s.t\ncolumn r of table u depends on type v";
    assert_eq!(detail_and_hint(&e).0, Some(users));
    let users = "column q of table o depends on type s2.d\nview v2 depends on column q of table o\ncolumn r of table u2 depends on type v2";
    let e = expect_code(c.batch_execute("DROP SCHEMA s2"), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(format!("type s2.d depends on schema s2\n{users}").as_str()));
    let e = expect_code(c.batch_execute(&format!("DROP OWNED BY {role}")), "2BP01");
    assert_eq!(detail_and_hint(&e).0, Some(users));
    c.batch_execute(&format!("DROP OWNED BY {role} CASCADE; DROP SCHEMA s, s2 CASCADE; DROP ROLE {role}")).expect("cascade");
    assert_eq!(rows(&mut c, "SELECT to_regclass('v')::text, to_regclass('v2')::text"), [["NULL", "NULL"]]);
}

/// An index or a CHECK goes with its column or domain, and is not listed next to it.
#[test]
fn parts_of_listed_columns_and_domains_are_not_listed() {
    let (_db, mut c) = setup();
    let role = format!("part_owner_{}", std::process::id());
    c.batch_execute(&format!(
        "CREATE ROLE {role};
         CREATE SCHEMA s;
         CREATE DOMAIN s.d AS text;
         CREATE COLLATION s.ci (provider = icu, locale = 'und');
         CREATE TABLE o (q s.d CHECK (q COLLATE s.ci > 'a'), z text);
         CREATE INDEX oi ON o (z, (q COLLATE s.ci));
         CREATE INDEX kept ON o (z COLLATE s.ci);
         CREATE DOMAIN d2 AS s.d CHECK (value COLLATE s.ci > 'a');
         ALTER DOMAIN s.d OWNER TO {role};
         ALTER COLLATION s.ci OWNER TO {role}",
    ))
    .expect("setup");
    let e = expect_code(c.batch_execute("DROP SCHEMA s"), "2BP01");
    let users = "type s.d depends on schema s\n\
                 column q of table o depends on type s.d\n\
                 type d2 depends on type s.d\n\
                 collation s.ci depends on schema s\n\
                 index kept depends on collation s.ci";
    assert_eq!(detail_and_hint(&e).0, Some(users));
    let e = expect_code(c.batch_execute(&format!("DROP OWNED BY {role}")), "2BP01");
    let users = "column q of table o depends on type s.d\n\
                 type d2 depends on type s.d\n\
                 index kept depends on collation s.ci";
    assert_eq!(detail_and_hint(&e).0, Some(users));
    for drop in ["DROP SCHEMA s CASCADE".to_owned(), format!("DROP OWNED BY {role} CASCADE")] {
        c.batch_execute(&format!("BEGIN; {drop}; INSERT INTO o VALUES ('z')")).expect(&drop);
        assert_eq!(rows(&mut c, "SELECT to_regclass('oi')::text, to_regclass('kept')::text, to_regtype('d2')::text"), [["NULL"; 3]]);
        c.batch_execute("ROLLBACK").expect("rollback");
    }
    c.batch_execute(&format!("DROP SCHEMA s CASCADE; DROP ROLE {role}")).expect("cleanup");
}

/// `DROP COLLATION a, b` reports the users of both, each once.
#[test]
fn dropping_several_collations_reports_all_their_users() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE COLLATION c1 (provider = icu, locale = 'und');
         CREATE COLLATION c2 (provider = icu, locale = 'und');
         CREATE COLLATION c3 (provider = icu, locale = 'und');
         CREATE TABLE t (a text COLLATE c1, b text COLLATE c2);
         CREATE TABLE u (x text COLLATE c2, y text COLLATE c1);
         CREATE VIEW v AS SELECT a, b FROM t",
    )
    .expect("setup");
    let several = "cannot drop desired object(s) because other objects depend on them";
    let both = "column b of table t depends on collation c2\n\
                column x of table u depends on collation c2\n\
                column a of table t depends on collation c1\n\
                view v depends on column a of table t\n\
                column y of table u depends on collation c1";
    let first = "column a of table t depends on collation c1\n\
                 view v depends on column a of table t\n\
                 column y of table u depends on collation c1";
    for (drop, error, detail) in [
        ("DROP COLLATION c1, c2", several, both),
        ("DROP COLLATION c3, c1", several, first),
        ("DROP COLLATION c1, c1", several, first),
        ("DROP COLLATION c1", "cannot drop collation c1 because other objects depend on it", first),
    ] {
        let e = expect_code(c.batch_execute(drop), "2BP01");
        assert_eq!((message(&e), detail_and_hint(&e).0), (error.to_owned(), Some(detail)), "{drop}");
    }
    c.batch_execute("DROP COLLATION c1, c2 CASCADE; DROP COLLATION c3, c3").expect("cascade");
    assert_eq!(
        rows(&mut c, "SELECT to_regclass('v')::text, count(*)::text FROM pg_collation WHERE collname IN ('c1', 'c2', 'c3')"),
        [["NULL", "0"]]
    );
}

/// `COLLATION FOR` with collations of `CREATE COLLATION`.
#[test]
fn collation_for_names_user_collations() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE COLLATION ci (provider = icu, locale = 'und');
         CREATE COLLATION s.other (provider = icu, locale = 'und');
         CREATE DOMAIN d AS text COLLATE s.other;
         CREATE TYPE co AS (x text COLLATE ci);
         CREATE TABLE t (a text COLLATE ci, b text COLLATE s.other, c text);
         INSERT INTO t VALUES ('a', 'b', 'c')",
    )
    .expect("setup");
    let named = "SELECT COLLATION FOR (a), COLLATION FOR (b), COLLATION FOR (a || c), COLLATION FOR (a || b),
                        COLLATION FOR (a || c COLLATE s.other), COLLATION FOR ('x'::d), COLLATION FOR ((ROW('a')::co).x) FROM t";
    assert_eq!(rows(&mut c, named), [["ci", "s.other", "ci", "NULL", "s.other", "s.other", "ci"]]);
    c.batch_execute("SET search_path = s, public").expect("search_path");
    assert_eq!(rows(&mut c, "SELECT COLLATION FOR (b) FROM t"), [["other"]]);
}
