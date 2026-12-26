//! Full-text search in an application's schema: `tsvector` / `tsquery` columns, expression
//! indexes, generated columns, and both wire formats.

use crate::support::{expect_code, message, setup, texts};
use postgres::types::{FromSql, IsNull, ToSql, Type, to_sql_checked};

type Error = Box<dyn std::error::Error + Sync + Send>;

/// A value as its bytes in binary format.
#[derive(Debug, PartialEq)]
struct Raw(Vec<u8>);

impl<'a> FromSql<'a> for Raw {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Raw, Error> {
        Ok(Raw(raw.to_vec()))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

impl ToSql for Raw {
    fn to_sql(&self, _: &Type, out: &mut postgres::types::private::BytesMut) -> Result<IsNull, Error> {
        out.extend_from_slice(&self.0);
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

fn rows(c: &mut postgres::Client, sql: &str) -> Vec<Vec<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()).collect()
}

/// The schema of issue #160.
#[test]
fn indexed_and_generated_documents() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE doc (id serial PRIMARY KEY, title text, body text,
             search tsvector GENERATED ALWAYS AS (setweight(to_tsvector('english', coalesce(title, '')), 'A')
                 || setweight(to_tsvector('english', coalesce(body, '')), 'B')) STORED);
         CREATE INDEX ON doc USING gin (to_tsvector('english', body));
         CREATE INDEX ON doc USING gin (search);
         INSERT INTO doc (title, body) VALUES
             ('Rust', 'A systems language for running fast programs'),
             ('Running shoes', 'Shoes that are made for long distances'),
             ('Gardening', NULL)",
    )
    .expect("schema");
    assert_eq!(
        rows(&mut c, "SELECT indexdef FROM pg_indexes WHERE tablename = 'doc' ORDER BY indexname"),
        [
            ["CREATE UNIQUE INDEX doc_pkey ON public.doc USING btree (id)"],
            ["CREATE INDEX doc_search_idx ON public.doc USING gin (search)"],
            ["CREATE INDEX doc_to_tsvector_idx ON public.doc USING gin (to_tsvector('english'::regconfig, body))"],
        ]
    );
    assert_eq!(
        rows(
            &mut c,
            "SELECT title, ts_rank(search, q)::text FROM doc, websearch_to_tsquery('english', 'run or shoes -garden') q
             WHERE search @@ q ORDER BY ts_rank(search, q) DESC"
        ),
        [["Running shoes", "0.42554894"], ["Rust", "0.081056945"]]
    );
    c.execute("UPDATE doc SET body = 'Run around the garden' WHERE title = 'Gardening'", &[]).expect("update");
    assert_eq!(rows(&mut c, "SELECT search FROM doc WHERE title = 'Gardening'"), [["'around':3B 'garden':1A,5B 'run':2B"]]);
    let found = c.query("SELECT title FROM doc WHERE to_tsvector('english', body) @@ plainto_tsquery('english', $1)", &[&"the garden"]);
    assert_eq!(found.expect("search").iter().map(|r| r.get::<_, String>(0)).collect::<Vec<_>>(), ["Gardening"]);
}

/// With the default configuration `to_tsvector` is stable: a setting changes what it returns.
#[test]
fn the_default_configuration_is_not_immutable() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE doc (lang text, config regconfig, body text)").expect("table");
    for (sql, text) in [
        ("CREATE INDEX ON doc USING gin (to_tsvector(body))", "functions in index expression must be marked IMMUTABLE"),
        ("CREATE INDEX ON doc (body) WHERE body @@ 'x'", "functions in index predicate must be marked IMMUTABLE"),
        ("ALTER TABLE doc ADD t tsvector GENERATED ALWAYS AS (to_tsvector(body)) STORED", "generation expression is not immutable"),
        ("CREATE INDEX ON doc USING gin (to_tsvector(lang::regconfig, body))", "functions in index expression must be marked IMMUTABLE"),
        (
            "CREATE INDEX ON doc USING gin (to_tsvector(get_current_ts_config(), body))",
            "functions in index expression must be marked IMMUTABLE",
        ),
        ("CREATE INDEX ON doc (body) WHERE lang::regconfig = config", "functions in index predicate must be marked IMMUTABLE"),
        (
            "ALTER TABLE doc ADD t tsvector GENERATED ALWAYS AS (to_tsvector(lang::regconfig, body)) STORED",
            "generation expression is not immutable",
        ),
    ] {
        assert_eq!(message(&expect_code(c.batch_execute(sql), "42P17")), text);
    }
    c.batch_execute("CREATE INDEX ON doc USING gin (to_tsvector(config, body))").expect("a regconfig column");
    c.batch_execute("SET default_text_search_config = 'simple'").expect("set");
    assert_eq!(rows(&mut c, "SELECT to_tsvector('The Cats'), 'cats' @@ 'cat'"), [["'cats':2 'the':1", "f"]]);
    c.batch_execute("SET default_text_search_config = 'english'").expect("set");
    assert_eq!(rows(&mut c, "SELECT to_tsvector('The Cats'), 'cats' @@ 'cat'"), [["'cat':2", "t"]]);
}

/// An untyped argument prefers a user function that takes a string over a builtin that does not.
#[test]
fn user_functions_named_like_builtins() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION strip(t text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT btrim(t)';
         CREATE FUNCTION ts_delete(a text, b text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT a || b'",
    )
    .expect("functions");
    assert_eq!(rows(&mut c, "SELECT strip('  a b  '), strip('b a'::tsvector), pg_catalog.strip('b a')"), [["a b", "'a' 'b'", "'a' 'b'"]]);
    assert_eq!(rows(&mut c, "SELECT ts_delete('a', 'b'), ts_delete('a'::tsvector, 'b')"), [["ab", "'a'"]]);
    let stmt = c.prepare("SELECT strip($1)").expect("prepare");
    assert_eq!((stmt.params(), stmt.columns()[0].type_()), (&[Type::TEXT][..], &Type::TEXT));
    assert_eq!(c.query_one(&stmt, &[&" x "]).expect("query").get::<_, &str>(0), "x");
    c.batch_execute("CREATE TABLE t (a text DEFAULT strip(' x '))").expect("table");
    assert_eq!(rows(&mut c, "INSERT INTO t DEFAULT VALUES RETURNING a"), [["x"]]);
    assert_eq!(rows(&mut c, "SELECT pg_get_expr(adbin, adrelid) FROM pg_attrdef WHERE adrelid = 't'::regclass"), [["strip(' x '::text)"]]);
}

#[test]
fn user_functions_named_like_set_returning_builtins() {
    let (_db, mut c) = setup();
    let builtin = "SELECT count(*)::text, (SELECT count(*)::text FROM ts_token_type('default')) FROM ts_parse('default', 'a b')";
    let missing = c.simple_query("SELECT ts_parse('a')").expect_err("no such function");
    let missing = missing.as_db_error().expect("database error");
    assert_eq!((missing.code().code(), missing.message()), ("42883", "function ts_parse(unknown) does not exist"));
    // An argument the builtin does not take.
    c.batch_execute(
        "CREATE FUNCTION ts_parse(v text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT upper(v)';
         CREATE FUNCTION ts_parse(v jsonb, k text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT v->>k'",
    )
    .expect("functions");
    assert_eq!(rows(&mut c, "SELECT ts_parse('a'), public.ts_parse('b'), ts_parse('{\"a\":\"b\"}'::jsonb, 'a')"), [["A", "B", "b"]]);
    assert_eq!(rows(&mut c, "SELECT x, y FROM ts_parse('a') x, public.ts_parse('{\"a\":\"b\"}'::jsonb, 'a') y"), [["A", "b"]]);
    let stmt = c.prepare("SELECT ts_parse($1)").expect("prepare");
    assert_eq!((stmt.params(), stmt.columns()[0].type_()), (&[Type::TEXT][..], &Type::TEXT));
    // An integer converts to the builtin's oid, but matches the user's function exactly.
    c.batch_execute("CREATE FUNCTION ts_token_type(v int) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT ''user '' || v'")
        .expect("function");
    assert_eq!(rows(&mut c, "SELECT ts_token_type(1), x FROM ts_token_type(2) x"), [["user 1", "user 2"]]);
    // The builtins still take their own calls.
    assert_eq!(rows(&mut c, builtin), [["3", "23"]]);
    assert_eq!(rows(&mut c, "SELECT count(*)::text FROM ts_token_type(3722::oid)"), [["23"]]);
    c.batch_execute(
        "CREATE VIEW v AS SELECT ts_parse('a') AS a, ts_token_type(1) AS b; CREATE VIEW w AS SELECT tokid FROM ts_parse('default', 'a b')",
    )
    .expect("views");
    assert_eq!(
        rows(&mut c, "SELECT pg_get_viewdef('v'), pg_get_viewdef('w')"),
        [[
            " SELECT ts_parse('a'::text) AS a,\n    ts_token_type(1) AS b;",
            " SELECT tokid\n   FROM ts_parse('default'::text, 'a b'::text) ts_parse(tokid, token);"
        ]]
    );
    assert_eq!(rows(&mut c, "SELECT a, b FROM v"), [["A", "user 1"]]);
}

#[test]
fn schema_qualified_calls_in_from_reach_user_functions() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA util;
         CREATE FUNCTION util.ts_parse(v text, fmt text) RETURNS timestamp LANGUAGE sql IMMUTABLE
           AS 'SELECT to_timestamp(v, fmt)::timestamp';
         CREATE FUNCTION util.ts_token_type(v text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT upper(v)';
         CREATE FUNCTION util.unnest(v tsvector) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT ''user ''::text || v::text';
         CREATE FUNCTION util.generate_series(a int, b int) RETURNS SETOF int LANGUAGE sql IMMUTABLE AS 'SELECT a * b';
         CREATE FUNCTION util.jsonb_array_elements(v jsonb) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT ''user ''::text || v::text'",
    )
    .expect("functions");
    // The user's functions take exactly the builtins' arguments.
    let parsed = [["2026-01-02 00:00:00"]];
    assert_eq!(rows(&mut c, "SELECT util.ts_parse('2026-01-02', 'YYYY-MM-DD')::text"), parsed);
    assert_eq!(rows(&mut c, "SELECT x::text FROM util.ts_parse('2026-01-02', 'YYYY-MM-DD') x"), parsed);
    assert_eq!(rows(&mut c, "SELECT x FROM util.ts_token_type('default') x"), [["DEFAULT"]]);
    assert_eq!(rows(&mut c, "SELECT x FROM util.unnest('a'::tsvector) x"), [["user 'a'"]]);
    assert_eq!(rows(&mut c, "SELECT x::text FROM util.generate_series(3, 4) x"), [["12"]]);
    assert_eq!(rows(&mut c, "SELECT x FROM util.jsonb_array_elements('[1]') x"), [["user [1]"]]);
    // pg_catalog and unqualified names are still the builtins.
    assert_eq!(
        rows(
            &mut c,
            "SELECT (SELECT count(*)::text FROM ts_token_type('default')), (SELECT count(*)::text FROM pg_catalog.ts_token_type('default')),
                    (SELECT count(*)::text FROM pg_catalog.ts_parse('default', 'a b')), (SELECT count(*)::text FROM pg_catalog.generate_series(3, 4))"
        ),
        [["23", "23", "3", "2"]]
    );
    // A schema without such a function has none.
    let missing = c.simple_query("SELECT * FROM util.ts_parse(1)").expect_err("no such function");
    let missing = missing.as_db_error().expect("database error");
    assert_eq!((missing.code().code(), missing.message()), ("42883", "function util.ts_parse(integer) does not exist"));
    let missing = c.simple_query("SELECT * FROM public.generate_series(1, 2)").expect_err("no such function");
    let missing = missing.as_db_error().expect("database error");
    assert_eq!((missing.code().code(), missing.message()), ("42883", "function public.generate_series(integer, integer) does not exist"));
}

#[test]
fn binary_format() {
    let (_db, mut c) = setup();
    let row = c.query_one("SELECT 'a:1A,2 b'::tsvector, 'a:*B <3> !b'::tsquery", &[]).expect("select");
    assert_eq!((row.columns()[0].type_(), row.columns()[1].type_()), (&Type::TS_VECTOR, &Type::TSQUERY));
    // What `tsvectorsend` and `tsquerysend` return.
    let vector = Raw(b"\0\0\0\x02a\0\0\x02\xc0\x01\0\x02b\0\0\0".to_vec());
    let query = Raw(b"\0\0\0\x04\x02\x04\0\x03\x02\x01\x01\0\0b\0\x01\x04\x01a\0".to_vec());
    assert_eq!((row.get::<_, Raw>(0), row.get::<_, Raw>(1)), (vector, query));
    let (vector, query) = (row.get::<_, Raw>(0), row.get::<_, Raw>(1));
    let row = c.query_one("SELECT $1::tsvector::text, $2::tsquery::text", &[&vector, &query]).expect("parameters");
    assert_eq!((row.get::<_, &str>(0), row.get::<_, &str>(1)), ("'a':1A,2 'b'", "'a':*B <3> !'b'"));
    // Truncated values are errors.
    let short = Raw(vector.0[..5].to_vec());
    assert!(c.query("SELECT $1::tsvector", &[&short]).is_err());
}
