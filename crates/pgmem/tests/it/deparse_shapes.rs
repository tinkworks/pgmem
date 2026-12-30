//! Parenthesization and argument-default printing, expression shape by expression shape.
//!
//! Every shape is printed in each place `ruleutils.c` deparses an expression: a view's target
//! list, `WHERE`, `JOIN ... ON` and `ORDER BY` (through `pg_get_viewdef(oid, true)` and
//! `pg_get_viewdef(oid)`), and a function argument default (`pg_get_function_arguments`,
//! `pg_get_function_arg_default`). The expected text is `deparse_shapes.expected`, recorded
//! from PostgreSQL 18 (`PGMEM_RECORD_EXPECTED=1 PGMEM_TEST_DSN=... cargo test -p pgmem --test
//! it deparse_shapes`), so the same test passes on pgmem and on a real server.

use super::support::*;
use std::fmt::Write as _;

/// `(type, expression)`. Boolean shapes are also used as `WHERE` and `ON` conditions;
/// shapes without a column reference or sub-select are also used as argument defaults.
const SHAPES: &[(&str, &str)] = &[
    // Operators of each precedence, and nesting of the same and different precedences.
    ("integer", "c_i + 1"),
    ("integer", "c_i + c_j + 1"),
    ("integer", "c_i + (c_j + 1)"),
    ("integer", "c_i - (c_j - 1)"),
    ("integer", "c_i * c_j + 1"),
    ("integer", "c_i * (c_j + 1)"),
    ("integer", "(c_i + c_j) * 2"),
    ("integer", "c_i + c_j * 2"),
    ("integer", "c_i / c_j / 2"),
    ("integer", "c_i / (c_j / 2)"),
    ("integer", "c_i % 3 + 1"),
    ("integer", "c_i ^ 2 + 1"),
    ("integer", "- c_i + 1"),
    ("integer", "- (c_i + 1)"),
    ("integer", "@ c_i"),
    ("integer", "c_i | c_j & 3"),
    ("integer", "(c_i | c_j) & 3"),
    ("integer", "c_i << 2 + 1"),
    ("integer", "c_i + c_j - 1"),
    ("integer", "c_i - c_j + 1"),
    ("integer", "c_i * c_j * 2"),
    ("integer", "c_i * (c_j * 2)"),
    ("integer", "1 + 2"),
    ("integer", "1 + 2 * 3"),
    ("integer", "(1 + 2) * 3"),
    ("integer", "-5"),
    ("integer", "2 - -1"),
    ("numeric", "c_n + 1.5"),
    ("numeric", "c_n * 2.5 + 1"),
    ("numeric", "1.5 + 2"),
    ("text", "c_s || 'x'"),
    ("text", "c_s || 'x' || 'y'"),
    ("text", "c_s || ('x' || 'y')"),
    ("text", "c_s || c_i::text"),
    ("text", "'a' || 'b'"),
    ("text", "'a' || 1"),
    ("boolean", "c_i = 1"),
    ("boolean", "c_i > 0 AND c_j < 5"),
    ("boolean", "c_i > 0 OR c_j < 5"),
    ("boolean", "c_i > 0 AND c_j < 5 OR c_b"),
    ("boolean", "c_i > 0 AND (c_j < 5 OR c_b)"),
    ("boolean", "c_b AND NOT c_b"),
    ("boolean", "NOT (c_b AND c_b)"),
    ("boolean", "NOT c_b"),
    ("boolean", "NOT NOT c_b"),
    ("boolean", "NOT (c_i = 1)"),
    ("boolean", "NOT c_i = 1"),
    ("boolean", "(c_i = 1) = c_b"),
    ("boolean", "c_i + 1 = c_j * 2"),
    ("boolean", "c_i + 1 > 2 AND c_j IS NULL"),
    ("boolean", "c_s LIKE 'a%'"),
    ("boolean", "c_s NOT LIKE 'a%'"),
    ("boolean", "c_s ILIKE 'a%' AND c_i > 1"),
    ("boolean", "c_s ~ 'a'"),
    ("boolean", "c_s || 'x' = 'ax'"),
    ("boolean", "c_i IN (1, 2, 3)"),
    ("boolean", "c_i NOT IN (1, 2)"),
    ("boolean", "c_i IN (1, 2) AND c_j > 0"),
    ("boolean", "c_i BETWEEN 1 AND 5"),
    ("boolean", "c_i NOT BETWEEN 1 AND 5"),
    ("boolean", "c_i BETWEEN 1 AND 5 AND c_j > 0"),
    ("boolean", "c_i = ANY (ARRAY[1, 2])"),
    ("boolean", "c_i = ALL (ARRAY[1, 2])"),
    ("boolean", "c_i > ANY (c_arr)"),
    ("boolean", "c_i = ANY (c_arr) AND c_b"),
    ("boolean", "c_i IS NULL"),
    ("boolean", "c_i IS NOT NULL"),
    ("boolean", "(c_i + 1) IS NULL"),
    ("boolean", "(c_i = 1) IS NULL"),
    ("boolean", "(c_i = 1) IS TRUE"),
    ("boolean", "c_b IS NOT TRUE"),
    ("boolean", "c_b IS FALSE"),
    ("boolean", "c_b IS NOT FALSE"),
    ("boolean", "c_b IS UNKNOWN"),
    ("boolean", "c_b IS NOT UNKNOWN"),
    ("boolean", "(c_b AND c_b) IS TRUE"),
    ("boolean", "c_i IS DISTINCT FROM c_j"),
    ("boolean", "c_i IS NOT DISTINCT FROM c_j"),
    ("boolean", "c_i + 1 IS DISTINCT FROM 2"),
    ("boolean", "(c_i IS DISTINCT FROM c_j) = c_b"),
    ("boolean", "(c_i IS NULL) = (c_j IS NULL)"),
    ("boolean", "(c_i IS NULL) IS NULL"),
    ("boolean", "(c_i, c_j) IS NULL"),
    ("boolean", "(c_i, c_j) IS NOT NULL"),
    ("boolean", "(c_i, c_j) < (1, 2)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 WHERE t2.c_i = t.c_i)"),
    ("boolean", "NOT EXISTS (SELECT 1 FROM t t2 WHERE t2.c_i = t.c_i)"),
    ("boolean", "c_i IN (SELECT c_i FROM t t2)"),
    ("boolean", "c_i NOT IN (SELECT c_i FROM t t2)"),
    ("boolean", "c_i = (SELECT max(c_i) FROM t t2)"),
    ("boolean", "c_i > ANY (SELECT c_i FROM t t2)"),
    ("boolean", "c_i = ALL (SELECT c_i FROM t t2)"),
    ("boolean", "(SELECT max(c_i) FROM t t2) > 1"),
    ("boolean", "(SELECT max(c_i) FROM t t2) + 1 > 1"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2) AND c_b"),
    ("boolean", "(EXISTS (SELECT 1 FROM t t2)) = c_b"),
    ("boolean", "true"),
    ("boolean", "NOT true"),
    ("boolean", "true AND false"),
    ("boolean", "true OR false AND true"),
    ("boolean", "1 = 1"),
    ("boolean", "'a' = 'b'"),
    ("boolean", "1 + 1 = 2"),
    ("boolean", "(1 = 1) IS TRUE"),
    ("boolean", "NULL IS NULL"),
    ("boolean", "'a' IN ('a', 'b')"),
    ("boolean", "1 BETWEEN 0 AND 2"),
    ("boolean", "2 > ALL (ARRAY[1, 2])"),
    ("boolean", "'x' LIKE 'x%'"),
    // Casts that are not function calls (relabels, I/O conversions), and mixed numeric types.
    ("text", "c_v || 'x'"),
    ("text", "(c_v || 'x') || c_v"),
    ("text", "c_v::text"),
    ("text", "(c_v || 'x')::text"),
    ("text", "c_v::varchar(3) || 'x'"),
    ("text", "(c_s || 'x')::varchar(5)"),
    ("text", "(c_s || 'x')::varchar"),
    ("text", "(c_v || c_v)::varchar(5) || c_v"),
    ("boolean", "c_v = 'a'"),
    ("boolean", "c_v || 'a' = 'ab'"),
    ("boolean", "(c_v || 'a')::text = 'ab'"),
    ("boolean", "c_v < c_s"),
    ("boolean", "c_v LIKE 'a%' AND c_s LIKE 'b%'"),
    ("boolean", "c_v IN ('a', 'b')"),
    ("boolean", "c_s::varchar(3) = c_v"),
    ("boolean", "(c_i + 1)::text = '2'"),
    ("boolean", "(c_i + 1)::text || 'x' = '2x'"),
    ("boolean", "(c_i || 'x') = '1x'"),
    ("boolean", "c_i::text = c_s"),
    ("boolean", "c_s::integer = c_i"),
    ("boolean", "(c_s || '1')::integer = c_i + 1"),
    ("boolean", "(c_s || '1')::integer + 1 > c_i"),
    ("boolean", "(c_s)::integer + (c_s)::integer > 1"),
    ("boolean", "(c_s::integer + 1)::text = c_s"),
    ("boolean", "c_d = '2024-01-01'"),
    ("boolean", "c_d + 1 > '2024-01-01'::date"),
    ("boolean", "c_d < CURRENT_DATE - 7"),
    ("boolean", "c_ts > c_d"),
    ("boolean", "c_ts::date = c_d"),
    ("boolean", "c_d::timestamptz < c_ts"),
    ("boolean", "(c_d + 1)::timestamptz < c_ts"),
    ("boolean", "(c_i + 1) * c_n > 1"),
    ("boolean", "c_n / (c_i + 1) > 1"),
    ("boolean", "c_i + c_n > 1"),
    ("boolean", "c_i::numeric * 2 > c_n"),
    ("boolean", "(c_i + 1)::numeric * 2 > c_n"),
    ("boolean", "c_i::float8 + c_i > 1"),
    ("boolean", "c_i > 1.5"),
    ("boolean", "c_i * 1.5 > c_j"),
    ("boolean", "c_n::integer % 2 = 0"),
    ("boolean", "(c_n::integer + 1) % 2 = 0"),
    ("numeric", "c_i::numeric(10,2)"),
    ("numeric", "(c_i + 1)::numeric(10,2) * 2"),
    ("numeric", "c_n::numeric(10,2) + c_n"),
    ("double precision", "c_i::float8 / (c_j + 1)"),
    ("double precision", "(c_i + 1)::float8 / c_j"),
    ("double precision", "c_n::float8 * c_n::float8"),
    ("bigint", "c_i::bigint * c_j::bigint + 1"),
    ("bigint", "c_i + c_j::bigint"),
    ("bigint", "(c_i + c_j)::bigint * 2"),
    ("bigint", "(c_i + 1)::bigint + (c_j * 2)::bigint"),
    ("integer", "extract(year FROM c_d)::integer + 1"),
    ("integer", "(extract(year FROM c_d)::integer + 1) * 2"),
    ("integer", "position('a' IN c_s) + 1"),
    ("integer", "position('a' IN c_s || 'b')"),
    ("text", "overlay(c_s PLACING 'x' FROM 1 FOR 1)"),
    ("text", "overlay(c_s || 'a' PLACING 'x' FROM c_i + 1)"),
    ("text", "trim(c_s || ' ')"),
    ("text", "(c_s || 'x') || trim(c_s)"),
    ("boolean", "c_s IS NOT NULL AND c_v IS NOT NULL AND c_i > 0"),
    ("boolean", "(c_s IS NOT NULL) AND (c_v IS NOT NULL OR c_i > 0)"),
    ("boolean", "NOT (c_s IS NOT NULL AND c_i > 0)"),
    ("boolean", "(c_s IS NULL) = (c_v IS NULL)"),
    ("boolean", "c_i IS NOT NULL IS TRUE"),
    ("boolean", "(c_i > 0) IS NOT TRUE AND c_b"),
    ("boolean", "(c_i > 0 AND c_b) IS FALSE"),
    ("boolean", "(c_i IS NULL) IS NOT UNKNOWN"),
    ("boolean", "c_i > ALL (ARRAY[c_j, c_j + 1])"),
    ("boolean", "(c_i + 1) = ANY (c_arr)"),
    ("boolean", "c_i = ANY (c_arr || 1)"),
    ("boolean", "c_i = ANY (c_arr) OR c_i = ALL (c_arr)"),
    ("boolean", "NOT (c_i = ANY (c_arr))"),
    ("boolean", "(c_i = ANY (c_arr)) IS TRUE"),
    ("boolean", "(c_i = ANY (c_arr)) = c_b"),
    ("boolean", "(c_i IN (1, 2)) = c_b"),
    ("boolean", "(c_i BETWEEN 1 AND 2) = c_b"),
    ("boolean", "(c_i BETWEEN 1 AND 2) IS NULL"),
    ("boolean", "(c_s LIKE 'a') IS NULL"),
    ("boolean", "(c_s LIKE 'a') = (c_s LIKE 'b')"),
    ("boolean", "(c_s ~ 'a') AND (c_s !~ 'b')"),
    ("boolean", "c_s LIKE 'a' || 'b'"),
    ("boolean", "c_s LIKE c_v || '%'"),
    ("boolean", "c_s LIKE 'a%' ESCAPE '!'"),
    ("boolean", "(c_s || 'x') LIKE 'a%'"),
    ("boolean", "c_s IS DISTINCT FROM c_v || 'x'"),
    ("boolean", "(c_s IS DISTINCT FROM c_v) IS TRUE"),
    ("boolean", "(c_s || 'x') IS NULL"),
    ("boolean", "(c_s || 'x') IS NOT DISTINCT FROM c_s"),
    ("boolean", "coalesce(c_b, false)"),
    ("boolean", "coalesce(c_b, false) AND c_b"),
    ("boolean", "coalesce(c_b, c_i > 1)"),
    ("boolean", "coalesce(c_i, 1) > 0 AND coalesce(c_j, 1) > 0"),
    ("boolean", "greatest(c_i, c_j) > least(c_i, c_j) + 1"),
    ("boolean", "nullif(c_i, 0) IS NULL"),
    ("boolean", "nullif(c_i, 0) = 1"),
    ("boolean", "abs(c_i) > 1 AND abs(c_j) < 2"),
    ("boolean", "abs(c_i) = (c_i)"),
    ("boolean", "(c_i) = (c_j)"),
    ("boolean", "((c_i = 1))"),
    ("boolean", "(((c_i = 1) AND (c_j = 2)))"),
    ("boolean", "c_i = (c_j)"),
    ("boolean", "c_i = (SELECT 1)"),
    ("boolean", "c_i = (SELECT 1) + 1"),
    ("boolean", "c_i + (SELECT 1) = 2"),
    ("boolean", "c_arr[1] + c_arr[2] > 1"),
    ("boolean", "(c_arr)[1] = 1"),
    ("boolean", "(c_arr || 1)[1] = 1"),
    ("boolean", "c_arr[c_i] = c_arr[c_j + 1]"),
    ("boolean", "array_length(c_arr, 1) > 1"),
    ("boolean", "array_length(c_arr, 1) + 1 > 1"),
    ("boolean", "(SELECT count(*) FROM t t2) > 0 AND c_b"),
    ("boolean", "(SELECT c_b FROM t t2 LIMIT 1)"),
    ("boolean", "(SELECT c_b FROM t t2 LIMIT 1) AND c_b"),
    ("boolean", "NOT (SELECT c_b FROM t t2 LIMIT 1)"),
    ("boolean", "(SELECT c_b FROM t t2 LIMIT 1) IS TRUE"),
    ("boolean", "(SELECT c_b FROM t t2 LIMIT 1) = c_b"),
    ("boolean", "c_i = ANY (SELECT c_i FROM t t2) AND c_b"),
    ("boolean", "NOT (c_i = ANY (SELECT c_i FROM t t2))"),
    ("boolean", "(c_i IN (SELECT c_i FROM t t2)) IS TRUE"),
    ("boolean", "(c_i IN (SELECT c_i FROM t t2)) = c_b"),
    ("boolean", "c_i + 1 IN (SELECT c_i FROM t t2)"),
    ("boolean", "(c_i + 1) IN (SELECT c_i + 1 FROM t t2)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 WHERE t2.c_i + 1 > t.c_i * 2)"),
    ("boolean", "EXISTS (SELECT c_i FROM t t2 GROUP BY c_i HAVING count(*) > 1)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 JOIN t t3 ON t2.c_i = t3.c_i AND t3.c_j > 0)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 ORDER BY t2.c_i + 1)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 UNION SELECT 1 FROM t t3 WHERE t3.c_i > 0)"),
    ("integer", "(SELECT t2.c_i + 1 FROM t t2 ORDER BY t2.c_i + 2 LIMIT 1)"),
    ("integer", "(SELECT max(t2.c_i + 1) FROM t t2 WHERE t2.c_j * 2 > 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 JOIN t t3 ON t2.c_i + 1 = t3.c_i LIMIT 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 JOIN t t3 ON t2.c_i = t3.c_i JOIN t t4 ON t4.c_i = t3.c_i LIMIT 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 LEFT JOIN t t3 ON t2.c_i = t3.c_i AND t3.c_b LIMIT 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 CROSS JOIN t t3 LIMIT 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 JOIN (t t3 JOIN t t4 ON t3.c_i = t4.c_i) ON t2.c_i = t3.c_i LIMIT 1)"),
    ("integer", "(SELECT t2.c_i FROM t t2 JOIN LATERAL (SELECT t2.c_i + 1 AS z) u ON u.z > 0 LIMIT 1)"),
    ("integer", "(SELECT c_i FROM t t2 JOIN t t3 USING (c_i) LIMIT 1)"),
    ("integer", "(SELECT c_i FROM t t2 NATURAL JOIN t t3 LIMIT 1)"),
    // Casts.
    ("integer", "c_s::integer"),
    ("integer", "CAST(c_s AS integer)"),
    ("integer", "(c_s || '1')::integer"),
    ("integer", "(c_i + 1)::integer"),
    ("integer", "c_n::integer + 1"),
    ("integer", "(c_n + 1)::integer"),
    ("integer", "c_i::bigint::integer"),
    ("bigint", "c_i::bigint"),
    ("bigint", "c_i::bigint + 1"),
    ("bigint", "c_i + 1::bigint"),
    ("bigint", "(c_i + 1)::bigint"),
    ("bigint", "(- c_i)::bigint"),
    ("text", "c_i::text"),
    ("text", "(c_i + 1)::text"),
    ("text", "(c_i = 1)::text"),
    ("text", "c_ts::text"),
    ("text", "(c_s || 'x')::text"),
    ("text", "('a' || 'b')::text"),
    ("text", "1::text"),
    ("text", "(1 + 1)::text"),
    ("text", "'x'::text"),
    ("text", "'x'::varchar(3)"),
    ("text", "(-1)::text"),
    ("integer", "(-1)::integer"),
    ("integer", "(-c_i)::integer"),
    ("numeric", "(1.5)::numeric(10,2)"),
    ("numeric", "c_i::numeric(10,2) + 1"),
    ("boolean", "c_i::boolean"),
    ("boolean", "(c_i = 1)::boolean"),
    ("boolean", "c_s::boolean AND c_b"),
    ("integer[]", "c_arr::integer[]"),
    ("integer", "(c_arr::bigint[])[1]::integer"),
    // CASE.
    ("integer", "CASE WHEN c_i > 0 THEN 1 ELSE 2 END"),
    ("integer", "CASE WHEN c_i > 0 THEN 1 END"),
    ("integer", "CASE WHEN c_i > 0 THEN 1 WHEN c_i < 0 THEN -1 ELSE 0 END"),
    ("integer", "CASE c_i WHEN 1 THEN 10 WHEN 2 THEN 20 ELSE 0 END"),
    ("integer", "CASE c_i WHEN 1 THEN 10 END + 1"),
    ("integer", "1 + CASE WHEN c_b THEN 1 ELSE 2 END"),
    ("integer", "CASE WHEN c_b THEN c_i + 1 ELSE c_j * 2 END"),
    ("integer", "CASE WHEN c_i + 1 > 2 AND c_j < 3 THEN 1 ELSE 0 END"),
    ("integer", "CASE WHEN c_b THEN CASE WHEN c_i > 0 THEN 1 ELSE 2 END ELSE 3 END"),
    ("text", "CASE WHEN c_b THEN 'a' ELSE 'b' END"),
    ("text", "CASE WHEN c_b THEN 'a' ELSE 'b' END || 'c'"),
    ("boolean", "CASE WHEN c_b THEN true ELSE false END"),
    ("boolean", "CASE WHEN c_b THEN true ELSE false END AND c_b"),
    ("boolean", "(CASE WHEN c_b THEN 1 ELSE 2 END) = 1"),
    ("integer", "CASE WHEN true THEN 1 ELSE 2 END"),
    ("integer", "CASE WHEN true THEN 1 + 1 ELSE 2 END"),
    ("integer", "CASE 1 WHEN 1 THEN 2 END"),
    ("integer", "1 + CASE WHEN true THEN 1 ELSE 2 END"),
    ("integer", "abs(CASE WHEN true THEN 1 ELSE 2 END)"),
    ("integer", "CASE WHEN true THEN CASE WHEN false THEN 1 ELSE 2 END ELSE 3 END"),
    ("integer", "CASE WHEN 1 + 1 = 2 THEN 1 + 1 ELSE abs(2) END * 2"),
    ("text", "CASE WHEN true THEN 'a' END || 'b'"),
    // Function calls, aggregates-free.
    ("integer", "abs(c_i)"),
    ("integer", "abs(c_i + 1)"),
    ("integer", "abs(c_i) + 1"),
    ("integer", "abs(- c_i)"),
    ("integer", "abs(c_i + c_j * 2)"),
    ("integer", "greatest(c_i, c_j)"),
    ("integer", "least(c_i + 1, c_j)"),
    ("integer", "coalesce(c_i, c_j + 1, 0)"),
    ("integer", "coalesce(c_i, 0) + 1"),
    ("integer", "nullif(c_i, 0)"),
    ("integer", "nullif(c_i + 1, 0) + 1"),
    ("integer", "length(c_s || 'x')"),
    ("integer", "length(c_s) + 1"),
    ("integer", "mod(c_i, 3) + 1"),
    ("integer", "abs(abs(c_i))"),
    ("integer", "abs(-1)"),
    ("integer", "abs(1 + 1)"),
    ("integer", "coalesce(1, 2)"),
    ("integer", "greatest(1, 2) + 1"),
    ("integer", "length('abc')"),
    ("text", "upper(c_s)"),
    ("text", "upper(c_s || 'x')"),
    ("text", "upper(c_s) || lower(c_s)"),
    ("text", "substr(c_s, c_i + 1)"),
    ("text", "left(c_s, c_i * 2)"),
    ("text", "concat(c_s, 'x')"),
    ("text", "concat('a', 'b')"),
    ("text", "to_char(c_ts, 'YYYY')"),
    ("text", "trim(c_s)"),
    ("text", "trim(BOTH 'x' FROM c_s)"),
    ("text", "position('a' IN c_s)::text"),
    ("text", "coalesce(c_s, 'x')"),
    ("text", "coalesce(c_s, 'x') || 'y'"),
    ("text", "upper('abc')"),
    ("text", "lower('ABC') || 'x'"),
    ("text", "repeat('ab', 2)"),
    ("text", "now()::text"),
    ("timestamp with time zone", "now()"),
    ("timestamp with time zone", "c_ts + interval '1 day'"),
    ("timestamp with time zone", "c_ts + '1 day'::interval"),
    ("timestamp with time zone", "(c_ts + interval '1 day') + interval '1 hour'"),
    ("timestamp with time zone", "now() + interval '1 day'"),
    ("timestamp with time zone", "date_trunc('day', c_ts)"),
    ("timestamp with time zone", "date_trunc('day', c_ts) + interval '1 day'"),
    ("timestamp with time zone", "'2024-01-01 00:00:00+00'::timestamptz"),
    ("timestamp with time zone", "CURRENT_TIMESTAMP"),
    ("timestamp with time zone", "CURRENT_TIMESTAMP + interval '1 hour'"),
    ("date", "CURRENT_DATE"),
    ("date", "CURRENT_DATE + 1"),
    ("date", "c_ts::date"),
    ("date", "c_ts::date + 1"),
    ("date", "'2024-01-01'::date + 7"),
    ("date", "(c_ts + interval '1 day')::date"),
    ("interval", "interval '1 day'"),
    ("interval", "interval '1 day' * 2"),
    ("interval", "c_i * interval '1 day'"),
    ("interval", "c_ts - c_ts"),
    ("interval", "(c_ts - c_ts) * 2"),
    ("double precision", "extract(epoch FROM c_ts)"),
    ("double precision", "extract(epoch FROM c_ts) + 1"),
    ("double precision", "extract(year FROM c_ts) * 2"),
    ("double precision", "round(c_n::double precision)"),
    ("double precision", "1.5::double precision * 2"),
    ("double precision", "sqrt(c_i)"),
    ("double precision", "sqrt(c_i + 1)"),
    // Arrays and subscripts.
    ("integer[]", "ARRAY[c_i, c_j]"),
    ("integer[]", "ARRAY[c_i + 1, c_j * 2]"),
    ("integer[]", "ARRAY[1, 2, 3]"),
    ("integer[]", "ARRAY[1 + 1, 2]"),
    ("integer[]", "'{1,2}'::integer[]"),
    ("integer[]", "ARRAY[c_i] || ARRAY[c_j]"),
    ("integer[]", "ARRAY[c_i] || c_j"),
    ("integer[]", "c_arr || 1"),
    ("integer[]", "c_arr || ARRAY[1]"),
    ("integer[]", "array_append(c_arr, c_i + 1)"),
    ("integer[]", "(SELECT array_agg(c_i) FROM t t2)"),
    ("integer[]", "ARRAY(SELECT c_i FROM t t2)"),
    ("integer[][]", "ARRAY[ARRAY[1, 2], ARRAY[3, 4]]"),
    ("integer", "c_arr[1]"),
    ("integer", "c_arr[c_i + 1]"),
    ("integer", "c_arr[1] + 1"),
    ("integer", "(c_arr || 1)[1]"),
    ("integer", "(ARRAY[1, 2])[1]"),
    ("integer", "(ARRAY[c_i, c_j])[2]"),
    ("integer[]", "c_arr[1:2]"),
    ("integer", "array_length(c_arr, 1)"),
    ("integer", "array_length(ARRAY[1, 2], 1)"),
    ("integer", "cardinality(c_arr) + 1"),
    ("integer", "(ARRAY[1, 2])[1] + 1"),
    // COLLATE.
    ("text", "c_s COLLATE \"C\""),
    ("text", "c_s COLLATE \"C\" || 'x'"),
    ("text", "(c_s || 'x') COLLATE \"C\""),
    ("text", "upper(c_s COLLATE \"C\")"),
    ("text", "'x' COLLATE \"C\""),
    ("boolean", "c_s COLLATE \"C\" = 'a'"),
    ("boolean", "c_s COLLATE \"C\" < c_s"),
    ("boolean", "(c_s || 'x') COLLATE \"C\" > 'a'"),
    // AT TIME ZONE.
    ("timestamp without time zone", "c_ts AT TIME ZONE 'UTC'"),
    ("timestamp without time zone", "(c_ts AT TIME ZONE 'UTC') + interval '1 day'"),
    ("timestamp without time zone", "c_ts AT TIME ZONE 'UTC' + interval '1 day'"),
    ("timestamp with time zone", "(c_ts AT TIME ZONE 'UTC') AT TIME ZONE 'UTC'"),
    ("timestamp with time zone", "'2024-01-01 00:00:00'::timestamp AT TIME ZONE 'UTC'"),
    ("timestamp without time zone", "now() AT TIME ZONE 'UTC'"),
    ("timestamp without time zone", "(c_ts + interval '1 day') AT TIME ZONE 'UTC'"),
    ("date", "(c_ts AT TIME ZONE 'UTC')::date"),
    ("boolean", "c_ts AT TIME ZONE 'UTC' > '2024-01-01'::timestamp"),
    ("boolean", "(c_ts AT TIME ZONE 'UTC')::date = CURRENT_DATE"),
    ("timestamp without time zone", "timezone('UTC', c_ts)"),
    // Row values.
    ("boolean", "ROW(c_i, c_j) IS NULL"),
    ("boolean", "ROW(c_i, c_j) IS NOT NULL"),
    ("boolean", "ROW(c_i + 1, c_j) < ROW(c_j, c_i)"),
    ("boolean", "ROW(1, 2) IS NULL"),
    ("boolean", "ROW(1, 2) < ROW(2, 3)"),
    // JSON operators.
    ("jsonb", "c_js -> 'a'"),
    ("text", "c_js ->> 'a'"),
    ("jsonb", "c_js -> 'a' -> 'b'"),
    ("text", "c_js -> 'a' ->> 'b'"),
    ("text", "(c_js -> 'a') ->> 'b'"),
    ("text", "c_js #>> '{a,b}'"),
    ("boolean", "c_js ? 'a'"),
    ("boolean", "c_js @> '{\"a\": 1}'"),
    ("boolean", "c_js ->> 'a' = 'x'"),
    ("boolean", "(c_js ->> 'a')::integer > 1"),
    ("boolean", "c_js -> 'a' = '1'::jsonb"),
    ("jsonb", "c_js || '{\"a\": 1}'"),
    ("jsonb", "'{\"a\": 1}'::jsonb"),
    ("jsonb", "'{\"a\": 1}'::jsonb -> 'a'"),
    ("jsonb", "to_jsonb(c_i + 1)"),
    ("jsonb", "jsonb_build_object('a', c_i + 1)"),
    // Scalar subqueries.
    ("integer", "(SELECT max(c_i) FROM t t2)"),
    ("integer", "(SELECT max(c_i) FROM t t2) + 1"),
    ("integer", "1 + (SELECT max(c_i) FROM t t2)"),
    ("integer", "coalesce((SELECT max(c_i) FROM t t2), 0)"),
    ("integer", "coalesce((SELECT max(c_i) FROM t t2), 0) + 1"),
    ("integer", "abs((SELECT max(c_i) FROM t t2))"),
    ("integer", "(SELECT count(*) FROM t t2 WHERE t2.c_i > t.c_i)::integer"),
    ("integer", "(SELECT c_i FROM t t2 ORDER BY c_i LIMIT 1)"),
    ("text", "(SELECT c_s FROM t t2 LIMIT 1) || 'x'"),
    ("text", "(SELECT 'a')"),
    ("integer", "(SELECT 1)"),
    ("integer", "(SELECT 1) + 1"),
    ("integer", "CASE WHEN EXISTS (SELECT 1 FROM t t2) THEN 1 ELSE 0 END"),
    ("integer", "CASE WHEN c_i IN (SELECT c_i FROM t t2) THEN 1 ELSE 0 END"),
    // Aggregates and windows (view targets and ORDER BY only through grouping).
    ("bigint", "count(*) OVER ()"),
    ("bigint", "count(*) OVER () + 1"),
    ("bigint", "sum(c_i) OVER (PARTITION BY c_j ORDER BY c_i)"),
    ("bigint", "row_number() OVER (ORDER BY c_i + 1)"),
    ("bigint", "(row_number() OVER (ORDER BY c_i)) * 2"),
    ("bigint", "sum(c_i) FILTER (WHERE c_j > 0) OVER ()"),
    // Miscellaneous.
    ("boolean", "c_b = true"),
    ("boolean", "c_b = (c_i = 1)"),
    ("boolean", "c_b <> (c_i > 1)"),
    ("boolean", "c_b AND c_i > 1 AND c_j < 2"),
    ("boolean", "(c_b OR c_b) AND (c_b OR c_b)"),
    ("boolean", "(c_b AND c_b) OR (c_b AND c_b)"),
    ("boolean", "c_b OR c_b OR c_b"),
    ("boolean", "c_b AND (c_b AND c_b)"),
    ("boolean", "(c_b OR c_b) OR c_b"),
    ("boolean", "c_b OR (c_b OR c_b)"),
    ("boolean", "NOT c_b OR c_b"),
    ("boolean", "NOT (c_b OR c_b) AND c_b"),
    ("boolean", "NOT c_b IS NULL"),
    ("boolean", "NOT (c_b IS NULL)"),
    ("boolean", "NOT c_s LIKE 'a'"),
    ("boolean", "NOT c_i IN (1, 2)"),
    ("boolean", "NOT EXISTS (SELECT 1 FROM t t2) OR c_b"),
    ("boolean", "c_s LIKE 'a' = c_b"),
    ("boolean", "c_i IN (1) = c_b"),
    ("boolean", "c_i + 1 IN (1, 2)"),
    ("boolean", "c_i IN (1 + 1, 2)"),
    ("boolean", "c_i IN (c_j, c_j + 1)"),
    ("boolean", "c_i BETWEEN c_j AND c_j + 1"),
    ("boolean", "c_i + 1 BETWEEN 0 AND 5"),
    ("boolean", "c_i BETWEEN SYMMETRIC 5 AND 1"),
    ("integer", "c_i IS NULL"),
    ("boolean", "c_i IS NULL AND c_j IS NULL"),
    ("boolean", "c_i IS NULL OR c_j IS NOT NULL"),
    ("integer", "c_i::integer"),
    ("integer", "c_i"),
    ("integer", "(c_i)"),
    ("integer", "((c_i))"),
    ("integer", "(c_i + 1)"),
    ("integer", "((c_i + 1))"),
    ("integer", "((c_i + 1) * 2)"),
    ("integer", "t.c_i + 1"),
    ("integer", "t.c_i"),
    ("integer", "(1)"),
    ("integer", "(1 + 2)"),
    ("integer", "7"),
    ("text", "'x'"),
    ("text", "'it''s'"),
    ("text", "E'a\\nb'"),
    ("text", "''"),
    ("integer", "NULL::integer"),
    ("integer", "coalesce(NULL, 1)"),
    ("integer", "NULL::integer + 1"),
    ("text", "NULL::text || 'x'"),
    ("boolean", "NULL::boolean"),
    ("boolean", "NULL::boolean AND c_b"),
    ("boolean", "c_s IS NOT DISTINCT FROM 'x'"),
    ("boolean", "c_s IS DISTINCT FROM 'x' AND c_b"),
    ("boolean", "c_i IS DISTINCT FROM c_j + 1"),
    ("boolean", "c_s SIMILAR TO 'a%'"),
    ("boolean", "c_s ~* 'a' OR c_s !~ 'b'"),
    ("boolean", "c_arr @> ARRAY[1]"),
    ("boolean", "c_arr && ARRAY[1, 2]"),
    ("boolean", "c_arr <@ ARRAY[1, 2] AND c_b"),
    ("boolean", "c_arr = ARRAY[1, 2]"),
    ("boolean", "c_arr[1] = 1 AND c_arr[2] = 2"),
    ("boolean", "1 = ANY (c_arr)"),
    ("boolean", "c_i = ANY (ARRAY[c_j, c_j + 1])"),
    ("boolean", "c_i = ANY ('{1,2}'::integer[])"),
    ("boolean", "c_s = ANY (ARRAY['a', 'b'])"),
    ("boolean", "c_s = ANY (ARRAY['a', 'b']) AND c_b"),
    ("boolean", "c_s IN ('a', 'b')"),
    ("boolean", "c_s NOT IN ('a', 'b') OR c_b"),
];

/// Every child in a position of every parent: `{}` in a template stands for the child.
const INT_CHILDREN: &[&str] = &[
    "c_i + 1",
    "c_i - c_j",
    "c_i * 2",
    "c_i / 2",
    "c_i % 3",
    "- c_i",
    "abs(c_i)",
    "c_s::integer",
    "(c_s || '1')::integer",
    "c_n::integer",
    "CASE WHEN c_b THEN 1 ELSE 2 END",
    "(SELECT max(c_i) FROM t t2)",
    "c_arr[1]",
    "coalesce(c_i, 0)",
    "c_i",
    "1",
    "1 + 2",
];

const INT_PARENTS: &[(&str, &str)] = &[
    ("integer", "{} + 1"),
    ("integer", "1 + {}"),
    ("integer", "{} - 1"),
    ("integer", "1 - {}"),
    ("integer", "{} * 2"),
    ("integer", "2 * {}"),
    ("integer", "{} / 2"),
    ("integer", "2 / {}"),
    ("integer", "{} % 2"),
    ("integer", "2 % {}"),
    ("integer", "- {}"),
    ("integer", "abs({})"),
    ("integer", "coalesce({}, 0)"),
    ("integer", "greatest({}, 1)"),
    ("integer", "{} | 1"),
    ("integer", "{} << 1"),
    ("integer[]", "ARRAY[{}]"),
    ("integer", "(ARRAY[1, 2])[{}]"),
    ("text", "({})::text"),
    ("bigint", "({})::bigint"),
    ("numeric", "({})::numeric(10,2)"),
    ("numeric", "{} + c_n"),
    ("numeric", "c_n * {}"),
    ("boolean", "{} = 1"),
    ("boolean", "{} > 1 AND c_b"),
    ("boolean", "c_b OR {} > 1"),
    ("boolean", "{} IS NULL"),
    ("boolean", "{} IN (1, 2)"),
    ("boolean", "{} BETWEEN 1 AND 2"),
    ("boolean", "1 BETWEEN {} AND 2"),
    ("boolean", "{} IS DISTINCT FROM 1"),
    ("boolean", "{} = ANY (c_arr)"),
    ("boolean", "{} IN (SELECT c_i FROM t t2)"),
    ("boolean", "EXISTS (SELECT 1 FROM t t2 WHERE t2.c_i = {})"),
    ("integer", "CASE WHEN c_b THEN {} END"),
    ("integer", "CASE {} WHEN 1 THEN 1 END"),
    ("integer", "CASE WHEN {} > 1 THEN 1 ELSE {} END"),
];

const BOOL_CHILDREN: &[&str] = &[
    "c_b",
    "c_i = 1",
    "c_b AND c_b",
    "c_b OR c_b",
    "NOT c_b",
    "c_i IS NULL",
    "c_i IN (1, 2)",
    "c_s LIKE 'a'",
    "EXISTS (SELECT 1 FROM t t2)",
    "c_i BETWEEN 1 AND 2",
    "c_b IS TRUE",
    "(c_i, c_j) < (1, 2)",
    "c_i = ANY (c_arr)",
    "true",
    "c_i::boolean",
    "(c_i = 1) = c_b",
];

const BOOL_PARENTS: &[(&str, &str)] = &[
    ("boolean", "{} AND c_b"),
    ("boolean", "c_b AND {}"),
    ("boolean", "{} OR c_b"),
    ("boolean", "c_b OR {}"),
    ("boolean", "NOT {}"),
    ("boolean", "{} IS NULL"),
    ("boolean", "{} IS TRUE"),
    ("boolean", "{} IS NOT FALSE"),
    ("boolean", "{} = c_b"),
    ("boolean", "c_b = {}"),
    ("boolean", "{} IS DISTINCT FROM c_b"),
    ("boolean", "{} <> c_b"),
    ("boolean", "{} AND {}"),
    ("boolean", "({} AND c_b) OR c_b"),
    ("boolean", "{} OR c_b AND c_b"),
    ("boolean", "c_b AND ({} OR c_b)"),
    ("boolean", "NOT ({} AND c_b)"),
    ("boolean", "NOT ({} OR c_b)"),
    ("boolean", "(NOT {}) AND c_b"),
    ("boolean", "c_b = ANY (ARRAY[{}])"),
    ("boolean", "coalesce({}, false)"),
    ("integer", "CASE WHEN {} THEN 1 ELSE 2 END"),
    ("boolean", "CASE WHEN c_b THEN {} ELSE false END"),
    ("text", "({})::text"),
    ("integer", "({})::integer"),
    ("boolean[]", "ARRAY[{}]"),
];

/// The hand-written shapes (printed in every place), then every child under every parent
/// (printed as a target-list entry and, when boolean, in `WHERE`).
fn shapes() -> Vec<(String, String, bool)> {
    let mut all: Vec<_> = SHAPES.iter().map(|&(t, e)| (t.to_owned(), e.to_owned(), true)).collect();
    for (children, parents) in [(INT_CHILDREN, INT_PARENTS), (BOOL_CHILDREN, BOOL_PARENTS)] {
        for &(ty, template) in parents {
            for child in children {
                // Comparisons do not nest without parentheses (a syntax error in Postgres).
                let comparison = [" = ", " < ", " IS "].iter().any(|c| child.contains(c));
                let compared =
                    ["{} =", "= {}", "{} <>", "{} IS DISTINCT", "{} >", "{} IN", "{} BETWEEN"].iter().any(|c| template.contains(c));
                if comparison && compared {
                    continue;
                }
                all.push((ty.to_owned(), template.replace("{}", child), false));
            }
        }
    }
    all
}

const SETUP: &str = "CREATE TABLE t (c_i integer, c_j integer, c_s text, c_b boolean, c_n numeric, c_ts timestamptz, c_arr integer[], c_js jsonb, c_v varchar(10), c_d date)";

/// A string with its line breaks visible.
fn show(s: Option<String>) -> String {
    s.map_or_else(|| "NULL".to_owned(), |s| s.replace('\n', "\\n"))
}

fn viewdefs(c: &mut postgres::Client, out: &mut String, place: &str, shape: &str, ddl: &str) {
    if let Err(e) = c.batch_execute(ddl) {
        let _ = writeln!(out, "{place}\t{shape}\tERROR {}", sqlstate(&e));
        return;
    }
    let pretty = text_value(c, "SELECT pg_get_viewdef('v_shape'::regclass, true)");
    let plain = text_value(c, "SELECT pg_get_viewdef('v_shape'::regclass)");
    let _ = writeln!(out, "{place}\t{shape}\t{}\t{}", show(pretty), show(plain));
    c.batch_execute("DROP VIEW v_shape").expect("drop view");
}

#[test]
fn deparse_shapes() {
    let (_db, mut c) = setup();
    c.batch_execute(SETUP).expect("setup");
    let mut out = String::new();
    for (ty, shape, everywhere) in &shapes() {
        let (ty, shape) = (ty.as_str(), shape.as_str());
        viewdefs(&mut c, &mut out, "target", shape, &format!("CREATE VIEW v_shape AS SELECT {shape} AS x FROM t"));
        if *everywhere && shape.contains("c_") {
            viewdefs(&mut c, &mut out, "order", shape, &format!("CREATE VIEW v_shape AS SELECT c_i FROM t ORDER BY {shape}"));
        }
        if ty == "boolean" {
            viewdefs(&mut c, &mut out, "where", shape, &format!("CREATE VIEW v_shape AS SELECT c_i FROM t WHERE {shape}"));
            if *everywhere {
                let ddl = format!("CREATE VIEW v_shape AS SELECT c_i FROM t JOIN (SELECT 1 AS k) u ON {shape}");
                viewdefs(&mut c, &mut out, "on", shape, &ddl);
            }
        }
        if !shape.contains("c_") && !shape.contains("SELECT") && !shape.contains("t.") && !shape.contains(" OVER ") {
            let ddl = format!("CREATE FUNCTION f_shape(p {ty} DEFAULT {shape}) RETURNS integer LANGUAGE sql AS 'SELECT 1'");
            match c.batch_execute(&ddl) {
                Err(e) => {
                    let _ = writeln!(out, "default\t{shape}\tERROR {}", sqlstate(&e));
                }
                Ok(()) => {
                    let args = text_value(&mut c, "SELECT pg_get_function_arguments('f_shape'::regproc)");
                    let one = text_value(&mut c, "SELECT pg_get_function_arg_default('f_shape'::regproc, 1)");
                    let _ = writeln!(out, "default\t{shape}\t{}\t{}", show(args), show(one));
                    c.batch_execute("DROP FUNCTION f_shape").expect("drop function");
                }
            }
        }
    }
    if std::env::var_os("PGMEM_RECORD_EXPECTED").is_some() {
        std::fs::write(concat!(env!("CARGO_MANIFEST_DIR"), "/tests/it/deparse_shapes.expected"), &out).expect("write expected");
        return;
    }
    let expected = include_str!("deparse_shapes.expected");
    let (got, want): (Vec<_>, Vec<_>) = (out.lines().collect(), expected.lines().collect());
    let diffs: Vec<String> = got.iter().zip(&want).filter(|(g, w)| g != w).map(|(g, w)| format!("pgmem:    {g}\npostgres: {w}")).collect();
    assert!(diffs.is_empty() && got.len() == want.len(), "{} of {} lines differ:\n{}", diffs.len(), want.len(), diffs.join("\n"));
}

/// tinkworks/pgmem#382: the target-list expression of a view, as `pg_get_viewdef` prints it in
/// both modes, and what `pg_matviews.definition` (always the plain mode) shows.
#[test]
fn matview_target_list_parentheses() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE t (id int); CREATE MATERIALIZED VIEW mv AS SELECT id + 1 AS id FROM t").expect("setup");
    let plain = " SELECT (id + 1) AS id\n   FROM t;";
    let pretty = " SELECT id + 1 AS id\n   FROM t;";
    assert_eq!(
        texts(&mut c, "SELECT pg_get_viewdef('mv'::regclass), pg_get_viewdef('mv'::regclass, true), (SELECT definition FROM pg_matviews)"),
        [[Some(plain.to_owned()), Some(pretty.to_owned()), Some(plain.to_owned())]]
    );
}

/// tinkworks/pgmem#385: a procedure's plain input parameters keep their `IN`; a function's do not.
#[test]
fn procedure_arguments_spell_out_in() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE PROCEDURE p(a int, INOUT b text, c int DEFAULT 3) LANGUAGE sql AS 'SELECT 1';
         CREATE PROCEDURE q() LANGUAGE sql AS 'SELECT 1';
         CREATE FUNCTION f(a int, INOUT b text, OUT c int, VARIADIC d int[]) RETURNS record LANGUAGE sql AS 'SELECT 1, 2'",
    )
    .expect("setup");
    let one = |c: &mut postgres::Client, sql: &str| text_value(c, sql).expect("not null");
    assert_eq!(one(&mut c, "SELECT pg_get_function_identity_arguments('p'::regproc)"), "IN a integer, INOUT b text, IN c integer");
    assert_eq!(one(&mut c, "SELECT pg_get_function_arguments('p'::regproc)"), "IN a integer, INOUT b text, IN c integer DEFAULT 3");
    assert_eq!(
        one(&mut c, "SELECT pg_get_functiondef('p'::regproc)"),
        "CREATE OR REPLACE PROCEDURE public.p(IN a integer, INOUT b text, IN c integer DEFAULT 3)\n LANGUAGE sql\nAS $procedure$SELECT 1$procedure$\n"
    );
    assert_eq!(one(&mut c, "SELECT pg_get_function_arguments('q'::regproc)"), "");
    assert_eq!(
        one(&mut c, "SELECT pg_get_function_arguments('f'::regproc)"),
        "a integer, INOUT b text, OUT c integer, VARIADIC d integer[]"
    );
}

/// tinkworks/pgmem#384: argument defaults print as the expression coerced to the argument's
/// type, in `pg_get_function_arguments`, `pg_get_functiondef` and `pg_get_function_arg_default`.
#[test]
fn function_argument_defaults() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE FUNCTION f(a text DEFAULT 'x', b int DEFAULT 5, c numeric DEFAULT 1 + 1, d text DEFAULT NULL, e boolean DEFAULT true)
           RETURNS text LANGUAGE sql AS 'SELECT a';
         CREATE FUNCTION g(a int, OUT o int, b int DEFAULT 2) RETURNS int LANGUAGE sql AS 'SELECT 1'",
    )
    .expect("setup");
    let one = |c: &mut postgres::Client, sql: &str| text_value(c, sql);
    assert_eq!(
        one(&mut c, "SELECT pg_get_function_arguments('f'::regproc)").as_deref(),
        Some("a text DEFAULT 'x'::text, b integer DEFAULT 5, c numeric DEFAULT (1 + 1), d text DEFAULT NULL::text, e boolean DEFAULT true")
    );
    assert_eq!(
        one(&mut c, "SELECT pg_get_function_identity_arguments('f'::regproc)").as_deref(),
        Some("a text, b integer, c numeric, d text, e boolean")
    );
    assert!(
        one(&mut c, "SELECT pg_get_functiondef('f'::regproc)")
            .expect("not null")
            .contains("(a text DEFAULT 'x'::text, b integer DEFAULT 5, ")
    );
    let defaults = texts(&mut c, "SELECT pg_get_function_arg_default('f'::regproc, n) FROM generate_series(0, 6) n ORDER BY n");
    let defaults: Vec<Option<&str>> = defaults.iter().map(|r| r[0].as_deref()).collect();
    assert_eq!(defaults, [None, Some("'x'::text"), Some("5"), Some("(1 + 1)"), Some("NULL::text"), Some("true"), None]);
    // Output arguments are numbered but have no default; a function without defaults and an unknown OID give NULL.
    assert_eq!(one(&mut c, "SELECT pg_get_function_arg_default('g'::regproc, 1)"), None);
    assert_eq!(one(&mut c, "SELECT pg_get_function_arg_default('g'::regproc, 2)"), None);
    assert_eq!(one(&mut c, "SELECT pg_get_function_arg_default('g'::regproc, 3)").as_deref(), Some("2"));
    assert_eq!(one(&mut c, "SELECT pg_get_function_arg_default(0, 1)"), None);
    assert_eq!(
        one(&mut c, "SELECT parameter_default FROM information_schema.parameters WHERE specific_name LIKE 'f_%' AND parameter_name = 'a'")
            .as_deref(),
        Some("'x'::text")
    );
}

/// `pg_get_function_arg_default` of PostgreSQL's own functions, output arguments counted.
#[test]
fn builtin_function_argument_defaults() {
    let (_db, mut c) = setup();
    let mut defaults = |sql: &str| -> Vec<Option<String>> { texts(&mut c, sql).into_iter().map(|mut r| r.remove(0)).collect() };
    let some = |s: &str| Some(s.to_owned());
    assert_eq!(
        defaults("SELECT pg_get_function_arg_default('make_interval'::regproc, n) FROM generate_series(0, 8) n ORDER BY n"),
        [None, some("0"), some("0"), some("0"), some("0"), some("0"), some("0"), some("0.0"), None]
    );
    assert_eq!(
        defaults("SELECT pg_get_function_arg_default('jsonb_set'::regproc, n) FROM generate_series(1, 4) n ORDER BY n"),
        [None, None, None, some("true")]
    );
    assert_eq!(
        defaults("SELECT pg_get_function_arg_default('pg_logical_slot_get_changes'::regproc, n) FROM generate_series(1, 7) n ORDER BY n"),
        [None, None, None, some("'{}'::text[]"), None, None, None]
    );
}

/// `information_schema.parameters` lists a function its reader may execute, but shows the defaults
/// only to the owner's roles.
#[test]
fn parameter_default_is_for_the_owner() {
    let (_db, mut c) = setup();
    let query = "SELECT parameter_name, parameter_default FROM information_schema.parameters
                 WHERE specific_name LIKE 'f\\_owned\\_%' ORDER BY ordinal_position";
    // A role is global on a server: the rollback removes them.
    c.batch_execute(
        "BEGIN; CREATE ROLE pd_owner; CREATE ROLE pd_member IN ROLE pd_owner; CREATE ROLE pd_other;
         CREATE FUNCTION f_owned(a int, b int DEFAULT 2) RETURNS int LANGUAGE sql AS 'SELECT 1';
         ALTER FUNCTION f_owned OWNER TO pd_owner",
    )
    .expect("setup");
    let row = |name: &str, default: Option<&str>| vec![Some(name.to_owned()), default.map(str::to_owned)];
    for (role, default) in [("pd_owner", Some("2")), ("pd_member", Some("2")), ("pd_other", None)] {
        c.batch_execute(&format!("SET LOCAL ROLE {role}")).expect("set role");
        assert_eq!(texts(&mut c, query), [row("a", None), row("b", default)], "{role}");
        c.batch_execute("RESET ROLE").expect("reset role");
    }
    c.batch_execute("ROLLBACK").expect("rollback");
}
