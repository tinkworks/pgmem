//! Function sweep: numeric precision of exp / ln / log / power, degree trigonometry,
//! statistical, ordered-set and hypothetical-set aggregates, regular expression functions,
//! string functions and multidimensional arrays.

use crate::support::{expect_code, message, setup, text_value, texts};

fn one(c: &mut postgres::Client, sql: &str) -> String {
    text_value(c, sql).unwrap_or_else(|| "NULL".into())
}

fn row(c: &mut postgres::Client, sql: &str) -> Vec<String> {
    texts(c, sql).into_iter().next().unwrap_or_default().into_iter().map(|v| v.unwrap_or_else(|| "NULL".into())).collect()
}

#[test]
fn numeric_transcendental_scales() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(&mut c, "SELECT exp(1.0), exp(-10.5), ln(10::numeric), ln(2.718281828459045)"),
        ["2.7182818284590452", "0.00002753644934974716", "2.3025850929940457", "0.9999999999999999"]
    );
    assert_eq!(
        row(&mut c, "SELECT log(2.0, 64.0), log(0.001::numeric), power(2.0, 3), power(9::numeric, 0.5), power(-8, 3.0)"),
        ["6.0000000000000000", "-3.0000000000000000", "8.0000000000000000", "3.0000000000000000", "-512.00000000000000"]
    );
    assert_eq!(one(&mut c, "SELECT 2.0 ^ 0.5"), "1.4142135623730950");
    let e = expect_code(c.simple_query("SELECT power(-8.0, 0.5)"), "2201F");
    assert_eq!(message(&e), "a negative number raised to a non-integer power yields a complex result");
    expect_code(c.simple_query("SELECT ln(0::numeric)"), "2201E");
    expect_code(c.simple_query("SELECT round(42.4382::float8, 2)"), "42883");
}

#[test]
fn trigonometry_in_degrees() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(&mut c, "SELECT sind(30), cosd(60), tand(45), asind(0.5), acosd(0.5), atand(1), atan2d(1, 0), cotd(45)"),
        ["0.5", "0.5", "1", "30", "60", "45", "90", "1"]
    );
    assert_eq!(row(&mut c, "SELECT sinh(0), cosh(0), tanh(0), asinh(0), acosh(1), atanh(0)"), ["0", "1", "0", "0", "0", "0"]);
    let e = expect_code(c.simple_query("SELECT asin(2)"), "22003");
    assert_eq!(message(&e), "input is out of range");
    assert_eq!(one(&mut c, "SELECT width_bucket(7, ARRAY[1, 5, 10])"), "2");
}

#[test]
fn statistical_and_ordered_set_aggregates() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(&mut c, "SELECT stddev(x::float8), variance(x::float8) FROM (VALUES (1), (2), (4)) v(x)"),
        ["1.5275252316519468", "2.3333333333333335"]
    );
    assert_eq!(
        row(&mut c, "SELECT stddev(x), variance(x) FROM (VALUES (1.5), (2.25), (4.125), (7.0)) v(x)"),
        ["2.4502869729890824", "6.0039062500000000"]
    );
    assert_eq!(
        row(
            &mut c,
            "SELECT corr(x, y), covar_pop(x, y), regr_slope(y, x), regr_intercept(y, x), regr_count(y, x) FROM (VALUES (1, 2), (2, 4), (3, 7), (NULL, 3)) v(x, y)"
        ),
        ["0.9933992677987828", "1.6666666666666667", "2.5", "-0.6666666666666666", "3"]
    );
    assert_eq!(row(&mut c, "SELECT bit_and(x), bit_or(x), bit_xor(x) FROM (VALUES (12), (10)) v(x)"), ["8", "14", "6"]);
    assert_eq!(
        row(
            &mut c,
            "SELECT percentile_cont(0.5) WITHIN GROUP (ORDER BY x), percentile_disc(0.5) WITHIN GROUP (ORDER BY x), mode() WITHIN GROUP (ORDER BY x) FROM (VALUES (1), (2), (2), (4)) v(x)"
        ),
        ["2", "2", "2"]
    );
    assert_eq!(
        row(
            &mut c,
            "SELECT percentile_cont(ARRAY[0, 0.25, 0.5, 1]) WITHIN GROUP (ORDER BY x), percentile_disc(ARRAY[0, 0.3, 1]) WITHIN GROUP (ORDER BY x DESC) FROM generate_series(1, 10) x"
        ),
        ["{1,3.25,5.5,10}", "{10,8,1}"]
    );
    assert_eq!(
        one(
            &mut c,
            "SELECT percentile_cont(0.3) WITHIN GROUP (ORDER BY d) FROM (VALUES (interval '1 day'), (interval '3 days'), (interval '10 hours')) v(d)"
        ),
        "18:24:00"
    );
    assert_eq!(
        row(
            &mut c,
            "SELECT rank(5) WITHIN GROUP (ORDER BY x), dense_rank(5) WITHIN GROUP (ORDER BY x), percent_rank(5) WITHIN GROUP (ORDER BY x), cume_dist(5) WITHIN GROUP (ORDER BY x) FROM (VALUES (5), (6), (5), (10), (NULL), (NULL)) v(x)"
        ),
        ["1", "1", "0", "0.42857142857142855"]
    );
    let e = expect_code(c.simple_query("SELECT percentile_cont(1.5) WITHIN GROUP (ORDER BY x) FROM (VALUES (1)) v(x)"), "22003");
    assert_eq!(message(&e), "percentile value 1.5 is not between 0 and 1");
    let e = expect_code(c.simple_query("SELECT count(*) WITHIN GROUP (ORDER BY 1)"), "42809");
    assert_eq!(message(&e), "count is not an ordered-set aggregate, so it cannot have WITHIN GROUP");
    let e = expect_code(c.simple_query("SELECT count(*) FILTER (WHERE sum(x) > 1) FROM (VALUES (1)) v(x)"), "42803");
    assert_eq!(message(&e), "aggregate functions are not allowed in FILTER");
}

#[test]
fn regular_expression_functions() {
    let (_db, mut c) = setup();
    assert_eq!(
        texts(&mut c, "SELECT regexp_matches('a1b2c3', '([a-z])(\\d)', 'g')"),
        vec![vec![Some("{a,1}".into())], vec![Some("{b,2}".into())], vec![Some("{c,3}".into())]]
    );
    assert_eq!(one(&mut c, "SELECT regexp_replace('A PostgreSQL function', 'a|e|i|o|u', 'X', 1, 3, 'i')"), "A PostgrXSQL function");
    assert_eq!(row(&mut c, "SELECT regexp_replace('abc', 'b*', '-', 'g'), regexp_replace('a.c', '.', 'x', 'q')"), ["-a--c-", "axc"]);
    assert_eq!(row(&mut c, "SELECT regexp_count('ABCABCAXYaxy', 'A.', 1, 'i'), regexp_count('aaa', 'a*')"), ["4", "2"]);
    assert_eq!(
        row(&mut c, "SELECT regexp_instr('ABCDEFGHI', '(c..)(...)', 1, 1, 0, 'i', 2), regexp_instr('abcabc', 'b', 1, 2, 1)"),
        ["6", "6"]
    );
    assert_eq!(row(&mut c, "SELECT regexp_substr('number of your row', '\\w+', 1, 3), regexp_substr('abc', 'z')"), ["your", "NULL"]);
    assert_eq!(
        texts(&mut c, "SELECT regexp_split_to_table('hello world', '\\s*')").len(),
        10,
        "zero-length matches at the ends and next to other matches are ignored"
    );
    let e = expect_code(c.simple_query("SELECT 'abc' ~ '('"), "2201B");
    assert_eq!(message(&e), "invalid regular expression: parentheses () not balanced");
}

#[test]
fn string_functions() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(&mut c, "SELECT substring('Thomas' SIMILAR '%#\"o_a#\"_' ESCAPE '#'), substring('Thomas' FROM '%#\"o_a#\"_' FOR '#')"),
        ["oma", "oma"]
    );
    assert_eq!(row(&mut c, "SELECT concat(VARIADIC ARRAY['a', 'b', 'c']), num_nulls(VARIADIC ARRAY[1, NULL, 3])"), ["abc", "1"]);
    assert_eq!(
        row(&mut c, "SELECT format('%*s|', 6, 'ab'), format('%-*s|', 6, 'ab'), format('%1$*2$s|', 'x', 4)"),
        ["    ab|", "ab    |", "   x|"]
    );
    assert_eq!(
        row(&mut c, "SELECT quote_literal(42.5), to_bin(10), to_oct(64), to_bin(-1)"),
        ["'42.5'", "1010", "100", "11111111111111111111111111111111"]
    );
    assert_eq!(texts(&mut c, "SELECT * FROM string_to_table('a|b|c', '|')").len(), 3);
    assert_eq!(row(&mut c, "SELECT unistr('d\\0061t\\+000061'), normalize('abc'), 'abc' IS NFC NORMALIZED"), ["data", "abc", "t"]);
}

#[test]
fn multidimensional_arrays() {
    let (_db, mut c) = setup();
    assert_eq!(
        row(&mut c, "SELECT ARRAY[[1, 2], [3, 4]], (ARRAY[[1, 2], [3, 4]])[2][1], (ARRAY[[1, 2], [3, 4]])[1:2][2:2]"),
        ["{{1,2},{3,4}}", "3", "{{2},{4}}"]
    );
    assert_eq!(
        row(&mut c, "SELECT array_dims(ARRAY[[1, 2], [3, 4]]), array_length(ARRAY[[1, 2, 3]], 2), cardinality(ARRAY[[1, 2], [3, 4]])"),
        ["[1:2][1:2]", "3", "4"]
    );
    assert_eq!(texts(&mut c, "SELECT unnest(ARRAY[[1, 2], [3, 4]])").len(), 4);
    assert_eq!(one(&mut c, "SELECT array_fill(0, ARRAY[2, 2])"), "{{0,0},{0,0}}");
    let e = expect_code(c.simple_query("SELECT ARRAY[[1, 2], [3]]"), "2202E");
    assert_eq!(message(&e), "multidimensional arrays must have array expressions with matching dimensions");
    c.batch_execute("CREATE TABLE grid (id int, cells int[]); INSERT INTO grid VALUES (1, '{{1,2},{3,4}}')").expect("ddl");
    c.batch_execute("UPDATE grid SET cells[2][2] = 40").expect("update");
    assert_eq!(one(&mut c, "SELECT cells FROM grid"), "{{1,2},{3,40}}");
    // Set-returning functions in the select list run in lockstep.
    assert_eq!(
        texts(&mut c, "SELECT generate_series(1, 3), unnest(ARRAY['a', 'b'])"),
        vec![vec![Some("1".into()), Some("a".into())], vec![Some("2".into()), Some("b".into())], vec![Some("3".into()), None]]
    );
}

fn hint(e: &postgres::Error) -> String {
    e.as_db_error().and_then(|d| d.hint()).unwrap_or_default().to_owned()
}

/// `text || "char"` has two equally good candidates (`textcat` and `textanycat`) in PostgreSQL 18,
/// because `"char"` casts implicitly to `text` but belongs to no category with a preferred type.
#[test]
fn concat_with_char_is_ambiguous() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS citext; CREATE DOMAIN ff_text AS text; CREATE DOMAIN ff_char AS \"char\";
         CREATE DOMAIN ff_citext AS citext",
    )
    .expect("types");
    for (sql, signature) in [
        ("SELECT 'a'::text || 'b'::\"char\"", "text || \"char\""),
        ("SELECT 'a'::\"char\" || 'b'::text", "\"char\" || text"),
        ("SELECT 'a'::name || ' ' || 'b'::\"char\"", "text || \"char\""),
        ("SELECT relname || ' ' || relkind FROM pg_class LIMIT 1", "text || \"char\""),
        ("SELECT 'a'::\"char\" || 'b'::\"char\"", "\"char\" || \"char\""),
        ("SELECT 'a'::\"char\" || 'b'::name", "\"char\" || name"),
        ("SELECT 'a'::\"char\" || 'b'::varchar", "\"char\" || character varying"),
        ("SELECT 'a'::\"char\" || 'b'", "\"char\" || unknown"),
        ("SELECT 'a'::\"char\" || NULL", "\"char\" || unknown"),
        ("SELECT 'a'::\"char\" || 'b'::citext", "\"char\" || citext"),
        ("SELECT 'a'::citext || 'b'::\"char\"", "citext || \"char\""),
        ("SELECT 'a'::ff_text || 'b'::\"char\"", "ff_text || \"char\""),
        ("SELECT 'a'::ff_char || 'b'::ff_citext", "ff_char || ff_citext"),
        ("SELECT 'a'::ff_char || 'b'", "ff_char || unknown"),
    ] {
        let e = expect_code(c.simple_query(sql), "42725");
        assert_eq!(message(&e), format!("operator is not unique: {signature}"), "{sql}");
        assert_eq!(hint(&e), "Could not choose a best candidate operator. You might need to add explicit type casts.", "{sql}");
    }
}

/// An operator is looked up with a domain's base type, but the error names the operand's own type.
#[test]
fn operator_errors_name_the_declared_types() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION IF NOT EXISTS citext; CREATE DOMAIN ff_text AS text; CREATE DOMAIN ff_nested AS ff_text;
         CREATE DOMAIN ff_int AS int; CREATE DOMAIN ff_json AS jsonb; CREATE DOMAIN ff_date AS date;
         CREATE DOMAIN ff_range AS int4range; CREATE DOMAIN ff_array AS int[]; CREATE DOMAIN ff_bool AS bool;
         CREATE SCHEMA ff_s; CREATE DOMAIN ff_s.i AS int",
    )
    .expect("types");
    for (expr, signature) in [
        ("1::ff_int = 'x'::text", "ff_int = text"),
        ("'x'::ff_text + 1", "ff_text + integer"),
        ("1 + 'x'::ff_nested", "integer + ff_nested"),
        ("1::ff_int || 2::ff_int", "ff_int || ff_int"),
        ("1::ff_s.i || 2", "ff_s.i || integer"),
        ("'{}'::ff_json + 1", "ff_json + integer"),
        ("'2020-01-01'::ff_date * 2", "ff_date * integer"),
        ("'[1,2)'::ff_range * true", "ff_range * boolean"),
        ("'{1}'::ff_array && '{a}'::text[]", "ff_array && text[]"),
        ("'x'::ff_text ~ ANY (ARRAY[1])", "ff_text ~ integer"),
        ("'x'::varchar + 1", "character varying + integer"),
        ("'x'::citext + 1", "citext + integer"),
        ("-'x'::ff_text", "- ff_text"),
        ("~true::ff_bool", "~ ff_bool"),
    ] {
        let e = expect_code(c.simple_query(&format!("SELECT {expr}")), "42883");
        assert_eq!(message(&e), format!("operator does not exist: {signature}"), "{expr}");
    }
}

/// The operator of an exclusion constraint is looked up like any other: the error names the domain.
#[test]
fn exclusion_operator_errors_name_the_declared_types() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN fx_range AS int4range; CREATE DOMAIN fx_nested AS fx_range; CREATE DOMAIN fx_int AS int;
         CREATE TABLE fx_later (r fx_range)",
    )
    .expect("types");
    for (sql, signature) in [
        ("CREATE TABLE fx (r fx_range, EXCLUDE USING gist (r WITH ~))", "fx_range ~ fx_range"),
        ("CREATE TABLE fx (r fx_nested, EXCLUDE USING gist (r WITH ~))", "fx_nested ~ fx_nested"),
        ("CREATE TABLE fx (r int4range, EXCLUDE USING gist ((r::fx_range) WITH ~))", "fx_range ~ fx_range"),
        ("CREATE TABLE fx (i fx_int, EXCLUDE USING btree (i WITH &&))", "fx_int && fx_int"),
        ("CREATE TABLE fx (r int4range, EXCLUDE USING gist (r WITH ~))", "int4range ~ int4range"),
        ("ALTER TABLE fx_later ADD EXCLUDE USING gist (r WITH ~)", "fx_range ~ fx_range"),
    ] {
        let e = expect_code(c.batch_execute(sql), "42883");
        assert_eq!(message(&e), format!("operator does not exist: {signature}"), "{sql}");
    }
    // The base type's operators still apply to a domain.
    c.batch_execute("ALTER TABLE fx_later ADD EXCLUDE USING gist (r WITH &&); INSERT INTO fx_later VALUES ('[1,3)')").expect("overlap");
    expect_code(c.batch_execute("INSERT INTO fx_later VALUES ('[2,4)')"), "23P01");
}

/// A domain has the comparison operators and operator classes of its base type: none for json, and only
/// `=` and hash for aclitem.
#[test]
fn domains_over_types_without_comparison_operators() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE EXTENSION btree_gist; CREATE DOMAIN fx_json AS json; CREATE DOMAIN fx_nested AS fx_json;
         CREATE DOMAIN fx_acl AS aclitem",
    )
    .expect("types");
    for (sql, ty, method) in [
        ("CREATE TABLE fx (j fx_json, EXCLUDE USING gist (j WITH =))", "fx_json", "gist"),
        ("CREATE TABLE fx (j fx_nested, EXCLUDE USING gist (j WITH =))", "fx_nested", "gist"),
        ("CREATE TABLE fx (j json, EXCLUDE USING gist (j WITH =))", "json", "gist"),
        ("CREATE TABLE fx (a fx_acl, EXCLUDE USING btree (a WITH <))", "fx_acl", "btree"),
        ("CREATE TABLE fx (a fx_acl, EXCLUDE USING gist (a WITH =))", "fx_acl", "gist"),
    ] {
        let e = expect_code(c.batch_execute(sql), "42704");
        assert_eq!(message(&e), format!("data type {ty} has no default operator class for access method \"{method}\""), "{sql}");
    }
    c.batch_execute("CREATE TABLE fx (a fx_acl, EXCLUDE USING hash (a WITH =))").expect("aclitem has a hash operator class");
    for (sql, signature) in [
        ("SELECT NULL::fx_json = NULL::fx_json", "fx_json = fx_json"),
        ("SELECT NULL::fx_nested <> NULL::fx_nested", "fx_nested <> fx_nested"),
        ("SELECT NULL::fx_acl < NULL::fx_acl", "fx_acl < fx_acl"),
    ] {
        let e = expect_code(c.batch_execute(sql), "42883");
        assert_eq!(message(&e), format!("operator does not exist: {signature}"), "{sql}");
    }
    c.batch_execute("SELECT NULL::fx_acl = NULL::fx_acl").expect("aclitem has =");
}

/// PostgreSQL has `~` for integers, bit strings, inet and macaddr, and prefers none for an untyped operand.
#[test]
fn bitwise_not_of_an_untyped_operand_is_ambiguous() {
    let (_db, mut c) = setup();
    for sql in ["SELECT ~ 'x'", "SELECT ~ '5'", "SELECT ~ NULL", "PREPARE fx AS SELECT ~ $1"] {
        let e = expect_code(c.batch_execute(sql), "42725");
        assert_eq!(message(&e), "operator is not unique: ~ unknown", "{sql}");
        assert_eq!(hint(&e), "Could not choose a best candidate operator. You might need to add explicit type casts.", "{sql}");
        let at = sql.find('~').map(|i| u32::try_from(i + 1).expect("position"));
        let position = match e.as_db_error().and_then(|d| d.position()) {
            Some(postgres::error::ErrorPosition::Original(p)) => Some(*p),
            _ => None,
        };
        assert_eq!(position, at, "{sql}");
    }
    assert_eq!(row(&mut c, "SELECT ~ '5'::int, ~ 5"), ["-6", "-6"]);
}

#[test]
fn concat_that_stays_unambiguous() {
    let (_db, mut c) = setup();
    for (sql, want) in [
        ("SELECT relname || ' ' || relkind::text FROM pg_class WHERE relname = 'pg_class'", "pg_class r"),
        ("SELECT 'a'::name || ' ' || 'b'::\"char\"::text", "a b"),
        ("SELECT 'a'::text || 'b'::text", "ab"),
        ("SELECT 'a'::text || 'b'", "ab"),
        ("SELECT 'a'::name || 'b'", "ab"),
        ("SELECT 'a'::name || 'b'::name", "ab"),
        ("SELECT 'a'::name || 'b'::text", "ab"),
        ("SELECT 'a'::text || 1", "a1"),
        ("SELECT 1 || 'a'::text", "1a"),
        ("SELECT 'a'::\"char\" || 1", "a1"),
        ("SELECT 1 || 'a'::\"char\"", "1a"),
        ("SELECT 'a'::\"char\"::text || 'b'::\"char\"::text", "ab"),
    ] {
        assert_eq!(one(&mut c, sql), want, "{sql}");
    }
}
