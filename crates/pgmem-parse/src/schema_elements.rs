//! What PostgreSQL's grammar takes as an element of `CREATE SCHEMA` (gram.y `schema_stmt`): a `GRANT`, and a
//! `CREATE` of a table, view, index, sequence or trigger.

use crate::is_keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::{Token, TokenWithSpan};

/// The tokens from the parser's place on, without whitespace.
fn ahead<'p>(p: &'p Parser) -> impl Iterator<Item = &'p TokenWithSpan> + 'p {
    (p.index()..).map(|i| p.token_at(i)).filter(|t| !matches!(t.token, Token::Whitespace(_)))
}

/// Refuses the `CREATE` that comes next if it is not an element, at the token PostgreSQL's parser fails on.
pub(crate) fn check_create(p: &Parser) -> Result<(), ParserError> {
    match misfit(&mut ahead(p)) {
        Some(t) => p.expected("a schema element", t.clone()),
        None => Ok(()),
    }
}

/// The first token of the `CREATE` that `tokens` start with that cannot be there in an element.
fn misfit<'t>(tokens: &mut impl Iterator<Item = &'t TokenWithSpan>) -> Option<&'t TokenWithSpan> {
    let is = |t: &TokenWithSpan, words: &[&str]| words.iter().any(|w| is_keyword(&t.token, w));
    tokens.next()?;
    let mut t = tokens.next()?;
    let replace = is(t, &["OR"]);
    if replace {
        t = tokens.next()?;
        if !is(t, &["REPLACE"]) {
            return Some(t);
        }
        t = tokens.next()?;
    }
    if is(t, &["CONSTRAINT"]) {
        t = tokens.next()?;
        return (!is(t, &["TRIGGER"])).then_some(t);
    }
    if is(t, &["TRIGGER"]) {
        return None;
    }
    if is(t, &["UNIQUE"]) && !replace {
        t = tokens.next()?;
        return (!is(t, &["INDEX"])).then_some(t);
    }
    if is(t, &["INDEX"]) && !replace {
        return None;
    }
    if is(t, &["LOCAL", "GLOBAL"]) {
        t = tokens.next()?;
        if !is(t, &["TEMP", "TEMPORARY"]) {
            return Some(t);
        }
        t = tokens.next()?;
    } else if is(t, &["TEMP", "TEMPORARY", "UNLOGGED"]) {
        t = tokens.next()?;
    }
    if is(t, &["RECURSIVE"]) {
        t = tokens.next()?;
        return (!is(t, &["VIEW"])).then_some(t);
    }
    if is(t, &["VIEW"]) || is(t, &["SEQUENCE"]) && !replace {
        return None;
    }
    if is(t, &["TABLE"]) && !replace { table_misfit(tokens) } else { Some(t) }
}

/// The token after `CREATE TABLE` at which it turns out to be a `CREATE TABLE AS`, or to have no columns.
fn table_misfit<'t>(tokens: &mut impl Iterator<Item = &'t TokenWithSpan>) -> Option<&'t TokenWithSpan> {
    let mut t = tokens.next()?;
    if is_keyword(&t.token, "IF") {
        // `NOT EXISTS`.
        t = tokens.nth(2)?;
    }
    // The name.
    loop {
        if !matches!(t.token, Token::Word(_)) {
            return Some(t);
        }
        t = tokens.next()?;
        if t.token != Token::Period {
            break;
        }
        t = tokens.next()?;
    }
    if is_keyword(&t.token, "OF") || is_keyword(&t.token, "PARTITION") {
        return None;
    }
    if t.token != Token::LParen {
        return Some(t);
    }
    let mut depth = 1usize;
    // How many tokens of a column or constraint came before `t`, and whether the first is a word.
    let (mut nth, mut named) = (0usize, false);
    while depth > 0 {
        t = tokens.next()?;
        match t.token {
            Token::EOF => return None,
            // A name without a type, as in the column list of `CREATE TABLE AS`.
            Token::Comma | Token::RParen if depth == 1 && nth == 1 && named => return Some(t),
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ => {}
        }
        if depth == 1 && t.token == Token::Comma {
            nth = 0;
        } else {
            named = if nth == 0 { matches!(t.token, Token::Word(_)) } else { named };
            nth += 1;
        }
    }
    // No clause after the columns has an AS.
    let ends = |t: &TokenWithSpan| {
        matches!(t.token, Token::EOF | Token::SemiColon) || ["AS", "CREATE", "GRANT"].iter().any(|w| is_keyword(&t.token, w))
    };
    tokens.find(|t| ends(t)).filter(|t| is_keyword(&t.token, "AS"))
}
