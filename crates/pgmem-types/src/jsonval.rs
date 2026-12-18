//! The in-memory JSON tree behind `jsonb`.
//!
//! This stands in for `serde_json::Value` so that pgmem needs none of serde_json's global
//! cargo features (`arbitrary_precision`, `preserve_order`): features are additive across the
//! whole dependency graph, so enabling them here would change `serde_json` for every program
//! that links pgmem. Numbers keep their exact decimal text and objects keep insertion order.

use std::fmt;
use std::str::FromStr;

/// A JSON value.
#[derive(Clone, Debug, PartialEq)]
pub enum J {
    Null,
    Bool(bool),
    Number(Number),
    String(String),
    Array(Vec<J>),
    Object(Map),
}

impl J {
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            J::Number(n) => n.as_i64(),
            _ => None,
        }
    }

    pub fn is_null(&self) -> bool {
        matches!(self, J::Null)
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            J::String(s) => Some(s),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            J::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn as_array(&self) -> Option<&Vec<J>> {
        match self {
            J::Array(a) => Some(a),
            _ => None,
        }
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        match self {
            J::Object(m) => m.get(key),
            _ => None,
        }
    }
}

/// A JSON number kept as its exact text, so no precision is lost.
#[derive(Clone, Debug, PartialEq)]
pub struct Number(String);

impl Number {
    /// `None` for NaN and the infinities, which JSON cannot represent.
    pub fn from_f64(f: f64) -> Option<Number> {
        f.is_finite().then(|| Number(format!("{f:?}")))
    }

    pub fn as_f64(&self) -> Option<f64> {
        self.0.parse().ok()
    }

    pub fn as_i64(&self) -> Option<i64> {
        self.0.parse().ok()
    }

    pub fn as_u64(&self) -> Option<u64> {
        self.0.parse().ok()
    }
}

impl From<i64> for Number {
    fn from(n: i64) -> Number {
        Number(n.to_string())
    }
}

impl From<u64> for Number {
    fn from(n: u64) -> Number {
        Number(n.to_string())
    }
}

impl From<usize> for Number {
    fn from(n: usize) -> Number {
        Number(n.to_string())
    }
}

/// Parses a number in JSON's grammar (`-?(0|[1-9]\d*)(\.\d+)?([eE][+-]?\d+)?`).
impl FromStr for Number {
    type Err = ();

    fn from_str(s: &str) -> Result<Number, ()> {
        valid_number(s).then(|| Number(s.to_owned())).ok_or(())
    }
}

impl fmt::Display for Number {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Whether `s` is a JSON number literal.
pub fn valid_number(s: &str) -> bool {
    let b = s.as_bytes();
    let mut i = usize::from(b.first() == Some(&b'-'));
    let digits = |i: &mut usize| {
        let start = *i;
        while b.get(*i).is_some_and(u8::is_ascii_digit) {
            *i += 1;
        }
        *i > start
    };
    match b.get(i) {
        Some(b'0') => i += 1,
        Some(b'1'..=b'9') => {
            digits(&mut i);
        }
        _ => return false,
    }
    if b.get(i) == Some(&b'.') {
        i += 1;
        if !digits(&mut i) {
            return false;
        }
    }
    if matches!(b.get(i), Some(b'e' | b'E')) {
        i += 1;
        if matches!(b.get(i), Some(b'+' | b'-')) {
            i += 1;
        }
        if !digits(&mut i) {
            return false;
        }
    }
    i == b.len()
}

/// A JSON object: members in insertion order, keys unique.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Map(Vec<(String, J)>);

impl Map {
    pub fn new() -> Map {
        Map(Vec::new())
    }

    pub fn with_capacity(n: usize) -> Map {
        Map(Vec::with_capacity(n))
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        self.0.iter().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.get(key).is_some()
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut J> {
        self.0.iter_mut().find(|(k, _)| k == key).map(|(_, v)| v)
    }

    /// Replaces the value of an existing key in place, otherwise appends.
    pub fn insert(&mut self, key: String, value: J) -> Option<J> {
        match self.get_mut(&key) {
            Some(slot) => Some(std::mem::replace(slot, value)),
            None => {
                self.0.push((key, value));
                None
            }
        }
    }

    /// Removes a key, keeping the order of the remaining members.
    pub fn remove(&mut self, key: &str) -> Option<J> {
        let at = self.0.iter().position(|(k, _)| k == key)?;
        Some(self.0.remove(at).1)
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = (&String, &J)> + ExactSizeIterator {
        self.0.iter().map(|(k, v)| (k, v))
    }

    pub fn keys(&self) -> impl DoubleEndedIterator<Item = &String> + ExactSizeIterator {
        self.0.iter().map(|(k, _)| k)
    }

    pub fn values(&self) -> impl DoubleEndedIterator<Item = &J> + ExactSizeIterator {
        self.0.iter().map(|(_, v)| v)
    }
}

impl Extend<(String, J)> for Map {
    fn extend<I: IntoIterator<Item = (String, J)>>(&mut self, iter: I) {
        for (k, v) in iter {
            self.insert(k, v);
        }
    }
}

impl IntoIterator for Map {
    type Item = (String, J);
    type IntoIter = std::vec::IntoIter<(String, J)>;

    fn into_iter(self) -> Self::IntoIter {
        self.0.into_iter()
    }
}

impl<'a> IntoIterator for &'a Map {
    type Item = (&'a String, &'a J);
    type IntoIter = Box<dyn DoubleEndedIterator<Item = (&'a String, &'a J)> + 'a>;

    fn into_iter(self) -> Self::IntoIter {
        Box::new(self.iter())
    }
}

impl FromIterator<(String, J)> for Map {
    fn from_iter<I: IntoIterator<Item = (String, J)>>(iter: I) -> Map {
        let mut m = Map::new();
        for (k, v) in iter {
            m.insert(k, v);
        }
        m
    }
}

/// Compact JSON text (`{"a":[1,2]}`), as `serde_json` prints it.
impl fmt::Display for J {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = String::new();
        write_compact(&mut out, self);
        f.write_str(&out)
    }
}

fn write_compact(out: &mut String, v: &J) {
    match v {
        J::Null => out.push_str("null"),
        J::Bool(b) => out.push_str(if *b { "true" } else { "false" }),
        J::Number(n) => out.push_str(&n.0),
        J::String(s) => crate::json::write_json_string(out, s),
        J::Array(items) => {
            out.push('[');
            for (i, item) in items.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write_compact(out, item);
            }
            out.push(']');
        }
        J::Object(m) => {
            out.push('{');
            for (i, (k, v)) in m.iter().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                crate::json::write_json_string(out, k);
                out.push(':');
                write_compact(out, v);
            }
            out.push('}');
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numbers_keep_their_text() {
        assert_eq!("1e300".parse::<Number>().expect("n").to_string(), "1e300");
        assert_eq!("2.50".parse::<Number>().expect("n").to_string(), "2.50");
        assert!("01".parse::<Number>().is_err());
        assert!("+1".parse::<Number>().is_err());
        assert!("1.".parse::<Number>().is_err());
        assert_eq!(Number::from_f64(1e300).map(|n| n.to_string()).as_deref(), Some("1e300"));
        assert!(Number::from_f64(f64::NAN).is_none());
    }

    #[test]
    fn map_keeps_insertion_order() {
        let mut m = Map::new();
        m.insert("b".into(), J::Null);
        m.insert("a".into(), J::Bool(true));
        m.insert("b".into(), J::Bool(false));
        assert_eq!(J::Object(m.clone()).to_string(), r#"{"b":false,"a":true}"#);
        m.remove("b");
        assert_eq!(m.keys().collect::<Vec<_>>(), ["a"]);
    }
}
