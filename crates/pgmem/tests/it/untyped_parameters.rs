//! Parameters whose type PostgreSQL can't infer (#460): `"any"` arguments (42P18, or 42P08 when a
//! later use has a type) and functions with several equally good candidates (42725).

use crate::support::{expect_code, setup};
use postgres::error::ErrorPosition;
use postgres::types::Type;

#[track_caller]
fn refused(c: &mut postgres::Client, sql: &str, code: &str, message: &str) {
    let e = expect_code(c.prepare(sql), code);
    assert_eq!(e.as_db_error().expect("db error").message(), message, "{sql}");
}

#[track_caller]
fn position(c: &mut postgres::Client, sql: &str, code: &str) -> Option<u32> {
    match expect_code(c.prepare(sql), code).as_db_error()?.position()? {
        ErrorPosition::Original(p) => Some(*p),
        ErrorPosition::Internal { .. } => None,
    }
}

#[track_caller]
fn param_types(c: &mut postgres::Client, sql: &str) -> Vec<Type> {
    c.prepare(sql).expect(sql).params().to_vec()
}

#[test]
fn any_arguments_give_a_parameter_no_type() {
    let (_db, mut c) = setup();
    for sql in [
        "SELECT jsonb_build_object('a', $1)",
        "SELECT json_build_object($1, 1)",
        "SELECT jsonb_build_array($1)",
        "SELECT json_build_array(1, $1)",
        "SELECT concat($1, 'a')",
        "SELECT concat_ws(',', $1)",
        "SELECT format('%s', $1)",
        "SELECT num_nulls($1)",
        "SELECT num_nonnulls(1, $1)",
        "SELECT pg_typeof($1)",
        "SELECT pg_column_size($1)",
        "SELECT count($1)",
        "SELECT jsonb_object_agg('a', $1)",
        "SELECT json_object_agg($1, 1)",
        "SELECT json_object($1: 1)",
        "PREPARE p AS SELECT concat($1)",
    ] {
        if sql.starts_with("PREPARE") {
            expect_code(c.batch_execute(sql), "42P18");
        } else {
            refused(&mut c, sql, "42P18", "could not determine data type of parameter $1");
        }
    }
    refused(&mut c, "SELECT concat($2), $1::int", "42P18", "could not determine data type of parameter $2");
}

#[test]
fn a_type_given_after_an_any_argument_is_too_late() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_t (id int PRIMARY KEY, s text, j jsonb)").expect("create");
    let message = "could not determine data type of parameter $1";
    for (sql, at) in [
        ("SELECT concat($1), $1::int", 15),
        ("SELECT jsonb_build_object('id', $1) FROM up_t WHERE id = $1", 33),
        ("INSERT INTO up_t (id, j) VALUES ($1, jsonb_build_object('id', $1))", 63),
        ("UPDATE up_t SET id = $1, s = concat($1)", 37),
    ] {
        refused(&mut c, sql, "42P08", message);
        assert_eq!(position(&mut c, sql, "42P08"), Some(at), "{sql}");
    }
    let merge = "MERGE INTO up_t USING (SELECT 1 AS k) q ON up_t.id = q.k WHEN NOT MATCHED THEN INSERT (id, s) VALUES ($1, concat($1))";
    refused(&mut c, merge, "42P08", message);
    // An output is text once the rest of the query has given it no type.
    for (sql, at) in [("INSERT INTO up_t (id, s) VALUES ($1, $1)", 38), ("SELECT $1 FROM up_t WHERE id = $1", 8), ("SELECT $1, $1::int", 8)]
    {
        refused(&mut c, sql, "42P08", "inconsistent types deduced for parameter $1");
        assert_eq!(position(&mut c, sql, "42P08"), Some(at), "{sql}");
    }
    refused(&mut c, "UPDATE up_t SET id = $1, s = $1", "42P08", "inconsistent types deduced for parameter $1");
}

#[test]
fn any_arguments_take_a_type_given_before() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_b (id int PRIMARY KEY, s text, j jsonb)").expect("create");
    assert_eq!(param_types(&mut c, "SELECT $1::int, concat($1)"), [Type::INT4]);
    assert_eq!(param_types(&mut c, "SELECT concat($1::text)"), [Type::TEXT]);
    assert_eq!(param_types(&mut c, "SELECT concat(coalesce($1, 'a'))"), [Type::TEXT]);
    // WHERE and RETURNING come before SET, and conditions of a join before the select list.
    assert_eq!(param_types(&mut c, "UPDATE up_b SET j = jsonb_build_object('id', $1) WHERE id = $1"), [Type::INT4]);
    assert_eq!(param_types(&mut c, "SELECT concat($1) FROM up_b a JOIN up_b b ON a.id = $1"), [Type::INT4]);
    // Sort keys are text, and so are the values of the SQL/JSON constructors.
    assert_eq!(param_types(&mut c, "SELECT count(DISTINCT $1)"), [Type::TEXT]);
    assert_eq!(param_types(&mut c, "SELECT json_object_agg('a', $1 ORDER BY $1)"), [Type::TEXT]);
    assert_eq!(param_types(&mut c, "SELECT json_object('a': $1), json_array($2)"), [Type::TEXT, Type::TEXT]);
    assert_eq!(param_types(&mut c, "SELECT $1 FROM up_b WHERE s = $1"), [Type::TEXT]);
    let sql = "INSERT INTO up_b (id, s) SELECT $1, 'x' WHERE NOT EXISTS (SELECT 1 FROM up_b WHERE id = $1)";
    assert_eq!(c.execute(sql, &[&7]).expect(sql), 1);
    // A declared type is a type.
    let declared = c.prepare_typed("SELECT concat($1, 'a')", &[Type::INT4]).expect("prepare");
    assert_eq!(c.query_one(&declared, &[&5]).expect("concat").get::<_, String>(0), "5a");
}

#[test]
fn untyped_constants_stay_any_arguments() {
    let (_db, mut c) = setup();
    let sql = "SELECT concat(NULL, 'a') || format('%s', 'b') || num_nulls(NULL, 'a') || jsonb_build_object('a', NULL, 'b', 'c')::text";
    assert_eq!(c.query_one(sql, &[]).expect(sql).get::<_, String>(0), r#"ab1{"a": null, "b": "c"}"#);
    assert_eq!(c.query_one("SELECT count('a') + count(NULL)", &[]).expect("count").get::<_, i64>(0), 1);
}

#[test]
fn extract_from_an_unknown_argument_is_ambiguous() {
    let (_db, mut c) = setup();
    for from in ["$1", "'2020-01-01'", "NULL", "($1)"] {
        let sql = format!("SELECT extract(epoch FROM {from})");
        refused(&mut c, &sql, "42725", "function pg_catalog.extract(unknown, unknown) is not unique");
        assert_eq!(position(&mut c, &sql, "42725"), Some(8), "{sql}");
    }
    refused(&mut c, "SELECT date_part('epoch', $1)", "42725", "function date_part(unknown, unknown) is not unique");
    refused(&mut c, "SELECT date_trunc('day', $1)", "42725", "function date_trunc(unknown, unknown) is not unique");
    refused(&mut c, "SELECT age($1)", "42725", "function age(unknown) is not unique");
    refused(&mut c, "SELECT extract(epoch FROM 1)", "42883", "function pg_catalog.extract(unknown, integer) does not exist");
    assert_eq!(param_types(&mut c, "SELECT extract(epoch FROM $1::date), age($2, $3)")[..2], [Type::DATE, Type::TIMESTAMPTZ]);
    assert_eq!(param_types(&mut c, "SELECT date_trunc('day', $1, 'UTC')"), [Type::TIMESTAMPTZ]);
}

#[test]
fn merge_binds_returning_before_its_actions() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_m (id int PRIMARY KEY, s text, j jsonb)").expect("create");
    let merge = "MERGE INTO up_m USING (SELECT 1 AS k) q ON up_m.id = q.k";
    let sql = format!("{merge} WHEN NOT MATCHED THEN INSERT (id, j) VALUES (q.k, jsonb_build_object('by', $1)) RETURNING $1::text");
    assert_eq!(param_types(&mut c, &sql), [Type::TEXT]);
    assert_eq!(c.query_one(&sql, &[&"me"]).expect(&sql).get::<_, String>(0), "me");
    let sql = format!("{merge} WHEN MATCHED THEN UPDATE SET id = $1 RETURNING concat($1)");
    refused(&mut c, &sql, "42P08", "could not determine data type of parameter $1");
}

#[test]
fn a_set_operation_gives_its_operands_parameters_a_type() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_u (id int PRIMARY KEY, s text); INSERT INTO up_u VALUES (7, 'x')").expect("create");
    for sql in [
        "SELECT $1 FROM up_u WHERE id = $1 UNION ALL SELECT s FROM up_u",
        "SELECT s FROM up_u UNION ALL SELECT $1 FROM up_u WHERE id = $1",
        "SELECT $1 FROM up_u WHERE id = $1 UNION ALL SELECT NULL",
        "(SELECT $1 FROM up_u WHERE id = $1 ORDER BY s LIMIT 1) UNION ALL SELECT s FROM up_u",
        "SELECT DISTINCT $1 FROM up_u WHERE id = $1 EXCEPT SELECT s FROM up_u",
    ] {
        refused(&mut c, sql, "42P08", "inconsistent types deduced for parameter $1");
    }
    for (sql, ty) in [
        ("SELECT $1 FROM up_u WHERE id = $1 UNION ALL SELECT id FROM up_u", Type::INT4),
        ("SELECT $1 UNION ALL SELECT id FROM up_u", Type::INT4),
    ] {
        assert_eq!(param_types(&mut c, sql), [ty], "{sql}");
        let rows = c.query(sql, &[&7]).expect(sql);
        assert_eq!(rows.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>(), [7, 7], "{sql}");
    }
    assert_eq!(param_types(&mut c, "SELECT $1 UNION SELECT $2"), [Type::TEXT, Type::TEXT]);
}

#[test]
fn a_set_operation_gives_a_parenthesized_operands_parameters_a_type() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_p (id int PRIMARY KEY, s text); INSERT INTO up_p VALUES (7, 'x')").expect("create");
    for sql in [
        "(SELECT $1 FROM up_p) UNION ALL SELECT id FROM up_p",
        "(SELECT $1 FROM up_p ORDER BY s) UNION ALL SELECT id FROM up_p",
        "SELECT id FROM up_p UNION ALL (SELECT $1 FROM up_p ORDER BY s LIMIT 1)",
        "((SELECT $1 FROM up_p ORDER BY s) LIMIT 1) UNION ALL SELECT id FROM up_p",
        "(SELECT DISTINCT ON (s) $1 FROM up_p ORDER BY s, id) UNION ALL SELECT id FROM up_p",
        "(SELECT $1 FROM up_p GROUP BY s ORDER BY count(*)) UNION ALL SELECT id FROM up_p",
        "(WITH w AS (SELECT 1 AS a) SELECT $1 FROM w ORDER BY a) UNION ALL SELECT id FROM up_p",
        "(SELECT $1 FROM up_p WHERE id = $1 ORDER BY s) UNION ALL SELECT id FROM up_p",
    ] {
        assert_eq!(param_types(&mut c, sql), [Type::INT4], "{sql}");
        let rows = c.query(sql, &[&7]).expect(sql);
        assert_eq!(rows.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>(), [7, 7], "{sql}");
    }
    c.batch_execute("PREPARE a AS (SELECT $1 FROM up_p ORDER BY s) UNION ALL SELECT id FROM up_p").expect("PREPARE");
    let sql = "(SELECT '5' FROM up_p ORDER BY s) UNION ALL SELECT id FROM up_p";
    assert_eq!(c.query(sql, &[]).expect(sql).iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>(), [5, 7]);
    let sql = "(SELECT $1 FROM up_p WHERE id = $1 ORDER BY s) UNION ALL SELECT s FROM up_p";
    refused(&mut c, sql, "42P08", "inconsistent types deduced for parameter $1");
}

#[test]
fn a_key_of_a_set_operations_operand_is_text() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TABLE up_k (id int PRIMARY KEY, s text)").expect("create");
    for operand in [
        "SELECT DISTINCT $1 FROM up_k",
        "SELECT $1 FROM up_k GROUP BY 1",
        "(SELECT DISTINCT $1 FROM up_k)",
        "(SELECT $1 FROM up_k GROUP BY 1)",
        "(SELECT $1 FROM up_k ORDER BY 1)",
        "(SELECT $1 AS a FROM up_k ORDER BY a)",
        "(SELECT DISTINCT ON (1) $1 FROM up_k)",
    ] {
        let sql = format!("{operand} UNION ALL SELECT id FROM up_k");
        refused(&mut c, &sql, "42804", "UNION types text and integer cannot be matched");
        assert_eq!(param_types(&mut c, &format!("{operand} UNION ALL SELECT s FROM up_k")), [Type::TEXT], "{operand}");
    }
}

#[test]
fn a_recursive_terms_parameter_takes_the_type_of_the_column() {
    let (_db, mut c) = setup();
    for (step, rows) in [
        ("SELECT $1 FROM r WHERE n < 2", vec![1, 7]),
        ("(SELECT $1 FROM r WHERE n < 2)", vec![1, 7]),
        ("SELECT $1 FROM r WHERE n < $1 AND n < 2", vec![1, 7]),
    ] {
        for op in ["UNION", "UNION ALL"] {
            let sql = format!("WITH RECURSIVE r AS (SELECT 1 AS n {op} {step}) SELECT * FROM r");
            assert_eq!(param_types(&mut c, &sql), [Type::INT4], "{sql}");
            let got = c.query(&sql, &[&7]).expect(&sql);
            assert_eq!(got.iter().map(|r| r.get::<_, i32>(0)).collect::<Vec<_>>(), rows, "{sql}");
        }
    }
    c.batch_execute("PREPARE b AS WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT $1 FROM r WHERE n < 1) SELECT * FROM r")
        .expect("PREPARE");
    let sql = "WITH RECURSIVE r AS (SELECT 1 AS n UNION ALL SELECT DISTINCT $1 FROM r WHERE n < 1) SELECT * FROM r";
    refused(&mut c, sql, "42804", "UNION types integer and text cannot be matched");
}
