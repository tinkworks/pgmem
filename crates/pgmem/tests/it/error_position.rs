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
