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

/// Conditions on a partitioned table that are `n` long, in a list of rows and written out.
fn prune_by_long_lists(c: &mut postgres::Client, n: usize) {
    for sql in [
        "create table by_a (a int, b int) partition by list (a)",
        "create table by_a_1 partition of by_a for values in (1)",
        "create table by_a_2 partition of by_a for values in (2)",
        "create table by_both (a int, b int) partition by range (a, b)",
        "create table by_both_1 partition of by_both for values from (1, 0) to (1, 5)",
        "create table by_both_2 partition of by_both for values from (2, 0) to (2, 5)",
        "insert into by_a values (1, 1), (2, 2)",
        "insert into by_both values (1, 1), (2, 2)",
    ] {
        c.batch_execute(sql).expect(sql);
    }
    let list = |item: &dyn Fn(usize) -> String, by: &str| (0..n).map(item).collect::<Vec<_>>().join(by);
    let rows = list(&|i| format!("(1, {i})"), ", ");
    for (condition, sum) in [
        (format!("(a, b) in ({rows})"), "1"),
        (format!("(a, b) not in ({rows})"), "2"),
        (list(&|i| format!("a = {}", i + 2), " or "), "2"),
        (list(&|i| format!("a <> {}", i + 10), " and "), "3"),
    ] {
        for table in ["by_a", "by_both"] {
            let sql = format!("select sum(b) from {table} where {condition}");
            assert_eq!(text_value(c, &sql).as_deref(), Some(sum), "{table}: {}", &condition[..30]);
        }
    }
    assert_eq!(c.execute(&format!("delete from by_a where (a, b) in ({rows})"), &[]).expect("delete"), 1);
}

#[test]
fn a_long_list_of_conditions_on_a_partitioned_table_is_pruned() {
    let (_db, mut c) = setup();
    prune_by_long_lists(&mut c, 3_000);
}

/// Pruning made a tree as deep as the list is long (#886), which takes quadratic time and can overflow
/// the stack. On pgmem only: PostgreSQL nests a list of rows itself, and 10,000 are a 54001 there.
#[test]
fn regression_pruning_by_a_far_longer_list_does_not_nest_as_deep() {
    let db = crate::support::TestDb::pgmem();
    let mut c = db.connect();
    prune_by_long_lists(&mut c, 20_000);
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
            // A catalog column is right or the query fails with 54001: an empty definition or
            // a missing default would read as a clean answer.
            let t = "t".to_owned();
            for (q, want) in [
                ("select length(pg_get_viewdef('v')) > 0", t.clone()),
                ("select length(pg_get_viewdef('v'::regclass::oid)) > 0", t.clone()),
                ("select count(*) from pg_attrdef where adrelid = 'd'::regclass", "1".into()),
                ("select length(pg_get_expr(adbin, adrelid)) > 0 from pg_attrdef where adrelid = 'd'::regclass", t.clone()),
                (
                    "select length(pg_get_constraintdef(oid)) > 0 from pg_constraint where conrelid = 'k'::regclass and contype = 'c'",
                    t.clone(),
                ),
                ("select count(*) from information_schema.columns where table_name = 'd' and column_default is not null", "1".into()),
                ("select length(view_definition) > 0 from information_schema.views where table_name = 'v'", t.clone()),
                (
                    "select length(check_clause) > 0 from information_schema.check_constraints where constraint_name = 'k_x_check'",
                    t.clone(),
                ),
                ("select length(definition) > 0 from pg_views where viewname = 'v'", t.clone()),
                ("select c from v", n.to_string()),
                ("insert into d default values returning x", n.to_string()),
                ("insert into k values (1) returning x", "1".into()),
                ("insert into j (y) values (1) returning x", (n + 1).to_string()),
                ("select sf()", n.to_string()),
            ] {
                match s.query(q) {
                    Ok(o) => assert_eq!(o.rows, vec![vec![Some(want)]], "{n}: {q}"),
                    Err(err) => assert_eq!((err.code(), err.message()), ("54001", "stack depth limit exceeded"), "{n}: {q}"),
                }
            }
            for q in ["drop view v", "drop table d, k, j", "drop function sf()"] {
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

/// What a query answers on an Embedded session, or its SQLSTATE.
fn answer(s: &mut pgmem::EmbeddedSession, sql: &str) -> Result<Vec<Vec<Option<String>>>, String> {
    s.query(sql).map(|o| o.rows).map_err(|e| e.code().to_owned())
}

#[test]
fn regression_stored_and_indirect_expressions_answer_as_deep_as_on_a_server() {
    // The statement's own text is shallow, the expression it runs is not: these ran on the
    // caller's thread with the small budget and failed with 54001 where main answered.
    for mib in [2, 8] {
        on_thread(mib, move || {
            let mut s = Embedded::new().session();
            for n in [40, 65, 300, 600] {
                let plus = chain("1", "+", n);
                let ones = "+ 1 ".repeat(n);
                s.execute_batch(&format!(
                    "drop view if exists v; drop table if exists d, k; drop function if exists sf(), pf(); deallocate all;
                     create view v as select {plus} as c;
                     create table d (x int default {plus});
                     create table k (x int check (x {ones} > 0));
                     create function sf() returns int language sql as $$select {plus}$$;
                     create function pf() returns int language plpgsql as $$begin return {plus}; end$$;
                     prepare p as select {plus}"
                ))
                .into_iter()
                .for_each(|r| assert_eq!(r.err().map(|e| e.to_string()), None, "{n} terms on {mib} MiB"));
                let sum = Ok(vec![vec![Some(n.to_string())]]);
                for q in ["select c from v", "insert into d default values returning x", "select sf()", "select pf()", "execute p"] {
                    assert_eq!(answer(&mut s, q), sum, "{q}: {n} terms on {mib} MiB");
                }
                assert_eq!(answer(&mut s, "insert into k values (1) returning x"), Ok(vec![vec![Some("1".into())]]), "{n} on {mib} MiB");
                assert_eq!(answer(&mut s, &format!("do $$begin perform {plus}; end$$")), Ok(vec![]), "do: {n} on {mib} MiB");
            }
        });
    }
}

#[test]
fn regression_altering_an_object_with_a_deep_stored_tree_is_not_a_crash() {
    // ALTER TABLE, ALTER VIEW, LIKE and pg_get_viewdef on the materialized view cloned the tree on
    // a 2 MiB thread and aborted, in a debug build too.
    on_thread(2, || {
        let e = Embedded::new();
        let mut s = e.session();
        let mut made = Vec::new();
        for n in [1_500, 6_000] {
            let plus = chain("1", "+", n);
            let created = s.execute_batch(&format!(
                "drop view if exists v, v2; drop materialized view if exists m; drop table if exists d, d3;
                 create table d (x int default {plus}, z int check (z {} > 0));
                 create view v as select {plus} as c;
                 create materialized view m as select {plus} as c",
                "+ 1 ".repeat(n)
            ));
            if let Some(Err(e)) = created.last() {
                assert_eq!(e.code(), "54001", "{n}: {e}");
                continue;
            }
            made.push(n);
            for q in [
                "alter table d add column y int",
                "alter table d alter column y set default 1",
                "alter table d alter column y drop default",
                "alter table d rename column y to w",
                "alter table d rename to d2",
                "alter table d2 rename to d",
                "begin; alter table d drop column w; rollback",
                "alter view v rename to v2",
                "create table d3 (like d including defaults including constraints)",
                "select length(pg_get_viewdef('m')) > 0",
                "select length(pg_get_viewdef('v2')) > 0",
                "select length(definition) > 0 from pg_matviews where matviewname = 'm'",
                "select count(*) > 0 from pg_rewrite where ev_class = 'm'::regclass",
            ] {
                if let Err(e) = s.query(q) {
                    assert_eq!(e.code(), "54001", "{n}: {q}: {e}");
                }
            }
            assert_eq!(answer(&mut s, "select 1"), Ok(vec![vec![Some("1".into())]]));
        }
        assert_eq!(made, [1_500, 6_000], "too shallow a tree would not have aborted");
        // The database, with its deep trees, is dropped here, on the small stack.
        drop(s);
        drop(e);
    });
}

#[test]
fn regression_nested_parentheses_and_subqueries_parse_on_a_small_stack() {
    // sqlparser recurses for each level with large frames in a debug build: 18 nested
    // subqueries and 22 parentheses aborted on a 2 MiB thread, 45 casts of parentheses on 8 MiB.
    on_thread(2, || {
        let mut s = Embedded::new().session();
        let rep = |s: &str, n: usize| s.repeat(n);
        // sqlparser's default recursion limit then refused 25 of the first two, and 50 of any.
        for n in [18, 22, 25, 45, 60, 100] {
            let one = Ok(vec![vec![Some("1".to_owned())]]);
            for sql in [
                format!("select {}1{}", rep("(select ", n), rep(")", n)),
                format!("select {}1{}", rep("(1*", n), rep(")", n)),
                format!("select {}1{}", rep("abs(", n), rep(")", n)),
                format!("select {}1{}", rep("case when true then ", n), rep(" end", n)),
                format!("select {}1{}", rep("coalesce(null, ", n), rep(")", n)),
                format!("select {}1{}", rep("(", n), rep(")::int", n)),
                format!("select array_length({}1{}, 1)", rep("array[", n), rep("]", n)),
            ] {
                assert_eq!(answer(&mut s, &sql), one, "{n}: {}", &sql[..40]);
            }
            let not = if n % 2 == 0 { "t" } else { "f" };
            assert_eq!(answer(&mut s, &format!("select {}true", rep("not ", n))), Ok(vec![vec![Some(not.into())]]), "not {n}");
        }
        // Deeper than sqlparser's recursion limit: an error, not an abort.
        for n in [3_000, 5_000] {
            for sql in [format!("select {}1{}", rep("(select ", n), rep(")", n)), format!("select {}1{}", rep("abs(", n), rep(")", n))] {
                let code = answer(&mut s, &sql).expect_err("too deep");
                assert_eq!(code, "54001", "{n}");
            }
        }
    });
}

#[test]
fn nested_expressions_and_subqueries_answer_at_1000_levels() {
    let (db, mut c) = setup();
    // sqlparser's recursion limit refused these at 50 levels, then at 250 to 500.
    let shapes: [(&str, &str, &str, &str); 11] = [
        ("(", "1", ")", "1"),
        ("(0 + ", "1", ")", "1"),
        ("(", "1", ")::int", "1"),
        ("not ", "true", "", "t"),
        ("not (", "true", ")", "t"),
        ("case when true then ", "1", " end", "1"),
        ("case when false then 0 else ", "1", " end", "1"),
        ("case when ", "true", " then true end", "t"),
        ("(select ", "1", ")", "1"),
        ("exists (select 1 where ", "true", ")", "t"),
        ("1 in (select 1 where ", "true", ")", "t"),
    ];
    for (open, inner, close, want) in shapes {
        let sql = |n: usize| format!("select {}{inner}{}", open.repeat(n), close.repeat(n));
        assert_eq!(text_value(&mut c, &sql(1_000)).as_deref(), Some(want), "{open}");
        // PostgreSQL's frames are smaller, and its grammar has a limit of its own.
        if !db.is_real_postgres() {
            too_deep(&mut c, &sql(5_000));
        }
    }
    let from = |n: usize| format!("select * from {}(select 1) t{}", "(select * from ".repeat(n), ") t".repeat(n));
    assert_eq!(text_value(&mut c, &from(1_000)).as_deref(), Some("1"));
    if !db.is_real_postgres() {
        too_deep(&mut c, &from(5_000));
    }
}

#[test]
fn regression_deeply_nested_joins_do_not_overflow_the_stack() {
    let (db, mut c) = setup();
    // sqlparser's frames for a join are twice those of an expression: 450 of these aborted a
    // debug build of the server.
    let sql = |n: usize| {
        let open: String = (0..n).map(|i| format!("(select 1) t{i} join (")).collect();
        format!("select 1 from {open}(select 1) y join (select 1) z on true{}", ") on true".repeat(n))
    };
    assert_eq!(text_value(&mut c, &sql(100)).as_deref(), Some("1"));
    if db.is_real_postgres() {
        return; // Its planner takes long over more.
    }
    for n in [450, 1_000, 2_000, 2_300, 5_000] {
        if let Err(e) = c.simple_query(&sql(n)) {
            assert_eq!(e.code().map(postgres::error::SqlState::code), Some("54001"), "{n}: {e}");
        }
    }
    assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
}

/// `1` in `n` nested row constructors.
fn nested_row(n: usize) -> String {
    format!("{}1{}", "row(".repeat(n), ")".repeat(n))
}

#[test]
fn regression_nested_rows_answer_as_deep_as_postgres_prints_them() {
    let (_db, mut c) = setup();
    assert_eq!(text_value(&mut c, &format!("select {}", nested_row(3))).as_deref(), Some(r#"("(""(1)"")")"#));
    // Each level doubles the quotes of the one inside: this is the text's length in Postgres.
    assert_eq!(text_value(&mut c, &format!("select length({}::text)", nested_row(20))).as_deref(), Some("1048615"));
    // 60 levels were refused with 54001. Nothing here prints the record.
    for n in [30, 60, 200] {
        let row = nested_row(n);
        assert_eq!(text_value(&mut c, &format!("select {row} is null")).as_deref(), Some("f"), "{n}");
        assert_eq!(text_value(&mut c, &format!("select {row} = {row}")).as_deref(), Some("t"), "{n}");
        assert_eq!(text_value(&mut c, &format!("select length(row_to_json({row})::text)")), Some((n * 7 + 1).to_string()), "{n}");
    }
}

#[test]
fn regression_a_nested_row_too_long_to_print_is_an_error_in_little_memory() {
    let (db, mut c) = setup();
    // Postgres does build the gigabyte, which takes it seconds: one statement will do there.
    let (depths, statements): (&[usize], usize) = if db.is_real_postgres() { (&[30], 1) } else { (&[30, 34, 60], 3) };
    // The text would take 2^n bytes; Postgres' strings end at 1 GB, which 30 levels pass.
    for &n in depths {
        let row = nested_row(n);
        let shapes = [format!("select {row}"), format!("select length({row}::text)"), format!("select array[{row}]")];
        for sql in shapes.into_iter().take(statements) {
            let e = expect_code(c.simple_query(&sql), "54000");
            let db = e.as_db_error().expect("a database error");
            // PostgreSQL 16 and older say "out of memory", with the same detail.
            assert_eq!(db.message(), "string buffer exceeds maximum allowed length (1073741823 bytes)", "{n}");
            assert_eq!(db.detail(), Some("Cannot enlarge string buffer containing 1073741822 bytes by 1 more bytes."), "{n}");
        }
    }
    let e = expect_code(c.simple_query(&format!("select array[{}]", nested_row(29))), "XX000");
    assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some("invalid memory alloc request size 1073741884"));
    assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
}

#[test]
fn a_row_nested_past_the_stack_limit_is_a_stack_depth_error() {
    let (db, mut c) = setup();
    let sql = format!("select {} is null", nested_row(5_000));
    if db.is_real_postgres() {
        // Its grammar's own stack runs out first ("memory exhausted at or near").
        expect_code(c.simple_query(&sql), "42601");
    } else {
        too_deep(&mut c, &sql);
    }
}

#[test]
fn regression_deep_sql_run_by_a_deeply_nested_function_is_not_a_crash() {
    let (db, mut c) = setup();
    // Each call sits inside 60 others of `abs`, so the innermost EXECUTE parses with most of
    // the stack in use. A parse limit that ignored that aborted the process.
    c.batch_execute(&format!(
        "create function f(n int, levels int) returns int language plpgsql as $$
         declare r int;
         begin
           if n = 0 then
             execute 'select ' || repeat('abs(', levels) || '1' || repeat(')', levels) into r;
             return r;
           end if;
           return {}f(n - 1, levels){};
         end $$",
        "abs(".repeat(60),
        ")".repeat(60)
    ))
    .expect("create the function");
    assert_eq!(text_value(&mut c, "select f(2, 40)").as_deref(), Some("1"));
    if db.is_real_postgres() {
        return; // It answers or refuses according to its own frames.
    }
    for levels in [200, 400, 500] {
        for calls in [2, 5, 10, 15, 20, 25, 30, 40, 60, 100] {
            match c.simple_query(&format!("select f({calls}, {levels})")) {
                Ok(_) => {}
                Err(e) => assert_eq!(e.code().map(postgres::error::SqlState::code), Some("54001"), "{calls} calls, {levels} levels: {e}"),
            }
        }
    }
    assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
}

#[test]
fn regression_raise_of_a_record_too_long_to_print_fails() {
    let (_db, mut c) = setup();
    // It raised an empty message.
    let row = nested_row(30);
    let e = expect_code(c.simple_query(&format!("do $$ begin raise notice '%', {row}; end $$")), "54000");
    assert_eq!(
        e.as_db_error().map(postgres::error::DbError::message),
        Some("string buffer exceeds maximum allowed length (1073741823 bytes)")
    );
}

/// The most memory a pgmem process has used, in kB, after it ran the statements.
#[cfg(target_os = "linux")]
fn peak_memory(statements: &[String]) -> u64 {
    use std::io::BufRead as _;
    let mut child = std::process::Command::new(env!("CARGO_BIN_EXE_pgmem"))
        .args(["--port", "0"])
        .stdout(std::process::Stdio::piped())
        .spawn()
        .expect("start the pgmem binary");
    let run = || {
        let mut line = String::new();
        std::io::BufReader::new(child.stdout.as_mut()?).read_line(&mut line).ok()?;
        let mut c = postgres::Client::connect(line.split_whitespace().find(|w| w.starts_with("postgres://"))?, postgres::NoTls).ok()?;
        for sql in statements {
            let _ = c.simple_query(sql);
        }
        assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
        let status = std::fs::read_to_string(format!("/proc/{}/status", child.id())).ok()?;
        status.lines().find_map(|l| l.strip_prefix("VmHWM:"))?.split_whitespace().next()?.parse().ok()
    };
    let peak = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run));
    let _ = child.kill();
    let _ = child.wait();
    peak.ok().flatten().expect("the process' peak memory")
}

#[test]
#[cfg(target_os = "linux")]
fn regression_memory_grows_linearly_with_the_depth_of_a_nested_row() {
    // Always the pgmem binary: a process of its own, so that no other test counts.
    let statements = |n: usize| {
        let row = nested_row(n);
        [format!("select {row}"), format!("select {row}::text"), format!("select {row} = {row}"), format!("select row_to_json({row})")]
    };
    let shallow = peak_memory(&statements(2));
    for n in [30, 60] {
        // 34 levels took more than 2 GB. A debug build takes 2 MB of stack for 30 levels.
        let used = peak_memory(&statements(n)).saturating_sub(shallow);
        assert!(used < 1_000 * u64::try_from(n).expect("small"), "{n} levels took {used} kB more than 2");
    }
}

/// Gives `f` a client of `pgmem_wire::serve` on a runtime of the caller's.
fn on_own_runtime(runtime: &mut tokio::runtime::Builder, f: impl FnOnce(&mut postgres::Client)) {
    let runtime = runtime.enable_all().build().expect("runtime");
    let shared = pgmem_wire::Shared::new(std::sync::Arc::default(), std::sync::Arc::default());
    let listener = runtime.block_on(tokio::net::TcpListener::bind("127.0.0.1:0")).expect("bind");
    let port = listener.local_addr().expect("address").port();
    let (stop, stopped) = tokio::sync::watch::channel(false);
    let server = runtime.spawn(pgmem_wire::serve(listener, std::sync::Arc::new(shared), stopped));
    let dsn = format!("host=127.0.0.1 port={port} user=pgmem dbname=pgmem sslmode=disable");
    f(&mut postgres::Client::connect(&dsn, postgres::NoTls).expect("connect"));
    stop.send(true).expect("stop");
    runtime.block_on(server).expect("the server ended");
}

#[test]
fn serve_on_a_callers_runtime_nests_as_deep_as_its_threads_allow() {
    let sum = |n: usize| format!("select {}", chain("1", "+", n));
    // Threads of a size pgmem can't know: an error, not an abort.
    on_own_runtime(&mut tokio::runtime::Builder::new_multi_thread(), |c| {
        assert_eq!(text_value(c, &sum(20)).as_deref(), Some("20"));
        too_deep(c, &sum(1_500));
    });
    on_own_runtime(pgmem_wire::statement_threads(&mut tokio::runtime::Builder::new_multi_thread()), |c| {
        assert_eq!(text_value(c, &sum(1_500)).as_deref(), Some("1500"));
        too_deep(c, &sum(50_000));
    });
}

/// Parsing a cast copied its operand (#844): a long one overflowed the stack, before its depth was checked,
/// and casts with something between them took quadratic time.
#[test]
fn regression_a_cast_does_not_copy_its_operand() {
    let (_db, mut c) = setup();
    for n in [150_000, 550_000] {
        too_deep(&mut c, &format!("select ({})::int", chain("1", "+", n)));
        too_deep(&mut c, &format!("select cast({} as int)", chain("1", "+", n)));
    }
    let started = std::time::Instant::now();
    too_deep(&mut c, &format!("select 'a'{}", "::text collate \"C\"".repeat(12_000)));
    assert!(started.elapsed() < std::time::Duration::from_secs(10), "{:?}", started.elapsed());
}
