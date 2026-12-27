//! `CREATE TYPE ... AS RANGE`: what the SQL corpus (`conformance/types/user_ranges.slt`) cannot
//! show: drivers' type lookup, binary values, and the DETAIL and HINT of errors.

use crate::support::{expect_code, setup, texts};
use postgres::types::{FromSql, IsNull, Kind, ToSql, Type, to_sql_checked};

/// A range value as its `range_send` bytes.
#[derive(Debug, PartialEq)]
struct Raw(Vec<u8>);

impl<'a> FromSql<'a> for Raw {
    fn from_sql(_: &Type, raw: &'a [u8]) -> Result<Raw, Box<dyn std::error::Error + Sync + Send>> {
        Ok(Raw(raw.to_vec()))
    }

    fn accepts(_: &Type) -> bool {
        true
    }
}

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

fn detail(e: &postgres::Error) -> (Option<&str>, Option<&str>) {
    let e = e.as_db_error().expect("a server error");
    (e.detail(), e.hint())
}

#[test]
fn drivers_read_the_type_and_binary_values() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE floatrange AS RANGE (subtype = float8); CREATE TABLE t (r floatrange, m floatmultirange, a floatrange[])")
        .expect("create");
    let insert = c.prepare("INSERT INTO t VALUES ($1, floatmultirange($1), ARRAY[$1])").expect("prepare");
    // The driver finds the subtype through pg_range.
    assert_eq!(insert.params()[0].name(), "floatrange");
    assert_eq!(*insert.params()[0].kind(), Kind::Range(Type::FLOAT8));
    // [1, 2]: both bounds inclusive (flags 0x06), each an 8-byte float8.
    let mut bytes = vec![0x06];
    for bound in [1.0_f64, 2.0] {
        bytes.extend_from_slice(&8_i32.to_be_bytes());
        bytes.extend_from_slice(&bound.to_be_bytes());
    }
    let sent = Raw(bytes.clone());
    c.execute(&insert, &[&sent]).expect("insert");
    let row = c.query_one("SELECT r, m, a FROM t", &[]).expect("select");
    assert_eq!(row.get::<_, Raw>(0), sent);
    // A multirange is its count and length-prefixed ranges.
    let mut multi = 1_i32.to_be_bytes().to_vec();
    multi.extend_from_slice(&i32::try_from(bytes.len()).expect("length").to_be_bytes());
    multi.extend_from_slice(&bytes);
    assert_eq!(row.get::<_, Raw>(1), Raw(multi));
    assert_eq!(texts(&mut c, "SELECT r::text, m::text, a::text FROM t"), [["[1,2]", "{[1,2]}", "{\"[1,2]\"}"].map(|s| Some(s.into()))]);
}

#[test]
fn drop_lists_what_depends_on_the_range() {
    let (_db, mut c) = setup();
    c.batch_execute(
        "CREATE TYPE fr AS RANGE (subtype = float8);
         CREATE TYPE nested AS RANGE (subtype = fr);
         CREATE TABLE t (a fr, b fr_multirange, c fr[], d fr_multirange[], e float8 DEFAULT lower(fr(1, 2)), f nested)",
    )
    .expect("create");
    let e = expect_code(c.batch_execute("DROP TYPE fr"), "2BP01");
    let (lines, hint) = detail(&e);
    let mut lines: Vec<&str> = lines.expect("detail").lines().collect();
    lines.sort_unstable();
    assert_eq!(
        lines,
        [
            "column a of table t depends on type fr",
            "column b of table t depends on type fr_multirange",
            "column c of table t depends on type fr[]",
            "column d of table t depends on type fr_multirange[]",
            "column f of table t depends on type nested",
            "default value for column e of table t depends on function fr(double precision,double precision)",
            "type nested depends on type fr",
        ]
    );
    assert_eq!(hint, Some("Use DROP ... CASCADE to drop the dependent objects too."));
    for (sql, hint) in [
        ("DROP TYPE fr_multirange CASCADE", "You can drop type fr instead."),
        ("DROP FUNCTION fr(float8, float8)", "You can drop type fr instead."),
        ("DROP FUNCTION fr_multirange()", "You can drop type fr_multirange instead."),
        ("DROP CAST (fr AS fr_multirange)", "You can drop function fr_multirange(fr) instead."),
    ] {
        let e = expect_code(c.batch_execute(sql), "2BP01");
        assert_eq!(detail(&e), (None, Some(hint)), "{sql}");
    }
    c.batch_execute("DROP TYPE fr CASCADE").expect("cascade");
    assert_eq!(
        texts(
            &mut c,
            "SELECT attname::text, atthasdef::text FROM pg_attribute WHERE attrelid = 't'::regclass AND attnum > 0 AND NOT attisdropped"
        ),
        [["e", "false"].map(|s| Some(s.into()))]
    );
    // The names are free again.
    c.batch_execute("CREATE TYPE fr AS RANGE (subtype = int4); SELECT fr(1, 2), fr_multirange(fr(1, 2))").expect("again");
}

#[test]
fn names_that_clash_say_how_to_choose_another() {
    let (_db, mut c) = setup();
    c.batch_execute("CREATE TYPE span_multirange AS ENUM ('x')").expect("create");
    let e = expect_code(c.batch_execute("CREATE TYPE span AS RANGE (subtype = float8)"), "42710");
    assert_eq!(
        detail(&e),
        (
            Some("Failed while creating a multirange type for type \"span\"."),
            Some("You can manually specify a multirange type name using the \"multirange_type_name\" attribute.")
        )
    );
    // Nothing of the failed statement stays.
    c.batch_execute("CREATE TYPE span AS RANGE (subtype = float8, multirange_type_name = spans); SELECT spans(span(1, 2))")
        .expect("create");
    let e = expect_code(c.batch_execute("CREATE TYPE j AS RANGE (subtype = json)"), "42704");
    assert_eq!(
        detail(&e).1,
        Some("You must specify an operator class for the range type or define a default operator class for the subtype.")
    );
}

#[test]
fn the_multirange_type_has_its_ranges_owner() {
    let (_db, mut c) = setup();
    c.batch_execute("BEGIN; CREATE ROLE range_owner; CREATE TYPE fr AS RANGE (subtype = float8); ALTER TYPE fr OWNER TO range_owner")
        .expect("create");
    assert_eq!(
        texts(&mut c, "SELECT typname::text, typowner::regrole::text FROM pg_type WHERE typname IN ('fr', 'fr_multirange') ORDER BY 1"),
        [["fr", "range_owner"], ["fr_multirange", "range_owner"]].map(|r| r.map(|s| Some(s.into())))
    );
    let e = expect_code(c.batch_execute("ALTER TYPE fr_multirange OWNER TO range_owner"), "42809");
    assert_eq!(detail(&e).1, Some("You can alter type fr, which will alter the multirange type as well."));
    c.batch_execute("ROLLBACK").expect("rollback");
}
