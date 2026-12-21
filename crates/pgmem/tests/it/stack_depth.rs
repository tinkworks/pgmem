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
    let or_chain = format!("{} or x = {n}", chain("x = 0", " or ", n - 1));
    assert_eq!(text_value(&mut c, &format!("select {or_chain} from (select {n} as x) t")), Some("t".into()));
    let and_chain = format!("{} and x = 0", chain("x > 0", " and ", n - 1));
    assert_eq!(text_value(&mut c, &format!("select {and_chain} from (select 1 as x) t")), Some("f".into()));
    assert_eq!(text_value(&mut c, &format!("select count(*) from generate_series(1, 3) x where {or_chain}")), Some("0".into()));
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

/// Runs `f` on a thread of `mib` MiB, as an application thread that calls `Embedded` would.
fn on_thread<T: Send + 'static>(mib: usize, f: impl FnOnce() -> T + Send + 'static) -> T {
    std::thread::Builder::new().stack_size(mib << 20).spawn(f).expect("spawn").join().expect("no stack overflow or failed assertion")
}

#[test]
fn regression_a_case_with_many_branches_answers_on_a_small_stack() {
    // Nothing in it nests, so it is never too deep: 1,500 branches were refused with 54001.
    on_thread(2, || {
        let mut s = Embedded::new().session();
        for n in [1_500, 3_000, 12_000] {
            let whens: String = (0..n).map(|i| format!(" when x = {i} then {i}")).collect();
            let sql = format!("select case{whens} else -1 end from (select {} as x) t", n - 1);
            let rows = s.query(&sql).unwrap_or_else(|e| panic!("{n} branches: {e}")).rows;
            assert_eq!(rows, vec![vec![Some((n - 1).to_string())]], "{n}");
        }
    });
}

#[test]
fn regression_embedded_chains_answer_on_the_callers_stack_size() {
    // Main answered these on an 8 MiB thread; a budget fixed at 1 MiB refused 40 terms and up.
    for mib in [2, 8] {
        on_thread(mib, move || {
            let mut s = Embedded::new().session();
            for n in [20, 40, 50, 55, 60, 64, 65, 80, 200] {
                let sum = s.query(&format!("select {}", chain("1", "+", n))).map(|r| r.rows);
                assert_eq!(sum.map_err(|e| e.to_string()), Ok(vec![vec![Some(n.to_string())]]), "+ {n} on {mib} MiB");
                let len = s.query(&format!("select length({})", chain("'a'", "||", n))).map(|r| r.rows);
                assert_eq!(len.map_err(|e| e.to_string()), Ok(vec![vec![Some(n.to_string())]]), "|| {n} on {mib} MiB");
                let and = s.query(&format!("select 1 from (select 1 as x) t where {}", chain("x = 1", " and ", n))).map(|r| r.rows);
                assert_eq!(and.map_err(|e| e.to_string()), Ok(vec![vec![Some("1".to_owned())]]), "and {n} on {mib} MiB");
                let or =
                    s.query(&format!("select 1 from (select 1 as x) t where {} or x = 1", chain("x = 0", " or ", n - 1))).map(|r| r.rows);
                assert_eq!(or.map_err(|e| e.to_string()), Ok(vec![vec![Some("1".to_owned())]]), "or {n} on {mib} MiB");
            }
        });
    }
}

#[test]
fn regression_deparsing_a_deep_stored_tree_on_a_small_stack_is_not_a_crash() {
    // The server's threads accept a tree far deeper than a 2 MiB thread can deparse:
    // `pg_get_viewdef` and the others aborted the process there.
    let server = pgmem::Server::start().expect("start pgmem");
    let mut c = postgres::Client::connect(&server.conninfo(), postgres::NoTls).expect("connect");
    let mut made_at = Vec::new();
    for n in [300, 1_500, 6_000, 12_000] {
        let plus = chain("1", "+", n);
        let ones = "+ 1 ".repeat(n);
        let made = c.batch_execute(&format!(
            "drop view if exists v; drop table if exists d, k, j; drop function if exists sf();
             create view v as select {plus} as c;
             create table d (x int default {plus});
             create table k (x int check (x {ones} > 0));
             create table j (y int, x int generated always as (y {ones}) stored);
             create function sf() returns int language sql as $$select {plus}$$"
        ));
        if let Err(e) = made {
            assert_eq!(e.code().map(postgres::error::SqlState::code), Some("54001"), "{n}: {e}");
            continue;
        }
        made_at.push(n);
        let e = server.embedded();
        on_thread(2, move || {
            let mut s = e.session();
            for q in [
                "select length(pg_get_viewdef('v'))",
                "select length(pg_get_viewdef('v'::regclass::oid))",
                "select length(pg_get_expr(adbin, adrelid)) from pg_attrdef where adrelid = 'd'::regclass",
                "select length(pg_get_constraintdef(oid)) from pg_constraint where conrelid = 'k'::regclass and contype = 'c'",
                "select count(*) from information_schema.columns where column_default is not null",
                "select count(*) from information_schema.views where table_name = 'v'",
                "select count(*) from information_schema.check_constraints",
                "select count(*) from pg_views where viewname = 'v'",
                "select c from v",
                "insert into d default values",
                "insert into k values (1)",
                "insert into j (y) values (1)",
                "select sf()",
                "drop view v",
                "drop table d, k, j",
                "drop function sf()",
            ] {
                if let Err(err) = s.query(q) {
                    assert_eq!((err.code(), err.message()), ("54001", "stack depth limit exceeded"), "{n}: {q}");
                }
            }
            assert_eq!(s.query("select 1").expect("still serving").rows, vec![vec![Some("1".to_owned())]]);
        });
    }
    assert!(made_at.contains(&1_500), "the server made the objects: {made_at:?}");
}

#[test]
fn regression_an_operand_of_a_long_and_chain_keeps_its_error_position() {
    let (_db, mut c) = setup();
    // Past 64 terms the chain is a balanced tree, and the position was lost.
    for n in [30, 70, 100, 300] {
        for op in [" and ", " or "] {
            let sql = format!("select {}{op}1{op}true", chain("true", op, n));
            let at = u32::try_from(sql.find(&format!("{op}1{op}")).expect("the operand") + op.len() + 1).expect("short");
            let e = expect_code(c.simple_query(&sql), "42804");
            let position = e.as_db_error().and_then(|d| d.position()).cloned();
            assert_eq!(position, Some(postgres::error::ErrorPosition::Original(at)), "{n} terms of{op}");
        }
    }
}
