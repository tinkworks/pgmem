//! The errors of Postgres' scanner (`scan.l`) that sqlparser's tokenizer doesn't report, or words
//! differently: numeric literals and parameters with letters directly after them, and constructs
//! left open at the end of the text.

use pgmem_types::SqlError;

/// Something Postgres' scanner rejects, at the bytes `start..end` of the text (the token its
/// message quotes).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LexError {
    what: &'static str,
    pub(crate) start: usize,
    end: usize,
    /// Whether it is a number or a parameter, not a construct left open.
    pub(crate) number: bool,
}

impl LexError {
    /// Postgres' error, without its position.
    pub(crate) fn error(&self, sql: &str) -> SqlError {
        let token = sql.get(self.start..self.end).unwrap_or_default();
        SqlError::syntax(format!("{} at or near \"{}\"", self.what, token.trim_end()))
    }

    /// Where it starts, as a 0-based character offset.
    pub(crate) fn offset(&self, sql: &str) -> Option<u32> {
        u32::try_from(sql.get(..self.start)?.chars().count()).ok()
    }
}

/// `ident_start`: what an unquoted identifier may start with.
pub(crate) fn ident_start(c: u8) -> bool {
    c.is_ascii_alphabetic() || c == b'_' || !c.is_ascii()
}

/// The end of the run of identifier characters (`ident_cont`) from `i`.
pub(crate) fn ident_end(b: &[u8], i: usize) -> usize {
    i + b[i..].iter().take_while(|&&c| ident_start(c) || c.is_ascii_digit() || c == b'$').count()
}

/// The end of the digits from `i`, each but the first after an optional underscore
/// (`{decdigit}(_?{decdigit})*`); `i` when there are none.
fn digits_end(b: &[u8], mut i: usize) -> usize {
    if !digit_at(b, i) {
        return i;
    }
    loop {
        i += 1;
        if b.get(i) == Some(&b'_') && digit_at(b, i + 1) {
            i += 1;
        } else if !digit_at(b, i) {
            return i;
        }
    }
}

fn digit_at(b: &[u8], i: usize) -> bool {
    b.get(i).is_some_and(u8::is_ascii_digit)
}

const JUNK: &str = "trailing junk after numeric literal";

/// The numeric literal at `i` (a digit, or a period before one): where the token the scanner
/// matches ends (it takes the longest), and what is wrong with it.
fn number(b: &[u8], i: usize) -> (usize, Option<&'static str>) {
    // Whether an identifier follows the digits `from..to`. In `1_000$` it is `_000$`: with the `1` before
    // it, that is longer than the number `1_000`.
    let junk_at = |from: usize, to: usize| match b.get(to) {
        Some(b'$') => b[from..to].contains(&b'_'),
        next => next.copied().is_some_and(ident_start),
    };
    let radix = match (b[i], b.get(i + 1)) {
        (b'0', Some(b'x' | b'X')) => Some((16, "invalid hexadecimal integer")),
        (b'0', Some(b'o' | b'O')) => Some((8, "invalid octal integer")),
        (b'0', Some(b'b' | b'B')) => Some((2, "invalid binary integer")),
        _ => None,
    };
    if let Some((radix, invalid)) = radix {
        let digit = |k: usize| b.get(k).is_some_and(|c| char::from(*c).is_digit(radix));
        let mut end = i + 2;
        loop {
            let next = end + usize::from(b.get(end) == Some(&b'_'));
            if !digit(next) {
                break;
            }
            end = next + 1;
        }
        let empty = end == i + 2;
        if empty && b.get(end) == Some(&b'_') {
            end += 1;
        }
        let word = ident_end(b, i + 1);
        return if word > end { (word, Some(JUNK)) } else { (end, empty.then_some(invalid)) };
    }
    let mut digits = i;
    let mut end = digits_end(b, i);
    if b.get(end) == Some(&b'.') {
        // `1..10` is an integer and `..`.
        if b.get(end + 1) == Some(&b'.') {
            return (end, None);
        }
        digits = end + 1;
        end = digits_end(b, digits);
    }
    if matches!(b.get(end), Some(b'e' | b'E')) {
        let signed = matches!(b.get(end + 1), Some(b'+' | b'-'));
        let exponent = end + 1 + usize::from(signed);
        let real = digits_end(b, exponent);
        if signed {
            return if real == exponent {
                (real, Some(JUNK))
            } else if junk_at(exponent, real) {
                (ident_end(b, real), Some(JUNK))
            } else {
                (real, None)
            };
        }
        let word = ident_end(b, end);
        return if real > exponent && word == real { (real, None) } else { (word, Some(JUNK)) };
    }
    if junk_at(digits, end) { (ident_end(b, end), Some(JUNK)) } else { (end, None) }
}

/// The first thing in `sql` that Postgres' scanner rejects.
pub(crate) fn first_error(sql: &str) -> Option<LexError> {
    let b = sql.as_bytes();
    let open = |what, start| Some(LexError { what, start, end: b.len(), number: false });
    let mut i = 0;
    while i < b.len() {
        match (b[i], b.get(i + 1)) {
            (b'-', Some(b'-')) => i += b[i..].iter().take_while(|&&c| c != b'\n' && c != b'\r').count(),
            (b'/', Some(b'*')) => match comment_end(b, i) {
                Some(end) => i = end,
                None => return open("unterminated /* comment", i),
            },
            (b'\'', _) => match quoted_end(b, i, false) {
                Some(end) => i = end,
                None => return open("unterminated quoted string", i),
            },
            (b'"', _) => match quoted_end(b, i, false) {
                Some(end) => i = end,
                None => return open("unterminated quoted identifier", i),
            },
            (b'$', Some(c)) if c.is_ascii_digit() => {
                let end = i + 1 + b[i + 1..].iter().take_while(|c| c.is_ascii_digit()).count();
                if b.get(end).copied().is_some_and(ident_start) {
                    return Some(LexError { what: "trailing junk after parameter", start: i, end: ident_end(b, end), number: true });
                }
                i = end;
            }
            (b'$', _) => match dollar_quoted_end(sql, i) {
                Some(Some(end)) => i = end,
                Some(None) => return open("unterminated dollar-quoted string", i),
                None => i += 1,
            },
            (b'.', Some(b'.')) => i += 2,
            (c, next) if c.is_ascii_digit() || c == b'.' && next.is_some_and(u8::is_ascii_digit) => match number(b, i) {
                (end, None) => i = end,
                (end, Some(what)) => return Some(LexError { what, start: i, end, number: true }),
            },
            (c, _) if ident_start(c) => {
                let end = ident_end(b, i);
                // A prefix (`E'..'`, `U&'..'`, `B'..'`, `X'..'`, `N'..'`) is part of the string.
                let quote = match (&b[i..end], b.get(end), b.get(end + 1)) {
                    ([b'e' | b'E' | b'b' | b'B' | b'x' | b'X' | b'n' | b'N'], Some(b'\''), _) => end,
                    ([b'u' | b'U'], Some(b'&'), Some(b'\'' | b'"')) => end + 1,
                    _ => {
                        i = end;
                        continue;
                    }
                };
                match quoted_end(b, quote, matches!(c, b'e' | b'E')) {
                    Some(end) => i = end,
                    None if b[quote] == b'"' => return open("unterminated quoted identifier", i),
                    None => return open("unterminated quoted string", i),
                }
            }
            _ => i += 1,
        }
    }
    None
}

/// The end of the `$tag$ ... $tag$` (the tag may be empty) that opens at `i`: `Some(None)` when it is not
/// closed, None when there is none.
pub(crate) fn dollar_quoted_end(sql: &str, i: usize) -> Option<Option<usize>> {
    let b = sql.as_bytes();
    if digit_at(b, i + 1) {
        return None;
    }
    let tag = b[i + 1..].iter().take_while(|&&c| ident_start(c) || c.is_ascii_digit()).count();
    let body = i + tag + 2;
    if b.get(body - 1) != Some(&b'$') {
        return None;
    }
    Some(sql.get(body..).and_then(|rest| rest.find(&sql[i..body])).map(|n| body + n + (body - i)))
}

/// The end of the (nesting) block comment that opens at `i`.
pub(crate) fn comment_end(b: &[u8], mut i: usize) -> Option<usize> {
    let mut depth = 0;
    loop {
        match (b.get(i)?, b.get(i + 1)) {
            (b'/', Some(b'*')) => {
                depth += 1;
                i += 2;
            }
            (b'*', Some(b'/')) => {
                depth -= 1;
                i += 2;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => i += 1,
        }
    }
}

/// The end of the string or identifier whose opening quote is at `i`.
pub(crate) fn quoted_end(b: &[u8], mut i: usize, escapes: bool) -> Option<usize> {
    let quote = b[i];
    i += 1;
    loop {
        match *b.get(i)? {
            b'\\' if escapes => i += 2,
            c if c == quote && b.get(i + 1) == Some(&quote) => i += 2,
            c if c == quote => return Some(i + 1),
            _ => i += 1,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn message(sql: &str) -> Option<String> {
        first_error(sql).map(|e| e.error(sql).message.clone())
    }

    /// The tokens are those of PostgreSQL 18's messages.
    #[test]
    fn letters_after_a_number_are_junk() {
        for junk in [
            "10s",
            "123abc",
            "0x1g",
            "0x0o",
            "0xG",
            "0b2",
            "0b0x",
            "0o8",
            "1b",
            "0.a",
            "0.0a",
            ".0a",
            "0.0e1a",
            "0.0e",
            "1e",
            "1Ea",
            "1e+",
            "0.0e+",
            "1e5_x",
            "1e-5x",
            "1e5$x",
            "100_",
            "100__000",
            "1_000._5",
            "1_000.5_",
            "1_000.5e_1",
            "1.FROM",
            "1a$b",
            "1é",
            "1_000$",
            "1_000$1",
            "1_000$$a$$",
            "1.5_0$a",
            ".5_0$",
            "1e5_0$",
            "1e+5_0$a",
        ] {
            for (before, after) in [("SELECT ", ""), ("SELECT 'é', a1, (", ") 'open"), ("", "/* open"), ("", "*2x")] {
                let sql = format!("{before}{junk}{after}");
                assert_eq!(message(&sql), Some(format!("trailing junk after numeric literal at or near \"{junk}\"")), "{sql}");
                assert_eq!(first_error(&sql).map(|e| e.start), Some(before.len()), "{sql}");
            }
        }
        // The message quotes one token.
        for (sql, token) in [("1_000_.5", "1_000_"), ("0.0e+a", "0.0e+"), ("a.5b", ".5b"), ("1..2x", "2x"), ("1x\"y\"", "1x")] {
            assert_eq!(message(sql), Some(format!("trailing junk after numeric literal at or near \"{token}\"")), "{sql}");
        }
    }

    #[test]
    fn prefixes_without_digits_and_letters_after_parameters() {
        for (sql, want) in [
            ("0x", "invalid hexadecimal integer at or near \"0x\""),
            ("0X_ + 1", "invalid hexadecimal integer at or near \"0X_\""),
            ("0o", "invalid octal integer at or near \"0o\""),
            ("0b", "invalid binary integer at or near \"0b\""),
            ("$1a", "trailing junk after parameter at or near \"$1a\""),
            ("$0_1", "trailing junk after parameter at or near \"$0_1\""),
        ] {
            assert_eq!(message(sql).as_deref(), Some(want), "{sql}");
        }
    }

    #[test]
    fn what_the_scanner_accepts() {
        for sql in [
            "1 1. .5 1.5 1e5 1.e5 1.5E-3 1e+5 1_000.5e0_1 0x1F 0XfF 0x_1 0b11 0b_1_0 0o17",
            "a[1..10] a1 a$1 _1_000 é1x t.a1b",
            "1$1 $1::int $1,$2 $ $a",
            "1$ 1_0.5$ 1_0.$ 1_0e+5$",
            "1\"a\" 1'a' 1/**/s 1--x\ns",
            "'10s' \"10s\" $$10s$$ $a$10s$$10s$a$ /* 10s /* 10s */ 10s */ -- 10s",
            r"E'\'10s' e'a''10s' U&'10s' U&'' B'1' x'1g' N'10s' 'a\'",
            "",
        ] {
            assert_eq!(first_error(sql), None, "{sql}");
        }
    }
}
