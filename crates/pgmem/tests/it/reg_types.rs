//! The `reg*` types as types: their comparisons (which are `oid`'s), their common types, and
//! `regoper`, `regoperator`, `regcollation`, `regconfig` and `regdictionary`.

use crate::support::{setup, text_value, texts};
use postgres::Client;

fn row(c: &mut Client, sql: &str) -> Vec<String> {
    texts(c, sql).remove(0).into_iter().map(|v| v.unwrap_or_else(|| "NULL".to_owned())).collect()
}

/// The SQLSTATE and message `sql` fails with.
fn error(c: &mut Client, sql: &str) -> (String, String) {
    let e = c.batch_execute(sql).expect_err(sql);
    let db = e.as_db_error().unwrap_or_else(|| panic!("{sql}: {e}"));
    (db.code().code().to_owned(), db.message().to_owned())
}

#[test]
fn comparisons_deparse_as_oid_comparisons() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE t (id int); CREATE TABLE x (e regclass, y regtype, o oid, i int, CONSTRAINT ck CHECK (e <> 't'::regclass));
         CREATE VIEW v AS SELECT e <> 't'::regclass AS a, e = o AS b, i = e AS c, e = y AS d, e IS DISTINCT FROM 't'::regclass AS f, e IN ('t', 'x') AS g,
             o IN (1, 2) AS h, CASE e WHEN 't'::regclass THEN 1 END AS i, nullif(e, 't'::regclass) AS j, e BETWEEN 't'::regclass AND 5 AS k,
             coalesce(e, 't') AS l, max(e) OVER () AS m, e = ANY (ARRAY['t']::regclass[]) AS n FROM x",
    )
    .expect("setup");
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_constraintdef(oid) FROM pg_constraint WHERE conname = 'ck'").as_deref(),
        Some("CHECK (((e)::oid <> ('t'::regclass)::oid))")
    );
    let want = [
        " SELECT ((e)::oid <> ('t'::regclass)::oid) AS a,",
        "    ((e)::oid = o) AS b,",
        "    ((i)::oid = (e)::oid) AS c,",
        "    ((e)::oid = (y)::oid) AS d,",
        "    ((e)::oid IS DISTINCT FROM ('t'::regclass)::oid) AS f,",
        "    ((e)::oid = ANY ((ARRAY['t'::regclass, 'x'::regclass])::oid[])) AS g,",
        "    (o = ANY (ARRAY[(1)::oid, (2)::oid])) AS h,",
        "        CASE e",
        "            WHEN 't'::regclass THEN 1",
        "            ELSE NULL::integer",
        "        END AS i,",
        "    NULLIF((e)::oid, ('t'::regclass)::oid) AS j,",
        "    (((e)::oid >= ('t'::regclass)::oid) AND ((e)::oid <= (5)::oid)) AS k,",
        "    COALESCE(e, 't'::regclass) AS l,",
        "    max((e)::oid) OVER () AS m,",
        "    ((e)::oid = ANY ((ARRAY['t'::regclass])::oid[])) AS n",
        "   FROM x;",
    ];
    assert_eq!(text_value(&mut c, "SELECT pg_get_viewdef('v'::regclass)"), Some(want.join("\n")));
    let types = "SELECT string_agg(format_type(atttypid, -1), ',' ORDER BY attnum) FROM pg_attribute WHERE attrelid = 'v'::regclass AND attname IN ('j', 'l', 'm')";
    assert_eq!(text_value(&mut c, types).as_deref(), Some("oid,regclass,oid"));
}

#[test]
fn an_untyped_literal_compared_with_a_reg_value_is_an_oid() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE x (e regclass); INSERT INTO x VALUES ('x')").expect("setup");
    let bad = ("22P02".to_owned(), "invalid input syntax for type oid: \"x\"".to_owned());
    for sql in ["SELECT 1 FROM x WHERE e = 'x'", "SELECT 1 FROM x WHERE e IN ('x')", "SELECT 1 FROM x WHERE e = ANY ('{x}')"] {
        assert_eq!(error(&mut c, sql), bad, "{sql}");
    }
    assert_eq!(row(&mut c, "SELECT count(*) FROM x WHERE e IN ('x', 'pg_class')"), ["1"]);
    assert_eq!(error(&mut c, "SELECT 'x'::regclass::regtype").0, "42846");
    assert_eq!(
        row(&mut c, "SELECT pg_typeof(coalesce(e, 1::oid)), pg_typeof(coalesce(1::oid, e)), pg_typeof(coalesce(1, e)) FROM x"),
        ["regclass", "oid", "regclass"]
    );
    // A name that finds nothing fails even where no row needs it.
    assert_eq!(error(&mut c, "SELECT 1 WHERE false AND 'nope'::regclass IS NULL").0, "42P01");
}

#[test]
fn operators_by_name_and_operand_types() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(
            &mut c,
            "SELECT '=(int4,int4)'::regoperator, '=(int4,int4)'::regoperator::oid, 'pg_catalog.||/'::regoper, '-(none,int4)'::regoperator, 96::regoper, 0::regoper, 99999::regoperator"
        ),
        ["=(integer,integer)", "96", "||/", "-(NONE,integer)", "pg_catalog.=", "0", "99999"]
    );
    assert_eq!(
        row(
            &mut c,
            "SELECT to_regoper('='), to_regoper('||/'), to_regoperator('=(int4,int4)'), to_regoperator('=(int4)'), pg_typeof(to_regoper('='))"
        ),
        ["NULL", "||/", "=(integer,integer)", "NULL", "regoper"]
    );
    for (sql, code, message) in [
        ("'='::regoper", "42725", "more than one operator named ="),
        ("'nope'::regoper", "42883", "operator does not exist: nope"),
        ("'=(int4,point)'::regoperator", "42883", "operator does not exist: =(int4,point)"),
        ("'=(int4)'::regoperator", "42P02", "missing argument"),
        ("'=(int4,int4,int4)'::regoperator", "54023", "too many arguments"),
        ("'='::regoperator", "22P02", "expected a left parenthesis"),
    ] {
        assert_eq!(error(&mut c, &format!("SELECT {sql}")), (code.to_owned(), message.to_owned()), "{sql}");
    }
}

#[test]
fn collations_and_text_search_objects_by_name() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(
            &mut c,
            "SELECT '\"C\"'::regcollation, 'default'::regcollation, 951::regcollation, '-'::regcollation, 'english'::regconfig, 'simple'::regconfig::oid, 'pg_catalog.simple'::regdictionary, 'english_stem'::regdictionary, 3748::regconfig"
        ),
        ["\"C\"", "\"default\"", "\"POSIX\"", "-", "english", "3748", "simple", "english_stem", "simple"]
    );
    assert_eq!(row(&mut c, "SELECT to_regcollation('\"C\"'), to_regcollation('nope')"), ["\"C\"", "NULL"]);
    for (sql, code, message) in [
        ("'C'::regcollation", "42704", "collation \"c\" for encoding \"UTF8\" does not exist"),
        ("'nope'::regconfig", "42704", "text search configuration \"nope\" does not exist"),
        ("'nope.simple'::regdictionary", "42704", "text search dictionary \"nope.simple\" does not exist"),
        ("'a.b.c.d'::regconfig", "42601", "improper qualified name (too many dotted names): a.b.c.d"),
    ] {
        assert_eq!(error(&mut c, &format!("SELECT {sql}")), (code.to_owned(), message.to_owned()), "{sql}");
    }
}

/// The `to_reg*` functions answer NULL for a name that finds nothing or is not a name, but fail, as
/// the types' input does, for one of too many parts or in another database (#435).
#[test]
fn names_of_too_many_parts_or_in_another_database_fail() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA app; CREATE TABLE app.a (i int4); CREATE FUNCTION app.f(int4) RETURNS int4 LANGUAGE sql AS 'SELECT $1'")
        .expect("setup");
    for (kind, name, args) in [
        ("regtype", "a", ""),
        ("regproc", "f", ""),
        ("regprocedure", "f", "(int4)"),
        ("regoper", "+", ""),
        ("regoperator", "+", "(int4,int4)"),
        ("regcollation", "a", ""),
    ] {
        for (path, code, message) in [
            ("x.y.z", "42601", "improper qualified name (too many dotted names)"),
            ("otherdb.app", "0A000", "cross-database references are not implemented"),
        ] {
            let expected = (code.to_owned(), format!("{message}: {path}.{name}"));
            for sql in [format!("SELECT to_{kind}('{path}.{name}{args}')"), format!("SELECT '{path}.{name}{args}'::{kind}")] {
                assert_eq!(error(&mut c, &sql), expected, "{sql}");
            }
        }
    }
    for (name, code, message) in [
        ("a.b.c.d", "42601", "improper relation name (too many dotted names): a.b.c.d"),
        ("otherdb.app.a", "0A000", "cross-database references are not implemented: \"otherdb.app.a\""),
        ("otherdb.nope.a", "0A000", "cross-database references are not implemented: \"otherdb.nope.a\""),
    ] {
        for sql in [format!("SELECT to_regclass('{name}')"), format!("SELECT '{name}'::regclass"), format!("SELECT nextval('{name}')")] {
            assert_eq!(error(&mut c, &sql), (code.to_owned(), message.to_owned()), "{sql}");
        }
    }
    // An argument's type is a name like any other.
    assert_eq!(
        error(&mut c, "SELECT to_regprocedure('lower(a.b.c.d)')"),
        ("42601".to_owned(), "improper qualified name (too many dotted names): a.b.c.d".to_owned())
    );
    let nulls = "SELECT to_regclass(''), to_regclass('.a'), to_regclass('a.'), to_regclass('nope.a'), to_regclass('12345678901234'),
                        to_regtype('nope.a'), to_regnamespace('a.b'), to_regrole('a.b'), to_regproc('sum'), to_regprocedure('lower')";
    assert_eq!(row(&mut c, nulls), ["NULL"; 10]);
}

#[test]
fn a_name_may_start_with_the_sessions_database() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA app; CREATE TABLE app.a (i int4); CREATE FUNCTION app.f(int4) RETURNS int4 LANGUAGE sql AS 'SELECT $1'")
        .expect("setup");
    let db = text_value(&mut c, "SELECT quote_ident(current_database())").expect("a database");
    let sql = format!(
        "SELECT to_regclass('{db}.app.a'), '{db}.pg_catalog.pg_class'::regclass, to_regtype('{db}.app.a'), to_regtype('{db}.pg_catalog.int4'),
                to_regproc('{db}.app.f'), to_regprocedure('{db}.pg_catalog.lower(text)'), to_regoperator('{db}.pg_catalog.+(int4,int4)')"
    );
    assert_eq!(row(&mut c, &sql), ["app.a", "pg_class", "app.a", "integer", "app.f", "lower(text)", "+(integer,integer)"]);
}

#[test]
fn the_types_store_and_read_like_the_others() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE r (a regoper, b regoperator, c regcollation, d regconfig, e regdictionary, f regoperator[], g regclass);
         INSERT INTO r VALUES ('||/', '=(int4,int4)', '\"C\"', 'english', 'simple', '{\"=(int4,int4)\"}', 'r');
         CREATE VIEW v AS SELECT 'simple'::regconfig AS a, '\"C\"'::regcollation AS b, '=(int4,int4)'::regoperator AS c",
    )
    .expect("setup");
    assert_eq!(
        row(&mut c, "SELECT * FROM r"),
        ["||/", "=(integer,integer)", "\"C\"", "english", "simple", "{\"=(integer,integer)\"}", "r"]
    );
    assert_eq!(
        text_value(&mut c, "SELECT pg_get_viewdef('v'::regclass)").as_deref(),
        Some(" SELECT 'simple'::regconfig AS a,\n    '\"C\"'::regcollation AS b,\n    '=(integer,integer)'::regoperator AS c;")
    );
    assert_eq!(
        row(
            &mut c,
            "SELECT string_agg(typname || ':' || oid || ':' || typarray, ' ' ORDER BY oid) FROM pg_type WHERE typname IN ('regoper', 'regoperator', 'regcollation', 'regconfig', 'regdictionary')"
        ),
        ["regoper:2203:2208 regoperator:2204:2209 regconfig:3734:3735 regdictionary:3769:3770 regcollation:4191:4192"]
    );
    // Names arrive through COPY as well.
    {
        use std::io::Write as _;
        let mut w = c.copy_in("COPY r (b, d, g) FROM STDIN").expect("copy");
        w.write_all(b"+(int4,int4)\tsimple\tpg_class\n").expect("write");
        w.finish().expect("finish");
    }
    assert_eq!(row(&mut c, "SELECT b, d, g FROM r WHERE a IS NULL"), ["+(integer,integer)", "simple", "pg_class"]);
}
