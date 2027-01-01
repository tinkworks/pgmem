//! `NOT VALID` in `CREATE TABLE`, which sqlparser takes only in `ALTER TABLE ... ADD`. A new table has no
//! rows to check, so PostgreSQL marks the constraint as validated: the words mean nothing, and are blanked
//! out before parsing. gram.y takes them only among the attributes at the end of a table constraint, and
//! refuses them there for the kinds that have an index.

use crate::is_keyword;
use pgmem_types::SqlError;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::tokenizer::{Location, Token, TokenWithSpan, Tokenizer};

/// A text whose `NOT VALID`s are blanked out, every other token where it was.
pub(crate) struct Blanked {
    pub text: String,
    /// PostgreSQL's error for the first one it refuses, if it refuses any.
    pub refused: Option<Refused>,
}

#[derive(Clone)]
pub(crate) struct Refused {
    pub error: SqlError,
    /// The position where the constraint's attributes start. They are read here, so only a syntax error
    /// before it comes before `error`.
    pub from: u32,
}

/// Blanks out the `NOT VALID`s of the constraints in `sql`'s `CREATE TABLE`s. `None` if there are none.
pub(crate) fn blank(sql: &str) -> Option<Blanked> {
    if !sql.to_ascii_lowercase().contains("valid") {
        return None;
    }
    let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    tokens.retain(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF));
    let mut found = Found::default();
    let mut k = 0;
    while k < tokens.len() {
        k = match elements(&tokens, k) {
            Some(open) => table(&tokens, open + 1, &mut found),
            None => k + 1,
        };
    }
    if found.pairs.is_empty() {
        return None;
    }
    let lines = crate::positions::line_starts(sql);
    let offset = |at: Location| -> Option<usize> {
        let line = lines.get(usize::try_from(at.line).ok()?.checked_sub(1)?)?;
        usize::try_from(*line).ok()?.checked_add(usize::try_from(at.column).ok()?.checked_sub(1)?)
    };
    let chars: Vec<char> = sql.chars().collect();
    let refused = found.refused.and_then(|(from, k, refusal)| {
        let t = tokens.get(k)?;
        let (start, end) = (offset(t.span.start)?, offset(t.span.end)?);
        let e = match refusal {
            Refusal::Syntax => {
                let written: String = chars.get(start..end)?.iter().collect();
                SqlError::syntax(format!("syntax error at or near \"{written}\""))
            }
            Refusal::Kind(what) => SqlError::feature_not_supported(format!("{what} constraints cannot be marked NOT VALID")),
        };
        let position = |offset: usize| u32::try_from(offset).ok()?.checked_add(1);
        Some(Refused { error: e.with_position(position(start)?), from: position(offset(tokens.get(from)?.span.start)?)? })
    });
    let mut text = chars;
    for k in found.pairs {
        for t in tokens.get(k..k + 2)? {
            text.get_mut(offset(t.span.start)?..offset(t.span.end)?)?.fill(' ');
        }
    }
    Some(Blanked { text: text.into_iter().collect(), refused })
}

enum Refusal {
    /// A syntax error at the token.
    Syntax,
    /// A kind of constraint that cannot be `NOT VALID`, whose attributes start at the token.
    Kind(&'static str),
}

#[derive(Default)]
struct Found {
    /// The `NOT` of each `NOT VALID` to blank out.
    pairs: Vec<usize>,
    /// The first refusal: where the attributes start, the token it is at, and why.
    refused: Option<(usize, usize, Refusal)>,
}

impl Found {
    fn refuse(&mut self, from: usize, at: usize, refusal: Refusal) {
        self.refused.get_or_insert((from, at, refusal));
    }
}

fn word(tokens: &[TokenWithSpan], k: usize, w: &str) -> bool {
    tokens.get(k).is_some_and(|t| is_keyword(&t.token, w))
}

fn words(tokens: &[TokenWithSpan], k: usize, all: &[&str]) -> bool {
    all.iter().enumerate().all(|(n, w)| word(tokens, k + n, w))
}

/// The parenthesis that opens the columns and constraints of the `CREATE TABLE` at `tokens[k]`.
fn elements(tokens: &[TokenWithSpan], k: usize) -> Option<usize> {
    if !word(tokens, k, "CREATE") {
        return None;
    }
    let mut n = k + 1;
    while ["GLOBAL", "LOCAL", "TEMP", "TEMPORARY", "UNLOGGED"].iter().any(|w| word(tokens, n, w)) {
        n += 1;
    }
    if !word(tokens, n, "TABLE") {
        return None;
    }
    // The table's name, and that of the type or the partitioned table it is made from.
    loop {
        n += 1;
        match &tokens.get(n)?.token {
            Token::LParen => return Some(n),
            Token::Period => {}
            Token::Word(_) if !word(tokens, n, "AS") && !word(tokens, n, "FOR") => {}
            _ => return None,
        }
    }
}

/// Reads the elements from `tokens[k]` on, up to the parenthesis that closes them, and returns the token
/// after it.
fn table(tokens: &[TokenWithSpan], mut k: usize, found: &mut Found) -> usize {
    loop {
        let start = k;
        let mut depth = 0usize;
        while let Some(t) = tokens.get(k) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen | Token::Comma if depth == 0 => break,
                Token::RParen => depth -= 1,
                Token::SemiColon => break,
                _ => {}
            }
            k += 1;
        }
        element(tokens, start, k, found);
        let comma = tokens.get(k).is_some_and(|t| t.token == Token::Comma);
        k += 1;
        if !comma {
            return k;
        }
    }
}

/// Looks for `NOT VALID` in the element `tokens[start..end]`.
fn element(tokens: &[TokenWithSpan], start: usize, end: usize, found: &mut Found) {
    let first = if word(tokens, start, "CONSTRAINT") { start + 2 } else { start };
    let opens = |k: usize| tokens.get(k).is_some_and(|t| t.token == Token::LParen);
    let refused = if word(tokens, first, "UNIQUE") {
        Some("UNIQUE")
    } else if words(tokens, first, &["PRIMARY", "KEY"]) {
        Some("PRIMARY KEY")
    } else if word(tokens, first, "EXCLUDE") && (opens(first + 1) || word(tokens, first + 1, "USING")) {
        Some("EXCLUDE")
    } else if word(tokens, first, "CHECK") || words(tokens, first, &["FOREIGN", "KEY"]) || words(tokens, first, &["NOT", "NULL"]) {
        None
    } else if word(tokens, start, "LIKE") {
        // `LIKE` takes only `INCLUDING` and `EXCLUDING`: PostgreSQL fails at the `NOT`.
        if let Some(k) = outside_parens(tokens, start + 1, end).into_iter().find(|&k| words(tokens, k, &["NOT", "VALID"])) {
            found.pairs.push(k);
            found.refuse(k, k, Refusal::Syntax);
        }
        return;
    } else {
        return column(tokens, start, end, found);
    };
    let outside = outside_parens(tokens, first, end);
    // The attributes follow what the constraint is about.
    let Some(about) = (if words(tokens, first, &["NOT", "NULL"]) {
        Some(first + 2)
    } else if word(tokens, first, "FOREIGN") {
        outside.iter().copied().find(|&k| word(tokens, k, "REFERENCES")).map(|k| k + 1)
    } else {
        outside.iter().copied().find(|&k| tokens[k].token == Token::RParen)
    }) else {
        return;
    };
    let Some(attributes) = outside.iter().copied().find(|&k| k > about && attribute(tokens, k).is_some()) else { return };
    let mut k = attributes;
    let before = found.pairs.len();
    while k < end
        && let Some(length) = attribute(tokens, k)
    {
        if words(tokens, k, &["NOT", "VALID"]) {
            found.pairs.push(k);
        }
        k += length;
    }
    if found.pairs.len() == before {
        return;
    }
    if k < end && begins_attribute(tokens, k) {
        found.refuse(attributes, k + 1, Refusal::Syntax);
    } else if let Some(what) = refused {
        found.refuse(attributes, attributes, Refusal::Kind(what));
    } else if k < end {
        found.refuse(attributes, k, Refusal::Syntax);
    }
}

/// A column's constraints have no `NOT VALID`: PostgreSQL takes its `NOT` for that of `NOT NULL`, and fails
/// at `VALID`.
fn column(tokens: &[TokenWithSpan], start: usize, end: usize, found: &mut Found) {
    // After the column's name and type.
    let mut nested = 0usize;
    for k in outside_parens(tokens, start + 2, end) {
        // A `DEFAULT` can be a bare `CASE ... END` or `ARRAY[...]`, with any expression inside: there
        // `NOT valid(1)` calls a function.
        if tokens[k].token == Token::LBracket || word(tokens, k, "CASE") {
            nested += 1;
        } else if tokens[k].token == Token::RBracket || word(tokens, k, "END") {
            nested = nested.saturating_sub(1);
        }
        // An expression or a condition goes there.
        let wanted = word(tokens, k - 1, "DEFAULT") || word(tokens, k - 1, "CHECK");
        if words(tokens, k, &["NOT", "VALID"]) && !wanted && nested == 0 {
            found.pairs.push(k);
            found.refuse(k, k + 1, Refusal::Syntax);
            return;
        }
    }
}

/// The tokens of `tokens[start..end]` outside parentheses, and the parentheses that close a group.
fn outside_parens(tokens: &[TokenWithSpan], start: usize, end: usize) -> Vec<usize> {
    let mut depth = 0usize;
    let mut outside = Vec::new();
    for (k, t) in tokens.iter().enumerate().take(end).skip(start) {
        match t.token {
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ => {}
        }
        if depth == 0 {
            outside.push(k);
        }
    }
    outside
}

/// How many tokens the constraint attribute at `tokens[k]` has (gram.y `ConstraintAttributeElem`).
fn attribute(tokens: &[TokenWithSpan], k: usize) -> Option<usize> {
    const ATTRIBUTES: &[&[&str]] = &[
        &["NOT", "DEFERRABLE"],
        &["DEFERRABLE"],
        &["INITIALLY", "IMMEDIATE"],
        &["INITIALLY", "DEFERRED"],
        &["NOT", "VALID"],
        &["NO", "INHERIT"],
        &["NOT", "ENFORCED"],
        &["ENFORCED"],
    ];
    ATTRIBUTES.iter().find(|a| words(tokens, k, a)).map(|a| a.len())
}

/// Whether `tokens[k]` is the first word of an attribute of two, so that PostgreSQL fails at the next token.
/// Its lexer makes another token of a `NOT` before `BETWEEN`, `IN`, `LIKE`, `ILIKE` or `SIMILAR`.
fn begins_attribute(tokens: &[TokenWithSpan], k: usize) -> bool {
    let operator = ["BETWEEN", "IN", "LIKE", "ILIKE", "SIMILAR"].iter().any(|w| word(tokens, k + 1, w));
    word(tokens, k, "NO") || word(tokens, k, "INITIALLY") || (word(tokens, k, "NOT") && !operator)
}
