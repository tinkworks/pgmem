//! The in-memory JSON tree behind `jsonb`.
//!
//! This stands in for `serde_json::Value` so that pgmem needs none of serde_json's global
//! cargo features (`arbitrary_precision`, `preserve_order`): features are additive across the
//! whole dependency graph, so enabling them here would change `serde_json` for every program
//! that links pgmem. Numbers keep their exact decimal text and objects keep jsonb's key order.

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

/// The deepest nesting of arrays and objects a jsonb value, or `json` text that is parsed, may
/// have: `[[1]]` is 2.
///
/// Everything that walks a [`J`] recurses once per level: printing, comparing, containment,
/// normalizing, path evaluation, and the derived `Clone`, `PartialEq`, `Debug` and `Drop`.
/// Parsing and [`crate::Jsonb::from_value`] refuse anything deeper (SQLSTATE 54001, what
/// Postgres answers when `max_stack_depth` runs out), and every jsonb value is made by one of
/// them, so none holds more levels. A value being built may reach twice this before it is
/// checked (`jsonb_set` puts one full document inside another).
///
/// Why 1000: on a 2 MiB thread, a debug build (the largest frames) took 3000 levels of every one
/// of those functions and 12000 for `Drop`, so a value of twice 1000 levels still leaves half
/// the stack to the executor's own frames. Postgres at its default `max_stack_depth` allows a
/// few thousand levels; nothing real nests past a few dozen.
pub const MAX_DEPTH: usize = 1000;

/// The error for nesting deeper than [`MAX_DEPTH`].
pub fn depth_error() -> crate::SqlError {
    crate::SqlError::new(crate::code::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
        "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
    )
}

/// Postgres orders jsonb object keys by length first, then bytewise.
pub fn key_order(a: &str, b: &str) -> std::cmp::Ordering {
    #[cfg(test)]
    KEY_COMPARES.with(|c| c.set(c.get() + 1));
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

#[cfg(test)]
thread_local! {
    static KEY_COMPARES: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// A JSON object as jsonb keeps it: keys unique and sorted by [`key_order`], so a lookup is a
/// binary search. Building from `n` members sorts once (`n log n`); the last of equal keys wins.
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

    fn find(&self, key: &str) -> Result<usize, usize> {
        self.0.binary_search_by(|(k, _)| key_order(k, key))
    }

    pub fn get(&self, key: &str) -> Option<&J> {
        self.find(key).ok().map(|at| &self.0[at].1)
    }

    pub fn contains_key(&self, key: &str) -> bool {
        self.find(key).is_ok()
    }

    pub fn get_mut(&mut self, key: &str) -> Option<&mut J> {
        self.find(key).ok().map(|at| &mut self.0[at].1)
    }

    /// Replaces the value of an existing key, otherwise inserts. A new key shifts the later
    /// members, so building a large object this way is quadratic: collect it instead.
    pub fn insert(&mut self, key: String, value: J) -> Option<J> {
        match self.find(&key) {
            Ok(at) => Some(std::mem::replace(&mut self.0[at].1, value)),
            Err(at) => {
                self.0.insert(at, (key, value));
                None
            }
        }
    }

    pub fn remove(&mut self, key: &str) -> Option<J> {
        let at = self.find(key).ok()?;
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

    pub fn values_mut(&mut self) -> impl DoubleEndedIterator<Item = &mut J> + ExactSizeIterator {
        self.0.iter_mut().map(|(_, v)| v)
    }

    /// Sorts members added after the sorted prefix and drops duplicate keys, keeping the last.
    /// The sort is stable and its runs are detected, so a sorted prefix plus a few additions
    /// costs about a merge.
    fn settle(&mut self) {
        self.0.sort_by(|(a, _), (b, _)| key_order(a, b));
        self.0.dedup_by(|later, kept| {
            let same = kept.0 == later.0;
            if same {
                std::mem::swap(&mut kept.1, &mut later.1);
            }
            same
        });
    }
}

impl Extend<(String, J)> for Map {
    fn extend<I: IntoIterator<Item = (String, J)>>(&mut self, iter: I) {
        let before = self.0.len();
        self.0.extend(iter);
        if self.0.len() != before {
            self.settle();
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
        let mut m = Map(iter.into_iter().collect());
        m.settle();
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
    fn map_sorts_keys_shorter_first_and_last_duplicate_wins() {
        let m: Map = [("b", J::Null), ("a", J::Bool(true)), ("b", J::Bool(false)), ("aa", J::Null)]
            .into_iter()
            .map(|(k, v)| (k.to_owned(), v))
            .collect();
        assert_eq!(J::Object(m.clone()).to_string(), r#"{"a":true,"b":false,"aa":null}"#);
        let mut m = m;
        m.remove("b");
        assert_eq!(m.keys().collect::<Vec<_>>(), ["a", "aa"]);
    }

    /// xorshift64*: a fixed-seed generator, so a failure reproduces.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }

        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }

        /// A key from a small pool, with mixed lengths, so duplicates and length ties are common.
        fn key(&mut self) -> String {
            let len = 1 + self.below(3) as usize;
            (0..len).map(|_| char::from(b'a' + self.below(4) as u8)).collect()
        }
    }

    /// What a `Map` must equal: members in an obvious `Vec`, the last write of a key winning,
    /// listed in jsonb's key order.
    #[derive(Default)]
    struct Model(Vec<(String, J)>);

    impl Model {
        fn insert(&mut self, k: String, v: J) -> Option<J> {
            match self.0.iter_mut().find(|(have, _)| *have == k) {
                Some(slot) => Some(std::mem::replace(&mut slot.1, v)),
                None => {
                    self.0.push((k, v));
                    None
                }
            }
        }

        fn remove(&mut self, k: &str) -> Option<J> {
            let at = self.0.iter().position(|(have, _)| have == k)?;
            Some(self.0.remove(at).1)
        }

        fn sorted(&self) -> Vec<(String, J)> {
            let mut v = self.0.clone();
            v.sort_by(|(a, _), (b, _)| key_order(a, b));
            v
        }
    }

    fn check(m: &Map, model: &Model, rng: &mut Rng) {
        let want = model.sorted();
        let got: Vec<(String, J)> = m.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        assert_eq!(got, want);
        assert_eq!(m.len(), want.len());
        for _ in 0..4 {
            let k = rng.key();
            assert_eq!(m.get(&k), want.iter().find(|(have, _)| *have == k).map(|(_, v)| v), "get {k}");
            assert_eq!(m.contains_key(&k), want.iter().any(|(have, _)| *have == k));
        }
    }

    #[test]
    fn map_matches_a_simple_model() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        for _ in 0..300 {
            let mut m = Map::new();
            let mut model = Model::default();
            for step in 0..40_i64 {
                match rng.below(5) {
                    0 | 1 => {
                        let (k, v) = (rng.key(), J::Number(Number::from(step)));
                        assert_eq!(m.insert(k.clone(), v.clone()), model.insert(k, v));
                    }
                    2 => {
                        let k = rng.key();
                        assert_eq!(m.remove(&k), model.remove(&k));
                    }
                    3 => {
                        // Concatenation: `a || b`, with duplicates inside `b` and against `a`.
                        let extra: Vec<(String, J)> = (0..rng.below(8)).map(|i| (rng.key(), J::String(format!("{step}.{i}")))).collect();
                        m.extend(extra.clone());
                        for (k, v) in extra {
                            model.insert(k, v);
                        }
                    }
                    _ => {
                        let k = rng.key();
                        if let Some(slot) = m.get_mut(&k) {
                            *slot = J::Bool(true);
                            assert!(model.insert(k, J::Bool(true)).is_some());
                        }
                    }
                }
                check(&m, &model, &mut rng);
            }
            // Collecting the same members, in any order and with duplicates, gives the same map.
            let members: Vec<(String, J)> = (0..rng.below(30)).map(|i| (rng.key(), J::Number(Number::from(i as i64)))).collect();
            let mut model = Model::default();
            for (k, v) in members.clone() {
                model.insert(k, v);
            }
            check(&members.into_iter().collect(), &model, &mut rng);
        }
    }

    /// Key comparisons made while running `f`.
    fn key_compares(f: impl FnOnce()) -> u64 {
        let before = KEY_COMPARES.with(std::cell::Cell::get);
        f();
        KEY_COMPARES.with(std::cell::Cell::get) - before
    }

    #[test]
    fn building_a_map_takes_n_log_n_comparisons() {
        // A shuffled order, so neither the sort nor the lookups get a sorted input.
        let members =
            |n: u64| -> Vec<(String, J)> { (0..n).map(|i| (format!("key{}", i.wrapping_mul(2_654_435_761) % n), J::Null)).collect() };
        for n in [2_000_u64, 16_000] {
            let log = u64::from(n.ilog2()) + 1;
            let build = key_compares(|| drop(members(n).into_iter().collect::<Map>()));
            assert!(build <= 2 * n * log, "collecting {n} members took {build} comparisons");
            let big: Map = members(n).into_iter().collect();
            let lookups = key_compares(|| {
                for i in 0..n {
                    assert!(big.contains_key(&format!("key{i}")));
                }
            });
            assert!(lookups <= n * (log + 1), "{n} lookups took {lookups} comparisons");
            // `a || b` with a small right side stays cheap on a big left side.
            let mut left = big.clone();
            let concat = key_compares(|| left.extend(members(16)));
            assert!(concat <= 3 * (n + 16), "extending {n} members by 16 took {concat} comparisons");
        }
    }
}
