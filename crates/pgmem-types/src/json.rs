//! `jsonb`: a parsed JSON document normalized the way Postgres stores it — object keys are
//! de-duplicated (last value wins) and sorted shorter-first then bytewise, and the text output
//! uses Postgres' spacing (`{"a": 1, "b": [1, 2]}`).

use crate::jsontext::{self, Node};
use crate::jsonval::{J, MAX_DEPTH, Number, depth_error};
use crate::{SqlError, SqlResult, code};
use std::cmp::Ordering;
use std::fmt;

#[derive(Clone, Debug, PartialEq)]
pub struct Jsonb(J);

impl Jsonb {
    pub fn parse(text: &str) -> SqlResult<Jsonb> {
        Jsonb::from_value(parse_without_nul(text)?)
    }

    /// Checks `json` input. Unlike [`Jsonb::parse`] it takes a number that numeric can't hold:
    /// `json` keeps the text.
    pub fn check_json(text: &str) -> SqlResult<()> {
        parse_without_nul(text).map(drop)
    }

    /// Wraps a value, normalizing numbers; SQLSTATE 54001 if it nests deeper than
    /// [`MAX_DEPTH`]. Every jsonb value is made here or by [`Jsonb::parse`], which is what keeps
    /// the recursive functions below within the stack.
    pub fn from_value(mut v: J) -> SqlResult<Jsonb> {
        normalize(&mut v, 0)?;
        Ok(Jsonb(v))
    }

    pub fn null() -> Jsonb {
        Jsonb(J::Null)
    }

    pub fn string(s: impl Into<String>) -> Jsonb {
        Jsonb(J::String(s.into()))
    }

    pub fn number_i64(n: i64) -> Jsonb {
        Jsonb(J::Number(Number::from(n)))
    }

    pub fn number_f64(f: f64) -> Jsonb {
        Number::from_f64(f).map_or(Jsonb(J::Null), |n| Jsonb(J::Number(n)))
    }

    pub fn as_value(&self) -> &J {
        &self.0
    }

    /// `jsonb_typeof`.
    pub fn type_name(&self) -> &'static str {
        match self.0 {
            J::Null => "null",
            J::Bool(_) => "boolean",
            J::Number(_) => "number",
            J::String(_) => "string",
            J::Array(_) => "array",
            J::Object(_) => "object",
        }
    }

    /// `jsonb @> jsonb` containment, following Postgres' rules: objects contain sub-objects
    /// key by key, arrays contain arrays element-wise (order and duplicates ignored), and a
    /// top-level array contains a bare scalar it has as an element.
    pub fn contains(&self, other: &Jsonb) -> bool {
        contains(&self.0, &other.0, true)
    }
}

fn parse_without_nul(text: &str) -> SqlResult<J> {
    let v = parse_json(text)?;
    if has_nul(&v) {
        return Err(SqlError::new(code::UNTRANSLATABLE_CHARACTER, "unsupported Unicode escape sequence")
            .with_detail("\\u0000 cannot be converted to text."));
    }
    Ok(v)
}

/// Parses JSON text (`json_in`'s validation).
pub fn parse_json(text: &str) -> SqlResult<J> {
    jsontext::parse(text).map(|n| to_value(&n))
}

fn to_value(n: &Node<'_>) -> J {
    match n {
        Node::Object { members, .. } => J::Object(members.iter().map(|(k, v)| (k.clone(), to_value(v))).collect()),
        Node::Array { items, .. } => J::Array(items.iter().map(to_value).collect()),
        Node::String { value, .. } => J::String(value.clone()),
        // `jsontext::parse` has already checked the number grammar.
        Node::Number { text } => text.parse().map_or(J::Null, J::Number),
        Node::Bool { value, .. } => J::Bool(*value),
        Node::Null { .. } => J::Null,
    }
}

fn has_nul(v: &J) -> bool {
    match v {
        J::String(s) => s.contains('\0'),
        J::Array(items) => items.iter().any(has_nul),
        J::Object(m) => m.iter().any(|(k, v)| k.contains('\0') || has_nul(v)),
        _ => false,
    }
}

/// jsonb stores numbers as numeric: `1e3` is 1000, `-0` is 0, `2.50` keeps its scale, and a number
/// that numeric can't hold (`1e-20000`) is an error.
fn normalize_number(n: &Number) -> SqlResult<Number> {
    let num = crate::Numeric::parse(&n.to_string())?;
    Ok(num.to_string().parse().unwrap_or_else(|_| n.clone()))
}

/// `jsonb_pretty`: four-space indentation, one member per line (an empty container still
/// breaks the line, as Postgres prints it).
pub fn write_pretty(out: &mut String, v: &J, level: usize) {
    let indent = |out: &mut String, n: usize| (0..n).for_each(|_| out.push_str("    "));
    match v {
        J::Array(items) => {
            out.push_str("[\n");
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                indent(out, level + 1);
                write_pretty(out, item, level + 1);
            }
            if !items.is_empty() {
                out.push('\n');
            }
            indent(out, level);
            out.push(']');
        }
        J::Object(map) => {
            out.push_str("{\n");
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(",\n");
                }
                indent(out, level + 1);
                write_json_string(out, k);
                out.push_str(": ");
                write_pretty(out, v, level + 1);
            }
            if !map.is_empty() {
                out.push('\n');
            }
            indent(out, level);
            out.push('}');
        }
        other => write_json(out, other),
    }
}

fn contains(l: &J, r: &J, top: bool) -> bool {
    match (l, r) {
        (J::Object(lm), J::Object(rm)) => rm.iter().all(|(k, rv)| lm.get(k).is_some_and(|lv| contains(lv, rv, false))),
        (J::Array(la), J::Array(ra)) => ra.iter().all(|rv| {
            la.iter().any(|lv| match (lv, rv) {
                (J::Array(_) | J::Object(_), J::Array(_) | J::Object(_)) => contains(lv, rv, false),
                _ => json_eq(lv, rv),
            })
        }),
        (J::Array(la), scalar) if top && !matches!(scalar, J::Object(_) | J::Array(_)) => la.iter().any(|lv| json_eq(lv, scalar)),
        _ => json_eq(l, r),
    }
}

fn json_eq(a: &J, b: &J) -> bool {
    cmp_json(a, b) == Ordering::Equal
}

/// Normalizes numbers in place; object keys are already unique and ordered (see [`Map`]).
/// Stops at [`MAX_DEPTH`], so it can be handed a value of any depth that is not itself deep
/// enough to overflow dropping it.
///
/// [`Map`]: crate::jsonval::Map
fn normalize(v: &mut J, depth: usize) -> SqlResult<()> {
    match v {
        J::Object(_) | J::Array(_) if depth == MAX_DEPTH => return Err(depth_error()),
        J::Object(map) => {
            for v in map.values_mut() {
                normalize(v, depth + 1)?;
            }
        }
        J::Array(items) => {
            for v in items {
                normalize(v, depth + 1)?;
            }
        }
        J::Number(n) => *n = normalize_number(n)?,
        _ => {}
    }
    Ok(())
}

/// Numbers compare as numeric, exactly: `1` equals `1.0`, and 2^53 is less than 2^53 + 1.
fn cmp_number(a: &Number, b: &Number) -> Ordering {
    if let (Some(x), Some(y)) = (a.as_i64(), b.as_i64()) {
        return x.cmp(&y);
    }
    // `normalize_number` has parsed every number of a jsonb value; NaN would still be a total order.
    let numeric = |n: &Number| crate::Numeric::parse(&n.to_string()).unwrap_or(crate::Numeric::NaN);
    numeric(a).cmp_num(&numeric(b))
}

/// `compareJsonbContainers`, the btree order of whole jsonb values. PostgreSQL stores a top-level
/// scalar as an array of one element and compares the lengths of two arrays last, so an empty
/// top-level array sorts before every scalar, null included. A nested one doesn't.
fn cmp_root(a: &J, b: &J) -> Ordering {
    let empty = |v: &J| matches!(v, J::Array(items) if items.is_empty());
    let scalar = |v: &J| !matches!(v, J::Array(_) | J::Object(_));
    if empty(a) && scalar(b) {
        Ordering::Less
    } else if scalar(a) && empty(b) {
        Ordering::Greater
    } else {
        cmp_json(a, b)
    }
}

/// The order of values inside a container: Object > Array > Boolean > Number > String > Null.
/// Containers compare by size first, objects then key, value, key, value in stored order.
fn cmp_json(a: &J, b: &J) -> Ordering {
    fn rank(v: &J) -> u8 {
        match v {
            J::Null => 0,
            J::String(_) => 1,
            J::Number(_) => 2,
            J::Bool(_) => 3,
            J::Array(_) => 4,
            J::Object(_) => 5,
        }
    }
    match (a, b) {
        (J::Null, J::Null) => Ordering::Equal,
        (J::String(x), J::String(y)) => x.as_bytes().cmp(y.as_bytes()),
        (J::Number(x), J::Number(y)) => cmp_number(x, y),
        (J::Bool(x), J::Bool(y)) => x.cmp(y),
        (J::Array(x), J::Array(y)) => x.len().cmp(&y.len()).then_with(|| {
            for (l, r) in x.iter().zip(y) {
                let o = cmp_json(l, r);
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        }),
        (J::Object(x), J::Object(y)) => x.len().cmp(&y.len()).then_with(|| {
            for ((lk, lv), (rk, rv)) in x.iter().zip(y) {
                // As strings: `aa` is before `b`, though it is stored after it.
                let o = lk.as_bytes().cmp(rk.as_bytes()).then_with(|| cmp_json(lv, rv));
                if o != Ordering::Equal {
                    return o;
                }
            }
            Ordering::Equal
        }),
        _ => rank(a).cmp(&rank(b)),
    }
}

impl PartialOrd for Jsonb {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.total_cmp(other))
    }
}

impl Jsonb {
    pub fn total_cmp(&self, other: &Self) -> Ordering {
        cmp_root(&self.0, &other.0)
    }

    /// Text that is the same for equal values only: `1.0` is written as `1`.
    pub(crate) fn group_text(&self) -> String {
        fn strip(v: &mut J) {
            match v {
                J::Number(n) => {
                    let text = n.to_string();
                    if let Some(short) = crate::Numeric::parse(&text).ok().and_then(|x| x.normalized().to_string().parse().ok()) {
                        *n = short;
                    }
                }
                J::Array(items) => items.iter_mut().for_each(strip),
                J::Object(map) => map.values_mut().for_each(strip),
                _ => {}
            }
        }
        let text = self.to_string();
        // Only a fraction can have zeros to strip.
        if !text.contains('.') {
            return text;
        }
        let mut v = self.clone();
        strip(&mut v.0);
        v.to_string()
    }
}

impl fmt::Display for Jsonb {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        write_json(&mut out, &self.0);
        f.write_str(&out)
    }
}

/// Writes a JSON value in Postgres' jsonb output style.
pub fn write_json(out: &mut String, v: &J) {
    match v {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Number(n) => out.push_str(&n.to_string()),
        J::String(s) => write_json_string(out, s),
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json(out, item);
            }
            out.push(']');
        }
        J::Object(map) => {
            out.push('{');
            for (i, (k, v)) in map.iter().enumerate() {
                if i > 0 {
                    out.push_str(", ");
                }
                write_json_string(out, k);
                out.push_str(": ");
                write_json(out, v);
            }
            out.push('}');
        }
    }
}

/// JSON string escaping as Postgres' `escape_json` does it.
pub fn write_json_string(out: &mut String, s: &str) {
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalizes_like_postgres() {
        let j = Jsonb::parse(r#"{"bb":1,"a":{"z":true,"y":null},"a":2}"#).expect("parse");
        assert_eq!(j.to_string(), r#"{"a": 2, "bb": 1}"#);
        let j = Jsonb::parse(r#"[1, "x", {"k":[]}]"#).expect("parse");
        assert_eq!(j.to_string(), r#"[1, "x", {"k": []}]"#);
    }

    #[test]
    fn numbers_are_numeric() {
        assert_eq!(Jsonb::parse("[1, 2.50, 1e2, -0, 1.000]").expect("parse").to_string(), "[1, 2.50, 100, 0, 1.000]");
        assert_eq!(Jsonb::parse(r#""\u0000""#).expect_err("nul").code, "22P05");
    }

    #[test]
    fn pretty_matches_postgres() {
        let j = Jsonb::parse(r#"{"a": 1, "b": [1, 2], "c": {}}"#).expect("parse");
        let mut out = String::new();
        write_pretty(&mut out, j.as_value(), 0);
        assert_eq!(out, "{\n    \"a\": 1,\n    \"b\": [\n        1,\n        2\n    ],\n    \"c\": {\n    }\n}");
    }

    #[test]
    fn sorts_like_compare_jsonb_containers() {
        let sorted = [
            "[]",
            "null",
            r#""""#,
            r#""a""#,
            r#""aa""#,
            r#""b""#,
            "-1",
            "1",
            "1.5",
            "9007199254740992",
            "9007199254740993",
            "false",
            "true",
            "[null]",
            r#"["a"]"#,
            "[1]",
            "[true]",
            "[[]]",
            "[{}]",
            "[1, 2]",
            "{}",
            r#"{"a": null}"#,
            r#"{"a": []}"#,
            r#"{"aa": 0}"#,
            r#"{"b": 0}"#,
            r#"{"a": 1, "b": 2}"#,
            r#"{"b": 1, "aa": 2}"#,
        ];
        let sorted = sorted.map(|s| Jsonb::parse(s).expect("parse"));
        for (i, a) in sorted.iter().enumerate() {
            for (k, b) in sorted.iter().enumerate() {
                assert_eq!(a.total_cmp(b), i.cmp(&k), "{a} and {b}");
            }
        }
    }

    /// `1e-16200` was kept as text and compared as text: 2 < 10 < 1e-16200 < 2.
    #[test]
    fn numbers_of_a_large_scale_are_in_order() {
        let sorted = ["0", "1e-16383", "1e-16200", "2", "10"].map(|s| Jsonb::parse(s).expect("parse"));
        for (i, a) in sorted.iter().enumerate() {
            for (k, b) in sorted.iter().enumerate() {
                assert_eq!(a.total_cmp(b), i.cmp(&k), "{i} and {k}");
            }
        }
    }

    #[test]
    fn a_number_numeric_cannot_hold_is_an_error() {
        for s in ["1e-16384", "0e-20000", r#"[1, {"a": 1e-20000}]"#, "1e-9223372036854775808", "1e99999999999999999999"] {
            let err = Jsonb::parse(s).expect_err(s);
            assert_eq!((err.code, &*err.message), ("22003", "value overflows numeric format"), "{s}");
        }
    }

    #[test]
    fn equal_values_share_a_group_key() {
        let key = |s: &str| Jsonb::parse(s).expect("parse").group_text();
        assert_eq!(key(r#"{"a": [1.50, 2]}"#), key(r#"{"a": [1.5, 2.0]}"#));
        assert_ne!(key("1.5"), key("15"));
        assert_ne!(key(r#""1.0""#), key(r#""1""#));
    }

    #[test]
    fn containment() {
        let doc = Jsonb::parse(r#"{"a":1,"tags":["x","y"],"n":{"m":2,"o":3}}"#).expect("parse");
        assert!(doc.contains(&Jsonb::parse(r#"{"a":1}"#).expect("parse")));
        assert!(doc.contains(&Jsonb::parse(r#"{"tags":["y"]}"#).expect("parse")));
        assert!(doc.contains(&Jsonb::parse(r#"{"n":{"o":3}}"#).expect("parse")));
        assert!(!doc.contains(&Jsonb::parse(r#"{"a":2}"#).expect("parse")));
        let arr = Jsonb::parse(r#"["a","b"]"#).expect("parse");
        assert!(arr.contains(&Jsonb::parse(r#""a""#).expect("parse")));
    }

    /// `n` arrays inside each other: `[[...[]...]]`.
    fn nested(n: usize) -> String {
        format!("{}{}", "[".repeat(n), "]".repeat(n))
    }

    /// Runs `f` on a 2 MiB thread, the stack `cargo test` gives a test, in whatever profile this
    /// is built with.
    fn on_small_stack<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        std::thread::Builder::new().stack_size(2 << 20).spawn(f).expect("spawn").join().expect("no stack overflow or panic")
    }

    #[test]
    fn nesting_past_the_limit_is_a_stack_depth_error() {
        on_small_stack(|| {
            for n in [MAX_DEPTH + 1, 20_000, 1_000_000] {
                let err = Jsonb::parse(&nested(n)).expect_err("too deep");
                assert_eq!((err.code, &*err.message), ("54001", "stack depth limit exceeded"));
                assert_eq!(crate::jsontext::parse(&nested(n)).expect_err("too deep").code, "54001");
            }
            let objects = format!("{}1{}", r#"{"a":"#.repeat(MAX_DEPTH + 1), "}".repeat(MAX_DEPTH + 1));
            assert_eq!(Jsonb::parse(&objects).expect_err("too deep").code, "54001");
        });
    }

    #[test]
    fn a_value_at_the_limit_works_in_every_function() {
        on_small_stack(|| {
            let text = nested(MAX_DEPTH);
            let a = Jsonb::parse(&text).expect("at the limit");
            let b = Jsonb::parse(&format!("{}1{}", "[".repeat(MAX_DEPTH - 1), "]".repeat(MAX_DEPTH - 1))).expect("at the limit");
            assert_eq!(a.to_string(), text);
            let mut pretty = String::new();
            write_pretty(&mut pretty, a.as_value(), 0);
            assert!(pretty.len() > MAX_DEPTH);
            assert_eq!(a.total_cmp(&a.clone()), Ordering::Equal);
            assert_ne!(a.total_cmp(&b), Ordering::Equal);
            assert!(a.contains(&a));
            assert!(b.contains(&b));
            assert!(a == a.clone());
            assert!(!format!("{a:?}").is_empty());
            assert!(crate::jsonval::J::to_string(a.as_value()).len() >= 2 * MAX_DEPTH);
            let again = Jsonb::from_value(a.as_value().clone()).expect("at the limit");
            assert_eq!(again, a);
            let text_node = crate::jsontext::parse(&text).expect("at the limit");
            drop((a, b, again, text_node));
        });
    }

    #[test]
    fn from_value_refuses_what_is_too_deep_even_when_twice_the_limit() {
        on_small_stack(|| {
            let mut v = J::Null;
            for _ in 0..2 * MAX_DEPTH {
                v = J::Array(vec![v]);
            }
            assert_eq!(Jsonb::from_value(v).expect_err("too deep").code, "54001");
            let mut v = J::Null;
            for _ in 0..MAX_DEPTH {
                v = J::Object(std::iter::once(("k".to_owned(), v)).collect());
            }
            assert!(Jsonb::from_value(v.clone()).is_ok());
            assert_eq!(Jsonb::from_value(J::Array(vec![v])).expect_err("one too many").code, "54001");
        });
    }
}
