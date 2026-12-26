//! Where the body of a routine is in the statement that defines it: errors in the body point into
//! the statement (Postgres' `function_parse_error_transpose`).

use crate::positions::line_starts;
use pgmem_types::InternalQuery;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};

fn tokens(sql: &str) -> Vec<TokenWithSpan> {
    let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().unwrap_or_default();
    tokens.retain(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF));
    tokens
}

/// The 0-based character offset of `at`, given where the lines start.
fn offset(lines: &[u32], at: Location) -> Option<u32> {
    let line = usize::try_from(at.line).ok()?.checked_sub(1)?;
    lines.get(line)?.checked_add(u32::try_from(at.column).ok()?.checked_sub(1)?)
}

/// The position in `sql` of the error in the routine body `body`.
pub(crate) fn position_in_statement(sql: &str, body: &InternalQuery) -> Option<u32> {
    let sent = tokens(sql);
    let lines = line_starts(sql);
    let into = body.position.checked_sub(1)?;
    for t in &sent {
        let start = offset(&lines, t.span.start)?;
        let inside = match &t.token {
            Token::DollarQuotedString(s) if s.value == body.query => {
                let tag = s.tag.as_ref().map_or(0, |t| t.chars().count());
                u32::try_from(tag).ok()?.checked_add(2)?.checked_add(into)?
            }
            Token::SingleQuotedString(s) if *s == body.query => {
                // A quote inside the literal is written twice.
                let quotes = s.chars().take(usize::try_from(into).ok()?).filter(|c| *c == '\'').count();
                1u32.checked_add(into)?.checked_add(u32::try_from(quotes).ok()?)?
            }
            _ => continue,
        };
        return start.checked_add(inside)?.checked_add(1);
    }
    // `RETURN expr` (kept as `SELECT expr`) and `BEGIN ATOMIC ... END`: the statement's own tokens.
    let own = tokens(&body.query);
    let own_lines = line_starts(&body.query);
    let failing = own.iter().position(|t| offset(&own_lines, t.span.start) == Some(into))?;
    let is = |t: &TokenWithSpan, w: &str| crate::is_keyword(&t.token, w);
    let run =
        |from: usize, own: &[TokenWithSpan]| own.iter().enumerate().all(|(i, t)| sent.get(from + i).is_some_and(|s| s.token == t.token));
    let found = (1..sent.len()).find_map(|k| {
        if is(&sent[k - 1], "ATOMIC") && run(k, &own) {
            return sent.get(k + failing);
        }
        if is(&sent[k - 1], "RETURN") && run(k, own.get(1..)?) {
            return sent.get(k + failing.checked_sub(1)?);
        }
        None
    })?;
    offset(&lines, found.span.start)?.checked_add(1)
}

/// The position in the PL/pgSQL source `source` of the error in `piece`, a statement of it.
pub fn position_of_piece(source: &str, piece: &InternalQuery) -> Option<u32> {
    let (sent, own) = (tokens(source), tokens(&piece.query));
    let (lines, own_lines) = (line_starts(source), line_starts(&piece.query));
    let into = piece.position.checked_sub(1)?;
    let run = |from: usize, own: &[TokenWithSpan]| {
        !own.is_empty() && own.iter().enumerate().all(|(i, t)| sent.get(from + i).is_some_and(|s| s.token == t.token))
    };
    // `PERFORM x` runs as `SELECT x`.
    let from = (0..sent.len())
        .find(|k| run(*k, &own) || crate::is_keyword(&sent[*k].token, "PERFORM") && own.len() > 1 && run(k + 1, &own[1..]))?;
    let at = match own.iter().position(|t| offset(&own_lines, t.span.start) == Some(into)) {
        Some(failing) => sent.get(from + failing)?.span.start,
        // The end of the piece: what follows it.
        None => sent.get(from + own.len())?.span.start,
    };
    offset(&lines, at)?.checked_add(1)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(sql: &str, query: &str, position: u32) -> Option<u32> {
        position_in_statement(sql, &InternalQuery { position, query: query.to_owned(), in_statement: true })
    }

    #[test]
    fn a_body_is_found_as_a_literal_whatever_its_quoting() {
        assert_eq!(at("CREATE FUNCTION f() AS 'SELECT nope'", "SELECT nope", 8), Some(32));
        assert_eq!(at("CREATE FUNCTION f() AS $$SELECT nope$$", "SELECT nope", 8), Some(33));
        assert_eq!(at("é $body$\nSELECT nope$body$", "\nSELECT nope", 9), Some(17));
        // Quotes before the error are doubled in the statement.
        assert_eq!(at("AS 'SELECT ''a'', nope'", "SELECT 'a', nope", 13), Some(19));
        assert_eq!(at("AS 'SELECT 1'", "SELECT nope", 8), None);
    }

    #[test]
    fn a_standard_body_is_found_by_its_tokens() {
        assert_eq!(at("CREATE FUNCTION f() RETURNS int RETURN a + nope", "SELECT a + nope", 12), Some(44));
        assert_eq!(at("CREATE FUNCTION f() BEGIN ATOMIC SELECT 1; SELECT nope; END", "SELECT 1 ; SELECT nope ; ", 19), Some(51));
    }
}
