//! `tsvector`: lexemes with their positions and weights (`tsvector.c`, `tsvector_parser.c`).

use crate::{SqlError, SqlResult, code};
use std::cmp::Ordering;

/// The most bytes a lexeme has (`MAXSTRLEN`).
pub const MAX_LEXEME: usize = (1 << 11) - 1;
/// The most bytes a vector's lexemes and positions take (`MAXSTRPOS`).
pub const MAX_BYTES: usize = (1 << 20) - 1;
/// Positions are below this (`MAXENTRYPOS`); larger ones are stored as the last one.
pub const MAX_POSITION: u16 = 1 << 14;
/// The most positions a lexeme keeps (`MAXNUMPOS`).
pub const MAX_POSITIONS: usize = 256;

const PROTOCOL_VIOLATION: &str = "08P01";

/// A position (14 bits) and its weight (2 bits: 0 is `D`, 3 is `A`), as Postgres stores them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Position(pub u16);

impl Position {
    /// Positions past the last one become it (`LIMITPOS`).
    pub fn new(pos: usize, weight: u8) -> Position {
        let last = MAX_POSITION - 1;
        Position((u16::from(weight & 3) << 14) | u16::try_from(pos).map_or(last, |p| p.min(last)))
    }

    pub fn pos(self) -> u16 {
        self.0 & (MAX_POSITION - 1)
    }

    pub fn weight(self) -> u8 {
        (self.0 >> 14) as u8
    }

    #[must_use]
    pub fn with_weight(self, weight: u8) -> Position {
        Position(self.pos() | (u16::from(weight & 3) << 14))
    }
}

/// A lexeme and where it occurs (nowhere in a stripped vector).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Lexeme {
    pub word: String,
    pub positions: Vec<Position>,
}

/// A vector: its lexemes in bytewise order, each once.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TsVector(pub Vec<Lexeme>);

/// The weight a letter stands for (`A` is 3).
pub fn weight_of(c: char) -> Option<u8> {
    match c.to_ascii_uppercase() {
        'A' => Some(3),
        'B' => Some(2),
        'C' => Some(1),
        'D' => Some(0),
        _ => None,
    }
}

/// C's `isspace` on a character of a UTF-8 string.
pub(crate) fn is_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r' | '\x0b' | '\x0c')
}

/// What [`Tokens`] parses for (the `P_TSV_*` flags).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenMode {
    Vector,
    Query,
    WebQuery,
}

/// The lexeme tokenizer `tsvector` and `tsquery` input share (`gettoken_tsvector`).
pub(crate) struct Tokens<'a> {
    /// The whole input, for messages.
    pub input: &'a str,
    pub chars: &'a [char],
    pub at: usize,
    pub mode: TokenMode,
}

pub(crate) struct Token {
    pub word: String,
    pub positions: Vec<Position>,
}

/// The characters that delimit the operands of a query (`ISOPERATOR`).
pub(crate) fn is_operator(c: char) -> bool {
    matches!(c, '!' | '&' | '|' | '(' | ')' | '<')
}

enum State {
    Word,
    EndWord,
    /// After a backslash: the next character as it is, then back into a quoted word or not.
    Escaped {
        quoted: bool,
    },
    Quoted,
    /// After a quote inside a quoted word: its end, or half of a doubled quote.
    AfterQuote,
    PositionInfo,
    Position,
    PositionDelimiter,
}

impl Tokens<'_> {
    fn syntax_error(&self) -> SqlError {
        let ty = if self.mode == TokenMode::Vector { "tsvector" } else { "tsquery" };
        SqlError::syntax(format!("syntax error in {ty}: \"{}\"", self.input))
    }

    /// `atoi` at the current character.
    fn number(&self) -> usize {
        self.chars[self.at..].iter().map_while(|c| c.to_digit(10)).fold(0usize, |n, d| n.saturating_mul(10).saturating_add(d as usize))
    }

    /// The next token, or `None` at the end of the input.
    pub fn next(&mut self) -> SqlResult<Option<Token>> {
        let web = self.mode == TokenMode::WebQuery;
        let query = self.mode != TokenMode::Vector;
        let mut word = String::new();
        let mut positions: Vec<Position> = Vec::new();
        let mut state = State::Word;
        loop {
            let c = self.chars.get(self.at).copied();
            let ends_word = c.is_none_or(|c| is_space(c) || (query && is_operator(c)) || (web && c == '"'));
            match state {
                State::Word => match c {
                    None => return Ok(None),
                    Some('\'') if !web => state = State::Quoted,
                    Some('\\') if !web => state = State::Escaped { quoted: false },
                    Some(c) if is_space(c) => {}
                    Some(_) if ends_word => return Err(self.syntax_error()),
                    Some(c) => {
                        word.push(c);
                        state = State::EndWord;
                    }
                },
                State::Escaped { quoted } => match c {
                    None => return Err(SqlError::syntax(format!("there is no escaped character: \"{}\"", self.input))),
                    Some(c) => {
                        word.push(c);
                        state = if quoted { State::Quoted } else { State::EndWord };
                    }
                },
                State::EndWord => match c {
                    Some('\\') if !web => state = State::Escaped { quoted: false },
                    _ if ends_word => return Ok(Some(Token { word, positions })),
                    Some(':') if query => return Ok(Some(Token { word, positions })),
                    Some(':') => state = State::Position,
                    Some(c) => word.push(c),
                    None => {}
                },
                State::Quoted => match c {
                    Some('\'') => state = State::AfterQuote,
                    Some('\\') => state = State::Escaped { quoted: true },
                    None => return Err(self.syntax_error()),
                    Some(c) => word.push(c),
                },
                State::AfterQuote => {
                    if c == Some('\'') {
                        word.push('\'');
                        state = State::Quoted;
                    } else if word.is_empty() {
                        return Err(self.syntax_error());
                    } else if query {
                        return Ok(Some(Token { word, positions }));
                    } else {
                        state = State::PositionInfo;
                        continue;
                    }
                }
                State::PositionInfo => {
                    if c != Some(':') {
                        return Ok(Some(Token { word, positions }));
                    }
                    state = State::Position;
                }
                State::Position => {
                    if !c.is_some_and(|c| c.is_ascii_digit()) {
                        return Err(self.syntax_error());
                    }
                    let p = Position::new(self.number(), 0);
                    if p.pos() == 0 {
                        return Err(SqlError::syntax(format!("wrong position info in tsvector: \"{}\"", self.input)));
                    }
                    positions.push(p);
                    state = State::PositionDelimiter;
                }
                State::PositionDelimiter => match c {
                    Some(',') => state = State::Position,
                    None => return Ok(Some(Token { word, positions })),
                    Some(c) if is_space(c) => return Ok(Some(Token { word, positions })),
                    Some(c) if c.is_ascii_digit() => {}
                    Some(c) => {
                        let weight = if c == '*' { Some(3) } else { weight_of(c) };
                        match (weight, positions.last_mut()) {
                            (Some(w), Some(p)) if p.weight() == 0 => *p = p.with_weight(w),
                            _ => return Err(self.syntax_error()),
                        }
                    }
                },
            }
            self.at += 1;
        }
    }
}

/// Sorts positions and drops repeated ones, keeping the highest weight (`uniquePos`).
fn unique_positions(mut positions: Vec<Position>) -> Vec<Position> {
    if positions.len() <= 1 {
        return positions;
    }
    positions.sort_by_key(|p| p.pos());
    let mut out: Vec<Position> = Vec::with_capacity(positions.len());
    for p in positions {
        match out.last_mut() {
            Some(last) if last.pos() == p.pos() => *last = last.with_weight(last.weight().max(p.weight())),
            _ => {
                out.push(p);
                // Full once a later position is the last possible one, or the most kept.
                if out.len() > 1 && (out.len() >= MAX_POSITIONS || p.pos() == MAX_POSITION - 1) {
                    break;
                }
            }
        }
    }
    out
}

pub(crate) fn too_long(bytes: usize) -> SqlError {
    SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("string is too long for tsvector ({bytes} bytes, max {MAX_BYTES} bytes)"))
}

/// Refuses a lexeme that is too long to store.
pub fn check_length(word: &str) -> SqlResult<()> {
    if word.len() <= MAX_LEXEME {
        return Ok(());
    }
    let message = format!("word is too long ({} bytes, max {MAX_LEXEME} bytes)", word.len());
    Err(SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, message))
}

impl TsVector {
    /// A vector of lexemes in any order; the positions of a repeated one are joined.
    pub fn from_lexemes(mut lexemes: Vec<Lexeme>) -> SqlResult<TsVector> {
        lexemes.sort_by(|a, b| a.word.as_bytes().cmp(b.word.as_bytes()));
        let mut out: Vec<Lexeme> = Vec::with_capacity(lexemes.len());
        for l in lexemes {
            match out.last_mut() {
                Some(last) if last.word == l.word => last.positions.extend(l.positions),
                _ => out.push(l),
            }
        }
        for l in &mut out {
            l.positions = unique_positions(std::mem::take(&mut l.positions));
        }
        TsVector(out).checked()
    }

    /// The vector, unless it is larger than Postgres can store.
    pub fn checked(self) -> SqlResult<TsVector> {
        let bytes = self.data_size();
        if bytes > MAX_BYTES { Err(too_long(bytes)) } else { Ok(self) }
    }

    /// `tsvectorin`.
    pub fn parse(s: &str) -> SqlResult<TsVector> {
        let chars: Vec<char> = s.chars().collect();
        let mut tokens = Tokens { input: s, chars: &chars, at: 0, mode: TokenMode::Vector };
        let mut lexemes = Vec::new();
        let mut bytes = 0;
        while let Some(Token { word, positions }) = tokens.next()? {
            check_length(&word)?;
            if bytes > MAX_BYTES {
                return Err(too_long(bytes));
            }
            bytes += word.len();
            lexemes.push(Lexeme { word, positions });
        }
        TsVector::from_lexemes(lexemes)
    }

    /// The bytes Postgres stores the lexemes and positions in: positions are 2-byte aligned.
    fn data_size(&self) -> usize {
        self.0.iter().fold(0, |at, l| {
            let end = at + l.word.len();
            if l.positions.is_empty() { end } else { end.next_multiple_of(2) + 2 + 2 * l.positions.len() }
        })
    }

    /// The index of a lexeme.
    pub fn find(&self, word: &str) -> Option<usize> {
        self.0.binary_search_by(|l| l.word.as_bytes().cmp(word.as_bytes())).ok()
    }

    /// The btree order (`silly_cmp_tsvector`): by stored size, then by contents.
    pub fn total_cmp(&self, other: &TsVector) -> Ordering {
        let size = |v: &TsVector| 4 * v.0.len() + v.data_size();
        let by_size = size(self).cmp(&size(other)).then(self.0.len().cmp(&other.0.len()));
        if by_size.is_ne() {
            return by_size;
        }
        for (a, b) in self.0.iter().zip(&other.0) {
            let (p, q) = (&a.positions, &b.positions);
            // More positions sort first, and so do higher ones.
            let order = q
                .is_empty()
                .cmp(&p.is_empty())
                .reverse()
                .then_with(|| a.word.as_bytes().cmp(b.word.as_bytes()))
                .then_with(|| q.len().cmp(&p.len()))
                .then_with(|| {
                    let differ = p.iter().zip(q).find(|(x, y)| x != y);
                    differ.map_or(Ordering::Equal, |(x, y)| y.pos().cmp(&x.pos()).then(y.weight().cmp(&x.weight())))
                });
            if order.is_ne() {
                return order;
            }
        }
        Ordering::Equal
    }

    /// `tsvectorsend`.
    pub fn to_binary(&self) -> Vec<u8> {
        let mut out = u32::try_from(self.0.len()).unwrap_or(u32::MAX).to_be_bytes().to_vec();
        for l in &self.0 {
            out.extend_from_slice(l.word.as_bytes());
            out.push(0);
            out.extend_from_slice(&u16::try_from(l.positions.len()).unwrap_or(u16::MAX).to_be_bytes());
            for p in &l.positions {
                out.extend_from_slice(&p.0.to_be_bytes());
            }
        }
        out
    }

    /// `tsvectorrecv`.
    pub fn from_binary(bytes: &[u8]) -> SqlResult<TsVector> {
        let mut r = Reader(bytes);
        let count = r.u32()?;
        // No lexeme is empty, so there cannot be more of them than bytes.
        if usize::try_from(count).map_or(true, |n| n > MAX_BYTES) {
            return Err(SqlError::internal("invalid size of tsvector"));
        }
        let mut lexemes: Vec<Lexeme> = Vec::new();
        for _ in 0..count {
            let word = r.string()?;
            let npos = usize::from(r.u16()?);
            if word.is_empty() {
                return Err(SqlError::internal("invalid tsvector: empty lexeme"));
            }
            if word.len() > MAX_LEXEME {
                return Err(SqlError::internal("invalid tsvector: lexeme too long"));
            }
            if npos > MAX_POSITIONS {
                return Err(SqlError::internal("unexpected number of tsvector positions"));
            }
            let mut positions: Vec<Position> = Vec::with_capacity(npos);
            for _ in 0..npos {
                let p = Position(r.u16()?);
                if positions.last().is_some_and(|last| p.pos() <= last.pos()) {
                    return Err(SqlError::internal("position information is misordered"));
                }
                positions.push(p);
            }
            lexemes.push(Lexeme { word, positions });
        }
        r.end()?;
        if TsVector(lexemes.clone()).data_size() > MAX_BYTES {
            return Err(SqlError::internal("invalid tsvector: maximum total lexeme length exceeded"));
        }
        TsVector::from_lexemes(lexemes)
    }
}

/// Reads the fields of a binary value (`pq_getmsg*`).
pub(crate) struct Reader<'a>(pub &'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> SqlResult<[u8; N]> {
        let (head, rest) =
            self.0.split_first_chunk::<N>().ok_or_else(|| SqlError::new(PROTOCOL_VIOLATION, "insufficient data left in message"))?;
        self.0 = rest;
        Ok(*head)
    }

    pub fn u8(&mut self) -> SqlResult<u8> {
        self.take::<1>().map(|[b]| b)
    }

    pub fn u16(&mut self) -> SqlResult<u16> {
        self.take().map(u16::from_be_bytes)
    }

    pub fn u32(&mut self) -> SqlResult<u32> {
        self.take().map(u32::from_be_bytes)
    }

    /// A string that ends with a NUL.
    pub fn string(&mut self) -> SqlResult<String> {
        let end = self.0.iter().position(|b| *b == 0).ok_or_else(|| SqlError::new(PROTOCOL_VIOLATION, "invalid string in message"))?;
        let s = std::str::from_utf8(&self.0[..end])
            .map_err(|_| SqlError::new("22021", "invalid byte sequence for encoding \"UTF8\""))?
            .to_owned();
        self.0 = &self.0[end + 1..];
        Ok(s)
    }

    pub fn end(&self) -> SqlResult<()> {
        if self.0.is_empty() { Ok(()) } else { Err(SqlError::new(code::INVALID_BINARY_REPRESENTATION, "incorrect binary data format")) }
    }
}

/// Writes a lexeme in quotes, with quotes and backslashes doubled.
pub(crate) fn write_quoted(f: &mut impl std::fmt::Write, word: &str) -> std::fmt::Result {
    f.write_char('\'')?;
    for c in word.chars() {
        if matches!(c, '\'' | '\\') {
            f.write_char(c)?;
        }
        f.write_char(c)?;
    }
    f.write_char('\'')
}

/// `tsvectorout`.
impl std::fmt::Display for TsVector {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        for (i, l) in self.0.iter().enumerate() {
            if i > 0 {
                f.write_str(" ")?;
            }
            write_quoted(f, &l.word)?;
            for (j, p) in l.positions.iter().enumerate() {
                f.write_str(if j == 0 { ":" } else { "," })?;
                write!(f, "{}{}", p.pos(), ["", "C", "B", "A"][usize::from(p.weight())])?;
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn round(s: &str) -> String {
        TsVector::parse(s).map_or_else(|e| e.message.to_string(), |v| v.to_string())
    }

    // The outputs are PostgreSQL 18's.
    #[test]
    fn input_and_output() {
        for (input, output) in [
            ("a fat cat", "'a' 'cat' 'fat'"),
            ("", ""),
            ("a:1 a:5B,3 a:3A", "'a':1,3A,5B"),
            ("'it''s' 'a\\\\b' x\\'y", "'a\\\\b' 'it''s' 'x''y'"),
            ("a:99999", "'a':16383"),
            ("a:0", "wrong position info in tsvector: \"a:0\""),
            ("a:", "syntax error in tsvector: \"a:\""),
            ("a:1AB", "syntax error in tsvector: \"a:1AB\""),
            ("''", "syntax error in tsvector: \"''\""),
            ("'a", "syntax error in tsvector: \"'a\""),
            ("a\\", "there is no escaped character: \"a\\\""),
            ("a:1*,2d", "'a':1A,2"),
            ("a&b", "'a&b'"),
        ] {
            assert_eq!(round(input), output, "{input}");
        }
    }

    #[test]
    fn binary_round_trip() {
        let v = TsVector::parse("a:1A,2 b 'c d':3C").expect("parse");
        let b = v.to_binary();
        assert_eq!(TsVector::from_binary(&b).expect("decode"), v);
        for n in 0..b.len() {
            assert!(TsVector::from_binary(&b[..n]).is_err(), "{n}");
        }
    }
}
