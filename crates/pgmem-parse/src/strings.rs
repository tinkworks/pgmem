//! What Postgres' scanner does with strings and comments and sqlparser's tokenizer does not:
//! a string that goes on after a line break (`'a'` newline `'b'` is `'ab'`), `U&'...'` and `U&"..."`
//! with their `UESCAPE`, and a comment right behind an operator (`||/* c */`, `||-- c`).
//!
//! [`normalize`] writes them the way sqlparser reads them. What it writes is never longer than what
//! was there and is filled up with spaces, so every other token keeps its character offset.

use crate::lexer::{comment_end, dollar_quoted_end, ident_end, ident_start, quoted_end};
use pgmem_types::SqlError;

/// An error of Postgres' scanner about the string at byte `start`.
#[derive(Debug)]
pub(crate) struct StringError {
    pub(crate) start: usize,
    /// With its position.
    pub(crate) error: SqlError,
}

/// `sql` with those strings and comments replaced; None when it has none of them.
pub(crate) fn normalize(sql: &str) -> Result<Option<String>, StringError> {
    let b = sql.as_bytes();
    let mut out = Output { sql, text: String::new(), copied: 0 };
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1)) {
            (b'-', Some(b'-')) => i = line_comment_end(b, i),
            (b'/', Some(b'*')) => match comment_end(b, i) {
                Some(end) => i = end,
                None => break,
            },
            (b'\'', _) => match string(b, i, false) {
                Some(s) => i = out.string(i, i, &s),
                None => break,
            },
            (b'"', _) => match quoted_end(b, i, false) {
                Some(end) => i = end,
                None => break,
            },
            (b'$', _) => match dollar_quoted_end(sql, i) {
                Some(Some(end)) => i = end,
                Some(None) => break,
                None => i += 1,
            },
            (c, _) if ident_start(c) => {
                let end = ident_end(b, i);
                match (&b[i..end], b.get(end), b.get(end + 1)) {
                    ([b'e' | b'E' | b'b' | b'B' | b'x' | b'X' | b'n' | b'N'], Some(b'\''), _) => {
                        match string(b, end, matches!(c, b'e' | b'E')) {
                            Some(s) => i = out.string(i, end, &s),
                            None => break,
                        }
                    }
                    ([b'u' | b'U'], Some(b'&'), Some(b'\'' | b'"')) => match out.unicode(i)? {
                        Some(end) => i = end,
                        None => break,
                    },
                    _ => i = end,
                }
            }
            (c, _) => {
                i += 1;
                // An operator ends where a comment starts; sqlparser reads on.
                if is_operator(c) {
                    let end = match (b.get(i), b.get(i + 1)) {
                        (Some(b'-'), Some(b'-')) => line_comment_end(b, i),
                        (Some(b'/'), Some(b'*')) => match comment_end(b, i) {
                            Some(end) => end,
                            None => break,
                        },
                        _ => continue,
                    };
                    out.replace(i, end, "");
                    i = end;
                }
            }
        }
    }
    Ok(out.finish())
}

fn is_operator(c: u8) -> bool {
    b"~!@#^&|`?+-*/%<>=".contains(&c)
}

fn line_comment_end(b: &[u8], i: usize) -> usize {
    i + b[i..].iter().take_while(|&&c| c != b'\n' && c != b'\r').count()
}

/// A string constant: where it ends, and between its quotes, the bytes of each of its parts.
struct Parts {
    end: usize,
    parts: Vec<(usize, usize)>,
}

/// The string whose first quote is at `quote`; None when it is not closed.
fn string(b: &[u8], quote: usize, escapes: bool) -> Option<Parts> {
    let mut end = quoted_end(b, quote, escapes)?;
    let mut parts = vec![(quote + 1, end - 1)];
    while let Some(next) = continued(b, end) {
        end = quoted_end(b, next, escapes)?;
        parts.push((next + 1, end - 1));
    }
    Some(Parts { end, parts })
}

/// Where the string that ended before `i` goes on (`quotecontinue`): a quote after white space and
/// `--` comments with a line break among them.
fn continued(b: &[u8], mut i: usize) -> Option<usize> {
    let mut line_break = false;
    loop {
        match b.get(i)? {
            b'\n' | b'\r' => line_break = true,
            b' ' | b'\t' | 0x0b | 0x0c => {}
            b'-' if b.get(i + 1) == Some(&b'-') => {
                i = line_comment_end(b, i);
                continue;
            }
            b'\'' if line_break => return Some(i),
            _ => return None,
        }
        i += 1;
    }
}

/// The next token's first byte, from `i`: behind white space and comments.
fn next_token(b: &[u8], mut i: usize) -> usize {
    loop {
        match (b.get(i), b.get(i + 1)) {
            (Some(b' ' | b'\t' | b'\n' | b'\r' | 0x0b | 0x0c), _) => i += 1,
            (Some(b'-'), Some(b'-')) => i = line_comment_end(b, i),
            (Some(b'/'), Some(b'*')) => match comment_end(b, i) {
                Some(end) => i = end,
                None => return b.len(),
            },
            _ => return i,
        }
    }
}

struct Output<'a> {
    sql: &'a str,
    text: String,
    /// How much of `sql` is in `text`.
    copied: usize,
}

impl Output<'_> {
    /// Puts `new` in the place of the bytes `start..end`, which it is not longer than, and white space for
    /// the rest of them: what follows keeps its character offset.
    fn replace(&mut self, start: usize, end: usize, new: &str) {
        self.text.push_str(&self.sql[self.copied..start]);
        self.text.push_str(new);
        let written = new.chars().count();
        self.text.extend(self.sql[start..end].chars().skip(written).map(|c| if matches!(c, '\n' | '\r') { c } else { ' ' }));
        self.copied = end;
    }

    /// Writes the string `s`, whose prefix starts at `start` and whose quote is at `quote`, in one part.
    /// Returns its end.
    fn string(&mut self, start: usize, quote: usize, s: &Parts) -> usize {
        if s.parts.len() > 1 {
            let mut text = self.sql[start..=quote].to_owned();
            s.parts.iter().for_each(|(from, to)| text.push_str(&self.sql[*from..*to]));
            text.push('\'');
            self.replace(start, s.end, &text);
        }
        s.end
    }

    /// Writes the `U&'...'` or `U&"..."` at `start` without its escapes. Returns its end, that of its
    /// `UESCAPE` when it has one, or None when something is not closed.
    fn unicode(&mut self, start: usize) -> Result<Option<usize>, StringError> {
        let b = self.sql.as_bytes();
        let quote = start + 2;
        let q = char::from(b[quote]);
        let parts = if q == '\'' {
            string(b, quote, false)
        } else {
            quoted_end(b, quote, false).map(|end| Parts { end, parts: vec![(quote + 1, end - 1)] })
        };
        let Some(Parts { mut end, parts }) = parts else { return Ok(None) };
        let doubled = format!("{q}{q}");
        let held: String = parts.iter().map(|(from, to)| self.sql[*from..*to].replace(&doubled, &q.to_string())).collect();
        let mut escape = '\\';
        let word = next_token(b, end);
        let word_end = ident_end(b, word.min(b.len()));
        if self.sql[word..word_end].eq_ignore_ascii_case("uescape") {
            let at = next_token(b, word_end);
            let Some((text, after)) = self.simple_string(at) else {
                return Err(self.error(start, at, "UESCAPE must be followed by a simple string literal"));
            };
            let mut chars = text.chars();
            escape = match (chars.next(), chars.next()) {
                (Some(c), None)
                    if c.is_ascii()
                        && !c.is_ascii_hexdigit()
                        && !matches!(c, '+' | '\'' | '"' | ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c') =>
                {
                    c
                }
                _ => return Err(self.error(start, at, "invalid Unicode escape character")),
            };
            end = after;
        }
        let text = match unescape(&held, escape) {
            Ok(text) => text,
            Err(e) => {
                let at = self.sql[..start].chars().count() + 3 + e.offset;
                let position = u32::try_from(at + 1).unwrap_or(u32::MAX);
                let error = SqlError::syntax(e.message).with_position(position);
                let error = if e.hint { error.with_hint("Unicode escapes must be \\XXXX or \\+XXXXXX.") } else { error };
                return Err(StringError { start, error });
            }
        };
        self.replace(start, end, &format!("{q}{}{q}", text.replace(q, &doubled)));
        Ok(Some(end))
    }

    /// The string constant at `at`, without its quotes, and its end.
    fn simple_string(&self, at: usize) -> Option<(String, usize)> {
        let b = self.sql.as_bytes();
        match (b.get(at)?, b.get(at + 1)) {
            (b'\'', _) => {
                let s = string(b, at, false)?;
                Some((s.parts.iter().map(|(from, to)| self.sql[*from..*to].replace("''", "'")).collect(), s.end))
            }
            (b'e' | b'E', Some(b'\'')) => {
                let s = string(b, at + 1, true)?;
                let text: String = s.parts.iter().map(|(from, to)| &self.sql[*from..*to]).collect();
                Some((if text == r"\\" { r"\".to_owned() } else { text }, s.end))
            }
            (b'$', _) => {
                let end = dollar_quoted_end(self.sql, at)??;
                let tag = self.sql[at + 1..].find('$')? + 2;
                Some((self.sql[at + tag..end - tag].to_owned(), end))
            }
            _ => None,
        }
    }

    /// An error of the string at `start` that is at the token at `at`, which its message names.
    fn error(&self, start: usize, at: usize, message: &str) -> StringError {
        let b = self.sql.as_bytes();
        let end = match b.get(at) {
            None => {
                let position = u32::try_from(self.sql.chars().count() + 1).unwrap_or(u32::MAX);
                return StringError { start, error: SqlError::syntax(format!("{message} at end of input")).with_position(position) };
            }
            Some(b'\'') => string(b, at, false).map(|s| s.end),
            Some(b'"') => quoted_end(b, at, false),
            Some(b'$') => dollar_quoted_end(self.sql, at).flatten(),
            Some(b'e' | b'E') if b.get(at + 1) == Some(&b'\'') => string(b, at + 1, true).map(|s| s.end),
            Some(c) if ident_start(*c) || c.is_ascii_digit() => Some(ident_end(b, at)),
            Some(_) => self.sql[at..].chars().next().map(|c| at + c.len_utf8()),
        };
        let position = u32::try_from(self.sql[..at].chars().count() + 1).unwrap_or(u32::MAX);
        let token = &self.sql[at..end.unwrap_or(self.sql.len())];
        StringError { start, error: SqlError::syntax(format!("{message} at or near \"{token}\"")).with_position(position) }
    }

    fn finish(mut self) -> Option<String> {
        if self.copied == 0 {
            return None;
        }
        self.text.push_str(&self.sql[self.copied..]);
        Some(self.text)
    }
}

struct EscapeError {
    /// In characters from the start of the string.
    offset: usize,
    message: &'static str,
    hint: bool,
}

/// `str_udeescape`: replaces `\XXXX` and `\+XXXXXX`, with `escape` for the backslash.
fn unescape(s: &str, escape: char) -> Result<String, EscapeError> {
    let chars: Vec<char> = s.chars().collect();
    let hex = |from: usize, n: usize| -> Option<u32> {
        let digits: String = chars.get(from..from + n)?.iter().collect();
        digits.chars().all(|c| c.is_ascii_hexdigit()).then(|| u32::from_str_radix(&digits, 16).ok())?
    };
    let mut out = String::with_capacity(s.len());
    let mut high: Option<u32> = None;
    let mut i = 0;
    while i < chars.len() {
        let bad_pair = EscapeError { offset: i, message: "invalid Unicode surrogate pair", hint: false };
        if chars[i] != escape || chars.get(i + 1) == Some(&escape) {
            if high.is_some() {
                return Err(bad_pair);
            }
            out.push(chars[i]);
            i += if chars[i] == escape { 2 } else { 1 };
            continue;
        }
        let long = chars.get(i + 1) == Some(&'+');
        let Some(code) = (if long { hex(i + 2, 6) } else { hex(i + 1, 4) }) else {
            return Err(EscapeError { offset: i, message: "invalid Unicode escape", hint: true });
        };
        if code == 0 || code > 0x0010_FFFF {
            return Err(EscapeError { offset: i, message: "invalid Unicode escape value", hint: false });
        }
        let code = match (high.take(), code) {
            (Some(high), 0xDC00..=0xDFFF) => 0x1_0000 + ((high - 0xD800) << 10) + (code - 0xDC00),
            (Some(_), _) | (None, 0xDC00..=0xDFFF) => return Err(bad_pair),
            (None, 0xD800..=0xDBFF) => {
                high = Some(code);
                i += if long { 8 } else { 5 };
                continue;
            }
            (None, code) => code,
        };
        out.extend(char::from_u32(code));
        i += if long { 8 } else { 5 };
    }
    match high {
        Some(_) => Err(EscapeError { offset: chars.len(), message: "invalid Unicode surrogate pair", hint: false }),
        None => Ok(out),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn normalized(sql: &str) -> String {
        normalize(sql).unwrap_or_else(|e| panic!("{sql}: {}", e.error.message)).unwrap_or_else(|| sql.to_owned())
    }

    /// Checks what each text starts with afterwards, and that it keeps its number of characters.
    fn check(cases: &[(&str, &str)]) {
        for (sql, want) in cases {
            let got = normalized(sql);
            assert!(got.starts_with(want), "{sql:?} became {got:?}");
            assert_eq!(got.chars().count(), sql.chars().count(), "{sql:?} became {got:?}");
        }
    }

    #[test]
    fn strings_go_on_after_a_line_break() {
        check(&[
            ("'a'\n'b', x", "'ab'   , x"),
            ("'a'  \r\n\t'b'", "'ab'"),
            ("'a' -- c\n -- 'd'\n 'b' || y", "'ab'"),
            ("'it''s'\n'''', x", "'it''s'''"),
            ("e'a\\''\n'\\n'", "e'a\\'\\n'"),
            ("B'1'\n'0'\n'1'", "B'101'"),
            ("N'\u{e9}'\n'b' x", "N'\u{e9}b'"),
        ]);
    }

    #[test]
    fn unicode_escapes() {
        check(&[
            (r"U&'d\0061t\+000061'", "'data'"),
            ("u&'d!0061t' uescape '!' x", "'dat'"),
            ("U&'!0061' /* c */ UESCAPE -- d\n '!'", "'a'"),
            ("U&'a'\n'!0062' UESCAPE '!'", "'ab'"),
            (r"U&'\0027\\'", r"'''\'"),
            (r"U&'\D83D\DE00'", "'\u{1f600}'"),
            ("U&\"!0061\"\"\" UESCAPE '!'", "\"a\"\"\""),
            ("U&'!0061' UESCAPE $$!$$", "'a'"),
        ]);
    }

    /// Messages and positions are those of PostgreSQL 18.
    #[test]
    fn errors_of_unicode_escapes() {
        for (sql, message, position) in [
            ("SELECT U&'!0061' UESCAPE 'ab'", "invalid Unicode escape character at or near \"'ab'\"", 26),
            ("SELECT U&'!0061' UESCAPE '1'", "invalid Unicode escape character at or near \"'1'\"", 26),
            ("SELECT U&'!0061' UESCAPE;", "UESCAPE must be followed by a simple string literal at or near \";\"", 25),
            (r"SELECT U&'\00zz'", "invalid Unicode escape", 11),
            (r"SELECT U&'\D83D'", "invalid Unicode surrogate pair", 16),
            ("SELECT U&'!D83Dx' UESCAPE '!'", "invalid Unicode surrogate pair", 16),
            ("SELECT U&'!DE00' UESCAPE '!'", "invalid Unicode surrogate pair", 11),
            ("SELECT U&'!0000' UESCAPE '!'", "invalid Unicode escape value", 11),
            ("SELECT U&'!+110000' UESCAPE '!'", "invalid Unicode escape value", 11),
        ] {
            let e = normalize(sql).expect_err(sql).error;
            assert_eq!((e.message.as_str(), e.position()), (message, Some(position)), "{sql}");
        }
    }

    #[test]
    fn an_operator_ends_at_a_comment() {
        check(&[("a||/* c */b", "a||       b"), ("a ->>-- c\n'b'", "a ->>    \n'b'"), ("2//* c */1", "2/       1")]);
    }

    #[test]
    fn what_stays_as_it_is() {
        for sql in [
            "SELECT 'a' 'b'",
            "SELECT 'a' /* \n */ 'b'",
            "SELECT 'a'\n/* c */ 'b'",
            "SELECT \"a\"\n\"b\"",
            "SELECT $$a'\n'b$$, $x$ U&'\\' $x$, $1",
            "SELECT 1 -- 'a'\n + 2 /* 'a'\n'b' */",
            "SELECT 'x' uescape, 'a",
            "SELECT 'a\n'\n, 'b'",
        ] {
            assert!(normalize(sql).is_ok_and(|n| n.is_none()), "{sql}");
        }
    }
}
