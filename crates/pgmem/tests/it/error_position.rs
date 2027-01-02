//! The ErrorResponse `position` field (`P`): the 1-based character offset into the query string
//! as sent that Postgres reports for syntax errors and parse-analysis errors (#245, #166).

use crate::support::{expect_code, setup};
use postgres::Client;
use postgres::error::ErrorPosition;

/// The position a statement sent as a simple Query fails at (`None`: no `P` field).
#[track_caller]
fn simple(c: &mut Client, sql: &str, code: &str) -> Option<u32> {
    original(&expect_code(c.batch_execute(sql), code))
}

/// The position a statement sent as an extended-protocol Parse fails at.
#[track_caller]
fn extended(c: &mut Client, sql: &str, code: &str) -> Option<u32> {
    original(&expect_code(c.prepare(sql), code))
}

fn original(e: &postgres::Error) -> Option<u32> {
    match e.as_db_error()?.position()? {
        ErrorPosition::Original(p) => Some(*p),
        ErrorPosition::Internal { .. } => None,
    }
}

#[test]
fn syntax_errors_point_at_the_offending_token() {
    let (_db, mut c) = setup();
    assert_eq!(simple(&mut c, "SELEC 1", "42601"), Some(1));
    assert_eq!(simple(&mut c, "SELECT 1 FROM;", "42601"), Some(14));
    assert_eq!(simple(&mut c, "SELECT 1 ORDER 2", "42601"), Some(16));
    assert_eq!(simple(&mut c, "SELECT 1 +", "42601"), Some(11));
    assert_eq!(simple(&mut c, "SELECT 'abc", "42601"), Some(8));
}

#[test]
fn syntax_error_positions_count_the_whole_query_string() {
    let (_db, mut c) = setup();
    // A later statement of a multi-statement Query: relative to the whole string.
    assert_eq!(simple(&mut c, "SELECT 1; SELEC 2", "42601"), Some(11));
    // Lines: newlines count as one character each.
    assert_eq!(simple(&mut c, "SELECT 1\n  FROM\n  WHERE", "42601"), Some(19));
    // Characters, not bytes.
    assert_eq!(simple(&mut c, "SELECT 'ééé' 'x' FROM", "42601"), Some(14));
    // Comments, tabs and dollar quotes before the error.
    assert_eq!(simple(&mut c, "/* é\n */ SELEC 1", "42601"), Some(10));
    assert_eq!(simple(&mut c, "SELECT\t$$ü$$ FROM;", "42601"), Some(18));
    assert_eq!(simple(&mut c, "-- ü\nSELECT 1; SELECT nope;", "42703"), Some(23));
}

#[test]
fn undefined_column_position() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE pt (a int, b text)").expect("create");
    assert_eq!(simple(&mut c, "SELECT nope", "42703"), Some(8));
    assert_eq!(simple(&mut c, "SELECT t.nope FROM (SELECT 1 AS a) t", "42703"), Some(8));
    assert_eq!(simple(&mut c, "SELECT a FROM pt ORDER BY zz", "42703"), Some(27));
    assert_eq!(simple(&mut c, "UPDATE pt SET a = 1 WHERE zz = 2", "42703"), Some(27));
    assert_eq!(simple(&mut c, "SELECT a FROM pt WHERE a IN (SELECT zz)", "42703"), Some(37));
    // Multi-line, non-ASCII text before the reference, and a later statement.
    assert_eq!(simple(&mut c, "SELECT\n  a,\n  zz\nFROM pt", "42703"), Some(15));
    assert_eq!(simple(&mut c, "SELECT 'ééé', nope", "42703"), Some(15));
    assert_eq!(simple(&mut c, "SELECT 1; SELECT nope", "42703"), Some(18));
    // Target columns of INSERT and UPDATE.
    assert_eq!(simple(&mut c, "INSERT INTO pt (zz) VALUES (1)", "42703"), Some(17));
    assert_eq!(simple(&mut c, "UPDATE pt SET zz = 1", "42703"), Some(15));
}

#[test]
fn missing_from_entry_and_ambiguous_column_positions() {
    let (_db, mut c) = setup();
    assert_eq!(simple(&mut c, "SELECT u.a FROM (SELECT 1 AS a) t", "42P01"), Some(8));
    assert_eq!(simple(&mut c, "SELECT a FROM (SELECT 1 AS a) x, (SELECT 2 AS a) y", "42702"), Some(8));
}

#[test]
fn undefined_relation_position() {
    let (_db, mut c) = setup();
    assert_eq!(simple(&mut c, "SELECT * FROM nope", "42P01"), Some(15));
    assert_eq!(simple(&mut c, "SELECT * FROM public.nope", "42P01"), Some(15));
    assert_eq!(simple(&mut c, "INSERT INTO nope VALUES (1)", "42P01"), Some(13));
    assert_eq!(simple(&mut c, "UPDATE nope SET a = 1", "42P01"), Some(8));
    assert_eq!(simple(&mut c, "DELETE FROM nope", "42P01"), Some(13));
    // Utility statements carry no position, as in Postgres.
    assert_eq!(simple(&mut c, "TRUNCATE nope", "42P01"), None);
    assert_eq!(simple(&mut c, "DROP TABLE nope", "42P01"), None);
}

#[test]
fn undefined_function_and_operator_positions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE pt (a int, b text)").expect("create");
    assert_eq!(simple(&mut c, "SELECT nofunc(1)", "42883"), Some(8));
    assert_eq!(simple(&mut c, "SELECT public.nofunc(1)", "42883"), Some(8));
    assert_eq!(simple(&mut c, "SELECT sum(b) FROM pt", "42883"), Some(8));
    assert_eq!(simple(&mut c, "SELECT 1 + 'a'::text", "42883"), Some(10));
    assert_eq!(simple(&mut c, "SELECT * FROM pt WHERE b = 1", "42883"), Some(26));
    assert_eq!(simple(&mut c, "SELECT a + b FROM pt", "42883"), Some(10));
}

#[test]
fn invalid_literal_position() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE pt (a int, b text)").expect("create");
    assert_eq!(simple(&mut c, "SELECT 'abc'::int", "22P02"), Some(8));
    assert_eq!(simple(&mut c, "SELECT 1 + 'x'", "22P02"), Some(12));
    assert_eq!(simple(&mut c, "INSERT INTO pt VALUES ('x')", "22P02"), Some(24));
}

#[test]
fn typed_literal_positions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE DOMAIN small AS int").expect("create");
    at(&mut c, "SELECT numeric 'abc'", "22P02", Some(16));
    at(&mut c, "SELECT date 'nope'", "22007", Some(13));
    at(&mut c, "SELECT small 'abc'", "22P02", Some(14));
    at(&mut c, "SELECT regclass 'nope'", "42P01", Some(17));
    at(&mut c, "SELECT interval 'x'", "22007", Some(17));
    at(&mut c, "SELECT interval 'x' day", "22007", Some(17));
    at(&mut c, "SELECT interval(2) 'x'", "22007", Some(20));
    at(&mut c, "SELECT B'12'", "22P02", Some(8));
    at(&mut c, "SELECT 1, X'zz'", "22P02", Some(11));
    let long = "x".repeat(300);
    at(&mut c, &format!("SELECT '{long}', numeric '{long}'"), "22P02", Some(320));
}

#[test]
fn typed_literal_positions_tell_equal_texts_apart() {
    let (_db, mut c) = setup();
    at(&mut c, "SELECT 'abc', numeric 'abc'", "22P02", Some(23));
    at(&mut c, "SELECT text 'abc', numeric 'abc'", "22P02", Some(28));
    at(&mut c, "SELECT numeric 'abc', numeric 'abc'", "22P02", Some(16));
    at(&mut c, "SELECT text 'abc', 'abc'::int", "22P02", Some(20));
    at(&mut c, "SELECT interval '1 day', '1 day'::int", "22P02", Some(26));
}

#[test]
fn extended_protocol_parse_errors_carry_positions() {
    let (_db, mut c) = setup();
    assert_eq!(extended(&mut c, "SELEC 1", "42601"), Some(1));
    assert_eq!(extended(&mut c, "SELECT nope", "42703"), Some(8));
    assert_eq!(extended(&mut c, "SELECT * FROM nope WHERE true", "42P01"), Some(15));
    assert_eq!(extended(&mut c, "SELECT nofunc($1::int)", "42883"), Some(8));
}

#[test]
fn errors_without_a_position_stay_without() {
    let (_db, mut c) = setup();
    // Run-time errors have no position.
    assert_eq!(simple(&mut c, "SELECT 1 / 0", "22012"), None);
    // Errors inside a PL/pgSQL body point into the body (internal position), never into the
    // DO statement.
    assert_eq!(simple(&mut c, "DO $$BEGIN PERFORM nope; END$$", "42703"), None);
}

/// A table the statements below read, and an assertion helper: `at(sql, code, position)`.
fn with_tables() -> (crate::support::TestDb, Client) {
    let (db, mut c) = setup();
    c.batch_execute("CREATE TABLE pt (a int, b text); CREATE TABLE pu (a int, d text)").expect("create");
    (db, c)
}

#[track_caller]
fn at(c: &mut Client, sql: &str, code: &str, position: Option<u32>) {
    assert_eq!(simple(c, sql, code), position, "{sql}");
}

#[test]
fn unknown_type_positions() {
    let (_db, mut c) = with_tables();
    // Multi-line text, as in a migration file.
    at(&mut c, "CREATE TABLE d (\n    id nosuchtype\n)", "42704", Some(25));
    at(&mut c, "CREATE TABLE d2 (id int, x public.nosuchtype)", "42704", Some(28));
    at(&mut c, "CREATE TABLE d3 (id int, x nosuch.foo)", "3F000", Some(28));
    at(&mut c, "CREATE TABLE d4 (id nosuchtype[])", "42704", Some(21));
    at(&mut c, "SELECT 1::nosuchtype", "42704", Some(11));
    at(&mut c, "SELECT CAST(1 AS nosuchtype)", "42704", Some(18));
    at(&mut c, "SELECT nosuchtype 'x'", "42704", Some(8));
    at(&mut c, "CREATE DOMAIN dd AS nosuchtype", "42704", Some(21));
    at(&mut c, "CREATE SEQUENCE sq AS nosuchtype", "42704", Some(23));
    at(&mut c, "PREPARE p (nosuchtype) AS SELECT 1", "42704", Some(12));
    at(&mut c, "ALTER TABLE pt ADD COLUMN z nosuchtype", "42704", Some(29));
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE nosuchtype", "42704", Some(36));
    // A later statement of the query string, after a comment with a multi-byte character.
    at(&mut c, "SELECT 1; -- é\nSELECT 2;\n SELECT nosuchtype 'x'", "42704", Some(34));
    // The message names an array type with its brackets.
    let e = expect_code(c.batch_execute("CREATE TABLE d5 (id nosuchtype[])"), "42704");
    assert_eq!(crate::support::message(&e), "type \"nosuchtype[]\" does not exist");
}

#[test]
fn unknown_types_without_a_position() {
    let (_db, mut c) = with_tables();
    // Postgres locates none of these.
    at(&mut c, "CREATE TYPE cc AS (a nosuchtype)", "42704", None);
    at(&mut c, "CREATE FUNCTION f() RETURNS nosuchtype LANGUAGE sql AS 'select 1'", "42704", None);
    at(&mut c, "DROP FUNCTION nofn(nosuchtype)", "42704", None);
}

#[test]
fn function_parameter_types_are_reported_unquoted() {
    let (_db, mut c) = with_tables();
    let sql = "CREATE FUNCTION f(x nosuchtype) RETURNS int LANGUAGE sql AS 'select 1'";
    let e = expect_code(c.batch_execute(sql), "42704");
    assert_eq!(crate::support::message(&e), "type nosuchtype does not exist");
    assert_eq!(original(&e), Some(21));
}

#[test]
fn grouping_errors_point_at_the_column_or_aggregate() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT a, count(*) FROM pt", "42803", Some(8));
    at(&mut c, "SELECT a, b FROM pt GROUP BY a", "42803", Some(11));
    // Not the first mention: the one outside an aggregate.
    at(&mut c, "SELECT sum(a), a FROM pt", "42803", Some(16));
    at(&mut c, "SELECT pt.a FROM pt GROUP BY pt.b", "42803", Some(8));
    at(&mut c, "SELECT upper(b) FROM pt GROUP BY a", "42803", Some(14));
    at(&mut c, "SELECT sum(count(a)) FROM pt", "42803", Some(12));
}

/// Checks that `sql` fails with `code` where the `^` in it (not sent) stands.
#[track_caller]
fn marked(c: &mut Client, sql: &str, code: &str) {
    let mark = u32::try_from(sql.split('^').next().expect("a first part").chars().count() + 1).expect("short");
    assert!(sql.contains('^'), "{sql}");
    at(c, &sql.replace('^', ""), code, Some(mark));
}

#[test]
fn grouping_errors_point_at_whole_rows_stars_and_grouping_arguments() {
    let (_db, mut c) = with_tables();
    for sql in [
        "SELECT count(*), ^pt FROM pt",
        "SELECT (SELECT ^pt FROM pu LIMIT 1) FROM pt GROUP BY a",
        "SELECT (SELECT to_json(^pt.*) FROM pu LIMIT 1) FROM pt GROUP BY a",
        "SELECT count(*), (SELECT ^pt.a) FROM pt",
        "SELECT ^* FROM pt GROUP BY a",
        "SELECT a, ^pt.* FROM pt GROUP BY a",
        "SELECT grouping(^a) FROM pt",
        "SELECT a, (SELECT grouping(pt.a, ^pt.b)) FROM pt GROUP BY a",
        "SELECT a FROM pt ORDER BY (SELECT grouping(^pt.a))",
        "SELECT sum(^grouping(a)) FROM pt GROUP BY a",
        "SELECT sum(^row_number() OVER ()) FROM pt",
    ] {
        marked(&mut c, sql, "42803");
    }
}

#[test]
fn distinct_errors_point_at_the_order_by_or_distinct_on_expression() {
    let (_db, mut c) = with_tables();
    for sql in [
        "SELECT DISTINCT a FROM pt ORDER BY ^b",
        "SELECT DISTINCT a + 1 FROM pt ORDER BY ^a",
        "SELECT DISTINCT ON (^a) a FROM pt ORDER BY b, a",
        "SELECT DISTINCT ON (a, ^b) a FROM pt ORDER BY a + 1, b, a",
        "SELECT DISTINCT ON (a, ^b) a FROM pt ORDER BY a, a + 1, a",
        "SELECT DISTINCT (SELECT 1 FROM pu WHERE pt.a = 1 LIMIT 1) FROM pt ORDER BY ^(SELECT 2 FROM pu WHERE pt.a = 1 LIMIT 1)",
    ] {
        marked(&mut c, sql, "42P10");
    }
}

#[test]
fn aggregates_outside_queries_point_at_the_call() {
    let (_db, mut c) = with_tables();
    for sql in [
        "UPDATE pt SET a = ^sum(a)",
        // The one in SET, not the one in the subquery's select list.
        "UPDATE pt SET a = (SELECT sum(x) FROM (SELECT 1 AS x) q) + ^sum(a)",
        "UPDATE pt SET a = max(^sum(a))",
        "SELECT a FROM pt LIMIT ^max(1)",
        "SELECT max(1) FROM pt OFFSET ^max(1)",
        "MERGE INTO pt USING pu ON pt.a = 1 WHEN MATCHED AND ^sum(pt.a) > 1 THEN DELETE",
        "CREATE INDEX ON pt (^sum(a))",
        "CREATE INDEX ON pt (a) WHERE ^sum(a) > 1",
        "SELECT a FROM pt WHERE (SELECT ^grouping(pt.a)) = 0",
    ] {
        marked(&mut c, sql, "42803");
    }
}

#[test]
fn misplaced_aggregates_and_window_calls_point_at_the_call() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT * FROM pt WHERE count(*) > 1", "42803", Some(24));
    // The one in WHERE, not the one in the select list.
    at(&mut c, "SELECT sum(a) FROM pt WHERE sum(a) > 1", "42803", Some(29));
    at(&mut c, "UPDATE pt SET a = 1 WHERE sum(a) > 1", "42803", Some(27));
    at(&mut c, "SELECT a FROM pt GROUP BY count(*)", "42803", Some(27));
    at(&mut c, "SELECT a FROM pt JOIN pu ON sum(pt.a) > 1", "42803", Some(29));
    at(&mut c, "SELECT a FROM pt GROUP BY a HAVING a > 0 AND row_number() OVER () > 1", "42P20", Some(46));
    at(&mut c, "CREATE TABLE x (a int DEFAULT sum(1))", "42803", Some(31));
    at(&mut c, "CREATE TABLE x (a int CHECK (sum(a) > 1))", "42803", Some(30));
}

#[test]
fn operator_positions_tell_equal_operators_apart() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT -b FROM pt", "42883", Some(8));
    at(&mut c, "SELECT ~b FROM pt", "42883", Some(8));
    // The second `+` is the one that fails.
    at(&mut c, "SELECT a + 1, b + 1 FROM pt", "42883", Some(17));
    at(&mut c, "SELECT a = 1, b = 1 FROM pt", "42883", Some(17));
}

#[test]
fn type_mismatch_positions_point_at_the_expression() {
    let (_db, mut c) = with_tables();
    // The same expression in the select list and in WHERE: the one in WHERE is wrong.
    at(&mut c, "SELECT a FROM pt WHERE a", "42804", Some(24));
    at(&mut c, "SELECT a, NOT a FROM pt", "42804", Some(15));
    at(&mut c, "SELECT CASE WHEN a THEN 1 END FROM pt", "42804", Some(18));
    at(&mut c, "SELECT a FROM pt WHERE a AND b", "42804", Some(24));
    at(&mut c, "SELECT a FROM pt WHERE a > 0 AND a", "42804", Some(34));
    at(&mut c, "SELECT coalesce(a, b) FROM pt", "42804", Some(20));
    at(&mut c, "SELECT greatest(a, b) FROM pt", "42804", Some(20));
    at(&mut c, "SELECT ARRAY[1, 'a'::text]", "42804", Some(17));
}

#[test]
fn dml_and_clause_positions() {
    let (_db, mut c) = with_tables();
    // The repeated column, not the first mention.
    at(&mut c, "INSERT INTO pt (a, a) VALUES (1, 2)", "42701", Some(20));
    // The first expression without a column, in the row that has it.
    at(&mut c, "INSERT INTO pt VALUES (1, 'a', 3), (2, 'b')", "42601", Some(32));
    at(&mut c, "INSERT INTO pt VALUES (1, 'a'), (2, 'b', 3)", "42601", Some(34));
    at(&mut c, "SELECT a FROM pt ORDER BY 5", "42P10", Some(27));
    // Not the `6` of the select list.
    at(&mut c, "SELECT 6 FROM pt GROUP BY 6, 7", "42P10", Some(27));
    at(&mut c, "SELECT x.* FROM pt", "42P01", Some(8));
    at(&mut c, "SELECT a FROM pt FOR UPDATE OF zz", "42P01", Some(32));
    at(&mut c, "SELECT a FROM pt FOR UPDATE OF public.pt", "42601", Some(32));
    at(&mut c, "SELECT 1 FROM generate_series(1, 2) g FOR SHARE OF g", "0A000", Some(52));
    at(&mut c, "SELECT * FROM nofunc(1)", "42883", Some(15));
    at(&mut c, "SELECT * FROM generate_series(1, 2) WHERE nofn(1)", "42883", Some(43));
    at(&mut c, "SELECT t1.a FROM pt t1 JOIN pu t2 ON t1.a = t2.zz", "42703", Some(45));
    at(&mut c, "SELECT 'ééé', pt.zz FROM pt", "42703", Some(15));
}

#[test]
fn syntax_errors_in_unterminated_constructs_and_unlocated_parser_errors() {
    let (_db, mut c) = setup();
    assert_eq!(simple(&mut c, "SELECT 1 AS \"abc", "42601"), Some(13));
    assert_eq!(simple(&mut c, "SELECT /* abc", "42601"), Some(8));
    assert_eq!(simple(&mut c, "SELECT 1; SELECT $tag$abc", "42601"), Some(18));
    assert_eq!(simple(&mut c, "SELECT 'é', FROM", "42601"), Some(13));
    assert_eq!(simple(&mut c, "SELECT $", "42601"), Some(8));
    let e = expect_code(c.batch_execute("SELECT 1 AS \"abc"), "42601");
    assert_eq!(crate::support::message(&e), "unterminated quoted identifier at or near \"\"abc\"");
}

#[test]
fn numbers_with_letters_after_them_and_delete_without_from() {
    let (_db, mut c) = setup();
    for (sql, message, position) in [
        ("SELECT 'é', 10s", "trailing junk after numeric literal at or near \"10s\"", 13),
        ("SELECT 0x1g", "trailing junk after numeric literal at or near \"0x1g\"", 8),
        ("SELECT 1 LIMIT 10s", "trailing junk after numeric literal at or near \"10s\"", 16),
        ("SELECT $1a", "trailing junk after parameter at or near \"$1a\"", 8),
        ("DELETE t", "syntax error at or near \"t\"", 8),
        ("DELETE t FROM t", "syntax error at or near \"t\"", 8),
        ("SELECT 1_000$", "trailing junk after numeric literal at or near \"1_000$\"", 8),
        ("SELECT 1.5_0$a", "trailing junk after numeric literal at or near \"1.5_0$a\"", 8),
        ("DELETE 't'", "syntax error at or near \"'t'\"", 8),
        ("DELETE t.*", "syntax error at or near \"t\"", 8),
        ("DELETE t.* FROM t", "syntax error at or near \"t\"", 8),
        ("DELETE FROM 5", "syntax error at or near \"5\"", 13),
        ("DELETE FROM", "syntax error at end of input", 12),
    ] {
        assert_eq!(simple(&mut c, sql, "42601"), Some(position), "{sql}");
        assert_eq!(extended(&mut c, sql, "42601"), Some(position), "{sql}");
        assert_eq!(crate::support::message(&expect_code(c.batch_execute(sql), "42601")), message, "{sql}");
    }
}

#[test]
fn rewritten_statements_keep_positions_into_the_text_as_sent() {
    let (_db, mut c) = with_tables();
    // Each of these is rewritten before parsing; the error comes after the rewritten part.
    at(&mut c, "SELECT concat(VARIADIC ARRAY['a']), nope FROM pt", "42703", Some(37));
    at(&mut c, "SELECT substring('abc' SIMILAR 'a' ESCAPE '#'), nope", "42703", Some(49));
    at(&mut c, "SELECT a FROM pt FOR NO KEY UPDATE OF zz", "42P01", Some(39));
}

#[test]
fn alter_table_expressions_and_domain_checks_carry_no_position() {
    let (_db, mut c) = with_tables();
    c.batch_execute("CREATE DOMAIN dom AS int").expect("domain");
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a SET DEFAULT 'x'", "22P02", None);
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a SET DEFAULT 1 + 'x'", "22P02", None);
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a SET DEFAULT nofunc(1)", "42883", None);
    at(&mut c, "ALTER TABLE pt ADD CONSTRAINT ck CHECK (a = 'x')", "22P02", None);
    at(&mut c, "ALTER TABLE pt ADD CONSTRAINT ck2 CHECK (zz = 1)", "42703", None);
    at(&mut c, "ALTER TABLE pt ADD CONSTRAINT ck3 CHECK (nofunc(a))", "42883", None);
    at(&mut c, "ALTER TABLE pt ADD COLUMN z int DEFAULT 'x'", "22P02", None);
    at(&mut c, "ALTER TABLE pt ADD COLUMN z2 int CHECK (z2 = 'x')", "22P02", None);
    at(&mut c, "ALTER DOMAIN dom SET DEFAULT 'x'", "22P02", None);
    at(&mut c, "ALTER DOMAIN dom ADD CONSTRAINT dck CHECK (VALUE = 'x')", "22P02", None);
    // CREATE TABLE's DEFAULT/CHECK and CREATE DOMAIN's DEFAULT locate their expressions;
    // CREATE DOMAIN's CHECK does not.
    at(&mut c, "CREATE TABLE x (a int DEFAULT 'x')", "22P02", Some(31));
    at(&mut c, "CREATE TABLE y (a int CHECK (a = 'x'))", "22P02", Some(34));
    at(&mut c, "CREATE TABLE z (a int DEFAULT nofunc(1))", "42883", Some(31));
    at(&mut c, "CREATE DOMAIN d1 AS int DEFAULT 'x'", "22P02", Some(33));
    at(&mut c, "CREATE DOMAIN d2 AS int CHECK (VALUE = 'x')", "22P02", None);
}

#[test]
fn wrong_calls_of_user_functions_in_ddl_show_the_name_as_written() {
    let (_db, mut c) = with_tables();
    c.batch_execute("CREATE FUNCTION norm(text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)'").expect("function");
    let mut wrong = |sql: &str, name: &str, position: Option<u32>| {
        let e = expect_code(c.simple_query(sql), "42883");
        assert_eq!(crate::support::message(&e), format!("function {name}(integer) does not exist"), "{sql}");
        assert_eq!(original(&e), position, "{sql}");
    };
    wrong("CREATE TABLE t (a int, CHECK (norm(a) <> 'x'))", "norm", Some(31));
    wrong("CREATE TABLE t (a int, CHECK (public.norm(a) <> 'x'))", "public.norm", Some(31));
    wrong("CREATE TABLE t (a text CHECK (norm(a) <> 'x'), b text DEFAULT norm(1))", "norm", Some(63));
    wrong("CREATE TABLE t (a int, b text GENERATED ALWAYS AS (norm(a)) STORED)", "norm", Some(52));
    wrong("CREATE INDEX ON pt (norm(b), norm(a))", "norm", Some(30));
    wrong("CREATE INDEX ON pt (b) WHERE norm(a) = 'x'", "norm", Some(30));
    wrong("CREATE DOMAIN d AS text DEFAULT norm(1)", "norm", Some(33));
    wrong("ALTER TABLE pt ALTER COLUMN a TYPE text USING norm(a)", "norm", Some(47));
    wrong("ALTER TABLE pt ADD CHECK (norm(a) <> 'x')", "norm", None);
    wrong("ALTER TABLE pt ALTER COLUMN b SET DEFAULT norm(1)", "norm", None);
}

#[test]
fn errors_around_user_functions_and_types_in_ddl_keep_their_position() {
    let (_db, mut c) = with_tables();
    c.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS citext;
         CREATE FUNCTION norm(text) RETURNS text LANGUAGE sql IMMUTABLE AS 'SELECT lower($1)'",
    )
    .expect("function");
    at(&mut c, "CREATE TABLE t (a text, CHECK (CASE WHEN norm(a) THEN true END))", "42804", Some(42));
    at(&mut c, "CREATE TABLE t (a text, CHECK (CASE WHEN a::citext THEN true END))", "42804", Some(42));
    at(&mut c, "CREATE TABLE t (a text, CHECK (COALESCE(norm(a), 1) = 'x'))", "42804", Some(50));
    // A function that is no aggregate or window function is refused as in a query.
    expect_code(c.batch_execute("CREATE TABLE t (a text, CHECK (norm(DISTINCT a) <> 'x'))"), "42809");
    expect_code(c.batch_execute("CREATE TABLE t (a text, CHECK (norm(a) OVER () <> 'x'))"), "42809");
}

#[test]
fn alter_column_type_using_carries_positions() {
    let (_db, mut c) = with_tables();
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE int USING 'x'", "22P02", Some(46));
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE int USING zz", "42703", Some(46));
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE int USING nofunc(a)", "42883", Some(46));
    // Type names in ALTER COLUMN TYPE are located too.
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE nosuchtype", "42704", Some(36));
}

#[test]
fn altering_an_inherited_columns_type_points_at_the_column() {
    let (_db, mut c) = with_tables();
    c.batch_execute(
        "CREATE TABLE ip (a int, x int) PARTITION BY RANGE (a); CREATE TABLE ip1 PARTITION OF ip FOR VALUES FROM (0) TO (10);
         CREATE TABLE ii (x int); CREATE TABLE ij () INHERITS (ii)",
    )
    .expect("tables");
    at(&mut c, "ALTER TABLE ip1 ALTER COLUMN x TYPE bigint", "42P16", Some(30));
    at(&mut c, "ALTER TABLE ip1 ALTER x TYPE bigint USING x::bigint", "42P16", Some(23));
    at(&mut c, "ALTER TABLE ij ALTER x TYPE bigint", "42P16", Some(22));
}

#[test]
fn alter_column_type_using_incompatible_type_and_constant_errors() {
    let (_db, mut c) = with_tables();
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING b"), "42804");
    assert_eq!(crate::support::message(&e), "result of USING clause for column \"a\" cannot be cast automatically to type integer");
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("You might need to add an explicit cast."));
    assert_eq!(original(&e), None);
    // Multiple ALTER COLUMN actions name the failing column.
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN b TYPE varchar USING b, ALTER COLUMN a TYPE int USING b"), "42804");
    assert_eq!(crate::support::message(&e), "result of USING clause for column \"a\" cannot be cast automatically to type integer");
    assert_eq!(e.as_db_error().and_then(|d| d.hint()), Some("You might need to add an explicit cast."));
    assert_eq!(original(&e), None);
    // Constant-folded USING expressions fail even on an empty table; column-dependent ones
    // only run for rows.
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING 1 / 0"), "22012");
    assert_eq!(crate::support::message(&e), "division by zero");
    assert_eq!(original(&e), None);
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING a + 1 / 0"), "22012");
    assert_eq!(crate::support::message(&e), "division by zero");
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a TYPE int USING ('x' || '')::int", "22P02", None);
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING abs(-2147483648)"), "22003");
    assert_eq!(crate::support::message(&e), "integer out of range");
    assert_eq!(original(&e), None);
    c.batch_execute(
        "ALTER TABLE pt ALTER COLUMN a TYPE int USING a / 0;
         ALTER TABLE pt ALTER COLUMN a TYPE int USING CASE WHEN false THEN 1 / 0 ELSE 1 END;
         ALTER TABLE pt ALTER COLUMN a TYPE int USING COALESCE(1, 1 / 0)",
    )
    .expect("column-dependent or unreachable constants are not evaluated");
}

#[test]
fn alter_column_type_using_rejects_subqueries() {
    let (_db, mut c) = with_tables();
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING (SELECT 1 / 0)"), "0A000");
    assert_eq!(crate::support::message(&e), "cannot use subquery in transform expression");
    assert_eq!(original(&e), Some(46));
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE text USING (SELECT true)::text"), "0A000");
    assert_eq!(crate::support::message(&e), "cannot use subquery in transform expression");
    assert_eq!(original(&e), Some(47));
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE int USING EXISTS (SELECT 1)"), "0A000");
    assert_eq!(original(&e), Some(46));
    let e = expect_code(c.simple_query("ALTER TABLE pt ALTER COLUMN a TYPE text USING ARRAY(SELECT 1)::text"), "0A000");
    assert_eq!(original(&e), Some(47));
}

#[test]
fn alter_column_type_using_skips_volatile_functions() {
    let (_db, mut c) = with_tables();
    c.batch_execute("CREATE TABLE lockt (a int)").expect("lockt");
    for expr in [
        "pg_try_advisory_lock(4242)::text",
        "pg_try_advisory_xact_lock(4242)::text",
        "pg_try_advisory_lock_shared(4242)::text",
        "pg_try_advisory_xact_lock_shared(4242)::text",
        "pg_advisory_lock(4242)::text",
        "pg_advisory_xact_lock(4242)::text",
        "pg_advisory_lock_shared(4242)::text",
        "pg_advisory_xact_lock_shared(4242)::text",
        "pg_advisory_unlock(4242)::text",
        "pg_advisory_unlock_shared(4242)::text",
        "pg_advisory_unlock_all()::text",
    ] {
        c.batch_execute(&format!("ALTER TABLE lockt ALTER COLUMN a TYPE text USING {expr}")).expect(expr);
        let locks = crate::support::texts(&mut c, "SELECT count(*) FROM pg_locks WHERE locktype = 'advisory'");
        assert_eq!(locks, [[Some("0".to_owned())]], "{expr}");
    }
}

#[test]
fn constraint_and_domain_grammar_errors_have_positions() {
    let (_db, mut c) = with_tables();
    // A key naming an unknown column is located at its constraint.
    at(&mut c, "CREATE TABLE k1 (a int, PRIMARY KEY (zz))", "42703", Some(25));
    at(&mut c, "CREATE TABLE k2 (a int, UNIQUE (a, zz))", "42703", Some(25));
    at(&mut c, "CREATE TABLE k3 (a int, CONSTRAINT u UNIQUE (zz))", "42703", Some(25));
    at(&mut c, "CREATE TABLE k4 (a int) PARTITION BY RANGE (zz)", "42703", Some(45));
    // Conflicting domain clauses: at the one that conflicts.
    at(&mut c, "CREATE DOMAIN dm AS int NOT NULL NULL", "42601", Some(34));
    at(&mut c, "CREATE DOMAIN dm AS int NOT NULL CONSTRAINT n NOT NULL", "42P17", Some(34));
    at(&mut c, "CREATE DOMAIN dm AS int DEFAULT 1 DEFAULT 2", "42601", Some(35));
    at(&mut c, "CREATE DOMAIN dm AS int COLLATE \"C\" COLLATE \"C\"", "42601", Some(37));
    at(&mut c, "CREATE DOMAIN dm AS int COLLATE \"C\"", "42804", Some(21));
}

#[test]
fn extended_protocol_parse_reports_the_new_positions() {
    let (_db, mut c) = with_tables();
    assert_eq!(extended(&mut c, "SELECT 1::nosuchtype", "42704"), Some(11));
    assert_eq!(extended(&mut c, "SELECT a, count(*) FROM pt", "42803"), Some(8));
    assert_eq!(extended(&mut c, "SELECT a FROM pt WHERE a", "42804"), Some(24));
}

// The cases of #308.

#[test]
fn keyword_operators_are_located_at_their_first_word() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT 1, b IN (1, 2) FROM pt", "42883", Some(13));
    at(&mut c, "SELECT b NOT IN (1) FROM pt", "42883", Some(10));
    at(&mut c, "SELECT a IN (SELECT b FROM pt) FROM pt", "42883", Some(10));
    at(&mut c, "SELECT (a, b) IN (SELECT 1, 2) FROM pt", "42883", Some(15));
    at(&mut c, "SELECT (a, b) IN ((1, 2)) FROM pt", "42883", Some(15));
    at(&mut c, "SELECT b LIKE 1 FROM pt", "42883", Some(10));
    at(&mut c, "SELECT b NOT ILIKE a FROM pt", "42883", Some(10));
    at(&mut c, "SELECT a SIMILAR TO 'x' FROM pt", "42883", Some(10));
    at(&mut c, "SELECT a IS DISTINCT FROM b FROM pt", "42883", Some(10));
    at(&mut c, "SELECT (a, b) IS DISTINCT FROM (1, 2) FROM pt", "42883", Some(15));
    at(&mut c, "SELECT a NOT BETWEEN 1 AND b FROM pt", "42883", Some(10));
    at(&mut c, "SELECT CASE a WHEN 1 THEN 2 WHEN b THEN 3 END FROM pt", "42883", Some(29));
    // ANY and ALL: at the operator before them.
    at(&mut c, "SELECT a = 1, a = ANY (SELECT b FROM pt) FROM pt", "42883", Some(17));
    at(&mut c, "SELECT a <> ALL (ARRAY['x'::text]) FROM pt", "42883", Some(10));
    at(&mut c, "SELECT a = ANY (1) FROM pt", "42809", Some(10));
    // Operands sqlparser gives no exact span: a cast, a function call, parentheses, a row.
    at(&mut c, "SELECT a::text = 1 FROM pt", "42883", Some(16));
    at(&mut c, "SELECT CAST(a AS text) = 1 FROM pt", "42883", Some(24));
    at(&mut c, "SELECT ('a'::text) = 1", "42883", Some(20));
    at(&mut c, "SELECT lower('a') = 1", "42883", Some(19));
    at(&mut c, "SELECT lower(b) + 1 FROM pt", "42883", Some(17));
    at(&mut c, "SELECT a FROM pt WHERE pg_catalog.lower(b) = a", "42883", Some(44));
    at(&mut c, "SELECT coalesce(b, 'x') * 2 FROM pt", "42883", Some(25));
    at(&mut c, "SELECT (a) = b FROM pt", "42883", Some(12));
    at(&mut c, "SELECT (a, b) < (1, 2) FROM pt", "42883", Some(15));
    let e = expect_code(c.batch_execute("SELECT b NOT LIKE a FROM pt"), "42883");
    assert_eq!(crate::support::message(&e), "operator does not exist: text !~~ integer");
}

#[test]
fn column_counts_and_set_operation_types_are_located_at_the_output() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT 1 UNION SELECT 1, 2", "42601", Some(23));
    at(&mut c, "SELECT 1 UNION SELECT 2 UNION SELECT 3, 4", "42601", Some(38));
    at(&mut c, "SELECT 1 EXCEPT SELECT * FROM pt", "42601", Some(24));
    at(&mut c, "WITH RECURSIVE w AS (SELECT 1 UNION ALL SELECT 1, 2 FROM w) SELECT * FROM w", "42601", Some(48));
    at(&mut c, "SELECT 1, 2 UNION SELECT 3, 'a'::text", "42804", Some(29));
    at(&mut c, "SELECT 1 UNION SELECT 'x'", "22P02", Some(23));
    at(&mut c, "SELECT 1, (SELECT a, b FROM pt)", "42601", Some(11));
    at(&mut c, "SELECT ARRAY(SELECT 1, 2)", "42601", Some(8));
    at(&mut c, "SELECT a IN (SELECT 1, 2) FROM pt", "42601", Some(10));
    at(&mut c, "SELECT (a, b) IN (SELECT 1) FROM pt", "42601", Some(15));
    at(&mut c, "WITH w(x, y, z) AS (SELECT 1, 2) SELECT 1", "42P10", Some(6));
    at(&mut c, "UPDATE pt SET (a, b) = (SELECT 1)", "42601", Some(24));
    at(&mut c, "INSERT INTO pt (a) SELECT 1, 2", "42601", Some(30));
    at(&mut c, "INSERT INTO pt (a, b) VALUES (1)", "42601", Some(20));
    at(&mut c, "VALUES (1), ('a'::text)", "42804", Some(14));
}

#[test]
fn windows_and_on_conflict_positions() {
    let (_db, mut c) = with_tables();
    c.batch_execute("CREATE TABLE pk (a int PRIMARY KEY, b text)").expect("create");
    at(&mut c, "SELECT sum(a) OVER w FROM pt", "42704", Some(20));
    at(&mut c, "SELECT sum(a) OVER (w ORDER BY a) FROM pt", "42704", Some(20));
    at(&mut c, "SELECT 1 FROM pt WINDOW w AS (x)", "42704", Some(30));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT (a, zz) DO NOTHING", "42703", Some(44));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT DO UPDATE SET b = 'x'", "42601", Some(32));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT (a) DO UPDATE SET a = excluded.b", "42804", Some(66));
    // Expression elements are lowered apart from the statement.
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT ((zz + 1)) DO NOTHING", "42703", Some(46));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT (nofunc(a)) DO NOTHING", "42883", Some(45));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT (a DESC) DO NOTHING", "42P10", Some(44));
    at(&mut c, "INSERT INTO pk VALUES (1, 'x') ON CONFLICT (b) DO NOTHING", "42P10", None);
}

#[test]
fn create_table_elements_and_type_modifiers_are_located() {
    let (_db, mut c) = with_tables();
    at(&mut c, "CREATE TABLE t (x text COLLATE \"C\", a text NOT NULL COLLATE nope)", "42704", Some(53));
    at(&mut c, "CREATE TABLE t (x text COLLATE \"C\", a int COLLATE \"C\")", "42804", Some(43));
    at(&mut c, "SELECT b COLLATE nope FROM pt", "42704", Some(10));
    at(&mut c, "SELECT a COLLATE \"C\" FROM pt", "42804", Some(10));
    at(&mut c, "ALTER TABLE pt ALTER COLUMN b TYPE text COLLATE nope", "42704", Some(41));
    at(&mut c, "ALTER TABLE pt ADD COLUMN z text COLLATE nope", "42704", Some(34));
    at(&mut c, "CREATE TABLE t (a int, LIKE nope INCLUDING ALL)", "42P01", Some(29));
    // Postgres does not locate a repeated column.
    at(&mut c, "CREATE TABLE t (a int, b int, a text)", "42701", None);
    at(&mut c, "CREATE TABLE t (x varchar(5), a varchar(0))", "22023", Some(33));
    at(&mut c, "CREATE TABLE t (a pg_catalog.varchar(0))", "22023", Some(19));
    at(&mut c, "CREATE TABLE t (a bit varying(0)[])", "22023", Some(19));
    at(&mut c, "SELECT 1::numeric(5), 1::numeric(0)", "22023", Some(26));
    at(&mut c, "SELECT 1::numeric(10, -2000)", "22023", Some(11));
    at(&mut c, "CREATE TABLE t (a int4(5))", "42601", Some(19));
    at(&mut c, "CREATE TYPE cc AS (a varchar(0))", "22023", None);
}

#[test]
fn names_of_sequences_and_relations_in_constants_are_located() {
    let (_db, mut c) = with_tables();
    at(&mut c, "SELECT nextval('nosuch')", "42P01", Some(16));
    at(&mut c, "SELECT 1, nextval('nosch.nosuch')", "42P01", Some(19));
    at(&mut c, "SELECT regclass 'nosuch'", "42P01", Some(17));
    at(&mut c, "SELECT int 'x'", "22P02", Some(12));
    at(&mut c, "CREATE TABLE t (a int DEFAULT nextval('nosuch'))", "42P01", Some(39));
    at(&mut c, "ALTER TABLE pt ALTER COLUMN a SET DEFAULT nextval('nosuch')", "42P01", None);
    // A sequence the statement creates itself.
    c.batch_execute("CREATE TABLE own (id serial, b int DEFAULT nextval('own_id_seq'))").expect("own sequence");
}

#[test]
fn syntax_errors_point_at_the_token_postgres_rejects() {
    let (_db, mut c) = with_tables();
    let near = |c: &mut Client, sql: &str, token: &str, position: u32| {
        let e = expect_code(c.batch_execute(sql), "42601");
        assert_eq!(crate::support::message(&e), format!("syntax error at or near \"{token}\""), "{sql}");
        assert_eq!(original(&e), Some(position), "{sql}");
    };
    near(&mut c, "SELECT a, FROM pt", "FROM", 11);
    near(&mut c, "SELECT CASE WHEN a THEN END FROM pt", "END", 25);
    near(&mut c, "SELECT CASE WHEN a > 1 THEN 1 ELSE END FROM pt", "END", 36);
    near(&mut c, "SELECT sum(a) OVER (PARTITION a) FROM pt", "a", 31);
    near(&mut c, "SELECT sum(a) OVER (ORDER a) FROM pt", "a", 27);
    near(&mut c, "UPDATE pt SET a = WHERE a = 1", "WHERE", 19);
    near(&mut c, "DELETE pt", "pt", 8);
    // The first error counts, not one after it.
    near(&mut c, "SELECT 1 1, FROM pt", "1", 10);
    at(&mut c, "SELECT ARRAY[1,", "42601", Some(16));
}

#[test]
fn untyped_constants_in_an_insert_source_take_the_columns_type() {
    let (_db, mut c) = with_tables();
    at(&mut c, "INSERT INTO pt SELECT 'x'", "22P02", Some(23));
    at(&mut c, "INSERT INTO pt (b, a) SELECT 'y', 'x'", "22P02", Some(35));
    // Sorting, DISTINCT and a set operation make them text first.
    at(&mut c, "INSERT INTO pt SELECT DISTINCT 'x'", "42804", Some(32));
    at(&mut c, "INSERT INTO pt SELECT 'x' ORDER BY 1", "42804", Some(23));
    at(&mut c, "INSERT INTO pt SELECT '1' UNION ALL SELECT '2'", "42804", Some(23));
    c.batch_execute("INSERT INTO pt SELECT '7', 'y' WHERE true; INSERT INTO pt SELECT NULL, NULL").expect("insert");
    let one = c.prepare("INSERT INTO pt SELECT $1, $2").expect("prepare");
    assert_eq!(one.params(), [postgres::types::Type::INT4, postgres::types::Type::TEXT]);
    assert_eq!(
        crate::support::texts(&mut c, "SELECT a::text, b FROM pt ORDER BY a NULLS LAST"),
        [[Some("7".to_owned()), Some("y".to_owned())], [None, None]]
    );
}

#[test]
fn prefix_operators_on_untyped_constants() {
    let (_db, mut c) = setup();
    let e = expect_code(c.batch_execute("SELECT 1, -'1'"), "42725");
    assert_eq!(crate::support::message(&e), "operator is not unique: - unknown");
    assert_eq!(original(&e), Some(11));
    at(&mut c, "SELECT ~'1'", "42725", Some(8));
    at(&mut c, "SELECT +'x'", "22P02", Some(9));
    assert_eq!(crate::support::texts(&mut c, "SELECT (+'1')::text, (@ '-1')::text"), [[Some("1".to_owned()), Some("1".to_owned())]]);
}

/// The internal position and query (`p`, `q`) a statement fails with.
#[track_caller]
fn internal(c: &mut Client, sql: &str, code: &str) -> (u32, String) {
    match expect_code(c.batch_execute(sql), code).as_db_error().and_then(|e| e.position().cloned()) {
        Some(ErrorPosition::Internal { position, query }) => (position, query),
        other => panic!("{sql}: {other:?}"),
    }
}

#[test]
fn errors_in_running_function_bodies_carry_the_internal_query() {
    let (_db, mut c) = with_tables();
    let mut inside = |sql: &str, code: &str, position: u32, query: &str| {
        assert_eq!(internal(&mut c, sql, code), (position, query.to_owned()), "{sql}");
    };
    inside("DO $$BEGIN PERFORM nope; END$$", "42703", 8, "SELECT nope");
    inside("DO $$DECLARE x int; BEGIN x := nope; END$$", "42703", 6, "x := nope");
    inside("DO $$BEGIN IF nope THEN NULL; END IF; END$$", "42703", 1, "nope");
    inside("DO $$BEGIN UPDATE pt SET a = 1 WHERE zz = 2; END$$", "42703", 27, "UPDATE pt SET a = 1 WHERE zz = 2");
    // Variables stay names; the INTO clause is blanked out.
    inside("DO $$DECLARE v int := 1; BEGIN PERFORM v + nope; END$$", "42703", 12, "SELECT v + nope");
    inside("DO $$DECLARE x int; BEGIN SELECT a INTO x FROM pt WHERE zz = 1; END$$", "42703", 31, "SELECT a        FROM pt WHERE zz = 1");
    inside("DO $$BEGIN EXECUTE 'SELECT nope'; END$$", "42703", 8, "SELECT nope");
    inside(
        "SET check_function_bodies = off; CREATE FUNCTION bad(x int) RETURNS int LANGUAGE sql AS 'SELECT x + nope'; SELECT bad(1)",
        "42703",
        12,
        "SELECT x + nope",
    );
    inside(
        "CREATE FUNCTION pl(x int) RETURNS int LANGUAGE plpgsql AS $$BEGIN RETURN x + nope; END$$; SELECT pl(1)",
        "42703",
        5,
        "x + nope",
    );
    // A syntax error is found before the block runs, and points into the statement.
    at(&mut c, "DO $$BEGIN PERFORM 1 +; END$$", "42601", Some(23));
    at(&mut c, "DO $$BEGIN PERFORM 1 END$$", "42601", Some(25));
}

#[test]
fn sql_function_bodies_are_checked_when_created() {
    let (_db, mut c) = with_tables();
    // The position is in the CREATE FUNCTION statement.
    at(&mut c, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT nope'", "42703", Some(57));
    at(&mut c, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $b$\n SELECT 1; SELECT nope$b$", "42703", Some(71));
    at(&mut c, "CREATE FUNCTION f() RETURNS text LANGUAGE sql AS 'SELECT ''a'' || nope'", "42703", Some(67));
    at(&mut c, "CREATE FUNCTION f(x int) RETURNS int LANGUAGE sql AS $$SELECT $2$$", "42P02", Some(63));
    at(&mut c, "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$SELEC 1$$", "42601", Some(51));
    at(&mut c, "CREATE FUNCTION f() RETURNS int LANGUAGE sql RETURN nope", "42703", Some(53));
    at(&mut c, "CREATE PROCEDURE f() LANGUAGE sql AS $$INSERT INTO nope VALUES (1)$$", "42P01", Some(52));
    let mut mismatch = |sql: &str, detail: &str| {
        let e = expect_code(c.batch_execute(sql), "42P13");
        assert!(crate::support::message(&e).starts_with("return type mismatch in function declared to return "), "{sql}");
        assert_eq!(e.as_db_error().and_then(|d| d.detail()), Some(detail), "{sql}");
    };
    mismatch("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$SELECT 'x'$$", "Actual return type is text.");
    mismatch("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$SELECT 1, 2$$", "Final statement must return exactly one column.");
    mismatch("CREATE FUNCTION f() RETURNS SETOF pt LANGUAGE sql AS $$SELECT 1$$", "Final statement returns too few columns.");
    mismatch("CREATE FUNCTION f() RETURNS pt LANGUAGE sql AS $$SELECT 1, 'x', 3$$", "Final statement returns too many columns.");
    mismatch(
        "CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$INSERT INTO pt VALUES (1)$$",
        "Function's final statement must be SELECT or INSERT/UPDATE/DELETE/MERGE RETURNING.",
    );
    // Valid bodies: a column goes before an argument of its name, which `function.argument`
    // reaches; recursion; assignment casts; the function's own search_path.
    c.batch_execute(
        "CREATE SCHEMA apart; CREATE TABLE apart.only_here (n int);
         CREATE FUNCTION f1(a int) RETURNS text LANGUAGE sql AS $$SELECT b FROM pt WHERE pt.a = f1.a$$;
         CREATE FUNCTION f2(b int) RETURNS text LANGUAGE sql AS $$SELECT b FROM pt$$;
         CREATE FUNCTION f3(n int) RETURNS int LANGUAGE sql AS $$SELECT CASE WHEN n = 0 THEN 1 ELSE n * f3(n - 1) END$$;
         CREATE FUNCTION f4() RETURNS int LANGUAGE sql AS $$SELECT sum(a) FROM pt$$;
         CREATE FUNCTION f5() RETURNS int LANGUAGE sql SET search_path = apart AS $$SELECT n FROM only_here$$;
         INSERT INTO pt VALUES (1, 'one'), (2, 'two')",
    )
    .expect("valid bodies");
    assert_eq!(crate::support::texts(&mut c, "SELECT f1(2), f3(4)::text, f4()::text"), [["two", "24", "3"].map(|v| Some(v.to_owned()))]);
    // The setting turns the check off.
    c.batch_execute("SET check_function_bodies = off; CREATE FUNCTION f() RETURNS int LANGUAGE sql AS $$SELECT nope$$").expect("unchecked");
}

/// PostgreSQL creates all of these. pgmem lacks what some of them use, which only calling them
/// may show.
#[test]
fn sql_function_bodies_can_use_system_relations_and_types_pgmem_lacks() {
    let (_db, mut c) = with_tables();
    let bodies = [
        // Relations.
        ("bigint", "SELECT sum(n_live_tup)::bigint FROM pg_stat_user_tables"),
        ("bigint", "SELECT xact_commit FROM pg_catalog.pg_stat_database LIMIT 1"),
        ("bigint", "SELECT count(*) FROM pt, pg_statio_user_tables s WHERE s.relid = 'pt'::regclass"),
        ("oid", "SELECT 'pg_stat_user_tables'::regclass::oid"),
        // Types.
        ("text", "SELECT '(1,2)'::point::text"),
        ("text", "SELECT CAST('(1,2),(3,4)' AS pg_catalog.box)::text"),
        ("int", "SELECT cardinality('{}'::point[])"),
        ("oid", "SELECT 'point'::regtype::oid"),
        // Columns pgmem declares with a simpler type.
        ("inet", "SELECT client_addr FROM pg_stat_activity LIMIT 1"),
        ("SETOF inet", "SELECT a FROM (SELECT * FROM pg_stat_activity) AS s (d, n, p, l, u, un, app, a)"),
        ("xid", "SELECT backend_xmin FROM pg_stat_activity LIMIT 1"),
        ("bool", "SELECT client_addr << inet '10.0.0.0/8' FROM pg_stat_activity LIMIT 1"),
        ("SETOF inet", "SELECT j.a FROM (pg_stat_activity x (d, n, p, l, u, un, app, a) CROSS JOIN (SELECT 1) y) AS j"),
        ("TABLE (pid int, addr inet)", "SELECT pid, client_addr FROM pg_stat_activity"),
    ];
    for (n, (returns, body)) in bodies.iter().enumerate() {
        let sql = format!("CREATE FUNCTION lacks{n}() RETURNS {returns} LANGUAGE sql AS $${body}$$");
        c.batch_execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    // Mistakes in such bodies, and in ones over other catalog columns, are still found.
    let mut refused = |returns: &str, body: &str, code: &str| {
        expect_code(c.batch_execute(&format!("CREATE FUNCTION f() RETURNS {returns} LANGUAGE sql AS $${body}$$")), code);
    };
    refused("int", "SELECT 1 FROM pg_stat_nope", "42P01");
    refused("int", "SELECT 1 FROM pt.pg_stat_user_tables", "42P01");
    refused("int", "SELECT 'x'::pointy", "42704");
    refused("inet", "SELECT client_addr, pid FROM pg_stat_activity", "42P13");
    refused("inet", "SELECT nope FROM pg_stat_activity", "42703");
    refused("int", "SELECT query FROM pg_stat_activity", "42P13");
    refused("int", "SELECT relname FROM pg_class", "42P13");
}

#[test]
fn sql_function_bodies_can_use_functions_operators_and_casts_pgmem_lacks() {
    let (_db, mut c) = with_tables();
    c.batch_execute(
        "CREATE EXTENSION unaccent; CREATE EXTENSION fuzzystrmatch; CREATE EXTENSION tablefunc; CREATE EXTENSION ltree;
         CREATE EXTENSION intarray; CREATE EXTENSION pg_stat_statements; CREATE EXTENSION intagg;
         CREATE TABLE g (a int, b int);
         CREATE SCHEMA ext; CREATE EXTENSION cube SCHEMA ext; CREATE DOMAIN addr AS inet",
    )
    .expect("extensions");
    let bodies = [
        // Extensions: functions, text search dictionaries, types, operators, relations.
        ("text", "text", "SELECT unaccent($1)"),
        ("text", "text", "SELECT public.unaccent('public.unaccent', lower($1))"),
        ("text", "text", "SELECT public.unaccent('public.unaccent'::regdictionary, $1)"),
        ("text", "oid", "SELECT 'unaccent(text)'::regprocedure::oid"),
        ("text", "int", "SELECT levenshtein(lower($1), upper($1)) + 1"),
        ("", "TABLE (a text, b text)", "SELECT * FROM crosstab('SELECT 1') AS ct (a text, b text)"),
        ("text", "int", "SELECT nlevel($1::ltree)"),
        ("text", "bool", "SELECT '{}'::public.ltree[] @> $1::ltree"),
        ("", "int", "SELECT ext.cube_dim('1'::ext.cube)"),
        ("int[]", "int[]", "SELECT $1 + 1"),
        ("int[]", "int[]", "SELECT $1 & $1"),
        ("", "bigint", "SELECT calls FROM pg_stat_statements LIMIT 1"),
        // Built-in operators.
        ("inet", "inet", "SELECT $1 + 1"),
        ("inet, inet", "bigint", "SELECT $1 - $2"),
        ("addr", "inet", "SELECT ~ $1"),
        ("text", "bool", "SELECT $1 ~<~ 'a'"),
        ("bytea", "bool", "SELECT $1 LIKE 'a'::bytea"),
        ("time, date", "timestamptz", "SELECT $2 + $1::timetz"),
        // Built-in functions: in a long call, and with a schema.
        ("text", "bigint", "SELECT hashtextextended(lower($1), 0)"),
        ("text", "text", "SELECT pg_catalog.casefold($1)"),
        // Built-in casts.
        ("int", "bytea", "SELECT $1::bytea"),
        // Aggregates, whose clauses and grouping a plain function does not have.
        ("", "text", "SELECT any_value(a::text) FILTER (WHERE a > 1) FROM g"),
        ("", "text", "SELECT any_value(a::text ORDER BY b) FROM g"),
        ("", "text", "SELECT any_value(DISTINCT a::text) FROM g"),
        ("", "text", "SELECT pg_catalog.any_value(a::text) OVER (PARTITION BY b) FROM g"),
        ("", "int", "SELECT any_value(a) FROM g GROUP BY b"),
        ("", "bigint", "SELECT count(*) FROM g GROUP BY b HAVING any_value(a) = 1"),
        ("", "int[]", "SELECT int_array_aggregate(a ORDER BY b) FROM g"),
        ("", "int[]", "SELECT public.int_array_aggregate(a) FROM g GROUP BY b"),
    ];
    for (n, (args, returns, body)) in bodies.iter().enumerate() {
        let sql = format!("CREATE FUNCTION lacks{n}({args}) RETURNS {returns} LANGUAGE sql AS $${body}$$");
        c.batch_execute(&sql).unwrap_or_else(|e| panic!("{sql}: {e:?}"));
    }
    let mut refused = |args: &str, returns: &str, body: &str, code: &str| {
        expect_code(c.batch_execute(&format!("CREATE FUNCTION f({args}) RETURNS {returns} LANGUAGE sql AS $${body}$$")), code);
    };
    refused("text", "text", "SELECT unacent($1)", "42883");
    refused("text", "text", "SELECT ext.unaccent($1)", "42883");
    refused("text", "bool", "SELECT $1 = 1", "42883");
    refused("text", "text", "SELECT $1 + 1", "42883");
    refused("int[]", "int[]", "SELECT $1 * 1", "42883");
    refused("date", "date", "SELECT $1 + $1", "42883");
    refused("int", "uuid", "SELECT $1::uuid", "42846");
    // Not aggregates.
    refused("text", "text", "SELECT lower($1) FILTER (WHERE true)", "42809");
    refused("text", "text", "SELECT lower($1) OVER ()", "42809");
    refused("int[]", "int", "SELECT int_array_enum($1 ORDER BY 1)", "42809");
    // Of extensions that are not installed.
    refused("text", "int", "SELECT '1'::seg::int", "42704");
    refused("", "bigint", "SELECT count(*) FROM pg_buffercache", "42P01");
}

#[test]
fn errors_of_statements_analyzed_when_they_run_are_located_in_the_extended_protocol_too() {
    let (_db, mut c) = with_tables();
    let e = expect_code(c.execute("CREATE TABLE t (a varchar(0))", &[]), "22023");
    assert_eq!(original(&e), Some(19));
    let e = expect_code(c.execute("CREATE FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT nope'", &[]), "42703");
    assert_eq!(original(&e), Some(57));
}

/// The function is stored with its schema; the errors are about what was written.
#[test]
fn stored_calls_of_a_function_found_through_the_search_path() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE SCHEMA e2; CREATE FUNCTION e2.zz(int) RETURNS int LANGUAGE sql IMMUTABLE AS 'SELECT 1'; \
         CREATE TABLE q (i int); SET search_path = public, e2",
    )
    .expect("setup");
    for (sql, code, message, at) in [
        ("CREATE TABLE n (i int DEFAULT zz('x'::text, 1))", "42883", "function zz(text, integer) does not exist", "zz("),
        ("CREATE INDEX ON q (zz(i, 2))", "42883", "function zz(integer, integer) does not exist", "zz("),
        ("ALTER TABLE q ADD CHECK (zz(i))", "42804", "argument of CHECK must be type boolean, not type integer", "no position"),
        ("CREATE INDEX ON q ((zz(i) AND true))", "42804", "argument of AND must be type boolean, not type integer", "zz("),
    ] {
        let e = expect_code(c.batch_execute(sql), code);
        assert_eq!(crate::support::message(&e), message, "{sql}");
        let expected = sql.find(at).and_then(|p| u32::try_from(p + 1).ok());
        assert_eq!(original(&e), expected, "{sql}");
    }
}

/// #690: a temporary table in a permanent schema is reported at its name, but not one that a query makes, nor
/// a view or sequence.
#[test]
fn temporary_tables_in_a_permanent_schema_point_at_their_name() {
    let (_db, mut c) = setup();
    for (sql, position) in [
        ("CREATE SCHEMA s CREATE TEMP TABLE t (id int)", Some(35)),
        ("CREATE SCHEMA s CREATE TABLE t (a int) CREATE TEMP TABLE IF NOT EXISTS s.t (id int)", Some(72)),
        ("CREATE SCHEMA s CREATE VIEW v AS SELECT * FROM t CREATE TEMP TABLE t (id int)", Some(68)),
        ("SELECT 1; CREATE TEMP TABLE public.t (id int)", Some(29)),
        ("CREATE TEMP TABLE public.t AS SELECT 1 AS a", None),
        ("SELECT 1 AS a INTO TEMP public.t", None),
        ("CREATE TEMP VIEW public.v AS SELECT 1 AS a", None),
        ("CREATE SCHEMA s CREATE TEMP SEQUENCE q CREATE TEMP TABLE t (id int)", None),
        // Inside a block it points into the block's statement, not into the query string.
        ("DO $$ BEGIN CREATE TEMP TABLE public.t (id int); END $$", None),
    ] {
        assert_eq!(simple(&mut c, sql, "42P16"), position, "{sql}");
    }
    // The statement fails when it runs, not when it is parsed.
    let sql = "CREATE TEMP TABLE public.t (id int)";
    assert_eq!(original(&expect_code(c.execute(sql, &[]), "42P16")), Some(19));
}

/// #690: `IF NOT EXISTS` with elements in a `DO` block or function points at the first element, in the query
/// string as sent, and fails before anything runs.
#[test]
fn schema_elements_after_if_not_exists_in_a_body_have_a_position() {
    let (_db, mut c) = setup();
    for sql in [
        "DO $$ BEGIN CREATE SCHEMA IF NOT EXISTS s ^CREATE TABLE t (a int); END $$",
        "SELECT 1; DO $x$ DECLARE i int; BEGIN IF false THEN CREATE SCHEMA IF NOT EXISTS s\n ^GRANT SELECT ON t TO PUBLIC; END IF; END $x$",
        "DO $$ BEGIN -- é\n /* é */ FOR i IN 1..3 LOOP CREATE SCHEMA IF NOT EXISTS s /* é */ ^CREATE TABLE t (a int); END LOOP; END $$",
        // A doubled quote is two characters of the query string.
        "DO 'BEGIN PERFORM ''é'', ''''''''; CREATE SCHEMA IF NOT EXISTS s ^CREATE TABLE t (a int); END'",
        "CREATE FUNCTION f() RETURNS void LANGUAGE plpgsql AS $$ BEGIN CREATE SCHEMA IF NOT EXISTS s AUTHORIZATION x ^CREATE VIEW v AS SELECT 1; END $$",
    ] {
        let position = u32::try_from(sql.chars().position(|c| c == '^').expect("a mark") + 1).expect("short");
        assert_eq!(simple(&mut c, &sql.replace('^', ""), "0A000"), Some(position), "{sql}");
    }
    // Not where the body as sent differs from its text, or is there twice, or in SQL that a block runs.
    let block = "DO $$ BEGIN CREATE SCHEMA IF NOT EXISTS s CREATE TABLE t (a int); END $$";
    for sql in [
        r"DO E'BEGIN\n CREATE SCHEMA IF NOT EXISTS s CREATE TABLE t (a int); END'",
        &format!("{block}; {block}"),
        "DO $$ BEGIN EXECUTE 'CREATE SCHEMA IF NOT EXISTS s CREATE TABLE t (a int)'; END $$",
    ] {
        assert_eq!(simple(&mut c, sql, "0A000"), None, "{sql}");
    }
}

/// #739: the same in a `LANGUAGE sql` function, whose body is checked when it is created.
#[test]
fn schema_elements_after_if_not_exists_in_a_sql_function_have_a_position() {
    let (_db, mut c) = setup();
    for sql in [
        "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS $$ CREATE SCHEMA IF NOT EXISTS s ^CREATE TABLE t (a int) $$",
        "CREATE FUNCTION f() RETURNS void LANGUAGE sql AS 'SELECT ''é''; CREATE SCHEMA IF NOT EXISTS s ^CREATE TABLE t (a int)'",
        "CREATE FUNCTION f() RETURNS void LANGUAGE sql BEGIN ATOMIC CREATE SCHEMA IF NOT EXISTS s ^CREATE TABLE t (a int); END",
    ] {
        assert_eq!(simple(&mut c, &sql.replace('^', ""), "0A000"), Some(mark_position(sql)), "{sql}");
    }
}

/// The position of the `^` in `sql`.
fn mark_position(sql: &str) -> u32 {
    u32::try_from(sql.chars().position(|c| c == '^').expect("a mark") + 1).expect("short")
}

/// #739: only a table, view, index, sequence, trigger or grant is an element of `CREATE SCHEMA`.
#[test]
fn what_is_not_a_schema_element_is_a_syntax_error() {
    let (_db, mut c) = setup();
    for (sql, token) in [
        ("CREATE SCHEMA s CREATE ^FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'", "FUNCTION"),
        ("CREATE SCHEMA s CREATE OR REPLACE ^FUNCTION f() RETURNS int LANGUAGE sql AS 'SELECT 1'", "FUNCTION"),
        ("CREATE SCHEMA s CREATE ^PROCEDURE p() LANGUAGE sql AS 'SELECT 1'", "PROCEDURE"),
        ("CREATE SCHEMA s CREATE ^TYPE y AS ENUM ('a')", "TYPE"),
        ("CREATE SCHEMA s CREATE ^DOMAIN d AS int", "DOMAIN"),
        ("CREATE SCHEMA s CREATE ^MATERIALIZED VIEW v AS SELECT 1", "MATERIALIZED"),
        ("CREATE SCHEMA IF NOT EXISTS s CREATE ^MATERIALIZED VIEW v AS SELECT 1", "MATERIALIZED"),
        ("CREATE SCHEMA s CREATE TABLE u (a int) CREATE UNLOGGED ^MATERIALIZED VIEW v AS SELECT 1", "MATERIALIZED"),
        ("CREATE SCHEMA s CREATE OR REPLACE ^TABLE t (a int)", "TABLE"),
        ("CREATE SCHEMA s CREATE OR REPLACE TEMP ^SEQUENCE q", "SEQUENCE"),
        ("CREATE SCHEMA s CREATE OR ^VIEW v AS SELECT 1", "VIEW"),
        ("CREATE SCHEMA s CREATE TEMP ^INDEX ON t (a)", "INDEX"),
        ("CREATE SCHEMA s CREATE UNIQUE ^TABLE t (a int)", "TABLE"),
        ("CREATE SCHEMA s CREATE LOCAL ^TABLE t (a int)", "TABLE"),
        ("CREATE SCHEMA s CREATE RECURSIVE ^TABLE t (a int)", "TABLE"),
        ("CREATE SCHEMA s CREATE CONSTRAINT ^x", "x"),
        ("CREATE SCHEMA s CREATE ^\"table\" t (a int)", "\"table\""),
        ("CREATE SCHEMA s CREATE^; SELECT 1", ";"),
        // CREATE TABLE AS: where it stops being a CREATE TABLE.
        ("CREATE SCHEMA s CREATE TABLE t ^AS SELECT 1 AS a", "AS"),
        ("CREATE SCHEMA IF NOT EXISTS s CREATE TABLE t ^AS SELECT 1", "AS"),
        ("SELECT 'é'; CREATE SCHEMA s CREATE TABLE IF NOT EXISTS s.t ^AS TABLE tab", "AS"),
        ("CREATE SCHEMA s CREATE TABLE t ^AS EXECUTE q", "AS"),
        ("CREATE SCHEMA s CREATE TABLE t (a^) AS SELECT 1", ")"),
        ("CREATE SCHEMA s CREATE TABLE t (a^, b) AS SELECT 1, 2", ","),
        ("CREATE SCHEMA s CREATE TABLE t (a numeric(3, 1), b^) AS SELECT 1, 2", ")"),
        ("CREATE SCHEMA s CREATE TABLE t (a int) ^AS SELECT 1", "AS"),
        ("CREATE SCHEMA s CREATE TABLE t (a int) WITH (fillfactor = 50) ^AS SELECT 1", "AS"),
        ("CREATE SCHEMA s CREATE TABLE t (a int) PARTITION BY RANGE (CAST(a AS text)) ^AS SELECT 1", "AS"),
        ("CREATE SCHEMA s CREATE TABLE if ^AS SELECT 1", "AS"),
        ("CREATE SCHEMA s CREATE TABLE t ^WITH (fillfactor = 50) AS SELECT 1", "WITH"),
        ("CREATE SCHEMA s CREATE TEMP TABLE t ^ON COMMIT DROP AS SELECT 1", "ON"),
        ("CREATE SCHEMA s CREATE TABLE t^; SELECT 1", ";"),
    ] {
        let e = expect_code(c.simple_query(&sql.replace('^', "")), "42601");
        assert_eq!(crate::support::message(&e), format!("syntax error at or near \"{token}\""), "{sql}");
        assert_eq!(original(&e), Some(mark_position(sql)), "{sql}");
    }
    let e = expect_code(c.simple_query("CREATE SCHEMA s CREATE"), "42601");
    assert_eq!(crate::support::message(&e), "syntax error at end of input");
    // What only looks like CREATE TABLE AS or IF NOT EXISTS.
    c.batch_execute(
        "CREATE SCHEMA k CREATE TABLE a (a int) PARTITION BY RANGE (CAST(a AS text)) \
         CREATE TABLE b (a int) PARTITION BY RANGE ((CAST(a AS bigint))) CREATE TABLE if (a int) CREATE TABLE k.if2 (if int); \
         CREATE SCHEMA if CREATE TABLE if.if (a int) CREATE TABLE IF NOT EXISTS if.t (a int)",
    )
    .expect("elements");
    // Every form of an element.
    c.batch_execute(
        "CREATE SCHEMA o CREATE TABLE p (a int) PARTITION BY RANGE (a); CREATE TYPE y AS (a int); CREATE TABLE src (a int, b text); \
         CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'",
    )
    .expect("setup");
    c.batch_execute(
        "CREATE SCHEMA s CREATE TABLE IF NOT EXISTS s.t (\"like\" int, n numeric(3, 1) DEFAULT (1), CHECK (n > 0), PRIMARY KEY (\"like\")) \
           WITH (fillfactor = 50) \
         CREATE UNLOGGED TABLE u (LIKE src INCLUDING ALL, c int) CREATE TABLE e () CREATE TABLE i () INHERITS (public.src) \
         CREATE TABLE p1 PARTITION OF o.p FOR VALUES FROM (1) TO (2) CREATE TABLE y1 OF y CREATE TABLE y2 OF y (a NOT NULL) \
         CREATE VIEW v AS SELECT 1 AS a CREATE OR REPLACE VIEW w AS SELECT 1 AS a \
         CREATE INDEX ON t (n) CREATE UNIQUE INDEX ON t (n) CREATE SEQUENCE q \
         CREATE OR REPLACE TRIGGER g BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION public.tr() \
         CREATE CONSTRAINT TRIGGER cg AFTER INSERT ON t FOR EACH ROW EXECUTE FUNCTION public.tr() \
         GRANT SELECT ON t TO PUBLIC",
    )
    .expect("elements");
}

/// #739: an error in a trigger's WHEN condition points into the statement.
#[test]
fn errors_in_a_trigger_condition_have_a_position() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TABLE tb (a int, b text); CREATE FUNCTION tr() RETURNS trigger LANGUAGE plpgsql AS 'BEGIN RETURN NEW; END'; \
         CREATE FUNCTION mine(int) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("setup");
    let on_tb = "CREATE TRIGGER g BEFORE INSERT ON tb FOR EACH ROW WHEN (#) EXECUTE FUNCTION tr('new.x')";
    for (when, code) in [
        ("^new.x > 0", "42703"),
        ("NEW.a > 0 AND /* é new.x */ ^nosuch", "42703"),
        ("new.a > new.a AND new.a = ^NEW . x", "42703"),
        ("^a > 0", "42702"),
        ("^x.a > 0", "42P01"),
        ("^NEW.a + 1", "42804"),
        ("^mine(NEW.a)", "42804"),
        ("mine(NEW.a) > 0 AND ^nofn(NEW.a)", "42883"),
        ("NEW.b = 'z' AND NEW.a = ^'zz'", "22P02"),
        ("NEW.a ^|| true", "42883"),
        ("NEW.a BETWEEN SYMMETRIC 1 AND 2 AND NEW.a::^nosuch IS NULL", "42704"),
    ] {
        let sql = on_tb.replace('#', when);
        assert_eq!(simple(&mut c, &sql.replace('^', ""), code), Some(mark_position(&sql)), "{sql}");
    }
    for sql in [
        // Not the same text in another trigger, or before the condition.
        "CREATE SCHEMA s CREATE TABLE t (x int) CREATE TABLE u (a int) \
         CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW WHEN (new.x > 0) EXECUTE FUNCTION public.tr() \
         CREATE TRIGGER g BEFORE INSERT ON u FOR EACH ROW WHEN (^new.x > 0) EXECUTE FUNCTION public.tr()",
        "CREATE SCHEMA s CREATE TABLE t (a int) \
         CREATE TRIGGER g BEFORE INSERT ON t FOR EACH ROW WHEN (new.a > 0) EXECUTE FUNCTION public.tr() \
         CREATE OR REPLACE TRIGGER g BEFORE INSERT ON t FOR EACH ROW WHEN (^new.x > 0) EXECUTE FUNCTION public.tr()",
        "SELECT 'é new.x'; CREATE CONSTRAINT TRIGGER g AFTER INSERT ON public.tb FOR EACH ROW\n WHEN (^new.x > 0) EXECUTE FUNCTION tr()",
    ] {
        assert_eq!(simple(&mut c, &sql.replace('^', ""), "42703"), Some(mark_position(sql)), "{sql}");
    }
    let sql = on_tb.replace('#', "^new.x > 0");
    assert_eq!(original(&expect_code(c.execute(&sql.replace('^', ""), &[]), "42703")), Some(mark_position(&sql)));
}

/// `OPERATOR(...)` is where its error is, whatever its operands are, and `AT TIME ZONE` at its `AT` (#788).
#[test]
fn named_operator_and_time_zone_positions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE SCHEMA s1; CREATE TABLE no (a int, b text, ts timestamptz)").expect("create");
    for (sql, code) in [
        ("SELECT a ^OPERATOR(pg_catalog.+) b FROM no", "42883"),
        ("SELECT (a) ^OPERATOR ( pg_catalog . + ) b FROM no", "42883"),
        ("SELECT a::int ^OPERATOR(pg_catalog.+) (b) FROM no", "42883"),
        ("SELECT abs(a) ^OPERATOR(s1.+) 1 FROM no", "42883"),
        ("SELECT 'é', a OPERATOR(pg_catalog.+) 1 ^OPERATOR(nosuch.+) 1 FROM no", "3F000"),
        ("SELECT a + 1, a ^OPERATOR(s1.+) 1 FROM no", "42883"),
        ("SELECT (a, b) ^OPERATOR(s1.=) (1, 'x') FROM no", "42883"),
        ("SELECT a ^OPERATOR(s1.=) ANY (ARRAY[1]) FROM no", "42883"),
        ("SELECT a ^OPERATOR(nosuch.=) ALL (SELECT 1) FROM no", "3F000"),
        ("SELECT ^OPERATOR(pg_catalog.-) b FROM no", "42883"),
        ("SELECT a + ^OPERATOR(nosuch.-) a FROM no", "3F000"),
        ("SELECT ^OPERATOR(pg_catalog.-) 3 ::int::text", "42883"),
        ("SELECT a, ^OPERATOR(pg_catalog.-) lower(b)::text::varchar FROM no", "42883"),
        ("SELECT a ^OPERATOR(nosuch.=) ANY (ARRAY[1])::text FROM no", "3F000"),
        ("SELECT a ^OPERATOR(s1.=) ALL (SELECT 1)::int + 1 FROM no", "42883"),
        ("SELECT a OPERATOR(pg_catalog.=) ANY (ARRAY[1]) ^* 2 FROM no", "42883"),
        ("SELECT a OPERATOR(pg_catalog.=) ANY (ARRAY[1])^[1] FROM no", "42601"),
        ("SELECT ts ^AT TIME ZONE a FROM no", "42883"),
        ("SELECT ts ^AT TIME ZONE 1 AT TIME ZONE 2 FROM no", "42883"),
    ] {
        let sent = sql.replace('^', "");
        assert_eq!(simple(&mut c, &sent, code), Some(mark_position(sql)), "{sql}");
        assert_eq!(extended(&mut c, &sent, code), Some(mark_position(sql)), "{sql}");
    }
}

/// What cannot follow `OPERATOR(...) ANY (...)` is where the syntax error is, and a cast that does not exist is at
/// its `::` or `CAST` (#844).
#[test]
fn positions_after_a_quantified_operator_and_of_casts() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE no (a int, b text)").expect("create");
    for (sql, code) in [
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])^[1:2]", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])^[:]", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])^[(1)]", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])^.x", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ALL (SELECT (1)) ^. x[1]", "42601"),
        ("SELECT 'é', (ARRAY[1])[1:2], 1 OPERATOR(pg_catalog.=) SOME ((ARRAY[(1)])[1:2])\n ^[1:2]", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1]), 1 OPERATOR(pg_catalog.=) ANY (ARRAY[2])^[1:2]", "42601"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])^::jsonb -> 'a'", "42846"),
        ("SELECT 1 OPERATOR(pg_catalog.=) ANY (ARRAY[1])::text::int ^:: jsonb", "42846"),
        ("SELECT a::text, a^::uuid FROM no", "42846"),
        ("SELECT abs(a::int)^::uuid::text FROM no", "42846"),
        ("SELECT (CASE WHEN a::int = 1 THEN 1 END)^::uuid FROM no", "42846"),
        ("SELECT (a::int8 + 1)::int^::uuid FROM no", "42846"),
        ("SELECT b, ^CAST(a AS uuid) FROM no", "42846"),
        ("SELECT CAST(a^::uuid AS text) FROM no", "42846"),
        ("SELECT ROW(1)^::no::text, 1::no", "42846"),
        ("INSERT INTO no VALUES (1, 'x'), (2^::uuid, 'y')", "42846"),
    ] {
        let sent = sql.replacen('^', "", 1);
        assert_eq!(simple(&mut c, &sent, code), Some(mark_position(sql)), "{sql}");
        assert_eq!(extended(&mut c, &sent, code), Some(mark_position(sql)), "{sql}");
    }
}

/// A `SET` value is a word, a string or a number, and a key constraint lists column names: anything else is a
/// syntax error at the first token that can't follow (#902).
#[test]
fn an_expression_as_a_set_value_or_a_key_column_is_a_syntax_error() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE sk (a int, b int)").expect("create");
    for (sql, token) in [
        ("SET a.b = 1^::int", "::"),
        ("SET a.b = ^CAST(1 AS int)", "CAST"),
        ("SET LOCAL a.b TO 'é'^::text", "::"),
        ("SET SESSION a.b = x, -1^::int", "::"),
        ("SET a.b = ^(1)", "("),
        ("SET a.b = 1 ^+ 2", "+"),
        ("SET a.b = -^foo", "foo"),
        ("SET a.b = lower^('X')", "("),
        ("SET a.b = c^.d", "."),
        ("SET a.b = date ^'2024-01-01'", "'2024-01-01'"),
        ("SET a.b = ^NULL", "NULL"),
        ("SET a.b = ^user", "user"),
        ("SET a.b = x ^y", "y"),
        ("SET a.b = x, ^DEFAULT", "DEFAULT"),
        ("SET a.b = DEFAULT^, x", ","),
        ("SET timezone = INTERVAL ^'1' HOUR", "'1'"),
        ("SET TIME ZONE 'UTC'^::text", "::"),
        ("SET TIME ZONE ^(1)", "("),
        ("SET TIME ZONE INTERVAL '1' HOUR ^+ 1", "+"),
        ("SET TIME ZONE INTERVAL ^5", "5"),
        ("SELECT 1; SET a.b = 1^::int", "::"),
        ("ALTER ROLE postgres SET a.b = 1^::int", "::"),
        ("ALTER DATABASE postgres SET a.b TO ^CAST(1 AS int)", "CAST"),
        ("CREATE TABLE t (a int, UNIQUE (^(a::text)))", "("),
        ("CREATE TABLE t (a int, UNIQUE (a^::text))", "::"),
        ("CREATE TABLE t (a int CHECK (a > (1)), b int, CONSTRAINT k UNIQUE NULLS NOT DISTINCT (b, ^(a + 1)))", "("),
        ("CREATE TABLE t (a int, PRIMARY KEY (\"a\", lower^(a), b))", "("),
        ("CREATE TABLE t (a int, UNIQUE (^CAST(a AS text)))", "CAST"),
        ("CREATE TABLE t (a int, UNIQUE (^1))", "1"),
        ("ALTER TABLE sk ADD UNIQUE (a ^+ 1)", "+"),
        ("ALTER TABLE sk ADD CONSTRAINT k PRIMARY KEY (b, sk^.a)", "."),
    ] {
        let sent = sql.replacen('^', "", 1);
        let e = expect_code(c.batch_execute(&sent), "42601");
        assert_eq!(original(&e), Some(mark_position(sql)), "{sql}");
        assert_eq!(e.as_db_error().expect("db error").message(), format!("syntax error at or near \"{token}\""), "{sql}");
    }
    assert_eq!(simple(&mut c, "SET a.b =", "42601"), Some(10));
}

/// The word of `SET TIME ZONE` is no keyword, and its interval has the units of an offset; a refused string is
/// named as it is written (#938).
#[test]
fn set_time_zone_refuses_keywords_and_other_interval_units() {
    const UNITS: &str = "time zone interval must be HOUR or HOUR TO MINUTE";
    let (_db, mut c) = setup();
    for (sql, token) in [
        ("SET TIME ZONE INTERVAL '1' ^DAY", None),
        ("SET LOCAL TIME ZONE INTERVAL '1' ^MONTH", None),
        ("SET TIME ZONE INTERVAL '1' ^YEAR TO MONTH", None),
        ("SET TIME ZONE INTERVAL '1' ^DAY TO HOUR", None),
        ("SET TIME ZONE INTERVAL '1' ^HOUR TO SECOND", None),
        ("SET TIME ZONE INTERVAL '1' ^MINUTE TO SECOND(3)", None),
        ("SET TIME ZONE INTERVAL 'é' ^second", None),
        ("SET TIME ZONE INTERVAL '1' ^DAY x", None),
        ("SET TIME ZONE INTERVAL '1' ^MONTH TO DAY", None),
        ("SELECT 1; SET TIME ZONE INTERVAL '1' ^DAY", None),
        ("ALTER ROLE postgres SET TIME ZONE INTERVAL '1' ^DAY", None),
        ("SET TIME ZONE INTERVAL '1' ^TO HOUR", Some("TO")),
        ("SET TIME ZONE INTERVAL '1' HOUR TO ^DAY", Some("DAY")),
        ("SET TIME ZONE INTERVAL '1' DAY TO ^YEAR", Some("YEAR")),
        ("SET TIME ZONE INTERVAL '1' HOUR TO^;", Some(";")),
        ("SET TIME ZONE INTERVAL '1' HOUR ^HOUR", Some("HOUR")),
        ("SET TIME ZONE INTERVAL '1' ^\"hour\"", Some("\"hour\"")),
        ("SET TIME ZONE INTERVAL '1' SECOND(^-1)", Some("-")),
        ("SET TIME ZONE INTERVAL(3) '1' ^HOUR", Some("HOUR")),
        ("SET TIME ZONE INTERVAL(^1.5) '1'", Some("1.5")),
        ("SET TIME ZONE ^left", Some("left")),
        ("SET TIME ZONE ^on", Some("on")),
        ("SET TIME ZONE ^TRUE", Some("TRUE")),
        ("SET TIME ZONE ^off", Some("off")),
        ("SET TIME ZONE ^int", Some("int")),
        ("ALTER ROLE postgres SET TIME ZONE ^left", Some("left")),
        ("SET TIME ZONE ^n'UTC'", Some("n")),
        ("SET TIME ZONE ^b'101'", Some("b'101'")),
        ("SET a.b = ^b'101'", Some("b'101'")),
        ("SET a.b = ^B'101'", Some("B'101'")),
        ("SET a.b = ^x'1f'", Some("x'1f'")),
        ("SET a.b = N^'abc'", Some("'abc'")),
        ("SET a.b = 'é',\n n^'a''b'", Some("'a''b'")),
        ("SET a.b = 'x' ^N'abc'", Some("N")),
        ("ALTER ROLE postgres SET a.b = N^'abc'", Some("'abc'")),
    ] {
        let sent = sql.replacen('^', "", 1);
        let e = expect_code(c.batch_execute(&sent), "42601");
        assert_eq!(original(&e), Some(mark_position(sql)), "{sql}");
        let message = token.map_or_else(|| UNITS.to_owned(), |t| format!("syntax error at or near \"{t}\""));
        assert_eq!(e.as_db_error().expect("db error").message(), message, "{sql}");
    }
    assert_eq!(simple(&mut c, "SET TIME ZONE INTERVAL '1' HOUR TO", "42601"), Some(35));
    for word in ["left", "interval"] {
        expect_code(c.batch_execute(&format!("SET TIME ZONE \"{word}\"")), "22023");
    }
}

/// The words other syntax errors look for are refused as `SET` values at the word itself, unless an earlier
/// statement has an error (#966).
#[test]
fn set_refuses_the_words_of_other_clauses_at_the_word() {
    let (_db, mut c) = setup();
    for (sql, token) in [
        ("SET TIME ZONE ^DEFERRABLE", "DEFERRABLE"),
        ("SET TIME ZONE ^INITIALLY", "INITIALLY"),
        ("SET TIME ZONE ^initially", "initially"),
        ("SET TIME ZONE ^order", "order"),
        ("SET TIME ZONE ^group", "group"),
        ("SET TIME ZONE ^ORDER BY", "ORDER"),
        ("SET LOCAL TIME ZONE ^order;", "order"),
        ("SET a.b = ^DEFERRABLE", "DEFERRABLE"),
        ("SET a.b = ^INITIALLY", "INITIALLY"),
        ("SET a.b = ^order", "order"),
        ("SET a.b TO 'é', ^GROUP", "GROUP"),
        ("SELECT 1; SET a.b = ^order", "order"),
        ("ALTER ROLE postgres SET a.b = ^DEFERRABLE", "DEFERRABLE"),
        ("SELECT 1 + ^FROM t; SET a.b = (1)", "FROM"),
        ("SELECT a, ^FROM t; SET a.b = order", "FROM"),
        ("SELECT a, ^FROM t; SET TIME ZONE DEFERRABLE", "FROM"),
    ] {
        let sent = sql.replacen('^', "", 1);
        let e = expect_code(c.batch_execute(&sent), "42601");
        assert_eq!(original(&e), Some(mark_position(sql)), "{sql}");
        assert_eq!(e.as_db_error().expect("db error").message(), format!("syntax error at or near \"{token}\""), "{sql}");
    }
    let e = expect_code(c.batch_execute("SET a.b = "), "42601");
    assert_eq!(e.as_db_error().expect("db error").message(), "syntax error at end of input");
}

/// What PostgreSQL does take as a `SET` value, by its value (#902).
#[test]
fn set_takes_words_strings_and_numbers() {
    let (_db, mut c) = setup();
    for (value, shown) in [
        ("1", "1"),
        ("- 5", "-5"),
        ("+5", "5"),
        ("-5.50", "-5.50"),
        ("'x y'", "x y"),
        ("E'a\\tb'", "a\tb"),
        ("$$x y$$", "x y"),
        ("$q$x$$y$q$", "x$$y"),
        ("U&'\\0041c'", "Ac"),
        ("Foo", "foo"),
        ("\"Foo bar\"", "Foo bar"),
        ("on", "on"),
        ("TRUE", "true"),
        ("date", "date"),
        ("interval", "interval"),
        ("left", "left"),
    ] {
        c.batch_execute(&format!("SET a.b = {value}")).expect(value);
        let got: String = c.query_one("SELECT current_setting('a.b')", &[]).expect(value).get(0);
        assert_eq!(got, shown, "{value}");
    }
    for zone in [
        "'UTC'",
        "UTC",
        "\"UTC\"",
        "-3",
        "+3.5",
        "LOCAL",
        "DEFAULT",
        "INTERVAL '1' HOUR",
        "INTERVAL '90' MINUTE",
        "INTERVAL '+05:30' HOUR TO MINUTE",
        "INTERVAL(2) '5'",
    ] {
        c.batch_execute(&format!("SET TIME ZONE {zone}")).expect(zone);
    }
}
