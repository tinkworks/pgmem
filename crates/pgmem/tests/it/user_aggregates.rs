//! User-defined aggregates: what the corpus (`ddl/aggregates.slt`) cannot record, checked against
//! PostgreSQL 18.

use crate::support::{expect_code, message, setup, texts};

const SETUP: &str = "CREATE FUNCTION add_plain(int, int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT coalesce($1, 0) + coalesce($2, 0)';
     CREATE AGGREGATE total(int) (sfunc = add_plain, stype = int);
     CREATE TABLE n (v int);
     INSERT INTO n VALUES (1), (2), (NULL)";

fn first(c: &mut postgres::Client, sql: &str) -> Vec<Option<String>> {
    texts(c, sql).into_iter().map(|r| r.into_iter().next().flatten()).collect()
}

/// (message, DETAIL, HINT) of the error `sql` fails with.
fn failure(c: &mut postgres::Client, sql: &str, code: &str) -> (String, Option<String>, Option<String>) {
    let e = expect_code(c.batch_execute(sql), code);
    let db = e.as_db_error();
    (message(&e), db.and_then(|d| d.detail()).map(str::to_owned), db.and_then(|d| d.hint()).map(str::to_owned))
}

#[test]
fn errors_carry_details_and_hints() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    let mut check = |sql: &str, code: &str, message: &str, detail: Option<&str>, hint: Option<&str>| {
        assert_eq!(failure(&mut c, sql, code), (message.to_owned(), detail.map(Into::into), hint.map(Into::into)), "{sql}");
    };
    let kind = "cannot change routine kind";
    check(
        "CREATE OR REPLACE FUNCTION total(int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
        "42809",
        kind,
        Some("\"total\" is an aggregate function."),
        None,
    );
    check(
        "CREATE OR REPLACE AGGREGATE add_plain(int, int) (sfunc = int4_sum, stype = int8)",
        "42883",
        "function int4_sum(bigint, integer, integer) does not exist",
        None,
        None,
    );
    check(
        "CREATE OR REPLACE AGGREGATE total(ORDER BY int) (sfunc = add_plain, stype = int)",
        "42809",
        kind,
        Some("\"total\" is an ordinary aggregate function."),
        None,
    );
    check(
        "CREATE OR REPLACE AGGREGATE total(int) (sfunc = int4_sum, stype = int8)",
        "42P13",
        "cannot change return type of existing function",
        None,
        Some("Use DROP AGGREGATE total(integer) first."),
    );
    check(
        "DROP FUNCTION total(int)",
        "42809",
        "\"total\" is an aggregate function",
        None,
        Some("Use DROP AGGREGATE to drop aggregate functions."),
    );
}

#[test]
fn an_unknown_argument_type_has_a_position() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    let position = |c: &mut postgres::Client, sql: &str| {
        let e = expect_code(c.batch_execute(sql), "42704");
        e.as_db_error().and_then(|d| d.position().cloned())
    };
    assert_eq!(
        position(&mut c, "CREATE AGGREGATE x(foo) (sfunc = add_plain, stype = int)"),
        Some(postgres::error::ErrorPosition::Original(20))
    );
    assert_eq!(position(&mut c, "CREATE AGGREGATE x(int) (sfunc = add_plain, stype = foo)"), None);
}

#[test]
fn dropping_a_state_function_lists_and_takes_the_aggregates() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    c.batch_execute("CREATE VIEW v AS SELECT total(v) FROM n; CREATE VIEW w AS SELECT * FROM v").expect("views");
    let hint = Some("Use DROP ... CASCADE to drop the dependent objects too.".to_owned());
    let on_total = "view v depends on function total(integer)\nview w depends on view v";
    assert_eq!(
        failure(&mut c, "DROP AGGREGATE total(int)", "2BP01"),
        ("cannot drop function total(integer) because other objects depend on it".to_owned(), Some(on_total.to_owned()), hint.clone())
    );
    assert_eq!(
        failure(&mut c, "DROP FUNCTION add_plain(int, int)", "2BP01"),
        (
            "cannot drop function add_plain(integer,integer) because other objects depend on it".to_owned(),
            Some(format!("function total(integer) depends on function add_plain(integer,integer)\n{on_total}")),
            hint
        )
    );
    c.batch_execute("DROP FUNCTION add_plain(int, int) CASCADE").expect("cascade");
    assert_eq!(first(&mut c, "SELECT count(*) FROM pg_proc WHERE proname = 'total'"), [Some("0".to_owned())]);
    assert_eq!(first(&mut c, "SELECT count(*) FROM pg_class WHERE relname IN ('v', 'w')"), [Some("0".to_owned())]);
}

#[test]
fn a_dropped_schema_lists_the_aggregates_outside() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA s;
         CREATE FUNCTION s.f(int, int) RETURNS int LANGUAGE sql AS 'SELECT 1';
         CREATE AGGREGATE outside(int) (sfunc = s.f, stype = int);
         CREATE AGGREGATE s.inside(int) (sfunc = s.f, stype = int);
         CREATE VIEW v AS SELECT outside(1), s.inside(2)",
    )
    .expect("setup");
    let (_, detail, _) = failure(&mut c, "DROP SCHEMA s", "2BP01");
    let detail = detail.unwrap_or_default();
    let mut lines: Vec<&str> = detail.lines().collect();
    lines.sort_unstable();
    assert_eq!(lines.first(), Some(&"function outside(integer) depends on function s.f(integer,integer)"));
    assert_eq!(lines.iter().filter(|l| l.starts_with("view v ")).count(), 1, "{detail}");
    c.batch_execute("DROP SCHEMA s CASCADE").expect("cascade");
    assert_eq!(first(&mut c, "SELECT count(*) FROM pg_aggregate WHERE aggfnoid::oid >= 16384"), [Some("0".to_owned())]);
}

/// Calls through the extended protocol, whose parameters take the types of the arguments.
#[test]
fn parameters_and_prepared_calls() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    let sum = c.prepare("SELECT total(v + $1) FROM n").expect("prepare");
    for (x, want) in [(1, 5), (10, 23)] {
        assert_eq!(c.query_one(&sum, &[&x]).expect("query").get::<_, i32>(0), want);
    }
    assert_eq!(c.query_one("SELECT total($1) FROM n", &[&2]).expect("query").get::<_, i32>(0), 6);
    // An aggregate of the outer query, called in a subquery.
    assert_eq!(first(&mut c, "SELECT (SELECT total(n.v)) FROM n"), [Some("3".to_owned())]);
}

/// A replaced aggregate is what views and later calls run; a transaction can undo it.
#[test]
fn replacing_an_aggregate_in_a_transaction() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    c.batch_execute("CREATE VIEW v AS SELECT total(v) FROM n").expect("view");
    let mut tx = c.transaction().expect("begin");
    tx.batch_execute("CREATE OR REPLACE AGGREGATE total(int) (sfunc = add_plain, stype = int, initcond = '100')").expect("replace");
    assert_eq!(tx.query_one("SELECT * FROM v", &[]).expect("query").get::<_, i32>(0), 103);
    tx.rollback().expect("rollback");
    assert_eq!(first(&mut c, "SELECT * FROM v"), [Some("3".to_owned())]);
}
