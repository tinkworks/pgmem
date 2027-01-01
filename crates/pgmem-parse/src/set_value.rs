//! The values of `SET name = ...` and `SET TIME ZONE ...`. PostgreSQL takes words, strings and numbers
//! there (`var_list`, `zone_value`), sqlparser any expression: what is none of them is refused first.

use crate::catalogddl::word_at;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

/// What a refused value's error expected: it is an error of the grammar, so `SET` isn't taken as a statement
/// pgmem doesn't model.
pub(crate) const EXPECTED: &str = "a SET value";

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
        _ => number(p, n),
    }
}

/// `NumericOnly` at token `n`: the token after it.
fn number(p: &Parser, n: usize) -> Result<usize, ParserError> {
    let digits = if matches!(p.peek_nth_token(n).token, Token::Plus | Token::Minus) { n + 1 } else { n };
    if matches!(p.peek_nth_token(digits).token, Token::Number(..)) { Ok(digits + 1) } else { refuse(p, digits) }
}

/// `zone_value` at token `n`: the token after it.
fn zone(p: &Parser, n: usize) -> Result<usize, ParserError> {
    if !word_at(p, n, "INTERVAL") {
        return if word_at(p, n, "DEFAULT") { Ok(n + 1) } else { value(p, n) };
    }
    let mut n = n + 1;
    if p.peek_nth_token(n).token == Token::LParen {
        n = number(p, n + 1)?;
        if p.peek_nth_token(n).token != Token::RParen {
            return refuse(p, n);
        }
        n += 1;
    }
    if !is_string(&p.peek_nth_token(n).token) {
        return refuse(p, n);
    }
    n += 1;
    while ["YEAR", "MONTH", "DAY", "HOUR", "MINUTE", "SECOND", "TO"].iter().any(|w| word_at(p, n, w)) {
        n += 1;
    }
    Ok(n)
}
