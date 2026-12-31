//! The `hstore` extension's text and binary forms (`hstore_io.c`).

use crate::{SqlError, SqlResult, code};
use std::cmp::Ordering;

/// hstore's key order: shorter keys first, then bytewise.
fn key_order(a: &str, b: &str) -> Ordering {
    a.len().cmp(&b.len()).then_with(|| a.as_bytes().cmp(b.as_bytes()))
}

/// Sorts pairs into hstore order, keeping the first value of a duplicated key.
pub fn normalize(mut pairs: Vec<(String, Option<String>)>) -> Vec<(String, Option<String>)> {
    // A stable sort keeps the first occurrence of each key first.
    pairs.sort_by(|a, b| key_order(&a.0, &b.0));
    pairs.dedup_by(|b, a| a.0 == b.0);
    pairs
}

/// Merges `right` into `left` (`||`: right's values win).
pub fn concat(left: &[(String, Option<String>)], right: &[(String, Option<String>)]) -> Vec<(String, Option<String>)> {
    let mut out: Vec<(String, Option<String>)> = right.to_vec();
    out.extend(left.iter().cloned());
    normalize(out)
}

/// Reads an `hstore` literal (`HSParser`).
struct Parser<'a> {
    text: &'a str,
    /// The byte offset of the next character.
    pos: usize,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.text.get(self.pos..)?.chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let c = self.peek()?;
        self.pos += c.len_utf8();
        Some(c)
    }

    fn skip_space(&mut self) {
        while self.peek().is_some_and(is_space) {
            self.next();
        }
    }

    /// `prseof` at the end of the text, `prssyntaxerror` at any other character.
    fn error(&self) -> SqlError {
        let message = match self.peek() {
            None => "syntax error in hstore: unexpected end of string".to_owned(),
            Some(c) => format!("syntax error in hstore, near \"{c}\" at position {}", self.pos),
        };
        SqlError::new(code::SYNTAX_ERROR, message)
    }

    /// The next character, which must be `c`.
    fn expect(&mut self, c: char) -> SqlResult<()> {
        if self.peek() != Some(c) {
            return Err(self.error());
        }
        self.next();
        Ok(())
    }

    /// A key or a value, and whether it was quoted; None at the end of the text (`get_val`). Unquoted, a
    /// key ends before `=` and a value before `,`; the other character is part of it.
    fn token(&mut self, is_key: bool) -> SqlResult<Option<(String, bool)>> {
        self.skip_space();
        let quoted = match self.peek() {
            None => return Ok(None),
            Some('=') if is_key => return Err(self.error()),
            c => c == Some('"'),
        };
        if quoted {
            self.next();
        }
        let end = if is_key { '=' } else { ',' };
        let mut out = String::new();
        loop {
            match self.peek() {
                Some('"') if quoted => {
                    self.next();
                    break;
                }
                None if quoted => return Err(self.error()),
                None => break,
                // The first character of a value is part of it, also a `,`.
                Some(c) if !quoted && (is_space(c) || (c == end && !out.is_empty())) => break,
                Some('\\') => {
                    self.next();
                    out.push(self.next().ok_or_else(|| self.error())?);
                }
                Some(c) => {
                    self.next();
                    out.push(c);
                }
            }
        }
        Ok(Some((out, quoted)))
    }
}

/// `scanner_isspace`.
fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// `hstore_in`: `key => value, ...` (keys and values optionally double-quoted, `NULL`
/// unquoted for a NULL value).
pub fn parse(s: &str) -> SqlResult<Vec<(String, Option<String>)>> {
    let mut p = Parser { text: s, pos: 0 };
    let mut pairs = Vec::new();
    while let Some((key, _)) = p.token(true)? {
        p.skip_space();
        p.expect('=')?;
        p.expect('>')?;
        let (value, quoted) = p.token(false)?.ok_or_else(|| p.error())?;
        let value = if !quoted && value.eq_ignore_ascii_case("null") { None } else { Some(value) };
        pairs.push((key, value));
        p.skip_space();
        if p.peek().is_none() {
            break;
        }
        p.expect(',')?;
    }
    Ok(normalize(pairs))
}

fn quote(s: &str) -> String {
    let mut out = String::from('"');
    for c in s.chars() {
        if c == '"' || c == '\\' {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// `hstore_out`: `"a"=>"1", "b"=>NULL`.
pub fn format(pairs: &[(String, Option<String>)]) -> String {
    pairs
        .iter()
        .map(|(k, v)| format!("{}=>{}", quote(k), v.as_deref().map_or_else(|| "NULL".to_owned(), quote)))
        .collect::<Vec<_>>()
        .join(", ")
}

/// `hstore_send`.
pub fn to_binary(pairs: &[(String, Option<String>)]) -> Vec<u8> {
    let len = |n: usize| i32::try_from(n).unwrap_or(i32::MAX).to_be_bytes();
    let mut out = len(pairs.len()).to_vec();
    for (k, v) in pairs {
        out.extend_from_slice(&len(k.len()));
        out.extend_from_slice(k.as_bytes());
        match v {
            Some(v) => {
                out.extend_from_slice(&len(v.len()));
                out.extend_from_slice(v.as_bytes());
            }
            None => out.extend_from_slice(&(-1i32).to_be_bytes()),
        }
    }
    out
}

pub fn from_binary(b: &[u8]) -> SqlResult<Vec<(String, Option<String>)>> {
    let bad = || SqlError::new(code::INVALID_BINARY_REPRESENTATION, "invalid hstore value");
    let n = i32::from_be_bytes(b.get(..4).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
    let mut pairs = Vec::new();
    let mut p = 4usize;
    for _ in 0..n {
        let kl = usize::try_from(i32::from_be_bytes(b.get(p..p + 4).ok_or_else(bad)?.try_into().map_err(|_| bad())?)).map_err(|_| bad())?;
        p += 4;
        let k = String::from_utf8(b.get(p..p + kl).ok_or_else(bad)?.to_vec()).map_err(|_| bad())?;
        p += kl;
        let vl = i32::from_be_bytes(b.get(p..p + 4).ok_or_else(bad)?.try_into().map_err(|_| bad())?);
        p += 4;
        let v = if vl < 0 {
            None
        } else {
            let vl = usize::try_from(vl).map_err(|_| bad())?;
            let v = String::from_utf8(b.get(p..p + vl).ok_or_else(bad)?.to_vec()).map_err(|_| bad())?;
            p += vl;
            Some(v)
        };
        pairs.push((k, v));
    }
    Ok(normalize(pairs))
}
