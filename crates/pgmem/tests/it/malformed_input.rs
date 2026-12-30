//! Input the fuzz targets (`pgmem-conformance --fuzz`) found to end a connection or the whole
//! process: each must be the error PostgreSQL gives, and the connection goes on.

use crate::support::{expect_code, setup, text_value};
use postgres::types::{IsNull, ToSql, Type, to_sql_checked};

/// A parameter's bytes in binary format.
#[derive(Debug)]
struct Raw(Vec<u8>);

impl ToSql for Raw {
    fn to_sql(&self, _: &Type, out: &mut postgres::types::private::BytesMut) -> Result<IsNull, Box<dyn std::error::Error + Sync + Send>> {
        out.extend_from_slice(&self.0);
        Ok(IsNull::No)
    }

    fn accepts(_: &Type) -> bool {
        true
    }

    to_sql_checked!();
}

/// An `int4[]` that claims these dimensions, and no elements.
fn array_header(dims: &[i32]) -> Raw {
    let count = i32::try_from(dims.len()).expect("small");
    let mut fields = vec![count, 0, 23];
    fields.extend(dims.iter().flat_map(|d| [*d, 1]));
    Raw(fields.into_iter().flat_map(i32::to_be_bytes).collect())
}

#[test]
fn regression_an_empty_jsonpath_is_an_error_not_a_lost_connection() {
    let (_db, mut c) = setup();
    for text in ["", "  "] {
        let e = expect_code(c.simple_query(&format!("select '{text}'::jsonpath")), "22P02");
        let message = format!("invalid input syntax for type jsonpath: \"{text}\"");
        assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some(message.as_str()));
    }
    for path in ["strict", "$.", "$.a ? (1 =="] {
        let e = expect_code(c.simple_query(&format!("select '{path}'::jsonpath")), "42601");
        assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some("syntax error at end of jsonpath input"), "{path}");
    }
    // Binary format: the version, then no text.
    expect_code(c.query("select $1::jsonpath is null", &[&Raw(vec![1])]), "22P02");
    assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
}

#[test]
fn regression_an_array_that_claims_more_elements_than_it_holds_takes_no_memory() {
    let (_db, mut c) = setup();
    let sql = "select $1::int4[]::text";
    // The first aborted the process: it asked for 24 bytes for each of the elements claimed.
    for dims in [&[i32::MAX][..], &[134_217_728], &[65_536, 65_536], &[i32::MAX; 6]] {
        let e = expect_code(c.query(sql, &[&array_header(dims)]), "54000");
        let message = "array size exceeds the maximum allowed (134217727)";
        assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some(message), "{dims:?}");
    }
    c.query(sql, &[&array_header(&[1_000_000])]).expect_err("no elements follow");
    // No elements at all, whatever the other dimension says.
    let row = c.query_one(sql, &[&array_header(&[1_000_000, 0])]).expect("an empty array");
    assert_eq!(row.get::<_, String>(0), "{}");
    let e = expect_code(c.query(sql, &[&array_header(&[i32::MAX, 0])]), "54000");
    assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some("array lower bound is too large: 1"));
}

/// Holding a `string_agg`'s inputs until all were evaluated took a multiple of its result's memory. What
/// shows it without a large text: the error of an early row's transition comes before the error of a later
/// row's arguments. No file in `fuzz/`: mutations of a text that large pass the memory limit rightly.
#[test]
fn regression_an_aggregate_adds_each_row_before_it_evaluates_the_next() {
    let (_db, mut c) = setup();
    for order in ["", " order by i"] {
        let sql = |key: &str| format!("select json_object_agg({key}, 1 / (2 - i){order}) from generate_series(1, 2) as i");
        expect_code(c.simple_query(&sql("nullif(i, 1)")), "22004");
        expect_code(c.simple_query(&sql("i")), "22012");
    }
    let sql = "select string_agg(i::text, ',' order by i desc) || ' ' || string_agg(i::text, ',' order by i)
               || ' ' || string_agg(i::text, ',' order by i desc) filter (where i <> 2) from generate_series(1, 3) as i";
    assert_eq!(text_value(&mut c, sql).as_deref(), Some("3,2,1 1,2,3 3,1"));
}

#[test]
fn an_unknown_version_of_binary_jsonb_or_jsonpath_is_an_internal_error() {
    let (_db, mut c) = setup();
    for (sql, message) in [
        ("select $1::jsonb is null", "unsupported jsonb version number 2"),
        ("select $1::jsonpath is null", "unsupported jsonpath version number: 2"),
    ] {
        let e = expect_code(c.query(sql, &[&Raw(b"\x02{}".to_vec())]), "XX000");
        assert_eq!(e.as_db_error().map(postgres::error::DbError::message), Some(message));
    }
    assert_eq!(text_value(&mut c, "select 1").as_deref(), Some("1"));
}
