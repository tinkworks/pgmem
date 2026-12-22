//! Tokens back to SQL text. sqlparser's `Display` of a token prints what the token holds, not
//! how it was written: `'it''s'` holds `it's` and prints as `'it's'`, and `E'a\\b'` prints as
//! `E'a\b'`. The rewrites in this crate put a statement's tokens together again and parse the
//! result, so they write each token with [`token_sql`].

use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Token, Tokenizer};

/// `t` as SQL text that reads as the same token.
pub fn token_sql(t: &Token) -> String {
    let doubled = |s: &str| s.replace('\'', "''");
    let escaped = |s: &str| s.replace('\\', "\\\\").replace('\'', "''");
    match t {
        Token::SingleQuotedString(s) => format!("'{}'", doubled(s)),
        Token::NationalStringLiteral(s) => format!("N'{}'", doubled(s)),
        Token::SingleQuotedByteStringLiteral(s) => format!("B'{}'", doubled(s)),
        Token::HexStringLiteral(s) => format!("X'{}'", doubled(s)),
        Token::EscapedStringLiteral(s) => format!("E'{}'", escaped(s)),
        Token::UnicodeStringLiteral(s) => format!("U&'{}'", escaped(s)),
        Token::Word(w) if w.quote_style == Some('"') => format!("\"{}\"", w.value.replace('"', "\"\"")),
        other => other.to_string(),
    }
}

/// [`token_sql`] of each of `tokens`, joined as they are (whitespace is a token too).
pub fn tokens_sql<'a>(tokens: impl IntoIterator<Item = &'a Token>) -> String {
    tokens.into_iter().map(token_sql).collect()
}

/// The statements of `sql`, split at the semicolons outside strings, quoted names, dollar
/// quotes and comments: each from its first to its last token, empty ones left out. `None`
/// when `sql` has something unterminated.
pub(crate) fn split_statements(sql: &str) -> Option<Vec<&str>> {
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    let lines = crate::positions::line_starts(sql);
    // The byte each character starts at, and the end of the text.
    let bytes: Vec<usize> = sql.char_indices().map(|(i, _)| i).chain([sql.len()]).collect();
    let byte_of = |at: sqlparser::tokenizer::Location| -> Option<usize> {
        let line = lines.get(usize::try_from(at.line).ok()?.checked_sub(1)?)?;
        bytes.get(usize::try_from(*line).ok()?.checked_add(usize::try_from(at.column).ok()?.checked_sub(1)?)?).copied()
    };
    let mut out = Vec::new();
    let mut piece: Option<(usize, usize)> = None;
    for t in &tokens {
        match &t.token {
            Token::Whitespace(_) | Token::EOF => {}
            Token::SemiColon => out.extend(piece.take().and_then(|(a, b)| sql.get(a..b))),
            _ => {
                let (start, end) = (byte_of(t.span.start)?, byte_of(t.span.end)?);
                piece = Some((piece.map_or(start, |(a, _)| a), end));
            }
        }
    }
    out.extend(piece.and_then(|(a, b)| sql.get(a..b)));
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(sql: &str) -> Vec<Token> {
        Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().unwrap_or_else(|e| panic!("{sql}: {e}"))
    }

    /// Every kind of token reads back as itself.
    #[test]
    fn tokens_survive_being_written_and_read_again() {
        for sql in [
            "'it''s'",
            "''''",
            "''",
            "'a''''b'",
            r"'back\slash'",
            r"E'a\\nb'",
            r"E'\'' ",
            r"E'\n\t'",
            r"E'it''s \\'",
            r"U&'\0061''b'",
            r"U&'a\\b'",
            "N'it''s'",
            "B'101'",
            "X'1F'",
            "$$it's; \"$$",
            "$tag$ $$ ' $tag$",
            "\"a\"\"b\"",
            "\"a\"\"\"\"b\"",
            "\"it's; \"",
            "/* it's /* ; */ */ 1",
            "a->>'b''c' @> $1 :: text[1]",
            "1.50e3, .5, 0x1F",
        ] {
            let before = tokens(sql);
            let text = tokens_sql(&before);
            assert_eq!(tokens(&text), before, "{sql} written as {text}");
        }
    }

    #[test]
    fn statements_split_only_at_their_semicolons() {
        for (sql, want) in [
            ("SET a = 1; SET b = 2;", vec!["SET a = 1", "SET b = 2"]),
            (";; ;", vec![]),
            ("SELECT 'it''s; x'; B", vec!["SELECT 'it''s; x'", "B"]),
            (r"SELECT E'\'; x'; B", vec![r"SELECT E'\'; x'", "B"]),
            ("SELECT $$;'$$, $a$;$$;$a$; B", vec!["SELECT $$;'$$, $a$;$$;$a$", "B"]),
            ("SELECT \"a;\"\";\" -- it's; \n; /* ; ' /* ; */ */ B /* c */", vec!["SELECT \"a;\"\";\"", "B"]),
            ("SELECT 'é;ü'\n, 'x'; \u{e9}t\u{e9}", vec!["SELECT 'é;ü'\n, 'x'", "été"]),
        ] {
            assert_eq!(split_statements(sql), Some(want), "{sql}");
        }
        assert_eq!(split_statements("SET a = 'x; B"), None);
        assert_eq!(split_statements("SET a = $$x; B"), None);
    }
}
