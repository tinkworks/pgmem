//! The values of `SET name = ...` and `SET TIME ZONE ...`. PostgreSQL takes words, strings and numbers
//! there (`var_list`, `zone_value`), sqlparser any expression: what is none of them is refused first.

use crate::catalogddl::word_at;
use crate::positions::Positions;
use pgmem_types::SqlError;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, Tokenizer};

/// What a refused value's error expected.
const EXPECTED: &str = "a SET value";
/// The same where PostgreSQL takes the `N` of `N'...'` as the value (a word), and fails at the string after it.
const EXPECTED_AFTER_N: &str = "a SET value, not a national string";
/// The same for an interval whose unit no time zone has: PostgreSQL's message.
const ZONE_UNITS: &str = "time zone interval must be HOUR or HOUR TO MINUTE";

/// The units of an interval (`opt_interval`), each with those that can follow its `TO`.
const UNITS: &[(&str, &[&str])] = &[
    ("YEAR", &["MONTH"]),
    ("MONTH", &[]),
    ("DAY", &["HOUR", "MINUTE", "SECOND"]),
    ("HOUR", &["MINUTE", "SECOND"]),
    ("MINUTE", &["SECOND"]),
    ("SECOND", &[]),
];

/// Keywords that can name a type or a function, and so be a `SET` value, though not a column.
const TYPE_FUNC_NAMES: &[&str] = &[
    "authorization",
    "binary",
    "collation",
    "concurrently",
    "cross",
    "current_schema",
    "freeze",
    "full",
    "ilike",
    "inner",
    "is",
    "isnull",
    "join",
    "left",
    "like",
    "natural",
    "notnull",
    "outer",
    "overlaps",
    "right",
    "similar",
    "tablesample",
    "verbose",
];

/// Fails at the first token PostgreSQL's grammar doesn't take in the values of the `SET` at the parser's
/// position, where it leaves the parser unless it fails. Every other statement and form of `SET` is left alone.
pub(crate) fn check(p: &mut Parser) -> Result<(), ParserError> {
    if !word_at(p, 0, "SET") {
        return Ok(());
    }
    let scoped = (word_at(p, 1, "LOCAL") || word_at(p, 1, "SESSION")) && matches!(p.peek_nth_token(2).token, Token::Word(_));
    let name = if scoped { 2 } else { 1 };
    if word_at(p, name, "TIME") && word_at(p, name + 1, "ZONE") {
        let end = zone(p, name + 2)?;
        return if ends(p, end) { Ok(()) } else { refuse(p, end) };
    }
    let mut n = name + 1;
    while p.peek_nth_token(n).token == Token::Period {
        n += 2;
    }
    if p.peek_nth_token(n).token != Token::Eq && !word_at(p, n, "TO") {
        // sqlparser takes `SET TIMEZONE value` too.
        return if word_at(p, name, "TIMEZONE") && !word_at(p, n, "FROM") { refuse(p, n) } else { Ok(()) };
    }
    n += 1;
    if word_at(p, n, "DEFAULT") {
        return if ends(p, n + 1) { Ok(()) } else { refuse(p, n + 1) };
    }
    // Peeking counts from the parser's position: it goes along, or a long list takes quadratic time.
    let mut taken = 0usize;
    loop {
        n = value(p, n)?;
        if ends(p, n) {
            break;
        }
        if p.peek_nth_token(n).token != Token::Comma {
            return refuse(p, n);
        }
        for _ in 0..=n {
            p.next_token();
        }
        taken += n + 1;
        n = 0;
    }
    for _ in 0..taken {
        p.prev_token();
    }
    Ok(())
}

/// Whether the sqlparser error `text` is [`check`]'s: an error of the grammar, so `SET` isn't taken as a
/// statement pgmem doesn't model.
pub(crate) fn refused(text: &str) -> bool {
    expected(text, EXPECTED) || expected(text, ZONE_UNITS)
}

fn expected(text: &str, what: &str) -> bool {
    text.split_once("Expected: ").is_some_and(|(_, rest)| rest.starts_with(what))
}

/// PostgreSQL's error for [`check`]'s `text`, which names the token as it is written in `sql`. `None` for
/// another error, and at the end of the input.
pub(crate) fn error(text: &str, sql: &str, positions: &Positions) -> Option<SqlError> {
    if !refused(text) {
        return None;
    }
    let at = crate::error_location(text)?;
    let position = positions.at(at);
    let (message, position) = if expected(text, ZONE_UNITS) {
        (ZONE_UNITS.to_owned(), position)
    } else {
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
        let token = tokens.iter().find(|t| t.span.start == at && t.token != Token::EOF)?;
        let written = crate::positions::written(sql, token.span)?;
        let (near, position) = match token.token {
            Token::NationalStringLiteral(_) if expected(text, EXPECTED_AFTER_N) => {
                (written.get(1..)?.to_owned(), position.map(|p| p.saturating_add(1)))
            }
            Token::NationalStringLiteral(_) => (written.get(..1)?.to_owned(), position),
            _ => (written, position),
        };
        (format!("syntax error at or near \"{near}\""), position)
    };
    let e = SqlError::syntax(message);
    Some(match position {
        Some(p) => e.with_position(p),
        None => e,
    })
}

fn refuse<T>(p: &Parser, n: usize) -> Result<T, ParserError> {
    p.expected(EXPECTED, p.peek_nth_token(n))
}

fn ends(p: &Parser, n: usize) -> bool {
    matches!(p.peek_nth_token(n).token, Token::EOF | Token::SemiColon)
}

fn is_string(t: &Token) -> bool {
    matches!(
        t,
        Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::UnicodeStringLiteral(_) | Token::DollarQuotedString(_)
    )
}

/// `var_value` at token `n`: the token after it.
fn value(p: &Parser, n: usize) -> Result<usize, ParserError> {
    match p.peek_nth_token(n).token {
        Token::Word(w) if w.quote_style.is_none() => {
            let word = w.value.to_ascii_lowercase();
            let taken = ["true", "false", "on"].contains(&word.as_str()) || TYPE_FUNC_NAMES.contains(&word.as_str());
            if word == "default" || crate::colid_rejected(&word) && !taken { refuse(p, n) } else { Ok(n + 1) }
        }
        Token::Word(_) => Ok(n + 1),
        t if is_string(&t) => Ok(n + 1),
        Token::NationalStringLiteral(_) => p.expected(EXPECTED_AFTER_N, p.peek_nth_token(n)),
        _ => number(p, n),
    }
}

/// `NumericOnly` at token `n`: the token after it.
fn number(p: &Parser, n: usize) -> Result<usize, ParserError> {
    let digits = if matches!(p.peek_nth_token(n).token, Token::Plus | Token::Minus) { n + 1 } else { n };
    if matches!(p.peek_nth_token(digits).token, Token::Number(..)) { Ok(digits + 1) } else { refuse(p, digits) }
}

/// `Iconst` and the closing parenthesis at token `n`: the token after them.
fn precision(p: &Parser, n: usize) -> Result<usize, ParserError> {
    if !matches!(p.peek_nth_token(n).token, Token::Number(d, _) if crate::set_number(&d, false).parse::<i32>().is_ok()) {
        return refuse(p, n);
    }
    if p.peek_nth_token(n + 1).token == Token::RParen { Ok(n + 2) } else { refuse(p, n + 1) }
}

/// `zone_value` at token `n`: the token after it. Its word is an `IDENT`, which no keyword is.
fn zone(p: &Parser, n: usize) -> Result<usize, ParserError> {
    if word_at(p, n, "INTERVAL") {
        return zone_interval(p, n + 1);
    }
    match p.peek_nth_token(n).token {
        Token::Word(w) if w.quote_style.is_none() => {
            let word = w.value.to_ascii_lowercase();
            let keyword = || crate::KEYWORDS.lines().any(|l| l.split('\t').next() == Some(word.as_str()));
            if word != "default" && word != "local" && keyword() { refuse(p, n) } else { Ok(n + 1) }
        }
        Token::NationalStringLiteral(_) => refuse(p, n),
        _ => value(p, n),
    }
}

/// The rest of a `zone_value` after `INTERVAL`, at token `n`: the token after it.
fn zone_interval(p: &Parser, n: usize) -> Result<usize, ParserError> {
    let has_precision = p.peek_nth_token(n).token == Token::LParen;
    let string = if has_precision { precision(p, n + 1)? } else { n };
    if !is_string(&p.peek_nth_token(string).token) {
        return refuse(p, string);
    }
    let first = string + 1;
    let unit = UNITS.iter().find(|(unit, _)| word_at(p, first, unit));
    let (Some((unit, ends)), false) = (unit, has_precision) else { return Ok(first) };
    let (mut last, mut n) = (*unit, first + 1);
    if !ends.is_empty() && word_at(p, n, "TO") {
        let Some(end) = ends.iter().find(|end| word_at(p, n + 1, end)) else { return refuse(p, n + 1) };
        (last, n) = (*end, n + 2);
    }
    if last == "SECOND" && p.peek_nth_token(n).token == Token::LParen {
        n = precision(p, n + 1)?;
    }
    // PostgreSQL takes MINUTE too, whatever its message says.
    if [*unit, last].iter().all(|u| ["HOUR", "MINUTE"].contains(u)) { Ok(n) } else { p.expected(ZONE_UNITS, p.peek_nth_token(first)) }
}
