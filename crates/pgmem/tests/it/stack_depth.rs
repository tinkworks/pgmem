//! Deep and long expressions (#416, #417). A chain of operators (`1+1+...+1`) nests one level
//! per operator, and a jsonpath nests one level per parenthesis. Postgres evaluates chains a
//! few thousand long and answers 54001 (`stack depth limit exceeded`) when its stack runs out;
//! pgmem used to overflow its stack instead, which aborts the whole process.

use crate::support::{expect_code, setup, text_value};
use pgmem::Embedded;

fn chain(term: &str, op: &str, n: usize) -> String {
    vec![term; n].join(op)
}

/// The statement fails with Postgres' 54001 and the connection carries on.
#[track_caller]
fn too_deep(c: &mut postgres::Client, sql: &str) {
    let e = expect_code(c.simple_query(sql), "54001");
    let db = e.as_db_error().expect("a database error");
    assert_eq!(db.message(), "stack depth limit exceeded");
    assert!(db.hint().is_some_and(|h| h.starts_with("Increase the configuration parameter \"max_stack_depth\"")), "{db:?}");
    assert_eq!(text_value(c, "select 1").as_deref(), Some("1"));
}

#[test]
fn regression_a_long_chain_of_operators_is_evaluated() {
    let (_db, mut c) = setup();
    // 175 terms aborted the server.
    for n in [175, 1000] {
        assert_eq!(text_value(&mut c, &format!("select {}", chain("1", "+", n))), Some(n.to_string()));
        assert_eq!(text_value(&mut c, &format!("select length({})", chain("'a'", "||", n))), Some(n.to_string()));
        assert_eq!(text_value(&mut c, &format!("select ('{{}}'::jsonb{}) is null", "->'a'".repeat(n))), Some("t".into()));
        assert_eq!(text_value(&mut c, &format!("select {}", chain("1 = 1", " and ", n))), Some("t".into()));
    }
    // These nest a larger frame a level (a debug build of pgmem takes about 500 casts).
    for n in [175, 400] {
        assert_eq!(text_value(&mut c, &format!("select 1{}", "::int".repeat(n))), Some("1".into()));
        assert_eq!(
            text_value(&mut c, &format!("select count(*) from (select {}) x", chain("1", " union all select ", n))),
            Some(n.to_string())
        );
    }
}

#[test]
fn a_long_and_or_chain_is_evaluated_as_postgres_keeps_it_flat() {
    let (_db, mut c) = setup();
    let n = 20_000;
    let ors = format!("{} or x = {n}", chain("x = 0", " or ", n - 1));
    assert_eq!(text_value(&mut c, &format!("select {ors} from (select {n} as x) t")), Some("t".into()));
    let ands = format!("{} and x = 0", chain("x > 0", " and ", n - 1));
    assert_eq!(text_value(&mut c, &format!("select {ands} from (select 1 as x) t")), Some("f".into()));
    assert_eq!(text_value(&mut c, &format!("select count(*) from generate_series(1, 3) x where {ors}")), Some("0".into()));
}

#[test]
fn regression_a_far_longer_chain_is_a_stack_depth_error_not_a_crash() {
    let (_db, mut c) = setup();
    let n = 50_000;
    too_deep(&mut c, &format!("select {}", chain("1", "+", n)));
    too_deep(&mut c, &format!("select {}", chain("'a'", "||", n)));
    too_deep(&mut c, &format!("select '{{}}'::jsonb{}", "->'a'".repeat(n)));
    // With a syntax error after it, and inside a function call.
    expect_code(c.simple_query(&format!("select {} +", chain("1", "+", n))), "42601");
    too_deep(&mut c, &format!("select abs({}), 1", chain("1", "+", n)));
    too_deep(&mut c, &format!("select jsonb_path_query('1', '{}')", chain("1", " + ", n)));
}

#[test]
fn regression_a_jsonpath_nested_in_parentheses_is_parsed() {
    let (_db, mut c) = setup();
    // 800 levels aborted the server.
    let n = 800;
    let path = format!("{}$.a{}", "(".repeat(n), ")".repeat(n));
    assert_eq!(text_value(&mut c, &format!("select '{path}'::jsonpath")), Some("$.\"a\"".into()));
    assert_eq!(text_value(&mut c, &format!("select jsonb_path_query('{{\"a\": 7}}', '{path}')")), Some("7".into()));
    let and = format!("$ ? ({})", chain("@ == 1", " && ", n));
    assert_eq!(text_value(&mut c, &format!("select jsonb_path_exists('1', '{and}')")), Some("t".into()));
    let sum = chain("1", " + ", n);
    assert_eq!(text_value(&mut c, &format!("select jsonb_path_query('null', '{sum}')")), Some(n.to_string()));
}

/// Statements on a 2 MiB thread, the stack `cargo test` gives a test, in whatever profile the
/// tests are built with: every depth answers or fails with 54001, none aborts the process.
#[test]
fn deep_statements_on_a_small_stack_answer_or_fail_with_54001() {
    std::thread::Builder::new()
        .stack_size(2 << 20)
        .spawn(|| {
            let e = Embedded::new();
            let mut s = e.session();
            let shapes: [fn(usize) -> String; 8] = [
                |n| format!("select {}", chain("1", "+", n)),
                |n| format!("select {}", chain("true", " and ", n)),
                |n| format!("select 1{}", "::int".repeat(n)),
                |n| format!("select {}", chain("1", " union all select ", n)),
                |n| format!("select abs({})", chain("1", "+", n)),
                |n| format!("select '{}$.a{}'::jsonpath", "(".repeat(n), ")".repeat(n)),
                |n| format!("select jsonb_path_query('1', '{}')", chain("1", " + ", n)),
                |n| format!("select jsonb_path_exists('1', '$ ? ({})')", chain("@ == 1", " && ", n)),
            ];
            for shape in shapes {
                for n in [10, 175, 800, 5_000, 50_000] {
                    let sql = shape(n);
                    if let Err(err) = s.query(&sql) {
                        assert_eq!(
                            (err.code(), err.message()),
                            ("54001", "stack depth limit exceeded"),
                            "{n}: {}",
                            sql.get(..60).unwrap_or(&sql)
                        );
                        assert!(n > 10, "{sql}");
                    }
                    assert_eq!(s.query("select 1").expect("still serving").rows, vec![vec![Some("1".to_owned())]]);
                }
            }
        })
        .expect("spawn")
        .join()
        .expect("no stack overflow or failed assertion");
}
