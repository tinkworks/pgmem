//! json formatting, json vs jsonb operators, jsonpath, SQL/JSON and record conversion.

use crate::support::{expect_code, message, setup, text_value, texts};

fn one(c: &mut postgres::Client, sql: &str) -> String {
    text_value(c, sql).unwrap_or_else(|| "NULL".into())
}

#[test]
fn json_output_formats_like_postgres() {
    let (_db, mut c) = setup();
    assert_eq!(one(&mut c, "SELECT json_build_object('a', 1, 'b', 'two', 'c', NULL)"), r#"{"a" : 1, "b" : "two", "c" : null}"#);
    assert_eq!(one(&mut c, "SELECT json_build_array(1, 'a', NULL, 2.5)"), r#"[1, "a", null, 2.5]"#);
    assert_eq!(
        one(&mut c, "SELECT row_to_json(r) FROM (SELECT 1 AS id, 'x' AS name, NULL::int AS z) r"),
        r#"{"id":1,"name":"x","z":null}"#
    );
    assert_eq!(one(&mut c, "SELECT row_to_json(ROW(1, 'foo'))"), r#"{"f1":1,"f2":"foo"}"#);
    assert_eq!(
        one(&mut c, "SELECT json_agg(r) FROM (VALUES (1, 'a'), (2, 'b')) r(id, name)"),
        "[{\"id\":1,\"name\":\"a\"}, \n {\"id\":2,\"name\":\"b\"}]"
    );
    assert_eq!(one(&mut c, "SELECT json_object_agg(k, v ORDER BY k) FROM (VALUES ('b', 2), ('a', 1)) t(k, v)"), r#"{ "a" : 1, "b" : 2 }"#);
    assert_eq!(one(&mut c, "SELECT to_jsonb(r) FROM (SELECT 1 AS id, ARRAY['a'] AS tags) r"), r#"{"id": 1, "tags": ["a"]}"#);
    assert_eq!(one(&mut c, "SELECT to_jsonb('Infinity'::numeric)"), r#""Infinity""#);
    assert_eq!(one(&mut c, "SELECT '[1, 2.50, 1e2, -0]'::jsonb"), "[1, 2.50, 100, 0]");
    let e = expect_code(c.simple_query(r#"SELECT '"\u0000"'::jsonb"#), "22P05");
    assert_eq!(message(&e), "unsupported Unicode escape sequence");
    // An ordered aggregate sorts the group's input for the other aggregates too (PG 16+).
    assert_eq!(
        texts(&mut c, "SELECT jsonb_agg(x ORDER BY x), json_agg(x) FROM (VALUES (2), (1)) v(x)"),
        vec![vec![Some("[1, 2]".into()), Some("[1, 2]".into())]]
    );
}

#[test]
fn json_operators_return_source_text() {
    let (_db, mut c) = setup();
    let row = c.query_one(r#"SELECT '{"a": [1,  2]}'::json -> 'a', pg_typeof('{"a": 1}'::json -> 'a')::text"#, &[]).expect("query");
    assert_eq!(row.get::<_, serde_json::Value>(0), serde_json::json!([1, 2]));
    assert_eq!(row.get::<_, String>(1), "json");
    assert_eq!(one(&mut c, r#"SELECT '{"a": [1,  2]}'::json -> 'a'"#), "[1,  2]");
    assert_eq!(
        texts(&mut c, "SELECT * FROM json_array_elements('[true, [1]]')"),
        vec![vec![Some("true".into())], vec![Some("[1]".into())]]
    );
    assert_eq!(one(&mut c, r#"SELECT ('{"a": {"b": 5}}'::jsonb)['a']['b']"#), "5");
    let e = expect_code(c.simple_query("SELECT * FROM jsonb_array_elements('{\"a\": 1}')"), "22023");
    assert_eq!(message(&e), "cannot extract elements from an object");
}

#[test]
fn jsonpath_queries_and_canonical_text() {
    let (_db, mut c) = setup();
    assert_eq!(one(&mut c, "SELECT '$.a ? (@ > 0 && @ < 5 || @ == 10)'::jsonpath"), r#"$."a"?(@ > 0 && @ < 5 || @ == 10)"#);
    assert_eq!(one(&mut c, "SELECT '$.a + 2 * (3 - $.b)'::jsonpath"), r#"($."a" + 2 * (3 - $."b"))"#);
    assert_eq!(
        texts(
            &mut c,
            r#"SELECT '{"a": 1}'::jsonb @? '$.a ? (@ > 0)', '{"a": 1}'::jsonb @@ '$.a == 1', jsonb_path_query_array('{"a": [1, 2, 3]}', '$.a[*] ? (@ > 1)'), jsonb_path_query_first('{"a": [1, 2]}', '$.a[last]')"#
        ),
        vec![vec![Some("t".into()), Some("t".into()), Some("[2, 3]".into()), Some("2".into())]]
    );
    assert_eq!(
        texts(&mut c, r#"SELECT * FROM jsonb_path_query('{"x": [1, 5, 9]}', '$.x[*] ? (@ >= $min)', '{"min": 5}')"#),
        vec![vec![Some("5".into())], vec![Some("9".into())]]
    );
    let e = expect_code(c.simple_query(r#"SELECT jsonb_path_query_first('{"a": 1}', 'strict $.b')"#), "2203A");
    assert_eq!(message(&e), "JSON object does not contain key \"b\"");
    let e = expect_code(c.simple_query("SELECT '@.a'::jsonpath"), "42601");
    assert_eq!(message(&e), "@ is not allowed in root expressions");
}

#[test]
fn jsonpath_datetime() {
    let (_db, mut c) = setup();
    c.batch_execute("SET timezone = 'America/New_York'").expect("timezone");
    let mut first = |doc: &str, path: &str| one(&mut c, &format!("SELECT jsonb_path_query('{doc}', '{path}')"));
    assert_eq!(first(r#""2026-06-01""#, "$.datetime()"), r#""2026-06-01""#);
    assert_eq!(first(r#""12:30""#, r#"$.datetime("HH24:MI")"#), r#""12:30:00""#);
    assert_eq!(first(r#""2026-06-01 12:30:00+02""#, "$.datetime()"), r#""2026-06-01T12:30:00+02:00""#);
    assert_eq!(first(r#""2026-06-01 12:30:00+02""#, "$.datetime().type()"), r#""timestamp with time zone""#);
    let e = expect_code(c.simple_query(r#"SELECT jsonb_path_query('"2026"', '$.datetime("yyyy_")', '{}', true)"#), "22007");
    assert_eq!(message(&e), "invalid datetime format separator: \"_\"");

    // A date filter, and one that needs the session's time zone.
    let events = r#"'[{"at": "2026-06-01"}, {"at": "2026-06-03"}]'"#;
    let before = |f: &str, t: &str| format!(r#"SELECT {f}({events}, '$[*].at ? (@.datetime() < "{t}".datetime())')"#);
    assert_eq!(one(&mut c, &before("jsonb_path_query_array", "2026-06-02")), r#"["2026-06-01"]"#);
    let e = expect_code(c.simple_query(&before("jsonb_path_query_array", "2026-06-01 04:00:01+00")), "0A000");
    assert_eq!(message(&e), "cannot convert value from date to timestamptz without time zone usage");
    assert_eq!(one(&mut c, &before("jsonb_path_query_array_tz", "2026-06-01 04:00:01+00")), r#"["2026-06-01"]"#);
    assert_eq!(one(&mut c, &before("jsonb_path_query_array_tz", "2026-06-01 04:00:00+00")), "[]");
}

#[test]
fn sql_json_functions() {
    let (_db, mut c) = setup();
    assert_eq!(
        texts(
            &mut c,
            r#"SELECT '{"a": 1}' IS JSON, '[1]' IS JSON ARRAY, '{"a": 1}' IS JSON SCALAR, 'abc' IS JSON, '{"a": 1, "a": 2}' IS JSON WITH UNIQUE KEYS"#
        ),
        vec![vec![Some("t".into()), Some("t".into()), Some("f".into()), Some("f".into()), Some("f".into())]]
    );
    assert_eq!(
        texts(&mut c, "SELECT JSON_OBJECT('a' VALUE 1, 'b' : 2), JSON_ARRAY(1, 'x', NULL), JSON_ARRAY(1, NULL NULL ON NULL)"),
        vec![vec![Some(r#"{"a" : 1, "b" : 2}"#.into()), Some(r#"[1, "x"]"#.into()), Some("[1, null]".into())]]
    );
    assert_eq!(
        texts(
            &mut c,
            r#"SELECT JSON_VALUE(jsonb '{"a": 42}', '$.a' RETURNING int), JSON_VALUE(jsonb '{"a": "x"}', '$.a' RETURNING int DEFAULT -1 ON ERROR), JSON_VALUE(jsonb '{"a": "x"}', '$.b' DEFAULT 'none' ON EMPTY), JSON_QUERY(jsonb '{"a": [1, 2]}', '$.a[*]' WITH WRAPPER), JSON_EXISTS(jsonb '{"a": [1, 2]}', '$.a[1]')"#
        ),
        vec![vec![Some("42".into()), Some("-1".into()), Some("none".into()), Some("[1, 2]".into()), Some("t".into())]]
    );
    let e = expect_code(c.simple_query(r#"SELECT JSON_VALUE(jsonb '{"a": [1]}', '$.a' ERROR ON ERROR)"#), "2203F");
    assert_eq!(message(&e), "JSON path expression in JSON_VALUE must return single scalar item");
    assert_eq!(
        texts(
            &mut c,
            r#"SELECT * FROM JSON_TABLE(jsonb '{"items": [{"x": 1, "t": [1, 2]}, {"x": 2}]}', '$.items[*]' COLUMNS (ord FOR ORDINALITY, x int PATH '$.x', NESTED PATH '$.t[*]' COLUMNS (tv int PATH '$'))) jt"#
        ),
        vec![
            vec![Some("1".into()), Some("1".into()), Some("1".into())],
            vec![Some("1".into()), Some("1".into()), Some("2".into())],
            vec![Some("2".into()), Some("2".into()), None],
        ]
    );
}

#[test]
fn json_records() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE person AS (name text, age int, tags text[])").expect("type");
    assert_eq!(
        texts(&mut c, r#"SELECT * FROM json_populate_record(NULL::person, '{"name": "Ann", "age": 30, "tags": ["x", "y"], "extra": 1}')"#),
        vec![vec![Some("Ann".into()), Some("30".into()), Some("{x,y}".into())]]
    );
    assert_eq!(
        texts(&mut c, r#"SELECT * FROM json_to_recordset('[{"a": 1}, {"a": 2, "b": true}]') AS t(a int, b bool)"#),
        vec![vec![Some("1".into()), None], vec![Some("2".into()), Some("t".into())]]
    );
    let e = expect_code(c.simple_query(r#"SELECT * FROM jsonb_populate_record(NULL::person, '{"age": "old"}')"#), "22P02");
    assert_eq!(message(&e), "invalid input syntax for type integer: \"old\"");
    assert_eq!(
        texts(
            &mut c,
            r#"SELECT jsonb_set_lax('{"a": 1, "b": 2}', '{a}', NULL, true, 'delete_key'), jsonb_insert('{"a": [0, 1, 2]}', '{a,1}', '"new"', true)"#
        ),
        vec![vec![Some(r#"{"b": 2}"#.into()), Some(r#"{"a": [0, 1, "new", 2]}"#.into())]]
    );
}

/// The corpus records neither an error's detail nor its hint.
#[test]
fn json_that_fills_no_array_says_where() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN ints AS int[]; CREATE TYPE holder AS (x int[], y ints)").expect("types");
    let dimensions = Some("Multidimensional arrays must have sub-arrays with matching dimensions.");
    for (doc, detail, hint) in [
        (r#"{"x": 1}"#, None, Some(r#"See the value of key "x"."#)),
        (r#"{"y": {"a": 1}}"#, None, Some(r#"See the value of key "y"."#)),
        (r#"{"x": [[1, 2], 3]}"#, None, Some(r#"See the array element [1] of key "x"."#)),
        (r#"{"y": [[[1]], [2]]}"#, None, Some(r#"See the array element [1][0] of key "y"."#)),
        (r#"{"x": [[1, 2], [3]]}"#, dimensions, None),
    ] {
        for call in [
            format!("SELECT * FROM jsonb_populate_record(NULL::holder, '{doc}')"),
            format!("SELECT JSON_QUERY('{doc}', '$' RETURNING holder ERROR ON ERROR)"),
        ] {
            let e = c.simple_query(&call).expect_err(&call);
            let e = e.as_db_error().expect(&call);
            assert_eq!((e.code().code(), e.detail(), e.hint()), ("22P02", detail, hint), "{call}");
        }
    }
    let e = c.simple_query("SELECT JSON_QUERY('[[1], 2]', '$' RETURNING int[] ERROR ON ERROR)").expect_err("not an array");
    assert_eq!(e.as_db_error().and_then(|e| e.hint()), Some("See the array element [1]."));
}

/// The corpus does not record an error's detail.
#[test]
fn a_jsonb_default_that_does_not_fit_says_why() {
    let (_db, mut c) = setup();
    for (call, detail) in [
        (r#"JSON_VALUE('{}', '$.a' RETURNING int DEFAULT '"x"'::jsonb ON EMPTY)"#, r#"invalid input syntax for type integer: "x""#),
        ("JSON_VALUE('{}', '$.a' RETURNING int[] DEFAULT '[1,2]'::jsonb ON EMPTY)", r#"malformed array literal: "[1, 2]""#),
        (r#"JSON_QUERY('{}', '$.a' RETURNING int DEFAULT '"5"'::jsonb ON EMPTY)"#, r#"invalid input syntax for type integer: ""5"""#),
        (r#"JSON_QUERY('{}', '$.a' RETURNING int[] DEFAULT '"x"'::jsonb ON EMPTY)"#, "expected JSON array"),
        ("JSON_VALUE('{}', '$.a' RETURNING date DEFAULT true ON EMPTY)", r#"invalid input syntax for type date: "false""#),
    ] {
        let e = c.simple_query(&format!("SELECT {call}")).expect_err(call);
        let e = e.as_db_error().expect(call);
        assert_eq!((e.code().code(), e.detail()), ("42804", Some(detail)), "{call}");
    }
}
