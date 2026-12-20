//! How deep a JSON value may nest. Every function that walks a jsonb value recurses once per
//! level, so nesting is bounded: [`MAX_DEPTH`] levels, SQLSTATE 54001 (`stack depth limit
//! exceeded`) beyond. Postgres allows more levels than pgmem does and fails the same way when
//! its own stack runs out, so the checks of the exact limit run on pgmem only.
//!
//! The limit tests run the whole engine on a 2 MiB thread, the stack `cargo test` gives a test,
//! in whatever profile the tests are built with.

use crate::support::{expect_code, setup};
use pgmem::Embedded;
use pgmem_types::jsonval::MAX_DEPTH;

type Rows = Vec<Vec<Option<String>>>;

/// Runs `f` with a fresh embedded session on a 2 MiB thread; a stack overflow aborts the process.
fn small_stack(f: impl FnOnce(&mut Session) + Send + 'static) {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(move || {
            let e = Embedded::new();
            f(&mut Session(e.session()));
        })
        .expect("spawn")
        .join()
        .expect("no stack overflow or failed assertion");
}

struct Session(pgmem::EmbeddedSession);

impl Session {
    fn rows(&mut self, sql: &str) -> Rows {
        self.0.query(sql).unwrap_or_else(|e| panic!("{sql}: {} {}", e.code(), e.message())).rows
    }

    /// The only value of a one-row, one-column result.
    fn one(&mut self, sql: &str) -> String {
        let rows = self.rows(sql);
        assert_eq!(rows.len(), 1, "{sql}");
        rows[0][0].clone().unwrap_or_default()
    }

    /// The statement fails with 54001 and the session carries on.
    #[track_caller]
    fn too_deep(&mut self, sql: &str) {
        let err = self.0.query(sql).expect_err(sql);
        assert_eq!((err.code(), err.message()), ("54001", "stack depth limit exceeded"), "{sql}");
        assert_eq!(self.one("select 1"), "1");
    }
}

/// SQL for a jsonb value of `n` arrays inside each other, built without nesting the SQL.
fn deep(n: usize) -> String {
    format!("(repeat('[', {n}) || repeat(']', {n}))::jsonb")
}

#[test]
fn regression_a_huge_literal_is_a_stack_depth_error_not_a_crash() {
    let (_db, mut c) = setup();
    for ty in ["json", "jsonb"] {
        for (open, close) in [("[", "]"), (r#"{"a":"#, "}")] {
            let n = 20_000;
            let literal = format!("{}1{}", open.repeat(n), close.repeat(n));
            expect_code(c.simple_query(&format!("select '{literal}'::{ty}")), "54001");
            // The connection, and the server, are still there.
            assert_eq!(crate::support::text_value(&mut c, "select 1").as_deref(), Some("1"));
        }
    }
}

#[test]
fn regression_a_huge_literal_on_a_small_stack_is_a_stack_depth_error() {
    small_stack(|s| {
        for n in [MAX_DEPTH + 1, 8_000, 20_000, 200_000] {
            s.too_deep(&format!("select '{}1{}'::jsonb", "[".repeat(n), "]".repeat(n)));
            s.too_deep(&format!("select '{}1{}'::json", "[".repeat(n), "]".repeat(n)));
            s.too_deep(&format!("select {}", deep(n)));
        }
    });
}

#[test]
fn a_value_at_the_limit_works_in_every_operation() {
    small_stack(|s| {
        let d = deep(MAX_DEPTH);
        let text = format!("{}{}", "[".repeat(MAX_DEPTH), "]".repeat(MAX_DEPTH));
        // One level less: the only member of `d`.
        let x = format!("{}{}", "[".repeat(MAX_DEPTH - 1), "]".repeat(MAX_DEPTH - 1));
        assert_eq!(s.one(&format!("select {d}::text")), text);
        assert_eq!(s.one(&format!("select {d}::json::text")), text);
        assert_eq!(s.one(&format!("select {d}::text::json::text")), text);
        assert_eq!(s.one(&format!("select to_jsonb({d})::text")), text);
        assert_eq!(s.one(&format!("select ({d} || {d})::text")), format!("[{x}, {x}]"));
        assert_eq!(s.one(&format!("select ({d} = {d}) and ({d} @> {d}) and ({d} <@ {d}) and not ({d} < {d})")), "t");
        assert_eq!(s.one(&format!("select length(jsonb_pretty({d}))::int > {MAX_DEPTH}")), "t");
        assert_eq!(s.one(&format!("select jsonb_strip_nulls({d})::text")), text);
        assert_eq!(s.one(&format!("select jsonb_typeof({d} -> 0)")), "array");
        assert_eq!(s.one(&format!("select jsonb_typeof({d} #> '{{0,0}}')")), "array");
        assert_eq!(s.one(&format!("select ({d} #>> '{{0}}') is not null")), "t");
        assert_eq!(s.one(&format!("select jsonb_path_query_first({d}, '$[0]')::text")), text[1..text.len() - 1]);
        assert_eq!(s.one(&format!("select jsonb_array_length({d})")), "1");
        assert_eq!(s.one(&format!("select ({d} ?| array['a'])")), "f");
        assert_eq!(s.one(&format!("select count(*) from (select {d} union select {d}) x")), "1");
        assert_eq!(s.one(&format!("select count(*) from (select {d} as j union all select {d}) x group by j")), "2");
        assert_eq!(s.one(&format!("select ({d} - 0)::text")), "[]");
        // Paths walk the document, `$.**` every level of it.
        assert_eq!(s.one(&format!("select count(*) from jsonb_path_query({d}, 'lax $.**')")), MAX_DEPTH.to_string());
        assert_eq!(s.one(&format!("select count(*) from jsonb_path_query({d}, 'strict $.**')")), MAX_DEPTH.to_string());
        assert_eq!(s.one(&format!("select {d} @? '$.**[*]'")), "t");
        assert_eq!(s.one(&format!("select jsonb_path_exists({d}, 'strict $[0][0]')")), "t");
        assert_eq!(
            s.one(&format!("select count(*) from jsonb_path_query({d}, '$[*]', jsonb_build_object('x', {}))", deep(MAX_DEPTH - 1))),
            "1"
        );
        assert_eq!(s.one(&format!("select json_query({d}, '$[0]')::text")), x);
        assert_eq!(s.one(&format!("select {d} is json")), "t");
        assert_eq!(s.one(&format!("select ({d}::text) is json")), "t");
        assert_eq!(s.one(&format!("select jsonb_agg(e)::text from jsonb_array_elements({d}) e")), text);
        assert_eq!(s.one(&format!("select json_agg({d})::text")), format!("[{text}]"));
        assert_eq!(s.one(&format!("select to_json(row({d}))::text")), format!("{{\"f1\":{text}}}"));
        // Stored and read back, indexed, updated.
        s.rows("create table t (j jsonb)");
        s.rows(&format!("insert into t values ({d}), ({d})"));
        s.rows("create index on t (j)");
        assert_eq!(s.one("select count(distinct j) from t"), "1");
        assert_eq!(s.one("select j::text from t limit 1"), text);
        assert_eq!(s.one(&format!("select count(*) from t where j = {d}")), "2");
        assert_eq!(s.one("select count(*) from (select j from t order by j) x"), "2");
        assert_eq!(s.one("select count(*) from (select row_to_json(t)::text from t) x"), "2");
        s.rows(&format!("update t set j = {d} || '[[]]'::jsonb"));
        assert_eq!(s.one("select j::text from t limit 1"), format!("[{x}, []]"));
    });
}

#[test]
fn every_way_to_nest_one_level_too_far_is_a_stack_depth_error() {
    small_stack(|s| {
        let d = deep(MAX_DEPTH);
        s.too_deep(&format!("select {}", deep(MAX_DEPTH + 1)));
        s.too_deep(&format!("select jsonb_build_array({d})"));
        s.too_deep(&format!("select jsonb_build_object('a', {d})"));
        s.too_deep(&format!("select to_jsonb(array[{d}])"));
        s.too_deep(&format!("select to_jsonb(row({d}))"));
        s.too_deep(&format!("select to_jsonb(array[array[{d}]])"));
        s.too_deep(&format!("select jsonb_agg({d})"));
        s.too_deep(&format!("select jsonb_object_agg('k', {d})"));
        s.too_deep(&format!("select jsonb_path_query_array({d}, '$')"));
        s.too_deep(&format!("select jsonb_set('[0]', '{{0}}', {d})"));
        s.too_deep(&format!("select jsonb_insert('[0]', '{{0}}', {d})"));
        s.too_deep(&format!("select jsonb_set('{{\"a\":1}}', '{{a}}', {d})"));
        s.too_deep(&format!("select {d}::json::jsonb || jsonb_build_array({d})"));
    });
}

#[test]
fn a_value_twice_the_limit_is_refused_not_overflowed() {
    small_stack(|s| {
        // `jsonb_set` puts one full-depth document inside another: 1999 levels, built before
        // anything can check them.
        let path = |len: usize| format!("array_fill('0'::text, array[{len}])");
        let d = deep(MAX_DEPTH);
        s.too_deep(&format!("select jsonb_set({d}, {}, {d})", path(MAX_DEPTH - 1)));
        s.too_deep(&format!("select jsonb_insert({d}, {}, {d})", path(MAX_DEPTH - 1)));
        // One that just fits: 997 levels down, then two more.
        let fits = format!("jsonb_set({}, {}, '[[]]')", deep(MAX_DEPTH - 2), path(MAX_DEPTH - 3));
        assert_eq!(s.one(&format!("select length({fits}::text)")), (2 * (MAX_DEPTH - 1)).to_string());
    });
}

#[test]
fn values_built_by_a_query_on_top_of_earlier_results_stop_at_the_limit() {
    small_stack(|s| {
        for build in [
            "jsonb_build_array(j)",
            "jsonb_build_object('a', j)",
            "to_jsonb(array[j])",
            "to_jsonb(row(j))",
            "(select jsonb_agg(x.j) from (select j) x)",
            "(select jsonb_object_agg('k', x.j) from (select j) x)",
            "jsonb_set('[0]', '{0}', j)",
        ] {
            // Start three levels short of the limit, so each builder is run a few times, not a thousand.
            let from = |start: usize, top: usize| {
                format!(
                    "with recursive t(j, n) as (select {}, {start} union all select {build}, n + 1 from t where n < {top}) \
                     select max(n)::text from t",
                    deep(start)
                )
            };
            assert_eq!(s.one(&from(MAX_DEPTH - 3, MAX_DEPTH)), MAX_DEPTH.to_string(), "{build}");
            s.too_deep(&from(MAX_DEPTH - 3, MAX_DEPTH + 1));
        }
        // From nothing, a level at a time.
        s.too_deep(&format!(
            "with recursive t(j, n) as (select '[]'::jsonb, 1 union all select jsonb_build_array(j), n + 1 from t where n <= {MAX_DEPTH}) \
             select max(n) from t"
        ));
        // A table column filled with the deepest value, aggregated into one level more.
        s.rows("create table t (j jsonb)");
        s.rows(&format!("insert into t values ({})", deep(MAX_DEPTH)));
        s.too_deep("select jsonb_agg(j) from t");
        s.too_deep("select jsonb_object_agg('k', j) from t");
        s.too_deep("select jsonb_build_array(j) from t");
        s.too_deep("select to_jsonb(t) from t");
        s.too_deep("select jsonb_agg(to_jsonb(t)) from t");
    });
}

#[test]
fn json_text_is_only_checked_when_it_is_parsed() {
    // `json` is text: building it nests without a check, and so does Postgres. Reading into it,
    // or into jsonb, parses it and meets the limit.
    let (db, _c) = setup();
    if db.is_real_postgres() {
        return;
    }
    small_stack(|s| {
        let n = 2 * MAX_DEPTH;
        let with = format!(
            "with recursive t(j, n) as (select '[]'::json, 1 union all select json_build_array(j), n + 1 from t where n < {n}) \
             select j::text from t where n = {n}"
        );
        let text = s.one(&with);
        assert_eq!(text.len(), 2 * n);
        s.too_deep(&format!("select ({with})::jsonb"));
        s.too_deep(&format!("select ({with})::json -> 0"));
        s.too_deep(&format!("select json_array_length(({with})::json)"));
        s.too_deep(&format!("select to_jsonb(({with})::json)"));
        s.too_deep(&format!("select json_strip_nulls(({with})::json)"));
        s.too_deep(&format!("select ({with})::json -> 'a'"));
        assert_eq!(s.one(&format!("select length(({with})::text)::int")), (2 * n).to_string());
    });
}

#[test]
fn copy_in_stops_at_the_limit() {
    use std::io::Write;
    let (db, mut c) = setup();
    if db.is_real_postgres() {
        return;
    }
    c.batch_execute("create table t (j jsonb)").expect("create");
    let load = |c: &mut postgres::Client, n: usize| {
        let mut w = c.copy_in("copy t (j) from stdin").expect("copy");
        w.write_all(format!("{}{}\n", "[".repeat(n), "]".repeat(n)).as_bytes()).expect("write");
        w.finish()
    };
    load(&mut c, MAX_DEPTH).expect("at the limit");
    expect_code(load(&mut c, MAX_DEPTH + 1), "54001");
    expect_code(load(&mut c, 20_000), "54001");
    assert_eq!(crate::support::text_value(&mut c, "select count(*)::text from t").as_deref(), Some("1"));
}

#[test]
fn large_objects_come_out_sorted_and_deduplicated() {
    small_stack(|s| {
        let n = 20_000;
        // The last of equal keys wins; keys come out shorter first, then bytewise.
        assert_eq!(
            s.one("select (jsonb_object_agg('k' || (i % 10), i order by i))::text from generate_series(1, 25) i"),
            r#"{"k0": 20, "k1": 21, "k2": 22, "k3": 23, "k4": 24, "k5": 25, "k6": 16, "k7": 17, "k8": 18, "k9": 19}"#
        );
        let doc = format!("(select jsonb_object_agg('key' || i, i) from generate_series(1, {n}) i)");
        assert_eq!(s.one(&format!("select k from jsonb_object_keys({doc}) k order by k limit 1")), "key1");
        assert_eq!(s.one(&format!("select ({doc} -> 'key{n}')::text")), n.to_string());
        assert_eq!(s.one(&format!("select count(*) from jsonb_each({doc} || {doc})")), n.to_string());
        assert_eq!(s.one(&format!("select count(*) from jsonb_each(({doc})::text::jsonb)")), n.to_string());
        assert_eq!(s.one(&format!("select {doc} = ({doc})::text::jsonb")), "t");
        assert_eq!(s.one(&format!("select ({doc} || '{{\"key1\": \"x\"}}')->>'key1'")), "x");
        // `json` keeps its order and its duplicates.
        assert_eq!(s.one(r#"select '{"b": 1, "a": 2, "b": 3}'::json::text"#), r#"{"b": 1, "a": 2, "b": 3}"#);
        assert_eq!(s.one(r#"select '{"b": 1, "a": 2, "b": 3}'::jsonb::text"#), r#"{"a": 2, "b": 3}"#);
    });
}
