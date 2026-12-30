//! Values bound to parameters whose type is a domain: checked when they are bound.

use crate::support::{RawConn, TestDb, setup, texts};
use postgres::Client;

fn domains() -> (TestDb, Client, RawConn) {
    let (db, mut c) = setup();
    c.batch_execute(
        "CREATE DOMAIN pos AS int CHECK (value > 0);
         CREATE DOMAIN small AS pos CHECK (value < 10);
         CREATE DOMAIN nn AS int NOT NULL;
         CREATE DOMAIN dv AS varchar(3);
         CREATE DOMAIN dn AS numeric(5,2);
         CREATE TABLE t (d pos, s small, n nn DEFAULT 0, v dv, x dn)",
    )
    .expect("setup");
    let raw = RawConn::connect(&db, &mut c);
    (db, c, raw)
}

const MINUS_ONE: &[u8] = &(-1i32).to_be_bytes();
const FIVE: &[u8] = &5i32.to_be_bytes();
const TWENTY: &[u8] = &20i32.to_be_bytes();
/// 1.239: two base-10000 digits, weight 0, positive, scale 3.
const NUMERIC: &[u8] = &[0, 2, 0, 0, 0, 0, 0, 3, 0, 1, 0x09, 0x56];
/// 12345.6: three digits, weight 1.
const NUMERIC_LONG: &[u8] = &[0, 3, 0, 1, 0, 0, 0, 1, 0, 1, 0x09, 0x29, 0x17, 0x70];

#[test]
fn bound_values_of_domains_are_checked() {
    let (_db, mut c, mut raw) = domains();
    // The statement, the value in text and in binary format, and the error.
    type Case<'a> = (&'a str, Option<&'a [u8]>, Option<&'a [u8]>, &'a str);
    let cases: &[Case] = &[
        ("INSERT INTO t (d) VALUES ($1)", Some(b"-1"), Some(MINUS_ONE), "23514"),
        ("INSERT INTO t (d) SELECT $1", Some(b"-1"), Some(MINUS_ONE), "23514"),
        // Whether or not a row uses it.
        ("INSERT INTO t (d) SELECT $1 WHERE false", Some(b"-1"), Some(MINUS_ONE), "23514"),
        ("UPDATE t SET d = $1", Some(b"-1"), Some(MINUS_ONE), "23514"),
        ("SELECT $1::pos", Some(b"-1"), Some(MINUS_ONE), "23514"),
        // A domain over a domain has the constraints of both.
        ("INSERT INTO t (s) VALUES ($1)", Some(b"-1"), Some(MINUS_ONE), "23514"),
        ("INSERT INTO t (s) VALUES ($1)", Some(b"20"), Some(TWENTY), "23514"),
        ("INSERT INTO t (n) VALUES ($1)", None, None, "23502"),
        ("INSERT INTO t (v) VALUES ($1)", Some(b"abcd"), Some(b"abcd"), "22001"),
        ("INSERT INTO t (x) VALUES ($1)", Some(b"12345.6"), Some(NUMERIC_LONG), "22003"),
    ];
    for (sql, text, binary, code) in cases {
        for (format, value) in [(0, text), (1, binary)] {
            let r = raw.bound(sql, format, &[*value]);
            assert_eq!((r.errors, r.tags), (vec![(*code).to_owned()], vec![]), "{sql} in format {format}");
        }
    }
    assert_eq!(texts(&mut c, "SELECT count(*)::text FROM t"), [[Some("0".to_owned())]]);
}

#[test]
fn bound_values_of_domains_are_stored() {
    let (_db, mut c, mut raw) = domains();
    let sql = "INSERT INTO t (d, s, n, v, x) VALUES ($1, $2, $3, $4, $5)";
    let text: [Option<&[u8]>; 5] = [Some(b"5"), Some(b"5"), Some(b"5"), Some(b"abc"), Some(b"1.239")];
    let binary = [Some(FIVE), Some(FIVE), Some(FIVE), Some(b"abc".as_slice()), Some(NUMERIC)];
    for (format, values) in [(0, text), (1, binary)] {
        let r = raw.bound(sql, format, &values);
        assert_eq!((r.errors, r.tags), (vec![], vec!["INSERT 0 1".to_owned()]), "format {format}");
    }
    // A check passes for NULL.
    let r = raw.bound("INSERT INTO t (d, v) VALUES ($1, $2)", 0, &[None, None]);
    assert_eq!(r.errors, Vec::<String>::new());
    let row = |v: [Option<&str>; 5]| v.map(|v| v.map(str::to_owned)).to_vec();
    let stored = [Some("5"), Some("5"), Some("5"), Some("abc"), Some("1.24")];
    assert_eq!(
        texts(&mut c, "SELECT d::text, s::text, n::text, v::text, x::text FROM t ORDER BY d"),
        [row(stored), row(stored), row([None, None, Some("0"), None, None])]
    );
}

#[test]
fn bound_values_are_checked_in_the_transaction_of_the_statement() {
    let (_db, _c, mut raw) = domains();
    // The domain and the table its check reads exist in this transaction only.
    raw.query("BEGIN; CREATE TABLE allowed (v int); INSERT INTO allowed VALUES (1)");
    raw.query(
        "CREATE FUNCTION ok(int) RETURNS bool LANGUAGE sql AS 'SELECT EXISTS (SELECT 1 FROM allowed WHERE v = $1)';
         CREATE DOMAIN listed AS int CHECK (ok(value))",
    );
    let r = raw.bound("SELECT $1::listed", 0, &[Some(b"1")]);
    assert_eq!((r.errors, r.values, r.status), (vec![], vec![Some("1".to_owned())], b'T'));
    let r = raw.bound("SELECT $1::listed", 0, &[Some(b"2")]);
    assert_eq!((r.errors, r.status), (vec!["23514".to_owned()], b'E'));
}
