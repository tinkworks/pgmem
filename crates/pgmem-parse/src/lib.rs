//! SQL text → [`pgmem_ir::Statement`]s.
//!
//! Parsing is delegated to `sqlparser`'s PostgreSQL dialect; this crate lowers its AST into the
//! dialect-neutral IR, folds identifiers the way Postgres does (unquoted → lower case), rewrites
//! special syntax into function calls the way Postgres' grammar does, and maps parse failures
//! to `42601 syntax_error` with Postgres-style messages.
//!
//! A handful of utility statements that `sqlparser` doesn't understand but that clients and
//! migration tools routinely send (`SET` variants, `COMMENT ON`, `CREATE EXTENSION`, ...) are
//! recognized by prefix as a fallback and become no-ops, so connection setup never fails.

mod aggddl;
mod body;
mod catalogddl;
mod copy;
mod ddl;
mod depth;
mod dialect;
mod dml;
mod expr;
mod extddl;
mod funcddl;
mod lexer;
mod not_valid;
mod objddl;
mod policy;
mod positions;
mod query;
mod relopts;
mod roles;
mod rules;
mod schema_elements;
mod search_cycle;
mod set_value;
mod sqljson;
mod strings;
mod tokens;
mod typeddl;
mod utility;

pub use body::position_of_piece;
use pgmem_ir::{ObjectName, ObjectType, Statement, TransactionStmt};
use pgmem_types::datetime::{IntervalRange, format_interval};
use pgmem_types::{ErrorRef, SourceRefs, SqlError, SqlResult, Type, Value, code};
use positions::Positions;
use sqlparser::ast as sq;
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::parser::ParserError;
use tokens::split_statements;
pub use tokens::{token_sql, tokens_sql};

/// Parses a query string that may contain several `;`-separated statements (the simple-query
/// protocol). An empty string yields `[Statement::Empty]`.
pub fn parse(sql: &str) -> SqlResult<Vec<Statement>> {
    Ok(parse_impl(sql, false)?.into_iter().map(|(s, _)| s).collect())
}

/// Gives a binder error about something in statement number `statement` of `sql` (as
/// [`parse`] returned them) the position Postgres reports it at, when it names what it is
/// about (see [`SqlError::about`]). The statement is lowered again, this time noting where
/// the things an error can point at start, which keeps that bookkeeping off the path of
/// every statement that parses and runs without error.
pub fn locate_error(sql: &str, statement: usize, e: SqlError) -> SqlError {
    if let Some(q) = e.internal_query() {
        // In the body of the routine the statement defines (or of a DO block).
        return match q.in_statement.then(|| body::position_in_statement(sql, q)).flatten() {
            Some(p) => e.moved_to_statement(p),
            None => e,
        };
    }
    if e.position().is_some() || !e.fields().is_some_and(|f| f.subject.is_some()) {
        return e;
    }
    if !depth::may_collect(sql) {
        return e;
    }
    match parse_impl(sql, true) {
        Ok(stmts) => match stmts.into_iter().nth(statement) {
            Some((_, refs)) => refs.resolve(e),
            None => e,
        },
        Err(_) => e,
    }
}

/// [`locate_error`] for an error of statement number `statement` of `text`, made from the SQL
/// `written` by replacing tokens (variables by parameters): the position goes to the internal
/// position fields, as an offset into `written`.
pub fn locate_internal(written: &str, text: &str, statement: usize, e: SqlError) -> SqlError {
    let e = locate_error(text, statement, e);
    match e.position() {
        Some(p) => match position_before_rewrite(written, text, p) {
            Some(p) => e.without_position().with_position(p).in_query(written, false),
            None => e.without_position(),
        },
        None => e,
    }
}

/// The position in `original` of what is at `position` of `rewritten`, made from it by replacing
/// tokens.
pub fn position_before_rewrite(original: &str, rewritten: &str, position: u32) -> Option<u32> {
    let positions = Positions::new(original, rewritten);
    let offset = position.checked_sub(1)?;
    if usize::try_from(offset).ok()? >= rewritten.chars().count() { Some(positions.end()) } else { positions.at_offset(offset) }
}

/// [`parse`], with (when `collect`) each statement's [`SourceRefs`]: where its column,
/// relation, function, operator, type and literal references start in `sql`.
fn parse_impl(sql: &str, collect: bool) -> SqlResult<Vec<(Statement, SourceRefs)>> {
    let number = lexer::first_error(sql).filter(|e| e.number);
    let number_error = |found: &lexer::LexError| {
        let e = found.error(sql);
        let e = match found.offset(sql) {
            Some(o) => e.with_position(o.saturating_add(1)),
            None => e,
        };
        scanner_error(sql, found.start, "0", e)
    };
    match (strings::normalize(sql), number) {
        (Err(e), Some(n)) if n.start < e.start => Err(number_error(&n)),
        (Err(e), _) => Err(scanner_error(sql, e.start, "''", e.error)),
        (Ok(_), Some(n)) => Err(number_error(&n)),
        (Ok(normalized), None) => parse_text(sql, normalized.as_deref().unwrap_or(sql), collect),
    }
}

/// The error for `sql`, in which Postgres' scanner rejects the token at byte `start` with `e` (sqlparser reads
/// `10s` as `10` and `s`). Postgres' parser takes one token after another, so a syntax error before
/// that token comes first: the text up to it, with `valid` in its place, has the same one.
fn scanner_error(sql: &str, start: usize, valid: &str, e: SqlError) -> SqlError {
    let before = sql.get(..start).unwrap_or_default();
    if let Err(earlier) = parse_impl(&format!("{before}{valid}"), false)
        && earlier.message.starts_with("syntax error at or near")
        && earlier.position().is_some_and(|p| e.position().is_some_and(|q| p < q))
    {
        return earlier;
    }
    e
}

/// [`parse_impl`] of a text Postgres' scanner accepts: `sent`, which reads as `sql`
/// ([`strings::normalize`]).
fn parse_text(sent: &str, sql: &str, collect: bool) -> SqlResult<Vec<(Statement, SourceRefs)>> {
    let original = sql;
    search_cycle::clear();
    FK_SET_COLUMNS.with(|c| c.borrow_mut().clear());
    VIEW_OPTIONS.with(|c| c.borrow_mut().clear());
    CTAS_COLUMNS.with(|c| c.borrow_mut().clear());
    TEMPORAL_KEYS.with(|c| c.borrow_mut().clear());
    ALTER_TYPE_COLLATIONS.with(|c| c.borrow_mut().clear());
    relopts::clear();
    CONFLICT_EXPRS.with(|c| c.borrow_mut().clear());
    INDEX_ONLY.with(|c| c.borrow_mut().clear());
    DROP_CONCURRENTLY.with(|c| c.borrow_mut().clear());
    CREATE_DATABASE_TEMPLATE.with(|c| c.borrow_mut().clear());
    DROP_DATABASE_FORCE.with(|c| c.borrow_mut().clear());
    if sql.trim().trim_matches(';').trim().is_empty() {
        return Ok(vec![(Statement::Empty, SourceRefs::default())]);
    }
    REWRITTEN_REFS.with(|c| c.borrow_mut().clear());
    if collect {
        ORIGINAL_TEXT.with(|t| original.clone_into(&mut t.borrow_mut()));
    }
    // References in text a rewrite takes out, placed in the query string as sent.
    let mut stripped: Vec<(ErrorRef, u32)> = Vec::new();
    let mut place = |rewritten: &str| {
        let refs = REWRITTEN_REFS.with(|c| std::mem::take(&mut *c.borrow_mut()));
        if collect && !refs.is_empty() {
            let positions = Positions::new(original, rewritten);
            stripped.extend(refs.into_iter().filter_map(|(r, at)| Some((r, positions.at(at)?))));
        }
    };
    relopts::precheck(sql)?;
    precheck_column_attrs(original, sql)?;
    let not_valid = not_valid::blank(sql);
    let sql = not_valid.as_ref().map_or(sql, |b| b.text.as_str());
    // SQL/JSON query functions are rewritten up front (sqlparser can't parse their clauses).
    let json_rewritten = sqljson::rewrite(sql);
    let sql = json_rewritten.as_deref().unwrap_or(sql);
    // So are CREATE TABLE's LIKE elements (sqlparser keeps one, without its position).
    let like_rewritten = rewrite_like(sql);
    place(sql);
    let sql = like_rewritten.as_deref().unwrap_or(sql);
    // And `ALTER COLUMN ... TYPE t COLLATE c`, which sqlparser does not parse.
    let collate_rewritten = match rewrite_alter_column_collate(sql) {
        Ok(rewritten) => rewritten,
        Err((message, at)) => {
            let e = SqlError::syntax(message);
            return Err(match Positions::new(original, sql).at(at) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
    };
    place(sql);
    let sql = collate_rewritten.as_deref().unwrap_or(sql);
    depth::precheck(sql)?;
    let first = parse_statements(sql);
    let failed_at = if first.is_err() { FAILED_AT.with(std::cell::Cell::get) } else { None };
    let parsed = first.map(|s| (s, sql.to_owned())).or_else(|err| match rewrite_unsupported(sql) {
        // Retry Postgres syntax sqlparser lacks after rewriting it to an equivalent form.
        Some(rewritten) => parse_statements(&rewritten).map(|s| (s, rewritten)).map_err(|_| err),
        None => Err(err),
    });
    // A refused `NOT VALID` is an error of Postgres' grammar: only a syntax error before the attributes comes first.
    if let Some(refused) = not_valid.as_ref().and_then(|b| b.refused.clone()) {
        let earlier = parsed.err().map(|err| map_parser_error(&err, sql, &Positions::new(original, sql), failed_at));
        return Err(earlier.filter(|e| e.position().is_some_and(|p| p < refused.from)).unwrap_or(refused.error));
    }
    match parsed {
        Ok((stmts, text)) => {
            POSITIONS.with(|p| *p.borrow_mut() = Positions::new(original, &text));
            PARSED_TEXT.with(|t| *t.borrow_mut() = text);
            PARSED_TOKENS.with(|t| *t.borrow_mut() = None);
            let mut lowered = Vec::with_capacity(stmts.len());
            for p in stmts {
                REFS.with(|r| *r.borrow_mut() = collect.then(Vec::new));
                // A statement whose lowering panicked on this thread may have left these set.
                QUIET.set(0);
                AGG_DEPTH.set(0);
                CLAUSES.with(|c| c.borrow_mut().clear());
                rules::clear();
                PLACED_REFS.with(|r| r.borrow_mut().clear());
                let stmt = lower_parsed(p);
                let refs = REFS.with(|r| r.borrow_mut().take()).unwrap_or_default();
                let mut stmt = stmt?;
                // PREPARE and DECLARE remember the query string they came from, as Postgres does.
                match &mut stmt {
                    Statement::Prepare(p) => sent.clone_into(&mut p.text),
                    Statement::DeclareCursor(d) => sent.clone_into(&mut d.text),
                    _ => {}
                }
                let mut refs: Vec<(ErrorRef, u32)> = refs.into_iter().filter_map(|(r, at)| Some((r, position_in_parsed(at)?))).collect();
                refs.extend(PLACED_REFS.with(|r| std::mem::take(&mut *r.borrow_mut())));
                refs.extend(stripped.iter().cloned());
                refs.sort_by_key(|(_, p)| *p);
                refs.dedup();
                lowered.push((stmt, SourceRefs(refs)));
            }
            Ok(lowered)
        }
        Err(err) => {
            // Fall back to per-statement prefix recognition for the utility statements
            // sqlparser doesn't model; only when every piece is recognized do we accept it.
            let refused = set_value::refused(&err.to_string());
            let fallback: Option<Vec<Statement>> =
                (!refused).then(|| split_statements(sql).and_then(|pieces| pieces.into_iter().map(fallback_statement).collect())).flatten();
            match fallback {
                Some(stmts) => Ok(stmts.into_iter().map(|s| (s, SourceRefs::default())).collect()),
                None => Err(map_parser_error(&err, sql, &Positions::new(original, sql), failed_at)),
            }
        }
    }
}

/// Records where a reference an error may be about starts in the text being lowered (a no-op
/// unless the references are being collected, see [`locate_error`]).
pub(crate) fn note_ref(r: ErrorRef, at: sqlparser::tokenizer::Location) {
    if at.line == 0 {
        return;
    }
    let quiet = QUIET.with(std::cell::Cell::get);
    let of_type = matches!(r, ErrorRef::Type(_) | ErrorRef::TypeModifiers(..) | ErrorRef::Part("collate", _));
    if quiet & if of_type { QUIET_TYPES } else { QUIET_EXPRS } != 0 {
        return;
    }
    REFS.with(|refs| {
        if let Some(refs) = refs.borrow_mut().as_mut() {
            refs.push((r, at));
        }
    });
}

/// Quiet: no references to expressions, columns, relations and the like are noted.
pub(crate) const QUIET_EXPRS: u8 = 1;
/// Quiet: no references to type names (and the collations after them) are noted.
pub(crate) const QUIET_TYPES: u8 = 2;

/// Runs `f` (lowering part of a statement) without noting the kinds of reference in `quiet`,
/// where Postgres gives its errors no position.
pub(crate) fn quietly<T>(quiet: u8, f: impl FnOnce() -> T) -> T {
    let before = QUIET.with(std::cell::Cell::get);
    QUIET.with(|q| q.set(before | quiet));
    let out = f();
    QUIET.with(|q| q.set(before));
    out
}

/// Notes `name` (lowered to `lowered`) as a reference of kind `kind` at its first part.
pub(crate) fn note_name(kind: fn(String) -> ErrorRef, name: &sq::ObjectName, lowered: &ObjectName) {
    if !collecting() {
        return;
    }
    if let Some(at) = name_start(name) {
        note_ref(kind(lowered.0.join(".")), at);
    }
}

/// Where a (possibly qualified) name starts.
pub(crate) fn name_start(name: &sq::ObjectName) -> Option<sqlparser::tokenizer::Location> {
    match name.0.first() {
        Some(sq::ObjectNamePart::Identifier(first)) => Some(first.span.start),
        _ => None,
    }
}

/// Notes a column reference as written (`parts` folded). Outside aggregate calls it is also a
/// candidate for the grouping check's "must appear in the GROUP BY clause" error.
pub(crate) fn note_column(parts: &[String], at: sqlparser::tokenizer::Location) {
    if !collecting() {
        return;
    }
    let name = parts.join(".");
    if AGG_DEPTH.with(std::cell::Cell::get) == 0 {
        note_ref(ErrorRef::Ungrouped(name.clone()), at);
    }
    note_ref(ErrorRef::Column(name), at);
}

/// Notes a function call at its name, and in every clause of the statement it sits in (an
/// aggregate there is what Postgres rejects at the call's position).
pub(crate) fn note_function(name: &sq::ObjectName, lowered: &ObjectName) {
    if !collecting() {
        return;
    }
    let Some(at) = name_start(name) else { return };
    let joined = lowered.0.join(".");
    note_in_clauses(at, |clause| ErrorRef::InClause(clause, Box::new(ErrorRef::Function(joined.clone()))));
    note_ref(ErrorRef::Function(joined), at);
}

/// Notes a reference per clause the expression being lowered sits in.
pub(crate) fn note_in_clauses(at: sqlparser::tokenizer::Location, r: impl Fn(&'static str) -> ErrorRef) {
    CLAUSES.with(|c| {
        for clause in c.borrow().iter() {
            note_ref(r(clause), at);
        }
    });
}

/// Runs `f` (lowering the expressions of one clause of a statement) with `clause` noted as
/// the clause of any function call in it, subqueries included. The names are the ones the
/// binder's errors use (`aggregate functions are not allowed in WHERE`).
pub(crate) fn in_clause<T>(clause: &'static str, f: impl FnOnce() -> T) -> T {
    CLAUSES.with(|c| c.borrow_mut().push(clause));
    let out = f();
    CLAUSES.with(|c| c.borrow_mut().pop());
    out
}

/// Runs `f` (lowering an aggregate call's arguments) with columns noted as inside it.
pub(crate) fn in_aggregate<T>(f: impl FnOnce() -> T) -> T {
    AGG_DEPTH.with(|d| d.set(d.get() + 1));
    let out = f();
    AGG_DEPTH.with(|d| d.set(d.get() - 1));
    out
}

/// Whether the references of the statement being lowered are being collected (see
/// [`note_ref`]): callers building a reference's name check this first.
pub(crate) fn collecting() -> bool {
    REFS.with(|r| r.borrow().is_some())
}

/// The position in the query string as sent of the token starting at `at` in the text being
/// lowered.
pub(crate) fn position_in_parsed(at: sqlparser::tokenizer::Location) -> Option<u32> {
    POSITIONS.with(|p| p.borrow().at(at))
}

/// Where the table element (column or constraint) containing the token at `at` starts: the
/// first token after the comma or opening parenthesis that precedes it. `at` is `nested`
/// parentheses deep inside the element (the column list of a key constraint: 1).
pub(crate) fn element_start(at: sqlparser::tokenizer::Location, nested: usize) -> Option<sqlparser::tokenizer::Location> {
    use sqlparser::tokenizer::Token;
    if !collecting() || at.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let here = tokens.partition_point(|t| starts_before(t, at));
        let mut depth = nested;
        let mut start = here;
        while start > 0 {
            match &tokens.get(start - 1)?.token {
                Token::RParen => depth += 1,
                Token::LParen if depth > 0 => depth -= 1,
                Token::LParen => break,
                Token::Comma if depth == 0 => break,
                _ => {}
            }
            start -= 1;
        }
        tokens.get(start).map(|t| t.span.start)
    })
}

/// Whether a token starts before `at`.
fn starts_before(t: &sqlparser::tokenizer::TokenWithSpan, at: sqlparser::tokenizer::Location) -> bool {
    (t.span.start.line, t.span.start.column) < (at.line, at.column)
}

/// Where the token before the one at `at` starts (a prefix operator, given its operand).
pub(crate) fn token_before(at: sqlparser::tokenizer::Location) -> Option<sqlparser::tokenizer::Location> {
    if collecting() { token_before_failing(at) } else { None }
}

/// [`token_before`] for an error the lowering itself raises, whether or not references are
/// collected.
pub(crate) fn token_before_failing(at: sqlparser::tokenizer::Location) -> Option<sqlparser::tokenizer::Location> {
    if at.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let here = tokens.partition_point(|t| starts_before(t, at));
        tokens.get(here.checked_sub(1)?).map(|t| t.span.start)
    })
}

/// Where the token after the parenthesis that closes the call of the function named at `name` starts, whether
/// or not references are collected.
pub(crate) fn token_after_call(name: sqlparser::tokenizer::Location) -> Option<sqlparser::tokenizer::Location> {
    use sqlparser::tokenizer::Token;
    if name.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let mut depth = 0usize;
        for (k, t) in tokens.iter().enumerate().skip(tokens.partition_point(|t| starts_before(t, name)) + 1) {
            match t.token {
                Token::LParen => depth += 1,
                Token::RParen => depth = depth.checked_sub(1)?,
                _ => {}
            }
            if depth == 0 {
                return tokens.get(k + 1).map(|t| t.span.start);
            }
        }
        None
    })
}

/// Where the last `word` (any case, unquoted) before `at` starts.
pub(crate) fn word_before(word: &str, at: sqlparser::tokenizer::Location) -> Option<sqlparser::tokenizer::Location> {
    use sqlparser::tokenizer::Token;
    if !collecting() || at.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        tokens
            .iter()
            .take_while(|t| (t.span.start.line, t.span.start.column) < (at.line, at.column))
            .filter(|t| matches!(&t.token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word)))
            .last()
            .map(|t| t.span.start)
    })
}

/// The syntax error of a key constraint's column list that isn't one of names, at the first token that is no
/// name, or no comma after one. `at` is in the list.
pub(crate) fn key_columns_error(at: sqlparser::tokenizer::Location) -> Option<SqlError> {
    use sqlparser::tokenizer::Token;
    if at.line == 0 {
        return None;
    }
    let failed = with_tokens(|tokens| {
        let before = tokens.get(..tokens.partition_point(|t| starts_before(t, at)))?;
        let list = before
            .windows(2)
            .rposition(|w| w[1].token == Token::LParen && ["KEY", "UNIQUE", "DISTINCT"].iter().any(|k| is_keyword(&w[0].token, k)))?;
        let mut rest = tokens.get(list + 2..)?.iter();
        loop {
            let name = rest.next()?;
            if !matches!(&name.token, Token::Word(w) if w.quote_style.is_some() || !colid_rejected(&w.value)) {
                return Some(name.span.start);
            }
            let after = rest.next()?;
            if after.token != Token::Comma {
                return Some(after.span.start);
            }
        }
    })?;
    Some(syntax_error_at(failed))
}

/// Runs `f` over the significant tokens (no whitespace or comments, no end of input) of the
/// text being lowered, tokenized once per query string.
fn with_tokens<T>(f: impl FnOnce(&[sqlparser::tokenizer::TokenWithSpan]) -> Option<T>) -> Option<T> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    PARSED_TOKENS.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.is_none() {
            let mut tokens = PARSED_TEXT.with(|t| Tokenizer::new(&PostgreSqlDialect {}, &t.borrow()).tokenize_with_location()).ok()?;
            tokens.retain(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF));
            *cache = Some(tokens);
        }
        f(cache.as_ref()?)
    })
}

/// The location of the binary operator spelled `text` whose left operand ends at or after
/// `left_end` and whose right one starts at `right`. sqlparser's spans leave out closing
/// parentheses, the type of a `::` cast and the keyword of `CAST(...)`, so when the token after
/// the left operand is not the operator, the one before the right operand is tried.
pub(crate) fn operator_location(
    left_end: sqlparser::tokenizer::Location,
    right: sqlparser::tokenizer::Location,
    text: &str,
) -> Option<sqlparser::tokenizer::Location> {
    use sqlparser::tokenizer::Token;
    if !collecting() || left_end.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let after = tokens.partition_point(|t| starts_before(t, left_end));
        if let Some(t) = tokens.get(after..)?.iter().find(|t| t.token != Token::RParen).filter(|t| t.token.to_string() == text) {
            return Some(t.span.start);
        }
        if right.line == 0 {
            return None;
        }
        let mut k = tokens.partition_point(|t| starts_before(t, right));
        while k > after {
            k -= 1;
            match &tokens[k].token {
                Token::LParen => {}
                Token::Word(_) if tokens.get(k + 1).is_some_and(|t| t.token == Token::LParen) => {}
                t => return (t.to_string() == text).then(|| tokens[k].span.start),
            }
        }
        None
    })
}

/// The location of the first `OPERATOR(` between `left_end`, where a left operand ends, and `right`,
/// where the right one starts.
pub(crate) fn written_operator_location(
    left_end: sqlparser::tokenizer::Location,
    right: sqlparser::tokenizer::Location,
) -> Option<sqlparser::tokenizer::Location> {
    if !collecting() || left_end.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let mut later = tokens.windows(2).skip(tokens.partition_point(|t| starts_before(t, left_end)));
        let found = later.find(|w| is_keyword(&w[0].token, "OPERATOR") && w[1].token == sqlparser::tokenizer::Token::LParen)?;
        (right.line == 0 || starts_before(&found[0], right)).then_some(found[0].span.start)
    })
}

/// The location of the last of the keywords `words` before `at`, or of the `NOT` in front of it
/// (`NOT IN`, `NOT LIKE`).
pub(crate) fn keyword_before(at: sqlparser::tokenizer::Location, words: &[&str]) -> Option<sqlparser::tokenizer::Location> {
    if !collecting() || at.line == 0 {
        return None;
    }
    with_tokens(|tokens| {
        let end = tokens.partition_point(|t| starts_before(t, at));
        let k = tokens[..end].iter().rposition(|t| words.iter().any(|w| is_keyword(&t.token, w)))?;
        match k.checked_sub(1).and_then(|p| tokens.get(p)) {
            Some(not) if is_keyword(&not.token, "NOT") => Some(not.span.start),
            _ => Some(tokens[k].span.start),
        }
    })
}

/// Whether `t` is the unquoted word `word`, in any case.
pub(crate) fn is_keyword(t: &sqlparser::tokenizer::Token, word: &str) -> bool {
    matches!(t, sqlparser::tokenizer::Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case(word))
}

/// Notes a type lowered to the internal name `name` with `modifiers`, at the first place it is
/// written so (sqlparser does not say where a built-in type is).
pub(crate) fn note_type_modifiers(name: &str, modifiers: &[i64]) {
    use sqlparser::tokenizer::Token;
    if modifiers.is_empty() || !collecting() {
        return;
    }
    let at = with_tokens(|tokens| {
        (0..tokens.len()).find_map(|k| {
            let Token::Word(w) = &tokens[k].token else { return None };
            if tokens.get(k + 1)?.token != Token::LParen {
                return None;
            }
            let mut rest = tokens[k + 2..].iter().map(|t| &t.token);
            for (i, m) in modifiers.iter().enumerate() {
                if i > 0 && rest.next()? != &Token::Comma {
                    return None;
                }
                let mut token = rest.next()?;
                if *m < 0 && *token == Token::Minus {
                    token = rest.next()?;
                }
                match token {
                    Token::Number(n, _) if n.parse() == Ok(m.abs()) => {}
                    _ => return None,
                }
            }
            if rest.next()? != &Token::RParen {
                return None;
            }
            let before = |n: usize| k.checked_sub(n).map(|p| &tokens[p]);
            let varying = w.quote_style.is_none() && w.value.eq_ignore_ascii_case("varying");
            let first = if varying { before(1)? } else { &tokens[k] };
            let Token::Word(start) = &first.token else { return None };
            let folded = if start.quote_style.is_some() { start.value.clone() } else { start.value.to_ascii_lowercase() };
            let internal = match (folded.as_str(), varying) {
                ("character" | "char" | "nchar", true) => "varchar",
                ("bit", true) => "varbit",
                ("character" | "char" | "nchar", false) => "bpchar",
                ("decimal" | "dec", _) => "numeric",
                (other, _) => other,
            };
            // `timestamp(3) with time zone` names the type after the modifier.
            if internal != name && name.strip_suffix("tz") != Some(internal) {
                return None;
            }
            // `schema.type(...)` starts at the schema.
            match (before(1), before(2)) {
                (Some(dot), Some(schema)) if !varying && dot.token == Token::Period => Some(schema.span.start),
                _ => Some(first.span.start),
            }
        })
    });
    if let Some(at) = at {
        note_ref(ErrorRef::TypeModifiers(name.to_owned(), modifiers.to_vec()), at);
    }
}

/// Lowers the `ON CONFLICT` target element `text`, which a rewrite took out of the statement,
/// with `lower`: what that notes is placed by finding the element in the query string as sent.
pub(crate) fn lower_apart<T>(text: &str, lower: impl FnOnce() -> SqlResult<T>) -> SqlResult<T> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    if !collecting() {
        return lower();
    }
    let tokenize = |text: &str| {
        let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, text).tokenize_with_location().unwrap_or_default();
        tokens.retain(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF));
        tokens
    };
    let own = tokenize(text);
    let refs = REFS.with(|r| r.replace(Some(Vec::new())));
    let parsed_text = PARSED_TEXT.with(|t| t.replace(text.to_owned()));
    let parsed_tokens = PARSED_TOKENS.with(|t| t.replace(Some(own.clone())));
    let positions = POSITIONS.with(|p| p.replace(Positions::default()));
    let out = lower();
    let noted = REFS.with(|r| r.replace(refs)).unwrap_or_default();
    PARSED_TEXT.with(|t| t.replace(parsed_text));
    PARSED_TOKENS.with(|t| t.replace(parsed_tokens));
    POSITIONS.with(|p| p.replace(positions));
    ORIGINAL_TEXT.with(|t| {
        let original = t.borrow();
        let sent = tokenize(&original);
        let same = |from: usize| own.iter().enumerate().all(|(i, t)| sent.get(from + i).is_some_and(|s| s.token == t.token));
        let Some(conflict) = sent.iter().position(|t| is_keyword(&t.token, "CONFLICT")) else { return };
        let Some(from) = (conflict..sent.len()).find(|&from| same(from)) else { return };
        let positions = Positions::new(&original, &original);
        PLACED_REFS.with(|placed| {
            placed.borrow_mut().extend(noted.into_iter().filter_map(|(r, at)| {
                let i = own.iter().position(|t| t.span.start == at)?;
                Some((r, positions.at(sent[from + i].span.start)?))
            }));
        });
    });
    out
}

/// Notes the piece `part` of `node` (see [`ErrorRef::Part`]) at `at`, when it is known.
pub(crate) fn note_part(part: &'static str, node: &dyn std::fmt::Debug, at: Option<sqlparser::tokenizer::Location>) {
    if let Some(at) = at
        && collecting()
    {
        note_ref(ErrorRef::Part(part, pgmem_types::node_hash(node)), at);
    }
}

/// The location of the first unquoted `word` after `after` in the text being lowered.
pub(crate) fn keyword_location(after: sqlparser::tokenizer::Location, word: &str) -> Option<sqlparser::tokenizer::Location> {
    with_tokens(|tokens| {
        let later = tokens.iter().filter(|t| (t.span.start.line, t.span.start.column) >= (after.line, after.column));
        later.filter(|t| is_keyword(&t.token, word)).map(|t| t.span.start).next()
    })
}

thread_local! {
    /// Trailing `WITH CHECK OPTION` / `WITH [NO] DATA` of CREATE VIEW statements, by view name:
    /// (check option, local check option, with data).
    static VIEW_OPTIONS: std::cell::RefCell<Vec<(String, bool, bool, bool)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The columns of `PRIMARY KEY / UNIQUE (..., c WITHOUT OVERLAPS)` keys, in statement order.
    static TEMPORAL_KEYS: std::cell::RefCell<Vec<Vec<String>>> = const { std::cell::RefCell::new(Vec::new()) };
    /// `CREATE TABLE name (a, b) AS ...` column name lists, by table name.
    static CTAS_COLUMNS: std::cell::RefCell<Vec<(String, Vec<String>)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// `ON DELETE SET NULL / SET DEFAULT [(cols)]` column lists in statement order (empty
    /// when there is none), stripped by the rewrite and taken by the lowering.
    static FK_SET_COLUMNS: std::cell::RefCell<std::collections::VecDeque<Vec<String>>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    /// `ALTER COLUMN ... TYPE ... COLLATE name` collations in statement order (None for
    /// TYPE actions without one), stripped by the rewrite and taken by the lowering.
    static ALTER_TYPE_COLLATIONS: std::cell::RefCell<std::collections::VecDeque<Option<ObjectName>>> =
        const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    /// Expression elements of `ON CONFLICT (...)` targets, by marker column number.
    static CONFLICT_EXPRS: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
    /// Whether each CREATE INDEX had `ON ONLY` (stripped by the rewrite), in statement order.
    static INDEX_ONLY: std::cell::RefCell<std::collections::VecDeque<bool>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    /// Whether each DROP INDEX had `CONCURRENTLY` (stripped by the rewrite), in statement order.
    static DROP_CONCURRENTLY: std::cell::RefCell<std::collections::VecDeque<bool>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    static CREATE_DATABASE_TEMPLATE: std::cell::RefCell<std::collections::VecDeque<Option<String>>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    static DROP_DATABASE_FORCE: std::cell::RefCell<std::collections::VecDeque<bool>> = const { std::cell::RefCell::new(std::collections::VecDeque::new()) };
    /// The text the statements being lowered were parsed from (spans point into it).
    static POSITIONS: std::cell::RefCell<Positions> = std::cell::RefCell::new(Positions::default());
    static PARSED_TEXT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// The clauses (`WHERE`, `HAVING`, ...) enclosing the expression being lowered.
    static CLAUSES: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The index of the parser's first unprocessed token when parsing last failed.
    static FAILED_AT: std::cell::Cell<Option<usize>> = const { std::cell::Cell::new(None) };
    /// What references are not being noted (see [`quietly`]).
    static QUIET: std::cell::Cell<u8> = const { std::cell::Cell::new(0) };
    /// How many aggregate calls enclose the expression being lowered.
    static AGG_DEPTH: std::cell::Cell<u32> = const { std::cell::Cell::new(0) };
    /// The references noted while lowering one statement (`None`: not recording).
    static REFS: std::cell::RefCell<Option<Vec<(ErrorRef, sqlparser::tokenizer::Location)>>> = const { std::cell::RefCell::new(None) };
    /// References in text a rewrite is taking out, located in the text it was given.
    static REWRITTEN_REFS: std::cell::RefCell<Vec<(ErrorRef, sqlparser::tokenizer::Location)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// References noted while lowering one statement whose position in the query string is known.
    static PLACED_REFS: std::cell::RefCell<Vec<(ErrorRef, u32)>> = const { std::cell::RefCell::new(Vec::new()) };
    /// The query string as sent (set when references are collected).
    static ORIGINAL_TEXT: std::cell::RefCell<String> = const { std::cell::RefCell::new(String::new()) };
    /// `PARSED_TEXT`'s tokens, for locating operators.
    static PARSED_TOKENS: std::cell::RefCell<Option<Vec<sqlparser::tokenizer::TokenWithSpan>>> = const { std::cell::RefCell::new(None) };
}

/// Postgres' `syntax error at or near "X"` for the first token at or after `at` in the text
/// being lowered (`at end of input` when there is none): for syntax sqlparser accepts but
/// Postgres' grammar rejects.
/// Whether the next CREATE INDEX being lowered had `ON ONLY` (see `rewrite_index_only`).
pub(crate) fn take_index_only() -> bool {
    INDEX_ONLY.with(|c| c.borrow_mut().pop_front()).unwrap_or(false)
}

/// Whether the next DROP INDEX being lowered had `CONCURRENTLY` (see `rewrite_unsupported`).
pub(crate) fn take_drop_concurrently() -> bool {
    DROP_CONCURRENTLY.with(|c| c.borrow_mut().pop_front()).unwrap_or(false)
}

fn take_create_database_template() -> Option<String> {
    CREATE_DATABASE_TEMPLATE.with(|c| c.borrow_mut().pop_front().flatten())
}

fn take_drop_database_force() -> bool {
    DROP_DATABASE_FORCE.with(|c| c.borrow_mut().pop_front()).unwrap_or(false)
}

/// The options the rewrite stripped from CREATE VIEW `name`: (check option, with data).
pub(crate) fn take_view_options(name: &str) -> (bool, bool, bool) {
    VIEW_OPTIONS.with(|v| {
        let mut v = v.borrow_mut();
        match v.iter().position(|(n, _, _, _)| n == name) {
            Some(i) => {
                let (_, c, l, d) = v.remove(i);
                (c, l, d)
            }
            None => (false, false, true),
        }
    })
}

/// Marker column name prefix for a `LIKE` element among CREATE TABLE columns:
/// `"__pgmem_like source INCLUDING ..."` (see `rewrite_like`).
pub(crate) const LIKE_MARKER: &str = "__pgmem_like ";

/// `CREATE TABLE t (a int, LIKE s INCLUDING ALL, ...)`: each LIKE element becomes a marker
/// column `"__pgmem_like s INCLUDING ALL" int` the lowering turns back into a LIKE clause.
fn rewrite_like(sql: &str) -> Option<String> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    if !sql.to_ascii_lowercase().contains("like") {
        return None;
    }
    let located = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    let (starts, tokens): (Vec<_>, Vec<Token>) = located.into_iter().map(|t| (t.span.start, t.token)).unzip();
    let sig: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| !matches!(t, Token::Whitespace(_))).map(|(i, _)| i).collect();
    let mut replace: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let mut drop = vec![false; tokens.len()];
    let mut depth = 0usize;
    let mut in_create_table = false;
    for (k, &i) in sig.iter().enumerate() {
        match &tokens[i] {
            Token::SemiColon => in_create_table = false,
            Token::LParen => depth += 1,
            Token::RParen => depth = depth.saturating_sub(1),
            _ if is_word(&tokens, &sig, k, "CREATE") => {
                // CREATE [GLOBAL | LOCAL] [TEMP | TEMPORARY | UNLOGGED] TABLE
                in_create_table = (1..=3).any(|o| is_word(&tokens, &sig, k + o, "TABLE"));
            }
            _ if in_create_table
                && depth == 1
                && is_word(&tokens, &sig, k, "LIKE")
                && k > 0
                && matches!(tokens[sig[k - 1]], Token::LParen | Token::Comma) =>
            {
                let mut spec = String::new();
                let mut n = k + 1;
                while let Some(&j) = sig.get(n) {
                    match &tokens[j] {
                        Token::Comma | Token::RParen => break,
                        Token::Period => spec.push('.'),
                        Token::Word(w) => {
                            if !spec.is_empty() && !spec.ends_with('.') {
                                spec.push(' ');
                            }
                            spec.push_str(&if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() });
                        }
                        _ => return None,
                    }
                    drop[j] = true;
                    n += 1;
                }
                if let (Some(source), Some(&at)) = (spec.split(' ').next(), sig.get(k + 1)) {
                    REWRITTEN_REFS.with(|r| r.borrow_mut().push((ErrorRef::Relation(source.to_owned()), starts[at])));
                }
                replace.insert(i, format!("\"{LIKE_MARKER}{}\" int", spec.replace('"', "\"\"")));
            }
            _ => {}
        }
    }
    if replace.is_empty() {
        return None;
    }
    Some(tokens.iter().enumerate().filter(|(i, _)| !drop[*i]).map(|(i, t)| replace.remove(&i).unwrap_or_else(|| token_sql(t))).collect())
}

/// The first part of the name [`rewrite_typed_table`] gives the type of a typed table.
pub(crate) const OF_TYPE_MARKER: &str = "__pgmem_of_type";

/// `CREATE TABLE t OF type [(options)]` → `CREATE TABLE t PARTITION OF "__pgmem_of_type".type
/// [(options)] DEFAULT`: sqlparser has no typed tables, and gram.y has the same options for both.
fn rewrite_typed_table(
    tokens: &Tokens,
    sig: &[usize],
    k: usize,
    replace: &mut [Option<&str>],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    let created = (1..=3).any(|o| k >= o && is_word(tokens, sig, k - o, "CREATE"));
    if !is_word(tokens, sig, k, "TABLE") || !created {
        return;
    }
    // The token after the name starting at token `n`.
    let after_name = |mut n: usize| {
        while sig.get(n + 1).is_some_and(|&j| tokens[j] == Token::Period) {
            n += 2;
        }
        n + 1
    };
    let mut name = k + 1;
    if is_word(tokens, sig, name, "IF") && is_word(tokens, sig, name + 1, "NOT") && is_word(tokens, sig, name + 2, "EXISTS") {
        name += 3;
    }
    let of = after_name(name);
    if !is_word(tokens, sig, of, "OF") || !sig.get(of + 1).is_some_and(|&j| matches!(tokens[j], Token::Word(_))) {
        return;
    }
    let mut end = after_name(of + 1);
    if sig.get(end).is_some_and(|&j| tokens[j] == Token::LParen) {
        let Some(close) = matching_paren(tokens, sig, end) else { return };
        // The list of options is not empty.
        if close == end + 1 {
            return;
        }
        end = close + 1;
    }
    let Some(&last) = sig.get(end - 1) else { return };
    replace[sig[of]] = Some("PARTITION OF \"__pgmem_of_type\".");
    insert_after.entry(last).or_default().push_str(" DEFAULT");
}

/// [`rewrite_typed_table`] at every token.
fn rewrite_typed_tables(
    tokens: &Tokens,
    sig: &[usize],
    replace: &mut [Option<&str>],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    for k in 0..sig.len() {
        rewrite_typed_table(tokens, sig, k, replace, insert_after);
    }
}

/// Whether the key over `columns` was written `WITHOUT OVERLAPS` (the record is consumed).
pub(crate) fn take_temporal_key(columns: &[String]) -> bool {
    TEMPORAL_KEYS.with(|t| {
        let mut t = t.borrow_mut();
        match t.iter().position(|c| c == columns) {
            Some(i) => {
                t.remove(i);
                true
            }
            None => false,
        }
    })
}

/// `PRIMARY KEY / UNIQUE (a, b WITHOUT OVERLAPS)`: records the key's columns and strips the
/// clause sqlparser lacks.
fn rewrite_without_overlaps(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "WITHOUT") && is_word(tokens, sig, k + 1, "OVERLAPS")) || k == 0 {
        return;
    }
    if !sig.get(k + 2).is_some_and(|&j| tokens[j] == Token::RParen) {
        return;
    }
    let Some(open) = sig[..k].iter().rposition(|&j| tokens[j] == Token::LParen) else { return };
    let mut cols = Vec::new();
    for &j in &sig[open + 1..k] {
        match &tokens[j] {
            Token::Word(w) => cols.push(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() }),
            Token::Comma => {}
            _ => return,
        }
    }
    drop[sig[k]] = true;
    drop[sig[k + 1]] = true;
    TEMPORAL_KEYS.with(|t| t.borrow_mut().push(cols));
}

/// The column names the rewrite stripped from `CREATE TABLE name (a, b) AS`.
pub(crate) fn take_ctas_columns(name: &str) -> Vec<String> {
    CTAS_COLUMNS.with(|v| {
        let mut v = v.borrow_mut();
        v.iter().position(|(n, _)| n == name).map(|i| v.remove(i).1).unwrap_or_default()
    })
}

/// `CREATE TABLE name (a, b) AS query`: the name list is recorded and stripped.
fn rewrite_ctas_columns(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    if tokens[sig[k]] != Token::LParen || k == 0 {
        return;
    }
    let Some(close) = matching_paren(tokens, sig, k) else { return };
    if !is_word(tokens, sig, close + 1, "AS") {
        return;
    }
    let start = sig[..k].iter().rposition(|&j| tokens[j] == Token::SemiColon).map_or(0, |p| p + 1);
    // The list follows the table name: `TABLE [IF NOT EXISTS] [schema.]name (`.
    let before_name = if k >= 2 && tokens[sig[k - 2]] == Token::Period { k.wrapping_sub(4) } else { k.wrapping_sub(2) };
    if !is_word(tokens, sig, start, "CREATE")
        || !(is_word(tokens, sig, before_name, "TABLE") || is_word(tokens, sig, before_name, "EXISTS"))
    {
        return;
    }
    let Token::Word(w) = &tokens[sig[k - 1]] else { return };
    let name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() };
    let mut cols = Vec::new();
    for (n, &j) in sig[k + 1..close].iter().enumerate() {
        match &tokens[j] {
            Token::Word(c) if n % 2 == 0 => cols.push(if c.quote_style.is_some() { c.value.clone() } else { c.value.to_lowercase() }),
            Token::Comma if n % 2 == 1 => {}
            _ => return,
        }
    }
    for &j in &sig[k..=close] {
        drop[j] = true;
    }
    CTAS_COLUMNS.with(|c| c.borrow_mut().push((name, cols)));
}

/// The next recorded `SET NULL / SET DEFAULT (cols)` list.
pub(crate) fn take_fk_set_columns() -> Vec<String> {
    FK_SET_COLUMNS.with(|c| c.borrow_mut().pop_front().unwrap_or_default())
}

/// The collation of the next `ALTER COLUMN ... TYPE` action (`None` when the rewrite did
/// not record one).
pub(crate) fn take_alter_type_collation() -> Option<ObjectName> {
    ALTER_TYPE_COLLATIONS.with(|c| c.borrow_mut().pop_front().flatten())
}

/// Skips to the end of one ALTER TABLE action (the next top-level `,` or `;`), returning its
/// token index.
fn action_end(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], mut k: usize) -> usize {
    use sqlparser::tokenizer::Token;
    let mut nested = 0usize;
    while k < sig.len() {
        match &tokens[sig[k]] {
            Token::LParen | Token::LBracket => nested += 1,
            Token::RParen | Token::RBracket => {
                if nested == 0 {
                    break;
                }
                nested -= 1;
            }
            Token::Comma | Token::SemiColon if nested == 0 => break,
            _ => {}
        }
        k += 1;
    }
    k
}

/// `ALTER TABLE ... ALTER [COLUMN] c [SET DATA] TYPE t COLLATE coll [USING ...]`: records
/// each TYPE action's collation (None when absent) and strips `COLLATE coll`, which
/// sqlparser does not accept there. A duplicate COLLATE is a syntax error at the second
/// clause, located in `sql` before stripping changes token alignment.
fn rewrite_alter_column_collate(sql: &str) -> Result<Option<String>, (String, sqlparser::tokenizer::Location)> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let lower = sql.to_ascii_lowercase();
    if !(lower.contains("alter") && lower.contains("type") && lower.contains("collate")) {
        return Ok(None);
    }
    let Ok(tokenized) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location() else {
        return Ok(None);
    };
    let starts: Vec<sqlparser::tokenizer::Location> = tokenized.iter().map(|t| t.span.start).collect();
    let tokens: Vec<Token> = tokenized.into_iter().map(|t| t.token).collect();
    let sig: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| !matches!(t, Token::Whitespace(_))).map(|(i, _)| i).collect();
    let word = |k: usize, w: &str| {
        sig.get(k).is_some_and(|&j| matches!(&tokens[j], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w)))
    };
    let ident_at = |k: usize| -> Option<(String, usize)> {
        let &j = sig.get(k)?;
        match &tokens[j] {
            Token::Word(w) => Some((if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() }, k + 1)),
            _ => None,
        }
    };
    let mut drop = vec![false; tokens.len()];
    let mut recorded: Vec<Option<ObjectName>> = Vec::new();
    let mut stripped = false;
    let mut k = 0;
    while k < sig.len() {
        if !(word(k, "ALTER") && word(k + 1, "TABLE")) {
            k += 1;
            continue;
        }
        k += 2;
        // Scan this statement's tokens at action depth (parentheses and brackets nested).
        let mut depth = 0usize;
        while k < sig.len() {
            match &tokens[sig[k]] {
                Token::SemiColon if depth == 0 => {
                    k += 1;
                    break;
                }
                Token::LParen | Token::LBracket => {
                    depth += 1;
                    k += 1;
                    continue;
                }
                Token::RParen | Token::RBracket => {
                    depth = depth.saturating_sub(1);
                    k += 1;
                    continue;
                }
                _ => {}
            }
            if depth != 0 || !word(k, "ALTER") {
                k += 1;
                continue;
            }
            // `ALTER [COLUMN] name [SET DATA] TYPE ...`
            let mut p = k + 1;
            if word(p, "COLUMN") {
                p += 1;
            }
            let Some((column, after_name)) = ident_at(p) else {
                k += 1;
                continue;
            };
            p = after_name;
            if word(p, "TYPE") {
                p += 1;
            } else if word(p, "SET") && word(p + 1, "DATA") && word(p + 2, "TYPE") {
                p += 3;
            } else {
                k += 1;
                continue;
            }
            // Find `COLLATE` at the top level of the type, before `USING` / `,` / `;`.
            let mut t = p;
            let mut nested = 0usize;
            let mut collate_at = None;
            while t < sig.len() {
                match &tokens[sig[t]] {
                    Token::LParen | Token::LBracket => nested += 1,
                    Token::RParen | Token::RBracket => {
                        if nested == 0 {
                            break;
                        }
                        nested -= 1;
                    }
                    Token::Comma | Token::SemiColon if nested == 0 => break,
                    Token::Word(w) if nested == 0 && w.quote_style.is_none() && w.value.eq_ignore_ascii_case("USING") => break,
                    Token::Word(w) if nested == 0 && w.quote_style.is_none() && w.value.eq_ignore_ascii_case("COLLATE") => {
                        collate_at = Some(t);
                        break;
                    }
                    _ => {}
                }
                t += 1;
            }
            if let Some(c) = collate_at {
                // `COLLATE [schema.]name`: record the parts and strip the clause.
                let mut n = c + 1;
                let mut parts = Vec::new();
                let mut after = n;
                while let Some((part, next)) = ident_at(n) {
                    parts.push(part);
                    after = next;
                    if sig.get(after).is_some_and(|&j| tokens[j] == Token::Period) {
                        n = after + 1;
                    } else {
                        break;
                    }
                }
                if parts.last().is_some() && (after == n || !sig.get(after).is_some_and(|&j| tokens[j] == Token::Period)) {
                    if word(after, "COLLATE") {
                        let tok = tokens[sig[after]].to_string();
                        return Err((format!("syntax error at or near \"{tok}\""), starts[sig[after]]));
                    }
                    for &j in &sig[c..after] {
                        drop[j] = true;
                    }
                    let collation = ObjectName(parts);
                    let part = ErrorRef::Part("collate", pgmem_types::node_hash(&(&column, &collation)));
                    REWRITTEN_REFS.with(|r| r.borrow_mut().push((part, starts[sig[c]])));
                    recorded.push(Some(collation));
                    stripped = true;
                    k = action_end(&tokens, &sig, after);
                    continue;
                }
            }
            recorded.push(None);
            // Skip to the action's end so `USING` expressions are not scanned as actions.
            k = action_end(&tokens, &sig, k);
        }
    }
    if !stripped {
        return Ok(None);
    }
    ALTER_TYPE_COLLATIONS.with(|c| c.borrow_mut().extend(recorded));
    Ok(Some(tokens.into_iter().zip(drop).filter(|(_, d)| !*d).map(|(t, _)| token_sql(&t)).collect()))
}

pub(crate) fn syntax_error_at(at: sqlparser::tokenizer::Location) -> SqlError {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let next = PARSED_TEXT.with(|t| {
        let text = t.borrow();
        let tokens = Tokenizer::new(&PostgreSqlDialect {}, &text).tokenize_with_location().ok()?;
        tokens
            .into_iter()
            .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
            .find(|t| (t.span.start.line, t.span.start.column) >= (at.line, at.column))
            .map(|t| (t.token.to_string(), t.span.start))
    });
    match next {
        Some((tok, loc)) => {
            let e = SqlError::syntax(format!("syntax error at or near \"{tok}\""));
            match position_in_parsed(loc) {
                Some(p) => e.with_position(p),
                None => e,
            }
        }
        None => {
            let e = SqlError::syntax("syntax error at end of input");
            e.with_position(POSITIONS.with(|p| p.borrow().end()))
        }
    }
}

fn lower_parsed(p: Parsed) -> SqlResult<Statement> {
    match p {
        Parsed::Sql(s) => lower_statement(*s),
        Parsed::TypeDdl(t) => typeddl::lower(*t),
        Parsed::FuncDdl(f) => funcddl::lower(*f),
        Parsed::Role(r) => roles::lower(*r),
        Parsed::ObjDdl(o) => objddl::lower(*o),
        Parsed::AggDdl(a) => aggddl::lower(*a),
        Parsed::CatalogDdl(s) => Ok(*s),
        Parsed::ExtDdl(e) => extddl::lower(*e),
        Parsed::Utility(u) => utility::lower(*u),
        Parsed::Schema(s, elements, at) => {
            let sq::Statement::CreateSchema { schema_name, if_not_exists, .. } = *s else {
                return Err(SqlError::internal("schema elements without CREATE SCHEMA"));
            };
            if if_not_exists && !elements.is_empty() {
                let e = SqlError::feature_not_supported("CREATE SCHEMA IF NOT EXISTS cannot include schema elements");
                return Err(match position_in_parsed(at) {
                    Some(p) => e.with_position(p),
                    None => e,
                });
            }
            let elements = elements.into_iter().map(lower_parsed).collect::<SqlResult<Vec<_>>>()?;
            lower_create_schema(schema_name, if_not_exists, elements)
        }
    }
}

fn lower_create_schema(schema_name: sq::SchemaName, if_not_exists: bool, elements: Vec<Statement>) -> SqlResult<Statement> {
    let (name, authorization) = match schema_name {
        sq::SchemaName::Simple(n) => (Some(object_name(&n)?.base().to_owned()), None),
        sq::SchemaName::UnnamedAuthorization(a) => (None, Some(ident(&a))),
        sq::SchemaName::NamedAuthorization(n, a) => (Some(object_name(&n)?.base().to_owned()), Some(ident(&a))),
    };
    Ok(Statement::CreateSchema(Box::new(pgmem_ir::CreateSchema { name, if_not_exists, authorization, elements })))
}

/// The function name `(x).*` is rewritten to before parsing; the select-list lowering turns
/// it back into a field expansion.
pub const FIELD_STAR_MARKER: &str = "__pgmem_field_star";

/// The pseudo-function `RETURNING WITH (OLD AS o, NEW AS n)` becomes, as the first RETURNING
/// item: `__pgmem_returning_aliases('o', 'n')`.
pub(crate) const RETURNING_ALIASES_MARKER: &str = "__pgmem_returning_aliases";

/// A window frame's EXCLUDE clause, as the first PARTITION BY item: `__pgmem_frame_exclude('ties')`.
pub(crate) const FRAME_EXCLUDE_MARKER: &str = "__pgmem_frame_exclude";

/// The OF-list markers of `FOR NO KEY UPDATE` and `FOR KEY SHARE`.
pub(crate) const NO_KEY_UPDATE_MARKER: &str = "__pgmem_lock_no_key_update";
pub(crate) const KEY_SHARE_MARKER: &str = "__pgmem_lock_key_share";

/// `WHERE CURRENT OF c` is rewritten to `WHERE __pgmem_current_of('c', ctid, tableoid)`.
pub const CURRENT_OF_FN: &str = "__pgmem_current_of";

/// `SEARCH BREADTH FIRST`'s depth: field 0 of the search record.
pub(crate) const SEARCH_DEPTH_FN: &str = "__pgmem_search_depth";

/// The function `BETWEEN SYMMETRIC`'s low bound is wrapped in before parsing.
pub(crate) const SYMMETRIC_MARKER: &str = "__pgmem_symmetric";

enum Parsed {
    Sql(Box<sq::Statement>),
    TypeDdl(Box<typeddl::TypeDdl>),
    FuncDdl(Box<funcddl::FuncDdl>),
    Role(Box<roles::RoleStmt>),
    ObjDdl(Box<objddl::ObjDdl>),
    AggDdl(Box<aggddl::AggDdl>),
    CatalogDdl(Box<Statement>),
    ExtDdl(Box<extddl::ExtDdl>),
    Utility(Box<utility::Utility>),
    /// `CREATE SCHEMA ...` followed by its schema elements, and where they start.
    Schema(Box<sq::Statement>, Vec<Parsed>, sqlparser::tokenizer::Location),
}

/// `Parser::parse_statements`, with the statements sqlparser models incompletely (domains,
/// `ALTER TYPE`) parsed by [`typeddl`].
fn parse_statements(sql: &str) -> Result<Vec<Parsed>, ParserError> {
    use sqlparser::tokenizer::Token;
    let mut p = depth::parser().try_with_sql(sql)?;
    let parsed = (|| -> Result<Vec<Parsed>, ParserError> {
        let mut out = Vec::new();
        let mut expecting_delimiter = false;
        loop {
            while p.consume_token(&Token::SemiColon) {
                expecting_delimiter = false;
            }
            if p.peek_token().token == Token::EOF {
                break;
            }
            if expecting_delimiter {
                return p.expected("end of statement", p.peek_token());
            }
            set_value::check(&mut p)?;
            if let Some(u) = utility::try_parse(&mut p)? {
                out.push(Parsed::Utility(Box::new(u)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(f) = funcddl::try_parse(&mut p)? {
                out.push(Parsed::FuncDdl(Box::new(f)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(a) = aggddl::try_parse(&mut p)? {
                out.push(Parsed::AggDdl(Box::new(a)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(s) = catalogddl::try_parse(&mut p)? {
                out.push(Parsed::CatalogDdl(Box::new(s)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(o) = objddl::try_parse(&mut p)? {
                out.push(Parsed::ObjDdl(Box::new(o)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(e) = extddl::try_parse(&mut p)? {
                out.push(Parsed::ExtDdl(Box::new(e)));
                expecting_delimiter = true;
                continue;
            }
            if let Some(r) = roles::try_parse(&mut p)? {
                out.push(Parsed::Role(Box::new(r)));
                expecting_delimiter = true;
                continue;
            }
            match typeddl::try_parse(&mut p)? {
                Some(t) => out.push(Parsed::TypeDdl(Box::new(t))),
                None => {
                    let stmt = p.parse_statement()?;
                    if matches!(stmt, sq::Statement::CreateSchema { .. }) {
                        // Schema elements follow without a delimiter (CREATE TABLE/VIEW/INDEX/
                        // SEQUENCE/TRIGGER, GRANT).
                        let at = p.peek_token().span.start;
                        let mut elements = Vec::new();
                        while matches!(&p.peek_token().token, Token::Word(w) if w.value.eq_ignore_ascii_case("CREATE") || w.value.eq_ignore_ascii_case("GRANT"))
                        {
                            if matches!(&p.peek_token().token, Token::Word(w) if w.value.eq_ignore_ascii_case("GRANT")) {
                                elements.push(Parsed::Role(Box::new(roles::schema_element(&mut p)?)));
                                continue;
                            }
                            schema_elements::check_create(&p)?;
                            if funcddl::at_create_trigger(&p)
                                && let Some(t) = funcddl::try_parse(&mut p)?
                            {
                                elements.push(Parsed::FuncDdl(Box::new(t)));
                                continue;
                            }
                            elements.push(Parsed::Sql(Box::new(p.parse_statement()?)));
                        }
                        out.push(Parsed::Schema(Box::new(stmt), elements, at));
                    } else {
                        out.push(Parsed::Sql(Box::new(stmt)));
                    }
                }
            }
            expecting_delimiter = true;
        }
        Ok(out)
    })();
    if parsed.is_err() {
        FAILED_AT.with(|f| f.set(Some(p.index())));
    }
    parsed
}

/// Parses exactly one statement (the extended-query `Parse` message). Postgres rejects
/// multiple commands in a prepared statement with 42601.
pub fn parse_one(sql: &str) -> SqlResult<Statement> {
    let mut stmts = parse(sql)?;
    if stmts.len() > 1 {
        return Err(SqlError::syntax("cannot insert multiple commands into a prepared statement"));
    }
    Ok(stmts.pop().unwrap_or(Statement::Empty))
}

/// Rewrites Postgres syntax that sqlparser does not accept into equivalent syntax it does,
/// for constructs pgmem treats identically: `FOR NO KEY UPDATE` / `FOR KEY SHARE` row locks
/// (row locks are no-ops), `DROP INDEX CONCURRENTLY` / `REINDEX`-style modifiers, `AT LOCAL`
/// (`AT TIME ZONE current_setting('TimeZone')`, as Postgres defines it), `COLLATION FOR (x)`
/// (`pg_catalog.pg_collation_for(x)`), the `TABLE t`
/// statement (`SELECT * FROM t`) and `BETWEEN [A]SYMMETRIC` (the low bound wrapped in
/// [`SYMMETRIC_MARKER`]). Works on tokens, so string literals and identifiers are never
/// touched. Returns None if nothing changed.
/// Wraps the argument of `VARIADIC` in function calls (sqlparser lacks the keyword).
pub(crate) const VARIADIC_MARKER: &str = "__pgmem_variadic";

/// The calls that `ANY` / `SOME` and `ALL` after `OPERATOR(...)` are parsed as (see [`rewrite_operator_any`]).
pub(crate) const ANY_MARKER: &str = "__pgmem_quantified_any";
pub(crate) const ALL_MARKER: &str = "__pgmem_quantified_all";

/// The index (into `sig`) of the parenthesis closing the one at `sig[k]`.
fn matching_paren(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], k: usize) -> Option<usize> {
    use sqlparser::tokenizer::Token;
    let mut depth = 0usize;
    for (n, &j) in sig.iter().enumerate().skip(k) {
        match tokens[j] {
            Token::LParen => depth += 1,
            Token::RParen => {
                depth -= 1;
                if depth == 0 {
                    return Some(n);
                }
            }
            _ => {}
        }
    }
    None
}

/// `ROLLUP ((a)::text, b)` → `ROLLUP (((a)::text), b)`, also for CUBE and GROUPING SETS: sqlparser
/// takes a parenthesis that starts an element for the parentheses around all of it.
fn rewrite_grouping_elements(tokens: &Tokens, sig: &[usize], k: usize, insert_after: &mut std::collections::HashMap<usize, String>) {
    use sqlparser::tokenizer::Token;
    let word = |k: usize, w: &str| {
        sig.get(k).is_some_and(|&j| matches!(&tokens[j], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w)))
    };
    let is = |k: usize, t: &Token| sig.get(k).is_some_and(|&j| tokens[j] == *t);
    let list = word(k, "ROLLUP") || word(k, "CUBE") || (word(k, "SETS") && k > 0 && word(k - 1, "GROUPING"));
    if !list || !is(k + 1, &Token::LParen) {
        return;
    }
    let Some(close) = matching_paren(tokens, sig, k + 1) else { return };
    let mut start = k + 2;
    while start < close {
        let mut end = start;
        while end < close && !is(end, &Token::Comma) {
            end = if is(end, &Token::LParen) { matching_paren(tokens, sig, end).unwrap_or(close) } else { end } + 1;
        }
        if is(start, &Token::LParen) && matching_paren(tokens, sig, start).is_some_and(|c| c + 1 < end) {
            insert_after.entry(sig[start - 1]).or_default().push('(');
            // Before what an element inside this one, which ends here too, has added.
            insert_after.entry(sig[end - 1]).or_default().insert(0, ')');
        }
        start = end + 1;
    }
}

type Tokens = [sqlparser::tokenizer::Token];

/// Whether `sig[k]` opens parentheses around one expression.
fn one_argument(tokens: &Tokens, sig: &[usize], k: usize) -> bool {
    use sqlparser::tokenizer::Token;
    if sig.get(k).is_none_or(|&j| tokens[j] != Token::LParen) {
        return false;
    }
    let Some(close) = matching_paren(tokens, sig, k) else { return false };
    let mut depth = 0usize;
    let list = sig[k + 1..close].iter().any(|&j| {
        match tokens[j] {
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket => depth = depth.saturating_sub(1),
            _ => {}
        }
        depth == 0 && tokens[j] == Token::Comma
    });
    close > k + 1 && !list
}

fn is_word(tokens: &Tokens, sig: &[usize], k: usize, w: &str) -> bool {
    use sqlparser::tokenizer::Token;
    sig.get(k).is_some_and(|&j| matches!(&tokens[j], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w)))
}

/// `RETURNING WITH (OLD AS o, NEW AS n) items` → `RETURNING __pgmem_returning_aliases('o', 'n'), items`.
fn rewrite_returning_with(
    tokens: &Tokens,
    sig: &[usize],
    k: usize,
    drop: &mut [bool],
    insert_after: &mut std::collections::HashMap<usize, String>,
) -> bool {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "RETURNING")
        && is_word(tokens, sig, k + 1, "WITH")
        && sig.get(k + 2).is_some_and(|&j| tokens[j] == Token::LParen))
    {
        return false;
    }
    let Some(close) = matching_paren(tokens, sig, k + 2) else { return false };
    let (mut old, mut new) = ("old".to_owned(), "new".to_owned());
    for w in sig[k + 3..close].split(|&j| tokens[j] == Token::Comma) {
        if let [which, as_, name] = w
            && matches!(&tokens[*as_], Token::Word(x) if x.value.eq_ignore_ascii_case("AS"))
            && let Token::Word(n) = &tokens[*name]
        {
            let n = if n.quote_style.is_some() { n.value.clone() } else { n.value.to_lowercase() };
            match &tokens[*which] {
                Token::Word(x) if x.value.eq_ignore_ascii_case("OLD") => old = n,
                Token::Word(x) if x.value.eq_ignore_ascii_case("NEW") => new = n,
                _ => {}
            }
        }
    }
    insert_after.insert(sig[k], format!(" {RETURNING_ALIASES_MARKER}('{}', '{}'),", old.replace('\'', "''"), new.replace('\'', "''")));
    for &j in &sig[k + 1..=close] {
        drop[j] = true;
    }
    true
}

/// Puts a marker locking clause `FOR SHARE OF marker` before the one starting at `sig[k]`
/// (its FOR): the lowering gives the next clause the marker's strength.
fn lock_marker(insert_after: &mut std::collections::HashMap<usize, String>, sig: &[usize], k: usize, marker: &str) {
    if k > 0 {
        insert_after.insert(sig[k - 1], format!(" FOR SHARE OF {marker}"));
    }
}

/// CREATE [OR REPLACE] [MATERIALIZED] VIEW name ... `WITH [CASCADED | LOCAL] CHECK OPTION` /
/// `WITH [NO] DATA` at the end of the statement: recorded by view name and stripped.
fn rewrite_view_options(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    if !is_word(tokens, sig, k, "WITH") {
        return;
    }
    let end = |o: usize| sig.get(k + o).is_none_or(|&j| matches!(tokens[j], Token::SemiColon | Token::EOF));
    let (len, check, local, data) = if is_word(tokens, sig, k + 1, "CHECK") && is_word(tokens, sig, k + 2, "OPTION") && end(3) {
        (3, true, false, true)
    } else if (is_word(tokens, sig, k + 1, "CASCADED") || is_word(tokens, sig, k + 1, "LOCAL"))
        && is_word(tokens, sig, k + 2, "CHECK")
        && is_word(tokens, sig, k + 3, "OPTION")
        && end(4)
    {
        (4, true, is_word(tokens, sig, k + 1, "LOCAL"), true)
    } else if is_word(tokens, sig, k + 1, "DATA") && end(2) {
        (2, false, false, true)
    } else if is_word(tokens, sig, k + 1, "NO") && is_word(tokens, sig, k + 2, "DATA") && end(3) {
        (3, false, false, false)
    } else {
        return;
    };
    // The statement's CREATE ... VIEW name.
    let start = sig[..k].iter().rposition(|&j| tokens[j] == Token::SemiColon).map_or(0, |p| p + 1);
    let Some(v) = (start..k).find(|&n| is_word(tokens, sig, n, "VIEW")) else { return };
    if !is_word(tokens, sig, start, "CREATE") {
        return;
    }
    let Some(Token::Word(w)) = sig.get(v + 1).map(|&j| &tokens[j]) else { return };
    let mut name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() };
    // A qualified name: the last part.
    let mut n = v + 2;
    while sig.get(n).is_some_and(|&j| tokens[j] == Token::Period) {
        if let Some(Token::Word(w)) = sig.get(n + 1).map(|&j| &tokens[j]) {
            name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() };
        }
        n += 2;
    }
    for o in 0..len {
        drop[sig[k + o]] = true;
    }
    VIEW_OPTIONS.with(|c| c.borrow_mut().push((name, check, local, data)));
}

/// `CREATE [UNIQUE] INDEX ... ON ONLY table`: records, for every CREATE INDEX in statement
/// order, whether it had ONLY, and strips the ONLY sqlparser lacks.
fn rewrite_index_only(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    if !is_word(tokens, sig, k, "CREATE") {
        return;
    }
    let start = if is_word(tokens, sig, k + 1, "UNIQUE") { k + 2 } else { k + 1 };
    if !is_word(tokens, sig, start, "INDEX") {
        return;
    }
    let mut n = start + 1;
    while let Some(&j) = sig.get(n) {
        if matches!(tokens[j], Token::SemiColon | Token::EOF | Token::LParen) {
            break;
        }
        if is_word(tokens, sig, n, "ON") {
            let only = is_word(tokens, sig, n + 1, "ONLY");
            if only {
                drop[sig[n + 1]] = true;
            }
            INDEX_ONLY.with(|c| c.borrow_mut().push_back(only));
            return;
        }
        n += 1;
    }
}

/// `ON DELETE SET NULL (cols)` / `SET DEFAULT (cols)`: records every such action's column list
/// (empty without one) and strips the list sqlparser lacks.
fn rewrite_fk_set_columns(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "ON")
        && is_word(tokens, sig, k + 1, "DELETE")
        && is_word(tokens, sig, k + 2, "SET")
        && (is_word(tokens, sig, k + 3, "NULL") || is_word(tokens, sig, k + 3, "DEFAULT")))
    {
        return;
    }
    let mut cols = Vec::new();
    if sig.get(k + 4).is_some_and(|&j| tokens[j] == Token::LParen)
        && let Some(close) = matching_paren(tokens, sig, k + 4)
    {
        for &j in &sig[k + 4..=close] {
            if let Token::Word(w) = &tokens[j] {
                cols.push(if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() });
            }
            drop[j] = true;
        }
    }
    FK_SET_COLUMNS.with(|c| c.borrow_mut().push_back(cols));
}

/// Marker column standing for an expression in an ON CONFLICT target (`rewrite_conflict_exprs`).
pub(crate) const CONFLICT_EXPR_MARKER: &str = "__pgmem_conflict_expr_";

/// The expression text a conflict-target marker column stands for.
pub(crate) fn conflict_expr(column: &str) -> Option<String> {
    let n: usize = column.strip_prefix(CONFLICT_EXPR_MARKER)?.parse().ok()?;
    CONFLICT_EXPRS.with(|c| c.borrow().get(n).cloned())
}

/// `ON CONFLICT (lower(email), id)`: each element that is not a plain column becomes a marker
/// column (sqlparser takes only column names); the lowering parses the recorded text.
fn rewrite_conflict_exprs(
    tokens: &Tokens,
    sig: &[usize],
    k: usize,
    drop: &mut [bool],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "ON")
        && is_word(tokens, sig, k + 1, "CONFLICT")
        && sig.get(k + 2).is_some_and(|&j| tokens[j] == Token::LParen))
    {
        return;
    }
    let Some(close) = matching_paren(tokens, sig, k + 2) else { return };
    // Elements: runs of significant tokens between top-level commas.
    let mut elements: Vec<Vec<usize>> = vec![Vec::new()];
    let mut depth = 0usize;
    for n in k + 3..close {
        match tokens[sig[n]] {
            Token::Comma if depth == 0 => elements.push(Vec::new()),
            Token::LParen => {
                depth += 1;
                elements.last_mut().unwrap_or_else(|| unreachable!()).push(n);
            }
            Token::RParen => {
                depth = depth.saturating_sub(1);
                elements.last_mut().unwrap_or_else(|| unreachable!()).push(n);
            }
            _ => elements.last_mut().unwrap_or_else(|| unreachable!()).push(n),
        }
    }
    for el in elements {
        if el.len() <= 1 {
            continue;
        }
        let text = tokens_sql(&tokens[sig[el[0]]..=sig[el[el.len() - 1]]]);
        let n = CONFLICT_EXPRS.with(|c| {
            let mut c = c.borrow_mut();
            c.push(text);
            c.len() - 1
        });
        for d in &mut drop[sig[el[0]]..=sig[el[el.len() - 1]]] {
            *d = true;
        }
        insert_after.insert(sig[el[0] - 1], format!(" {CONFLICT_EXPR_MARKER}{n}"));
    }
}

/// `WHERE CURRENT OF cursor` → `WHERE __pgmem_current_of('cursor', ctid, tableoid)`.
fn rewrite_current_of(
    tokens: &Tokens,
    sig: &[usize],
    k: usize,
    drop: &mut [bool],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "WHERE") && is_word(tokens, sig, k + 1, "CURRENT") && is_word(tokens, sig, k + 2, "OF")) {
        return;
    }
    let Some(Token::Word(name)) = sig.get(k + 3).map(|&j| &tokens[j]) else { return };
    let name = if name.quote_style.is_some() { name.value.clone() } else { name.value.to_lowercase() };
    for n in 1..=3 {
        drop[sig[k + n]] = true;
    }
    insert_after.insert(sig[k], format!(" {CURRENT_OF_FN}('{}', ctid, tableoid)", name.replace('\'', "''")));
}

/// `WITH RECURSIVE name AS (...) SEARCH ... / CYCLE ...` (recorded, then stripped).
fn rewrite_search_cycle(tokens: &Tokens, sig: &[usize], k: usize, drop: &mut [bool]) -> bool {
    use sqlparser::tokenizer::Token;
    if !(is_word(tokens, sig, k, "SEARCH") || is_word(tokens, sig, k, "CYCLE"))
        || k == 0
        || !(tokens[sig[k - 1]] == Token::RParen || drop[sig[k - 1]])
    {
        return false;
    }
    let Some(name) = cte_name_before(tokens, sig, k) else { return false };
    let Some(len) = search_cycle::strip(tokens, sig, k, &name) else { return false };
    for &j in &sig[k..k + len] {
        drop[j] = true;
    }
    true
}

/// A window frame's `EXCLUDE CURRENT ROW | GROUP | TIES | NO OTHERS` becomes a marker first in
/// the window's PARTITION BY: `__pgmem_frame_exclude('current row')`.
fn rewrite_frame_exclude(
    tokens: &Tokens,
    sig: &[usize],
    k: usize,
    drop: &mut [bool],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    let at = |o: usize, w: &str| is_word(tokens, sig, k + o, w);
    if !at(0, "EXCLUDE") {
        return;
    }
    let kind = if at(1, "CURRENT") && at(2, "ROW") {
        ("current row", 2)
    } else if at(1, "GROUP") {
        ("group", 1)
    } else if at(1, "TIES") {
        ("ties", 1)
    } else if at(1, "NO") && at(2, "OTHERS") {
        ("no others", 2)
    } else {
        return;
    };
    let mut depth = 0usize;
    let Some(open) = sig[..k].iter().rposition(|&j| match tokens[j] {
        Token::RParen => {
            depth += 1;
            false
        }
        Token::LParen if depth > 0 => {
            depth -= 1;
            false
        }
        Token::LParen => true,
        _ => false,
    }) else {
        return;
    };
    for n in 0..=kind.1 {
        drop[sig[k + n]] = true;
    }
    let marker = format!("{FRAME_EXCLUDE_MARKER}('{}')", kind.0);
    if is_word(tokens, sig, open + 1, "PARTITION") && is_word(tokens, sig, open + 2, "BY") {
        insert_after.insert(sig[open + 2], format!(" {marker},"));
    } else if sig.get(open + 1).is_some_and(|&j| matches!(&tokens[j], Token::Word(_)))
        && !["ORDER", "ROWS", "RANGE", "GROUPS"].iter().any(|w| is_word(tokens, sig, open + 1, w))
    {
        // `OVER (base_window ...)`.
        insert_after.insert(sig[open + 1], format!(" PARTITION BY {marker}"));
    } else {
        insert_after.insert(sig[open], format!("PARTITION BY {marker} "));
    }
}

/// The name of the CTE whose body ends just before `sig[k]` (skipping a SEARCH clause
/// already stripped there): `name [(cols)] AS [[NOT] MATERIALIZED] (body)`.
fn cte_name_before(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], k: usize) -> Option<String> {
    use sqlparser::tokenizer::Token;
    let word = |j: usize, w: &str| matches!(&tokens[j], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    // Back over a stripped SEARCH clause to the body's closing parenthesis.
    let mut close = k - 1;
    while close > 0 && tokens[sig[close]] != Token::RParen {
        close -= 1;
    }
    let mut depth = 0usize;
    let mut open = close;
    loop {
        match tokens[sig[open]] {
            Token::RParen => depth += 1,
            Token::LParen => {
                depth -= 1;
                if depth == 0 {
                    break;
                }
            }
            _ => {}
        }
        open = open.checked_sub(1)?;
    }
    let mut j = open.checked_sub(1)?;
    while word(sig[j], "MATERIALIZED") || word(sig[j], "NOT") {
        j = j.checked_sub(1)?;
    }
    if !word(sig[j], "AS") {
        return None;
    }
    j = j.checked_sub(1)?;
    if tokens[sig[j]] == Token::RParen {
        while tokens[sig[j]] != Token::LParen {
            j = j.checked_sub(1)?;
        }
        j = j.checked_sub(1)?;
    }
    match &tokens[sig[j]] {
        Token::Word(w) if w.quote_style.is_some() => Some(w.value.clone()),
        Token::Word(w) => Some(w.value.to_lowercase()),
        _ => None,
    }
}

/// PostgreSQL 18's keyword list (word, catcode, barelabel, catdesc, baredesc), recorded from the server.
pub const KEYWORDS: &str = include_str!("pg_keywords.tsv");

/// PostgreSQL keywords that cannot be a `STORAGE` / `COMPRESSION` column option value
/// (`ColId` excludes reserved and type_func_name keywords; `DEFAULT` is the one special
/// reserved word the grammar accepts).
const COLID_REJECTED: &[&str] = &[
    "all",
    "analyse",
    "analyze",
    "and",
    "any",
    "array",
    "as",
    "asc",
    "asymmetric",
    "authorization",
    "binary",
    "both",
    "case",
    "cast",
    "check",
    "collate",
    "collation",
    "column",
    "concurrently",
    "constraint",
    "create",
    "cross",
    "current_catalog",
    "current_date",
    "current_role",
    "current_schema",
    "current_time",
    "current_timestamp",
    "current_user",
    "deferrable",
    "desc",
    "distinct",
    "do",
    "else",
    "end",
    "except",
    "false",
    "fetch",
    "for",
    "foreign",
    "freeze",
    "from",
    "full",
    "grant",
    "group",
    "having",
    "ilike",
    "in",
    "initially",
    "inner",
    "intersect",
    "into",
    "is",
    "isnull",
    "join",
    "lateral",
    "leading",
    "left",
    "like",
    "limit",
    "localtime",
    "localtimestamp",
    "natural",
    "not",
    "notnull",
    "null",
    "offset",
    "on",
    "only",
    "or",
    "order",
    "outer",
    "overlaps",
    "placing",
    "primary",
    "references",
    "returning",
    "right",
    "select",
    "session_user",
    "similar",
    "some",
    "symmetric",
    "system_user",
    "table",
    "tablesample",
    "then",
    "to",
    "trailing",
    "true",
    "union",
    "unique",
    "user",
    "using",
    "variadic",
    "verbose",
    "when",
    "where",
    "window",
    "with",
];

fn colid_rejected(word: &str) -> bool {
    let lower = word.to_ascii_lowercase();
    lower != "default" && COLID_REJECTED.contains(&lower.as_str())
}

/// The column definition an inline `STORAGE` / `COMPRESSION` option belongs to, when it sits
/// in a valid position (after the type, before column constraints, at most once each):
/// `(col_start, is_storage, marker_prefix)`.
fn inline_column_attr_site(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], k: usize) -> Option<(usize, bool, &'static str)> {
    use sqlparser::tokenizer::Token;
    let Token::Word(w) = &tokens[sig[k]] else { return None };
    if w.quote_style.is_some() {
        return None;
    }
    let prefix = if w.value.eq_ignore_ascii_case("STORAGE") {
        "__pgmem_storage:"
    } else if w.value.eq_ignore_ascii_case("COMPRESSION") {
        "__pgmem_compression:"
    } else {
        return None;
    };
    let is_storage = prefix == "__pgmem_storage:";
    let word_at =
        |n: usize, w: &str| matches!(&tokens[sig[n]], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    let start = sig[..k].iter().rposition(|&j| tokens[j] == Token::SemiColon).map_or(0, |p| p + 1);
    let is_create = matches!(&tokens[sig[start]], Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case("CREATE"))
        && (1..=4).any(|o| word_at(start + o, "TABLE"));
    let is_alter = word_at(start, "ALTER") && word_at(start + 1, "TABLE");
    if !is_create && !is_alter {
        return None;
    }
    let col_start = if is_create {
        let mut depth = 0i32;
        let mut partition_of = false;
        for n in start..k {
            match &tokens[sig[n]] {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                _ if depth == 0 && word_at(n, "PARTITION") && word_at(n + 1, "OF") => partition_of = true,
                _ => {}
            }
        }
        if partition_of || depth != 1 {
            return None;
        }
        let mut depth = 0i32;
        let mut elem = start;
        for n in (start..k).rev() {
            match &tokens[sig[n]] {
                Token::RParen => depth += 1,
                Token::LParen if depth == 0 => {
                    elem = n + 1;
                    break;
                }
                Token::LParen => depth -= 1,
                Token::Comma if depth == 0 => {
                    elem = n + 1;
                    break;
                }
                _ => {}
            }
        }
        let &first = sig.get(elem)?;
        let Token::Word(name) = &tokens[first] else { return None };
        if name.quote_style.is_none()
            && (name.value.starts_with(LIKE_MARKER)
                || ["CONSTRAINT", "PRIMARY", "UNIQUE", "CHECK", "FOREIGN", "EXCLUDE", "LIKE"]
                    .iter()
                    .any(|kw| name.value.eq_ignore_ascii_case(kw)))
        {
            return None;
        }
        elem
    } else {
        let mut depth = 0i32;
        let mut action_start = start;
        let mut add_at = None;
        for n in start..k {
            match tokens[sig[n]] {
                Token::LParen => depth += 1,
                Token::RParen => depth -= 1,
                Token::Comma if depth == 0 => {
                    action_start = n + 1;
                    add_at = None;
                }
                _ if depth == 0 && word_at(n, "ADD") => add_at = Some(n),
                _ => {}
            }
        }
        let mut p = add_at.map(|n| n + 1)?;
        if action_start > p {
            return None;
        }
        if word_at(p, "COLUMN") {
            p += 1;
        }
        if word_at(p, "IF") && word_at(p + 1, "NOT") && word_at(p + 2, "EXISTS") {
            p += 3;
        }
        p
    };
    if k <= col_start + 1 {
        return None;
    }
    let mut depth = 0i32;
    let mut seen_storage = false;
    let mut seen_compression = false;
    for n in (col_start + 1)..k {
        match &tokens[sig[n]] {
            Token::LParen => depth += 1,
            Token::RParen => depth -= 1,
            _ if depth == 0 => {
                let Token::Word(x) = &tokens[sig[n]] else { continue };
                if x.quote_style.is_none() {
                    if x.value.eq_ignore_ascii_case("STORAGE") {
                        seen_storage = true;
                    } else if x.value.eq_ignore_ascii_case("COMPRESSION") {
                        seen_compression = true;
                    } else if ["NOT", "NULL", "DEFAULT", "PRIMARY", "UNIQUE", "CHECK", "REFERENCES", "GENERATED", "COLLATE", "CONSTRAINT"]
                        .iter()
                        .any(|kw| x.value.eq_ignore_ascii_case(kw))
                    {
                        return None;
                    }
                }
            }
            _ => {}
        }
    }
    if (is_storage && (seen_storage || seen_compression)) || (!is_storage && seen_compression) {
        return None;
    }
    Some((col_start, is_storage, prefix))
}

/// Postgres' `syntax error at or near "X"` for inline `STORAGE`/`COMPRESSION` followed by
/// something that cannot be their value (a reserved keyword, a literal, `)`, ...).
fn precheck_column_attrs(original: &str, sql: &str) -> SqlResult<()> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let lower = sql.to_ascii_lowercase();
    if !lower.contains("storage") && !lower.contains("compression") {
        return Ok(());
    }
    let Ok(with_loc) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location() else { return Ok(()) };
    let tokens: Vec<Token> = with_loc.iter().map(|t| t.token.clone()).collect();
    let sig: Vec<usize> =
        tokens.iter().enumerate().filter(|(_, t)| !matches!(t, Token::Whitespace(_) | Token::EOF)).map(|(i, _)| i).collect();
    let positions = Positions::new(original, sql);
    for k in 0..sig.len() {
        let Some((_, is_storage, _)) = inline_column_attr_site(&tokens, &sig, k) else { continue };
        let Some(&next) = sig.get(k + 1) else {
            return Err(SqlError::syntax("syntax error at end of input"));
        };
        let valid = matches!(&tokens[next], Token::Word(w) if w.quote_style.is_some() || !colid_rejected(&w.value));
        // STORAGE comes before COMPRESSION, each at most once: a repeated or misplaced one is
        // the error, not the option before it.
        let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
        let misplaced =
            sig.get(k + 2).copied().filter(|&t| valid && (word(&tokens[t], "STORAGE") || (word(&tokens[t], "COMPRESSION") && !is_storage)));
        if !valid || misplaced.is_some() {
            let next = misplaced.unwrap_or(next);
            let e = SqlError::syntax(format!("syntax error at or near \"{}\"", tokens[next]));
            let e = match positions.at(with_loc[next].span.start) {
                Some(p) => e.with_position(p),
                None => e,
            };
            return Err(e);
        }
    }
    Ok(())
}

/// Inline column `STORAGE value` / `COMPRESSION value` (sqlparser has no column option for
/// them). Valid ones are replaced by a `COMMENT '__pgmem_*:value'` marker that
/// `lower_column_def` turns back into a column constraint.
fn rewrite_column_attrs(
    tokens: &[sqlparser::tokenizer::Token],
    sig: &[usize],
    k: usize,
    drop: &mut [bool],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    let Some((_, _, prefix)) = inline_column_attr_site(tokens, sig, k) else { return };
    let Some(&next) = sig.get(k + 1) else { return };
    let Token::Word(value_word) = &tokens[next] else { return };
    let value = if value_word.quote_style.is_some() { value_word.value.clone() } else { value_word.value.to_lowercase() };
    let literal = value.replace('\'', "''");
    drop[sig[k]] = true;
    drop[next] = true;
    let Some(prev) = (0..k).rev().find(|&n| !drop[sig[n]]).map(|n| sig[n]) else { return };
    insert_after.entry(prev).or_default().push_str(&format!(" COMMENT '{prefix}{literal}'"));
}

/// `t.*::type` or `t.* = u`, a whole row in a select item (view definitions print the first) →
/// `t."*"::type`, `t."*" = u`: sqlparser ends the item after `t.*`. The quoted name lowers to the
/// same column reference as `t.*` elsewhere; a bare `t` could name a column.
fn rewrite_whole_row(tokens: &Tokens, sig: &[usize], k: usize, replace: &mut [Option<&str>]) {
    use sqlparser::tokenizer::Token;
    let token = |k: usize| sig.get(k).map(|&j| &tokens[j]);
    let row = matches!(token(k), Some(Token::Word(_))) && token(k + 1) == Some(&Token::Period) && token(k + 2) == Some(&Token::Mul);
    use Token::{DoubleColon, Eq, Gt, GtEq, Lt, LtEq, Minus, Neq, Plus, StringConcat};
    let operator = matches!(token(k + 3), Some(DoubleColon | Eq | Neq | Lt | LtEq | Gt | GtEq | Plus | Minus | StringConcat));
    if row && (operator || ["IS", "IN", "NOT", "BETWEEN", "OPERATOR"].iter().any(|w| is_word(tokens, sig, k + 3, w))) {
        replace[sig[k + 2]] = Some("\"*\"");
    }
}

/// `x OPERATOR(pg_catalog.=) ANY (...)` → `x OPERATOR(pg_catalog.=) __pgmem_quantified_any((...))`:
/// sqlparser takes only the bare comparison operators before `ANY`, `SOME` and `ALL`.
fn rewrite_operator_any(tokens: &Tokens, sig: &[usize], k: usize, replace: &mut [Option<&str>]) {
    use sqlparser::tokenizer::Token;
    if !is_word(tokens, sig, k, "OPERATOR") || sig.get(k + 1).is_none_or(|&j| tokens[j] != Token::LParen) {
        return;
    }
    let Some(quantifier) = matching_paren(tokens, sig, k + 1).map(|close| close + 1) else { return };
    let marker = if is_word(tokens, sig, quantifier, "ALL") {
        "__pgmem_quantified_all("
    } else if ["ANY", "SOME"].iter().any(|w| is_word(tokens, sig, quantifier, w)) {
        "__pgmem_quantified_any("
    } else {
        return;
    };
    if sig.get(quantifier + 1).is_some_and(|&j| tokens[j] == Token::LParen)
        && let Some(end) = matching_paren(tokens, sig, quantifier + 1)
    {
        replace[sig[quantifier]] = Some(marker);
        replace[sig[end]] = Some("))");
    }
}

fn rewrite_unsupported(sql: &str) -> Option<String> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let assigned = rewrite_subscripted_targets(sql);
    let sql = assigned.as_deref().unwrap_or(sql);
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    // Indexes of significant (non-whitespace) tokens.
    let sig: Vec<usize> = tokens.iter().enumerate().filter(|(_, t)| !matches!(t, Token::Whitespace(_))).map(|(i, _)| i).collect();
    let mut drop = vec![false; tokens.len()];
    // Text inserted after a token.
    let mut insert_after: std::collections::HashMap<usize, String> = std::collections::HashMap::new();
    let mut replace: Vec<Option<&str>> = vec![None; tokens.len()];
    for (k, &i) in sig.iter().enumerate() {
        if word(&tokens[i], "CREATE") && sig.get(k + 1).is_some_and(|&j| word(&tokens[j], "DATABASE")) {
            rewrite_create_database_template(&tokens, &sig, k, &mut drop);
        }
        if word(&tokens[i], "DROP") && sig.get(k + 1).is_some_and(|&j| word(&tokens[j], "DATABASE")) {
            rewrite_drop_database_force(&tokens, &sig, k, &mut drop);
        }
        // `(expr).*` → `__pgmem_field_star((expr))`.
        if tokens[i] == Token::RParen
            && sig.get(k + 1).is_some_and(|&j| tokens[j] == Token::Period)
            && sig.get(k + 2).is_some_and(|&j| tokens[j] == Token::Mul)
        {
            let mut depth = 0usize;
            let open = sig[..=k].iter().rev().find(|&&j| {
                match tokens[j] {
                    Token::RParen => depth += 1,
                    Token::LParen => depth -= 1,
                    _ => {}
                }
                depth == 0
            });
            if let Some(&open) = open {
                replace[open] = Some("__pgmem_field_star((");
                replace[i] = Some("))");
                drop[sig[k + 1]] = true;
                drop[sig[k + 2]] = true;
            }
            continue;
        }
        let at = |o: usize, w: &str| sig.get(k + o).is_some_and(|&j| word(&tokens[j], w));
        // `substring(x SIMILAR p ESCAPE e)` → `substring(x, p, e)`.
        if word(&tokens[i], "SUBSTRING")
            && sig.get(k + 1).is_some_and(|&j| tokens[j] == Token::LParen)
            && let Some(close) = matching_paren(&tokens, &sig, k + 1)
        {
            let mut depth = 0usize;
            let inner: Vec<usize> = sig[k + 2..close].to_vec();
            let similar = inner.iter().any(|&j| {
                match tokens[j] {
                    Token::LParen => depth += 1,
                    Token::RParen => depth = depth.saturating_sub(1),
                    _ => {}
                }
                depth == 0 && word(&tokens[j], "SIMILAR")
            });
            if similar {
                let mut depth = 0usize;
                for &j in &inner {
                    match tokens[j] {
                        Token::LParen => depth += 1,
                        Token::RParen => depth = depth.saturating_sub(1),
                        _ if depth == 0 && (word(&tokens[j], "SIMILAR") || word(&tokens[j], "ESCAPE")) => replace[j] = Some(","),
                        _ => {}
                    }
                }
            }
        }
        // `f(a, VARIADIC arr)` → `f(a, __pgmem_variadic(arr))`.
        if word(&tokens[i], "VARIADIC")
            && k > 0
            && matches!(tokens[sig[k - 1]], Token::LParen | Token::Comma)
            && let Some(open) = {
                // The call's opening parenthesis: the nearest unmatched one before.
                let mut depth = 0usize;
                sig[..k].iter().rposition(|&j| match tokens[j] {
                    Token::RParen => {
                        depth += 1;
                        false
                    }
                    Token::LParen if depth > 0 => {
                        depth -= 1;
                        false
                    }
                    Token::LParen => true,
                    _ => false,
                })
            }
            && let Some(close) = matching_paren(&tokens, &sig, open)
            && close > k
        {
            replace[i] = Some("__pgmem_variadic(");
            replace[sig[close]] = Some("))");
        }
        if rewrite_returning_with(&tokens, &sig, k, &mut drop, &mut insert_after) || rewrite_search_cycle(&tokens, &sig, k, &mut drop) {
            continue;
        }
        rewrite_grouping_elements(&tokens, &sig, k, &mut insert_after);
        rewrite_operator_any(&tokens, &sig, k, &mut replace);
        rewrite_whole_row(&tokens, &sig, k, &mut replace);
        rewrite_frame_exclude(&tokens, &sig, k, &mut drop, &mut insert_after);
        rewrite_current_of(&tokens, &sig, k, &mut drop, &mut insert_after);
        rewrite_fk_set_columns(&tokens, &sig, k, &mut drop);
        rewrite_conflict_exprs(&tokens, &sig, k, &mut drop, &mut insert_after);
        rewrite_view_options(&tokens, &sig, k, &mut drop);
        rewrite_index_only(&tokens, &sig, k, &mut drop);
        rewrite_ctas_columns(&tokens, &sig, k, &mut drop);
        rewrite_without_overlaps(&tokens, &sig, k, &mut drop);
        relopts::rewrite_constraint_with(&tokens, &sig, k, &mut drop);
        relopts::rewrite_partition_with(&tokens, &sig, k, &mut drop, &mut insert_after);
        rewrite_column_attrs(&tokens, &sig, k, &mut drop, &mut insert_after);
        // MERGE's `THEN INSERT DEFAULT VALUES` → `THEN INSERT VALUES (__pgmem_default_values())`.
        if word(&tokens[i], "THEN") && at(1, "INSERT") && at(2, "DEFAULT") && at(3, "VALUES") {
            drop[sig[k + 2]] = true;
            replace[sig[k + 3]] = Some("VALUES (__pgmem_default_values())");
        }
        // `FOR NO KEY UPDATE` / `FOR KEY SHARE` → `FOR UPDATE` / `FOR SHARE` with a marker
        // table first in OF (sqlparser has neither strength).
        if word(&tokens[i], "FOR") && at(1, "NO") && at(2, "KEY") && at(3, "UPDATE") {
            drop[sig[k + 1]] = true;
            drop[sig[k + 2]] = true;
            lock_marker(&mut insert_after, &sig, k, NO_KEY_UPDATE_MARKER);
        } else if word(&tokens[i], "FOR") && at(1, "KEY") && at(2, "SHARE") {
            drop[sig[k + 1]] = true;
            lock_marker(&mut insert_after, &sig, k, KEY_SHARE_MARKER);
        } else if word(&tokens[i], "GENERATED")
            && at(1, "ALWAYS")
            && at(2, "AS")
            && sig.get(k + 3).is_some_and(|&j| tokens[j] == Token::LParen)
            && let Some(close) = matching_paren(&tokens, &sig, k + 3)
        {
            // `GENERATED ALWAYS AS (expr) [VIRTUAL | STORED]`: sqlparser only parses STORED,
            // so wrap VIRTUAL / the PG 18 default (VIRTUAL) expression in a marker call that
            // lowering unwraps (`__pgmem_virtual(expr)`), and spell STORED.
            if sig.get(close + 1).is_some_and(|&j| word(&tokens[j], "VIRTUAL")) {
                replace[sig[k + 3]] = Some("(__pgmem_virtual(");
                replace[sig[close]] = Some("))");
                replace[sig[close + 1]] = Some("STORED");
            } else if !sig.get(close + 1).is_some_and(|&j| word(&tokens[j], "STORED")) {
                replace[sig[k + 3]] = Some("(__pgmem_virtual(");
                replace[sig[close]] = Some("))");
                insert_after.insert(sig[close], " STORED".to_owned());
            }
        } else if word(&tokens[i], "NOT") && at(1, "VALID") && at(2, "NO") && at(3, "INHERIT") {
            // `CHECK (...) NOT VALID NO INHERIT` → `NO INHERIT NOT VALID` (sqlparser takes only
            // this order).
            replace[i] = Some("NO");
            replace[sig[k + 1]] = Some("INHERIT");
            replace[sig[k + 2]] = Some("NOT");
            replace[sig[k + 3]] = Some("VALID");
        } else if word(&tokens[i], "DROP") && at(1, "INDEX") {
            // `DROP INDEX CONCURRENTLY`: the flag is recorded (see `take_drop_concurrently`) and
            // the keyword stripped, as sqlparser lacks it.
            let concurrently = at(2, "CONCURRENTLY");
            if concurrently {
                drop[sig[k + 2]] = true;
            }
            DROP_CONCURRENTLY.with(|c| c.borrow_mut().push_back(concurrently));
        } else if word(&tokens[i], "COLLATION") && at(1, "FOR") && one_argument(&tokens, &sig, k + 2) {
            replace[i] = Some("pg_catalog.pg_collation_for");
            drop[sig[k + 1]] = true;
        } else if word(&tokens[i], "AT") && at(1, "LOCAL") {
            replace[sig[k + 1]] = Some("TIME ZONE current_setting('TimeZone')");
        } else if word(&tokens[i], "TABLE") && (k == 0 || tokens[sig[k - 1]] == Token::SemiColon) {
            // `TABLE t` as a statement is `SELECT * FROM t`.
            replace[i] = Some("SELECT * FROM");
        } else if word(&tokens[i], "BETWEEN") && (at(1, "SYMMETRIC") || at(1, "ASYMMETRIC")) {
            // `BETWEEN SYMMETRIC lo AND hi` → `BETWEEN __pgmem_symmetric(lo) AND hi`: the low
            // bound is a b_expr, so it ends at the first AND outside parentheses.
            let symmetric = at(1, "SYMMETRIC");
            let mut depth = 0i32;
            let and = sig[k + 2..].iter().copied().find(|&j| {
                match tokens[j] {
                    Token::LParen | Token::LBracket => depth += 1,
                    Token::RParen | Token::RBracket => depth -= 1,
                    _ => {}
                }
                depth == 0 && word(&tokens[j], "AND")
            });
            if let Some(and) = and {
                if symmetric {
                    replace[sig[k + 1]] = Some("__pgmem_symmetric(");
                    replace[and] = Some(") AND");
                } else {
                    drop[sig[k + 1]] = true;
                }
            }
        }
    }
    rewrite_not_null_constraints(&tokens, &sig, &mut drop, &mut replace, &mut insert_after);
    rewrite_typed_tables(&tokens, &sig, &mut replace, &mut insert_after);
    if !drop.contains(&true) && replace.iter().all(Option::is_none) && insert_after.is_empty() {
        return assigned;
    }
    Some(
        tokens
            .iter()
            .zip(drop)
            .zip(replace)
            .enumerate()
            .filter(|(_, ((_, d), _))| !d)
            .map(|(i, ((t, _), r))| {
                let mut text = r.map_or_else(|| token_sql(t), str::to_owned);
                if let Some(extra) = insert_after.get(&i) {
                    text.push_str(extra);
                }
                text
            })
            .collect(),
    )
}

/// Rewrites Postgres 18's `NOT NULL ... NO INHERIT` forms sqlparser lacks:
/// - column option `NOT NULL NO INHERIT` → `NOT NULL COMMENT '__pgmem_not_null_no_inherit'`
///   (the lowering marks the preceding NOT NULL constraint NO INHERIT);
/// - table/ALTER constraint `[CONSTRAINT name] NOT NULL col [NO INHERIT]` →
///   `[CONSTRAINT name] CHECK (__pgmem_not_null(col)) [NO INHERIT]`, which the lowering turns
///   back into `TableConstraintKind::NotNull`.
fn rewrite_not_null_constraints(
    tokens: &[sqlparser::tokenizer::Token],
    sig: &[usize],
    drop: &mut [bool],
    replace: &mut [Option<&str>],
    insert_after: &mut std::collections::HashMap<usize, String>,
) {
    use sqlparser::tokenizer::Token;
    let word = |k: usize, w: &str| is_word(tokens, sig, k, w);
    let is_word_token = |k: usize| sig.get(k).is_some_and(|&j| matches!(tokens[j], Token::Word(_)));
    // Column option form: `NOT NULL NO INHERIT`. The table-constraint form has the column name
    // between NULL and NO INHERIT, so consecutive tokens are unambiguous.
    for k in 0..sig.len() {
        if word(k, "NOT") && word(k + 1, "NULL") && word(k + 2, "NO") && word(k + 3, "INHERIT") {
            if drop[sig[k]] || drop[sig[k + 1]] {
                continue;
            }
            drop[sig[k + 2]] = true;
            drop[sig[k + 3]] = true;
            insert_after.entry(sig[k + 1]).or_default().push_str(" COMMENT '__pgmem_not_null_no_inherit'");
        }
    }
    // Table constraint forms; work one statement at a time.
    let starts: Vec<usize> =
        std::iter::once(0).chain(sig.iter().enumerate().filter(|&(_, &j)| tokens[j] == Token::SemiColon).map(|(k, _)| k + 1)).collect();
    let transform = |not_k: usize,
                     col_k: usize,
                     drop: &mut [bool],
                     replace: &mut [Option<&str>],
                     insert_after: &mut std::collections::HashMap<usize, String>| {
        replace[sig[not_k]] = Some("CHECK (__pgmem_not_null(");
        drop[sig[not_k + 1]] = true;
        insert_after.entry(sig[col_k]).or_default().push_str("))");
    };
    for (si, &start) in starts.iter().enumerate() {
        let end = starts.get(si + 1).map_or(sig.len(), |&n| n.saturating_sub(1));
        if start >= end {
            continue;
        }
        let create = word(start, "CREATE") && (1..=4).any(|o| word(start + o, "TABLE")) && !word(start + 1, "SCHEMA");
        if create {
            // The column definition or PARTITION OF options list: the first top-level `(`.
            let mut open = None;
            let mut depth = 0i32;
            for k in start + 1..end {
                match tokens[sig[k]] {
                    Token::LParen if depth == 0 => {
                        open = Some(k);
                        break;
                    }
                    Token::LParen => depth += 1,
                    Token::RParen => depth -= 1,
                    _ => {
                        if depth == 0 && word(k, "AS") {
                            break;
                        }
                    }
                }
            }
            let Some(open) = open else { continue };
            let mut depth = 0i32;
            let mut at_element = true;
            for k in open + 1..end {
                match tokens[sig[k]] {
                    Token::LParen => {
                        depth += 1;
                        continue;
                    }
                    Token::RParen => {
                        if depth == 0 {
                            break;
                        }
                        depth -= 1;
                        continue;
                    }
                    Token::Comma if depth == 0 => {
                        at_element = true;
                        continue;
                    }
                    _ => {}
                }
                if depth != 0 || !at_element {
                    continue;
                }
                at_element = false;
                if word(k, "CONSTRAINT") && is_word_token(k + 1) && word(k + 2, "NOT") && word(k + 3, "NULL") && is_word_token(k + 4) {
                    transform(k + 2, k + 4, drop, replace, insert_after);
                } else if word(k, "NOT") && word(k + 1, "NULL") && is_word_token(k + 2) {
                    transform(k, k + 2, drop, replace, insert_after);
                }
            }
        } else if word(start, "ALTER") && word(start + 1, "TABLE") {
            let mut depth = 0i32;
            for k in start + 2..end {
                match tokens[sig[k]] {
                    Token::LParen => {
                        depth += 1;
                        continue;
                    }
                    Token::RParen => {
                        depth -= 1;
                        continue;
                    }
                    _ if depth == 0 && word(k, "ADD") => {
                        let mut p = k + 1;
                        if word(p, "COLUMN") {
                            continue;
                        }
                        if word(p, "CONSTRAINT") {
                            p += 2;
                        }
                        if word(p, "NOT") && word(p + 1, "NULL") && is_word_token(p + 2) {
                            transform(p, p + 2, drop, replace, insert_after);
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

fn rewrite_create_database_template(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    let template = (k + 2..sig.len()).take_while(|&n| tokens[sig[n]] != Token::SemiColon).find(|&n| word(&tokens[sig[n]], "TEMPLATE"));
    let mut template_name = None;
    if let Some(n) = template {
        let after_eq = sig.get(n + 1).is_some_and(|&j| tokens[j] == Token::Eq);
        let name_pos = n + 1 + usize::from(after_eq);
        if let Some(&name_idx) = sig.get(name_pos)
            && let Token::Word(template) = &tokens[name_idx]
        {
            template_name = Some(if template.quote_style.is_some() { template.value.clone() } else { template.value.to_ascii_lowercase() });
            for &j in &sig[n..=name_pos] {
                drop[j] = true;
            }
            if n > k + 2 && word(&tokens[sig[n - 1]], "WITH") {
                drop[sig[n - 1]] = true;
            }
        }
    }
    CREATE_DATABASE_TEMPLATE.with(|q| q.borrow_mut().push_back(template_name));
}

fn rewrite_drop_database_force(tokens: &[sqlparser::tokenizer::Token], sig: &[usize], k: usize, drop: &mut [bool]) {
    use sqlparser::tokenizer::Token;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    let force =
        (k + 2..sig.len()).take_while(|&n| tokens[sig[n]] != Token::SemiColon).find(|&n| word(&tokens[sig[n]], "WITH")).and_then(|n| {
            (n + 3 < sig.len()
                && tokens[sig[n + 1]] == Token::LParen
                && word(&tokens[sig[n + 2]], "FORCE")
                && tokens[sig[n + 3]] == Token::RParen)
                .then_some(n)
        });
    if let Some(n) = force {
        for &j in &sig[n..=n + 3] {
            drop[j] = true;
        }
    }
    DROP_DATABASE_FORCE.with(|q| q.borrow_mut().push_back(force.is_some()));
}

/// `UPDATE t SET col[i] = v, col[i].f = w`: a subscripted assignment target becomes
/// `col = store('i', (i), '.', 'f', w)` ([`pgmem_ir::STORE_FUNCTION`]).
fn rewrite_subscripted_targets(sql: &str) -> Option<String> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize().ok()?;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    let mut out = String::new();
    // Whether the next significant token starts a target of a SET list.
    let mut at_target = false;
    let mut changed = false;
    let mut depth = 0usize;
    let mut set_depth = None;
    let mut i = 0;
    while i < tokens.len() {
        let t = &tokens[i];
        if at_target
            && matches!(t, Token::Word(_))
            && let Some((eq, path)) = subscripted_target(&tokens, i)
        {
            let end = set_value_end(&tokens, eq + 1);
            let value = tokens_sql(&tokens[eq + 1..end]);
            let (column, path) = path;
            out.push_str(&format!("{column} = {}({path}{}) ", pgmem_ir::STORE_FUNCTION, value.trim()));
            changed = true;
            at_target = false;
            i = end;
            continue;
        }
        match t {
            Token::Whitespace(_) => {}
            Token::LParen | Token::LBracket => {
                depth += 1;
                at_target = false;
            }
            Token::RParen | Token::RBracket => {
                depth = depth.saturating_sub(1);
                at_target = false;
            }
            Token::Comma => at_target = set_depth == Some(depth),
            t if word(t, "SET") => {
                set_depth = Some(depth);
                at_target = true;
            }
            t if set_depth == Some(depth)
                && (*t == Token::SemiColon || ["WHERE", "FROM", "RETURNING", "WHEN"].iter().any(|w| word(t, w))) =>
            {
                set_depth = None;
                at_target = false;
            }
            _ => at_target = false,
        }
        out.push_str(&token_sql(t));
        i += 1;
    }
    changed.then_some(out)
}

/// The assignment target starting at token `start` when it has a subscript and `=` follows it:
/// where the `=` is, the text up to the first subscript, and the rest as leading arguments of
/// [`pgmem_ir::STORE_FUNCTION`].
fn subscripted_target(tokens: &[sqlparser::tokenizer::Token], start: usize) -> Option<(usize, (String, String))> {
    use sqlparser::tokenizer::Token;
    let next_sig = |from: usize| (from..tokens.len()).find(|&j| !matches!(tokens[j], Token::Whitespace(_)));
    let mut column = token_sql(&tokens[start]);
    let mut path = String::new();
    let mut j = next_sig(start + 1)?;
    loop {
        match &tokens[j] {
            Token::Eq if !path.is_empty() => return Some((j, (column, path))),
            Token::Period => {
                j = next_sig(j + 1)?;
                let Token::Word(field) = &tokens[j] else { return None };
                if path.is_empty() {
                    column.push('.');
                    column.push_str(&token_sql(&tokens[j]));
                } else {
                    let name = if field.quote_style.is_some() { field.value.clone() } else { field.value.to_lowercase() };
                    path.push_str(&format!("'.', '{}', ", name.replace('\'', "''")));
                }
            }
            Token::LBracket => {
                let (close, colon) = subscript_end(tokens, j)?;
                let bound = |a: usize, b: usize| -> String {
                    let s = tokens_sql(&tokens[a..b]);
                    if s.trim().is_empty() { "NULL".to_owned() } else { format!("({})", s.trim()) }
                };
                match colon {
                    Some(c) => path.push_str(&format!("'r', {}, {}, ", bound(j + 1, c), bound(c + 1, close))),
                    None => path.push_str(&format!("'i', {}, ", bound(j + 1, close))),
                }
                j = close;
            }
            _ => return None,
        }
        j = next_sig(j + 1)?;
    }
}

/// The `]` closing the `[` at `open`, and the `:` between a slice's bounds.
fn subscript_end(tokens: &[sqlparser::tokenizer::Token], open: usize) -> Option<(usize, Option<usize>)> {
    use sqlparser::tokenizer::Token;
    let mut depth = 0usize;
    let mut colon = None;
    for (k, t) in tokens.iter().enumerate().skip(open + 1) {
        match t {
            Token::LBracket | Token::LParen => depth += 1,
            Token::RBracket if depth == 0 => return Some((k, colon)),
            Token::RBracket | Token::RParen => depth = depth.checked_sub(1)?,
            Token::Colon if depth == 0 => colon = Some(k),
            _ => {}
        }
    }
    None
}

/// Where the value of a SET item starting at token `start` ends: at a top-level comma or the
/// end of the SET list.
fn set_value_end(tokens: &[sqlparser::tokenizer::Token], start: usize) -> usize {
    use sqlparser::tokenizer::Token;
    let word = |t: &Token, w: &str| matches!(t, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w));
    let mut depth = 0usize;
    let mut after_distinct = false;
    for (k, t) in tokens.iter().enumerate().skip(start) {
        match t {
            Token::Whitespace(_) => continue,
            Token::LParen | Token::LBracket => depth += 1,
            Token::RParen | Token::RBracket if depth == 0 => return k,
            Token::RParen | Token::RBracket => depth -= 1,
            // CASE ... END has its own WHEN.
            t if word(t, "CASE") => depth += 1,
            t if word(t, "END") => depth = depth.saturating_sub(1),
            Token::Comma | Token::SemiColon if depth == 0 => return k,
            // `a IS DISTINCT FROM b` is part of the value.
            t if depth == 0 && word(t, "FROM") && !after_distinct => return k,
            t if depth == 0 && ["WHERE", "RETURNING", "WHEN"].iter().any(|w| word(t, w)) => return k,
            _ => {}
        }
        after_distinct = word(t, "DISTINCT");
    }
    tokens.len()
}

/// Prefix recognition for utility statements sqlparser can't parse.
fn fallback_statement(sql: &str) -> Option<Statement> {
    let upper = sql.trim().trim_end_matches(';').trim().to_ascii_uppercase();
    let words: Vec<&str> = upper.split_whitespace().collect();
    let first = *words.first()?;
    let second = words.get(1).copied().unwrap_or("");
    let tag = match (first, second) {
        // Parsed in full: an error is one.
        ("SET", "TRANSACTION") => return None,
        ("SET", "LOCAL" | "SESSION") if words.get(2) == Some(&"TRANSACTION") => return None,
        ("SET", "SESSION") if words.get(2) == Some(&"CHARACTERISTICS") => return None,
        ("SET", _) => "SET",
        ("RESET", _) => "RESET",
        ("DISCARD", "ALL") => "DISCARD ALL",
        ("DISCARD", _) => "DISCARD",
        ("COMMENT", "ON") if upper.ends_with(['\'', '$']) || words.last() == Some(&"NULL") => "COMMENT",
        ("CREATE", "EXTENSION") => "CREATE EXTENSION",
        ("DROP", "EXTENSION") => "DROP EXTENSION",
        ("ANALYZE" | "ANALYSE", _) => "ANALYZE",
        ("VACUUM", _) => "VACUUM",
        ("GRANT", _) => "GRANT",
        ("REVOKE", _) => "REVOKE",
        ("ALTER", "DEFAULT") => "ALTER DEFAULT PRIVILEGES",
        ("CHECKPOINT", _) => "CHECKPOINT",
        _ => return None,
    };
    Some(Statement::NoOp { tag: tag.to_owned() })
}

/// Turns a sqlparser error into Postgres' `syntax error at or near "X"` (42601).
fn map_parser_error(err: &ParserError, sql: &str, positions: &Positions, failed_at: Option<usize>) -> SqlError {
    let text = err.to_string();
    if let ParserError::RecursionLimitExceeded = err {
        return pgmem_types::stack::depth_error();
    }
    if let Some(e) = lexer_error(&text, sql, positions) {
        return e;
    }
    if text.contains(utility::COLUMN_NUMBER_RANGE) {
        let e = SqlError::new(code::INVALID_PARAMETER_VALUE, utility::COLUMN_NUMBER_RANGE);
        return match error_location(&text).and_then(|at| positions.at(at)) {
            Some(p) => e.with_position(p),
            None => e,
        };
    }
    // sqlparser's own MERGE checks: `UPDATE is not allowed in a NOT MATCHED merge clause`.
    if let Some((what, _)) = text.split_once(" is not allowed in a ")
        && let Some(word) = what.rsplit(' ').next()
    {
        return SqlError::syntax(format!("syntax error at or near \"{word}\""));
    }
    // Before the checks for single words, which `SET` refuses as values. sqlparser goes on past some errors
    // (`SELECT a, FROM t; SET a.b = (1)`): one before the value comes first.
    if let Some(refused) = set_value::error(&text, sql, positions) {
        return grammar_error(sql, error_location(&text), positions)
            .filter(|e| e.position().zip(refused.position()).is_some_and(|(earlier, value)| earlier < value))
            .unwrap_or(refused);
    }
    // `CHECK (...) DEFERRABLE` as a column constraint.
    if (text.contains("found: DEFERRABLE") || text.contains("found: INITIALLY")) && !text.contains("Expected: EXECUTE") {
        let what = if text.contains("found: DEFERRABLE") { "DEFERRABLE" } else { "INITIALLY" };
        return SqlError::syntax(format!("misplaced {what} clause"));
    }
    let wants_name = text.contains("Expected: identifier, found: ");
    if (wants_name || text.contains("Expected: FROM, found: "))
        && let Some((token, at)) = after_delete(sql, error_location(&text), wants_name)
    {
        let e = SqlError::syntax(format!("syntax error at or near \"{token}\""));
        return match positions.at(at) {
            Some(p) => e.with_position(p),
            None => e,
        };
    }
    if let Some(e) = grammar_error(sql, error_location(&text), positions) {
        return e;
    }
    let found = text.split("found: ").nth(1).map(|rest| rest.split(" at Line:").next().unwrap_or(rest).trim().to_owned());
    let location = error_location(&text).or_else(|| failed_at.and_then(|i| failed_token(sql, i, found.as_deref()?)));
    let at = location.and_then(|at| positions.at(at));
    let end = Some(positions.end());
    let (message, position) = match found.as_deref() {
        Some("EOF") | None if text.contains("EOF") => ("syntax error at end of input".to_owned(), end),
        // `... ORDER` / `... GROUP` without BY: Postgres fails at the token after the keyword.
        Some(tok) if (tok.eq_ignore_ascii_case("ORDER") || tok.eq_ignore_ascii_case("GROUP")) && text.contains("end of statement") => {
            match error_location(&text).and_then(|at| token_after(sql, at)) {
                Some((next, loc)) if !next.eq_ignore_ascii_case("BY") => (format!("syntax error at or near \"{next}\""), positions.at(loc)),
                Some(_) => (format!("syntax error at or near \"{tok}\""), at),
                None => ("syntax error at end of input".to_owned(), end),
            }
        }
        Some(tok) => (format!("syntax error at or near \"{}\"", tok), at),
        None => (format!("syntax error: {text}"), None),
    };
    let e = SqlError::syntax(message);
    match position {
        Some(p) => e.with_position(p),
        None => e,
    }
}

/// Words that never start an expression or a list item in Postgres' grammar.
const CLAUSE_WORDS: [&str; 26] = [
    "FROM",
    "WHERE",
    "GROUP",
    "ORDER",
    "HAVING",
    "LIMIT",
    "OFFSET",
    "UNION",
    "INTERSECT",
    "EXCEPT",
    "WINDOW",
    "FETCH",
    "FOR",
    "INTO",
    "RETURNING",
    "USING",
    "ON",
    "AS",
    "AND",
    "OR",
    "ASC",
    "DESC",
    "THEN",
    "ELSE",
    "WHEN",
    "END",
];

/// The syntax error Postgres reports for text sqlparser failed on at `reported`, where that is a
/// token next to one it cannot follow (`SELECT a, FROM t`, `CASE WHEN a THEN END`,
/// `OVER (PARTITION a)`). sqlparser goes on past some of these, and takes others back to the start
/// of the construct they are in; an error it reports before that construct came first.
fn grammar_error(sql: &str, reported: Option<sqlparser::tokenizer::Location>, positions: &Positions) -> Option<SqlError> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let mut tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    tokens.retain(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF));
    let word = |k: usize, w: &str| tokens.get(k).is_some_and(|t| is_keyword(&t.token, w));
    let any = |k: usize, words: &[&str]| words.iter().any(|w| word(k, w));
    // The open parentheses and CASEs around the token being looked at.
    let mut open: Vec<usize> = Vec::new();
    let mut failed = None;
    for (k, t) in tokens.iter().enumerate() {
        let next = k + 1;
        let ends = tokens.get(next).is_none_or(|t| matches!(t.token, Token::SemiColon));
        let before = |words: &[&str]| k.checked_sub(1).is_some_and(|p| any(p, words));
        let closes = tokens.get(next).is_some_and(|t| matches!(t.token, Token::RParen | Token::Comma));
        let bad = match &t.token {
            Token::Comma => ends || closes || any(next, &CLAUSE_WORDS),
            // `trim(FROM x)`, `OVER (ORDER BY x)`, `FILTER (WHERE x)`.
            Token::LParen => {
                ends || any(next, &["GROUP", "HAVING", "LIMIT", "UNION", "THEN", "ELSE", "WHEN", "END", "AND", "OR"])
                    || word(next, "FROM") && !before(&["TRIM"])
                    || before(&["FILTER"]) && !word(next, "WHERE")
            }
            Token::Eq | Token::Plus | Token::Minus | Token::Div | Token::Lt | Token::Gt | Token::LtEq | Token::GtEq | Token::Neq => {
                ends || closes || any(next, &CLAUSE_WORDS)
            }
            Token::Word(w) if w.quote_style.is_none() && !before_dot(&tokens, k) => match w.value.to_ascii_uppercase().as_str() {
                "THEN" | "ELSE" => any(next, &["THEN", "ELSE", "WHEN", "END"]),
                "WHEN" => any(next, &["THEN", "ELSE", "WHEN", "END"]),
                "PARTITION" => k.checked_sub(2).is_some_and(|p| word(p, "OVER")) && !word(next, "BY"),
                "ORDER" => !word(next, "BY"),
                "GROUP" => {
                    !word(next, "BY")
                        && !before(&["WITHIN", "CREATE", "ALTER", "DROP", "TO", "FROM", "EXCLUDE"])
                        && !tokens.get(next).is_some_and(|t| t.token == Token::LParen)
                }
                _ => false,
            },
            _ => false,
        };
        match &t.token {
            Token::LParen => open.push(k),
            _ if word(k, "CASE") => open.push(k),
            Token::RParen => drop(open.pop()),
            _ if word(k, "END") && open.last().is_some_and(|o| word(*o, "CASE")) => drop(open.pop()),
            _ => {}
        }
        // `t.(`: nothing opens after a period.
        if t.token == Token::LParen && k.checked_sub(1).is_some_and(|p| tokens[p].token == Token::Period) {
            failed = Some(k);
            break;
        }
        if bad {
            failed = Some(next);
            break;
        }
    }
    let failed = failed?;
    let at = |k: usize| tokens.get(k).map(|t| (t.span.start.line, t.span.start.column));
    if let Some(reported) = reported.map(|r| (r.line, r.column))
        && at(failed).is_none_or(|f| reported < f)
        && open.last().is_none_or(|o| at(*o).is_some_and(|o| reported < o))
        && at(failed - 1).is_some_and(|last| reported < last)
    {
        return None;
    }
    Some(match tokens.get(failed) {
        Some(t) => {
            let e = SqlError::syntax(format!("syntax error at or near \"{}\"", t.token));
            match positions.at(t.span.start) {
                Some(p) => e.with_position(p),
                None => e,
            }
        }
        None => SqlError::syntax("syntax error at end of input").with_position(positions.end()),
    })
}

/// Whether token `k` is a part of a qualified name after its first.
fn before_dot(tokens: &[sqlparser::tokenizer::TokenWithSpan], k: usize) -> bool {
    k.checked_sub(1).is_some_and(|p| tokens[p].token == sqlparser::tokenizer::Token::Period)
}

/// The token after `DELETE`, where Postgres expects `FROM`, and where it starts, when sqlparser
/// read a list of names there (MySQL's `DELETE t, u FROM ...`; a string is a name too) and failed at the
/// token after it or, as in `DELETE t.*`, after one of its periods and commas, at `failed` (`None`: the
/// end of the text). `wants_name`: sqlparser wanted a name there. Unless a period or a comma comes before
/// it, that is the name after `DELETE FROM` or a trigger's `DELETE ON`, and the error is where it says.
fn after_delete(
    sql: &str,
    failed: Option<sqlparser::tokenizer::Location>,
    wants_name: bool,
) -> Option<(String, sqlparser::tokenizer::Location)> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    let read: Vec<_> = tokens
        .iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
        .take_while(|t| failed.is_none_or(|at| (t.span.start.line, t.span.start.column) < (at.line, at.column)))
        .collect();
    // Names and the periods and commas between them alternate, back to the keyword.
    let mut first = read.len();
    let in_list = matches!(read.last()?.token, Token::Period | Token::Comma);
    if wants_name && !in_list {
        return None;
    }
    if in_list {
        first -= 1;
    }
    loop {
        first = first.checked_sub(1)?;
        if !matches!(read[first].token, Token::Word(_) | Token::SingleQuotedString(_)) {
            return None;
        }
        let before = first.checked_sub(1)?;
        match &read[before].token {
            Token::Period | Token::Comma => first = before,
            Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("DELETE") => {
                // A list with commas follows other uses of DELETE too: `REFERENCES u ON DELETE CASCADE, 5`.
                if in_list && !starts_statement(before.checked_sub(1).map(|k| &read[k].token)) {
                    return None;
                }
                return Some((token_sql(&read[first].token), read[first].span.start));
            }
            _ => return None,
        }
    }
}

/// Whether a DELETE after the token `before` (`None`: at the start) is a statement, not a column, a
/// privilege, or the event of a trigger, a rule or a foreign key.
fn starts_statement(before: Option<&sqlparser::tokenizer::Token>) -> bool {
    use sqlparser::tokenizer::Token;
    const KEYWORDS: &[&str] = &["ALSO", "ANALYSE", "ANALYZE", "AS", "ATOMIC", "DO", "EXPLAIN", "INSTEAD", "VERBOSE"];
    match before {
        None | Some(Token::SemiColon | Token::LParen | Token::RParen) => true,
        Some(Token::Word(w)) => w.quote_style.is_none() && KEYWORDS.iter().any(|k| w.value.eq_ignore_ascii_case(k)),
        Some(_) => false,
    }
}

/// Where the token `found` is, for a sqlparser error that does not say: the one at or just
/// before the parser's `index` (parsers look at a token before they reject it).
fn failed_token(sql: &str, index: usize, found: &str) -> Option<sqlparser::tokenizer::Location> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    let significant: Vec<_> = tokens.iter().enumerate().filter(|(_, t)| !matches!(t.token, Token::Whitespace(_))).collect();
    let nearest = significant.iter().rposition(|(i, _)| *i < index.saturating_add(1)).unwrap_or(0);
    [nearest, nearest.saturating_sub(1), nearest + 1]
        .into_iter()
        .filter_map(|k| significant.get(k))
        .find(|(_, t)| t.token.to_string() == found)
        .map(|(_, t)| t.span.start)
}

/// The `Line: L, Column: C` location in a sqlparser error message.
fn error_location(text: &str) -> Option<sqlparser::tokenizer::Location> {
    let rest = text.rsplit("Line: ").next()?;
    let (line, col) = rest.split_once(", Column: ")?;
    let col: String = col.chars().take_while(char::is_ascii_digit).collect();
    Some(sqlparser::tokenizer::Location { line: line.trim().parse().ok()?, column: col.parse().ok()? })
}

/// The first token after the one starting at `at`, and where it starts.
fn token_after(sql: &str, at: sqlparser::tokenizer::Location) -> Option<(String, sqlparser::tokenizer::Location)> {
    use sqlparser::tokenizer::{Token, Tokenizer};
    let tokens = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize_with_location().ok()?;
    tokens
        .into_iter()
        .filter(|t| !matches!(t.token, Token::Whitespace(_) | Token::EOF))
        .find(|t| (t.span.start.line, t.span.start.column) > (at.line, at.column))
        .map(|t| (t.token.to_string(), t.span.start))
}

/// Tokenizer failures, worded like Postgres' scanner (`unterminated quoted string at or near
/// "'abc"`, quoting the rest of the input from where the construct opens).
fn lexer_error(text: &str, sql: &str, positions: &Positions) -> Option<SqlError> {
    let tokenizer_failure = ["Unterminated", "Expected close delimiter", "Unexpected EOF while in a multi-line comment"];
    if !tokenizer_failure.iter().any(|f| text.contains(f)) {
        return None;
    }
    let found = lexer::first_error(sql)?;
    let e = found.error(sql);
    Some(match found.offset(sql).and_then(|o| positions.at_offset(o)) {
        Some(p) => e.with_position(p),
        None => e,
    })
}

/// Postgres identifier folding: unquoted identifiers are lower-cased.
pub(crate) fn ident(i: &sq::Ident) -> String {
    if i.quote_style.is_some() { i.value.clone() } else { i.value.to_lowercase() }
}

pub(crate) fn object_name(name: &sq::ObjectName) -> SqlResult<ObjectName> {
    let mut parts = Vec::with_capacity(name.0.len());
    for part in &name.0 {
        match part {
            sq::ObjectNamePart::Identifier(i) => parts.push(ident(i)),
            sq::ObjectNamePart::Function(_) => return Err(unsupported("function-valued name parts")),
        }
    }
    Ok(ObjectName(parts))
}

pub(crate) fn unsupported(what: &str) -> SqlError {
    SqlError::new(code::FEATURE_NOT_SUPPORTED, format!("{what} is not supported by pgmem"))
}

pub(crate) fn lower_statement(stmt: sq::Statement) -> SqlResult<Statement> {
    use sq::Statement as S;
    Ok(match stmt {
        S::Query(mut q) => {
            // `SELECT ... INTO [TEMP | UNLOGGED] [TABLE] t ...` is CREATE TABLE t AS.
            if let sq::SetExpr::Select(s) = q.body.as_mut()
                && let Some(into) = s.into.take()
            {
                let name = match into.targets.as_slice() {
                    [sq::Expr::Identifier(i)] => pgmem_ir::ObjectName(vec![ident(i)]),
                    [sq::Expr::CompoundIdentifier(parts)] => pgmem_ir::ObjectName(parts.iter().map(ident).collect()),
                    _ => return Err(SqlError::syntax("syntax error at or near \"INTO\"")),
                };
                let query = query::lower_query(*q)?;
                return Ok(Statement::CreateTable(Box::new(pgmem_ir::CreateTable {
                    name,
                    if_not_exists: false,
                    temporary: into.temporary,
                    columns: Vec::new(),
                    constraints: Vec::new(),
                    as_query: Some(Box::new(query)),
                    options: pgmem_ir::CreateTableOptions { unlogged: into.unlogged, ..Default::default() },
                })));
            }
            let mut q = query::lower_query(*q)?;
            // `WITH ... INSERT / UPDATE / DELETE`: the WITH belongs to the statement.
            if let pgmem_ir::SetExpr::Dml(_) = q.body {
                let with = q.with.take();
                let pgmem_ir::SetExpr::Dml(mut inner) = q.body else { unreachable!() };
                match inner.as_mut() {
                    Statement::Insert(i) => i.with = with,
                    Statement::Update(u) => u.with = with,
                    Statement::Delete(d) => d.with = with,
                    Statement::Merge(m) => m.with = with,
                    _ => return Err(unsupported("WITH on this statement")),
                }
                return Ok(*inner);
            }
            Statement::Query(Box::new(q))
        }
        S::Insert(i) => Statement::Insert(Box::new(dml::lower_insert(i)?)),
        S::Update(u) => Statement::Update(Box::new(dml::lower_update(u)?)),
        S::Delete(d) => Statement::Delete(Box::new(dml::lower_delete(d)?)),
        S::Merge(m) => Statement::Merge(Box::new(dml::lower_merge(m)?)),
        S::CreateTable(ct) => Statement::CreateTable(Box::new(ddl::lower_create_table(ct)?)),
        S::CreateView(cv) => Statement::CreateView(Box::new(ddl::lower_create_view(cv)?)),
        S::RefreshMaterializedView(r) => Statement::RefreshMatview {
            name: object_name(&r.name)?,
            concurrently: r.concurrently,
            with_data: r.with_data.is_none_or(|d| d),
        },
        S::AlterView(av) => match av.operation {
            sq::AlterViewOperation::RenameTo { new_name } => Statement::RenameView {
                name: object_name(&av.name)?,
                new_name: object_name(&new_name)?.base().to_owned(),
                materialized: av.materialized,
                if_exists: av.if_exists,
            },
            sq::AlterViewOperation::SetOptions { options } => Statement::AlterRelOptions {
                object: if av.materialized { ObjectType::MaterializedView } else { ObjectType::View },
                name: object_name(&av.name)?,
                if_exists: av.if_exists,
                reset: false,
                options: options.iter().map(ddl::rel_option).collect::<SqlResult<Vec<_>>>()?,
            },
            _ => return Err(unsupported("this ALTER VIEW action")),
        },
        S::CreateIndex(ci) => Statement::CreateIndex(Box::new(ddl::lower_create_index(ci)?)),
        S::AlterTable(at)
            if at.operations.len() == 1
                && matches!(
                    at.operations[0],
                    sq::AlterTableOperation::SetOptionsParens { .. } | sq::AlterTableOperation::ResetOptions { .. }
                ) =>
        {
            let (reset, options) = match &at.operations[0] {
                sq::AlterTableOperation::SetOptionsParens { options } => {
                    (false, options.iter().map(ddl::rel_option).collect::<SqlResult<Vec<_>>>()?)
                }
                sq::AlterTableOperation::ResetOptions { options } => {
                    (true, options.iter().map(|n| ddl::rel_option(&sq::SqlOption::Ident(n.clone()))).collect::<SqlResult<Vec<_>>>()?)
                }
                _ => unreachable!(),
            };
            Statement::AlterRelOptions { object: ObjectType::Table, name: object_name(&at.name)?, if_exists: at.if_exists, reset, options }
        }
        S::AlterTable(at) => Statement::AlterTable(Box::new(ddl::lower_alter_table(at)?)),
        S::CreateRule(r) => rules::lower_create(r)?,
        S::DropRule(r) => rules::lower_drop(&r)?,
        S::CreatePolicy(p) => policy::lower_create(p)?,
        S::AlterPolicy(p) => policy::lower_alter(p)?,
        S::DropPolicy(p) => policy::lower_drop(&p)?,
        S::CreateSequence { name, temporary, if_not_exists, sequence_options, .. } => {
            Statement::CreateSequence(Box::new(ddl::lower_create_sequence(&name, temporary, if_not_exists, &sequence_options)?))
        }
        S::Drop { object_type, if_exists, names, cascade, .. } => {
            if object_type == sq::ObjectType::Database {
                let names = names.iter().map(|n| object_name(n).map(|n| n.base().to_owned())).collect::<SqlResult<Vec<_>>>()?;
                return Ok(Statement::DropDatabase { names, if_exists, force: take_drop_database_force() });
            }
            let object_type = match object_type {
                sq::ObjectType::Table => ObjectType::Table,
                sq::ObjectType::View => ObjectType::View,
                sq::ObjectType::MaterializedView => ObjectType::MaterializedView,
                sq::ObjectType::Index => ObjectType::Index,
                sq::ObjectType::Sequence => ObjectType::Sequence,
                sq::ObjectType::Schema => ObjectType::Schema,
                sq::ObjectType::Type => ObjectType::Type,
                other => return Err(unsupported(&format!("DROP {other}"))),
            };
            let names = names.iter().map(object_name).collect::<SqlResult<Vec<_>>>()?;
            let concurrently = object_type == ObjectType::Index && take_drop_concurrently();
            Statement::Drop(Box::new(pgmem_ir::Drop { object_type, names, if_exists, cascade, concurrently, arrays: Vec::new() }))
        }
        S::CreateType { name, representation } => {
            use pgmem_ir::CreateTypeKind as K;
            let kind = match representation {
                Some(sq::UserDefinedTypeRepresentation::Enum { labels }) => K::Enum(labels.into_iter().map(|l| l.value).collect()),
                Some(sq::UserDefinedTypeRepresentation::Composite { attributes }) => K::Composite(
                    attributes
                        .iter()
                        .map(|a| {
                            let collation = a.collation.as_ref().map(object_name).transpose()?;
                            Ok((ident(&a.name), quietly(QUIET_TYPES, || expr::lower_type(&a.data_type))?, collation))
                        })
                        .collect::<SqlResult<Vec<_>>>()?,
                ),
                // `CREATE TYPE name` (a shell type) and base types; range types are parsed in typeddl.
                _ => return Err(unsupported("this form of CREATE TYPE")),
            };
            Statement::CreateType(Box::new(pgmem_ir::CreateType { name: object_name(&name)?, kind }))
        }
        S::DropDomain(d) => Statement::Drop(Box::new(pgmem_ir::Drop {
            object_type: ObjectType::Domain,
            names: vec![object_name(&d.name)?],
            if_exists: d.if_exists,
            cascade: matches!(d.drop_behavior, Some(sq::DropBehavior::Cascade)),
            concurrently: false,
            arrays: Vec::new(),
        })),
        S::Truncate(t) => Statement::Truncate(Box::new(pgmem_ir::Truncate {
            tables: t.table_names.iter().map(|tt| object_name(&tt.name)).collect::<SqlResult<Vec<_>>>()?,
            only: t.table_names.iter().map(|tt| tt.only).collect(),
            restart_identity: matches!(t.identity, Some(sq::TruncateIdentityOption::Restart)),
            cascade: matches!(t.cascade, Some(sq::CascadeOption::Cascade)),
        })),
        S::Commit { chain, .. } => Statement::Transaction(TransactionStmt::Commit { chain }),
        S::Rollback { chain, savepoint } => match savepoint {
            Some(name) => Statement::Transaction(TransactionStmt::RollbackTo(ident(&name))),
            None => Statement::Transaction(TransactionStmt::Rollback { chain }),
        },
        S::Savepoint { name } => Statement::Transaction(TransactionStmt::Savepoint(ident(&name))),
        S::ReleaseSavepoint { name } => Statement::Transaction(TransactionStmt::Release(ident(&name))),
        S::Set(set) => lower_set(set)?,
        S::Reset(r) => match r.reset {
            sq::Reset::ALL => Statement::Reset { name: None },
            sq::Reset::ConfigurationParameter(name) => Statement::Reset { name: Some(object_name(&name)?.to_string()) },
            sq::Reset::SessionAuthorization => Statement::NoOp { tag: "RESET".into() },
        },
        S::ShowVariable { variable } => Statement::Show { name: show_name(&variable.iter().map(ident).collect::<Vec<_>>()) },
        S::Discard { object_type } => Statement::Discard(match object_type {
            sq::DiscardObject::ALL => pgmem_ir::DiscardKind::All,
            sq::DiscardObject::PLANS => pgmem_ir::DiscardKind::Plans,
            sq::DiscardObject::SEQUENCES => pgmem_ir::DiscardKind::Sequences,
            sq::DiscardObject::TEMP => pgmem_ir::DiscardKind::Temp,
        }),
        S::Prepare { name, data_types, statement } => Statement::Prepare(Box::new(pgmem_ir::Prepare {
            name: ident(&name),
            param_types: data_types.iter().map(expr::lower_type).collect::<SqlResult<Vec<_>>>()?,
            statement: lower_statement(*statement)?,
            text: String::new(),
        })),
        S::Execute { name: Some(name), parameters, immediate: false, .. } => {
            Statement::Execute { name: object_name(&name)?.base().to_owned(), args: expr::lower_exprs(parameters)? }
        }
        S::Deallocate { name, .. } => {
            let all = name.quote_style.is_none() && name.value.eq_ignore_ascii_case("all");
            Statement::Deallocate { name: (!all).then(|| ident(&name)) }
        }
        S::Declare { mut stmts, .. } if stmts.len() == 1 && stmts[0].for_query.is_some() => {
            let d = stmts.remove(0);
            let [name] = d.names.as_slice() else { return Err(unsupported("DECLARE with several names")) };
            let Some(query) = d.for_query else { return Err(unsupported("DECLARE without a query")) };
            Statement::DeclareCursor(Box::new(pgmem_ir::DeclareCursor {
                name: ident(name),
                query: query::lower_query(*query)?,
                binary: d.binary == Some(true),
                scroll: d.scroll,
                hold: d.hold == Some(true),
                text: String::new(),
            }))
        }
        S::Close { cursor } => Statement::CloseCursor {
            name: match cursor {
                sq::CloseCursor::All => None,
                sq::CloseCursor::Specific { name } => Some(ident(&name)),
            },
        },
        S::LISTEN { channel } => Statement::Listen { channel: ident(&channel) },
        S::UNLISTEN { channel } => {
            Statement::Unlisten { channel: (channel.quote_style.is_some() || channel.value != "*").then(|| ident(&channel)) }
        }
        S::NOTIFY { channel, payload } => Statement::Notify { channel: ident(&channel), payload },
        S::Explain { statement, analyze, verbose, options, format, .. } => {
            let mut explain = pgmem_ir::Explain {
                statement: lower_statement(*statement)?,
                analyze,
                verbose,
                costs: true,
                timing: None,
                summary: None,
                format: pgmem_ir::ExplainFormat::Text,
            };
            if let Some(f) = format {
                explain.format = explain_format(&f.to_string());
            }
            for o in options.unwrap_or_default() {
                let arg = o.arg.as_ref().map(set_value).unwrap_or_default();
                let name = ident(&o.name);
                match name.as_str() {
                    "analyze" => explain.analyze = option_bool(&name, &arg)?,
                    "verbose" => explain.verbose = option_bool(&name, &arg)?,
                    "costs" => explain.costs = option_bool(&name, &arg)?,
                    "timing" => explain.timing = Some(option_bool(&name, &arg)?),
                    "summary" => explain.summary = Some(option_bool(&name, &arg)?),
                    "format" => explain.format = explain_format(&arg),
                    _ => {}
                }
            }
            Statement::Explain(Box::new(explain))
        }
        S::Lock(l) => Statement::Lock {
            tables: l.tables.iter().map(|t| Ok((object_name(&t.name)?, t.only))).collect::<SqlResult<Vec<_>>>()?,
            mode: match l.lock_mode {
                Some(sq::LockTableMode::AccessShare) => 1,
                Some(sq::LockTableMode::RowShare) => 2,
                Some(sq::LockTableMode::RowExclusive) => 3,
                Some(sq::LockTableMode::ShareUpdateExclusive) => 4,
                Some(sq::LockTableMode::Share) => 5,
                Some(sq::LockTableMode::ShareRowExclusive) => 6,
                Some(sq::LockTableMode::Exclusive) => 7,
                _ => 8,
            },
            nowait: l.nowait,
        },
        S::Comment { object_type, object_name: target_name, comment, .. } => {
            use pgmem_ir::CommentTarget as T;
            let target = match object_type {
                sq::CommentObject::Table => T::Table,
                sq::CommentObject::View => T::View,
                sq::CommentObject::MaterializedView => T::MaterializedView,
                sq::CommentObject::Sequence => T::Sequence,
                sq::CommentObject::Index => T::Index,
                sq::CommentObject::Column => T::Column,
                sq::CommentObject::Schema => T::Schema,
                sq::CommentObject::Type => T::Type,
                sq::CommentObject::Domain => T::Domain,
                _ => T::Other,
            };
            Statement::Comment { target, name: object_name(&target_name)?, text: comment }
        }
        S::AlterSchema(a) => {
            let name = object_name(&a.name)?.base().to_owned();
            let mut rename_to = None;
            for op in a.operations {
                match op {
                    sq::AlterSchemaOperation::Rename { name: new } => rename_to = Some(object_name(&new)?.base().to_owned()),
                    sq::AlterSchemaOperation::OwnerTo { .. } => {}
                    _ => return Err(unsupported("this ALTER SCHEMA action")),
                }
            }
            Statement::AlterSchema { name, rename_to }
        }
        S::CreateExtension(e) => Statement::CreateExtension {
            name: ident(&e.name),
            if_not_exists: e.if_not_exists,
            schema: e.schema.as_ref().map(ident),
            version: e.version.as_ref().map(ident),
            cascade: e.cascade,
        },
        S::DropExtension(d) => Statement::DropExtension {
            names: d.names.iter().map(ident).collect(),
            if_exists: d.if_exists,
            cascade: matches!(d.cascade_or_restrict, Some(sq::ReferentialAction::Cascade)),
        },
        S::CreateDatabase {
            db_name,
            if_not_exists,
            location,
            managed_location,
            or_replace,
            transient,
            clone,
            data_retention_time_in_days,
            max_data_extension_time_in_days,
            external_volume,
            catalog,
            replace_invalid_characters,
            default_ddl_collation,
            storage_serialization_policy,
            comment,
            default_charset,
            default_collation,
            catalog_sync,
            catalog_sync_namespace_mode,
            catalog_sync_namespace_flatten_delimiter,
            with_tags,
            with_contacts,
        } => {
            if if_not_exists
                || location.is_some()
                || managed_location.is_some()
                || or_replace
                || transient
                || clone.is_some()
                || data_retention_time_in_days.is_some()
                || max_data_extension_time_in_days.is_some()
                || external_volume.is_some()
                || catalog.is_some()
                || replace_invalid_characters.is_some()
                || default_ddl_collation.is_some()
                || storage_serialization_policy.is_some()
                || comment.is_some()
                || default_charset.is_some()
                || default_collation.is_some()
                || catalog_sync.is_some()
                || catalog_sync_namespace_mode.is_some()
                || catalog_sync_namespace_flatten_delimiter.is_some()
                || with_tags.is_some()
                || with_contacts.is_some()
            {
                return Err(unsupported("CREATE DATABASE options"));
            }
            Statement::CreateDatabase { name: object_name(&db_name)?.base().to_owned(), template: take_create_database_template() }
        }
        S::CreateSchema { schema_name, if_not_exists, .. } => lower_create_schema(schema_name, if_not_exists, Vec::new())?,
        S::Grant(_) | S::GrantRole(_) => Statement::NoOp { tag: "GRANT".into() },
        S::Revoke(_) | S::RevokeRole(_) => Statement::NoOp { tag: "REVOKE".into() },
        other => {
            let text = other.to_string();
            let head: String = text.split_whitespace().take(2).collect::<Vec<_>>().join(" ");
            return Err(unsupported(&format!("statement {head}")));
        }
    })
}

/// The value of a boolean option (`defGetBoolean`); without one it is on.
fn option_bool(name: &str, arg: &str) -> SqlResult<bool> {
    match arg.to_ascii_lowercase().as_str() {
        "" | "true" | "on" | "1" => Ok(true),
        "false" | "off" | "0" => Ok(false),
        _ => Err(SqlError::syntax(format!("{name} requires a Boolean value"))),
    }
}

fn explain_format(f: &str) -> pgmem_ir::ExplainFormat {
    match f.to_ascii_lowercase().as_str() {
        "json" => pgmem_ir::ExplainFormat::Json,
        "yaml" => pgmem_ir::ExplainFormat::Yaml,
        "xml" => pgmem_ir::ExplainFormat::Xml,
        _ => pgmem_ir::ExplainFormat::Text,
    }
}

/// The text form of a SET value: identifiers and strings by value, the interval of `SET TIME ZONE` by
/// [`set_interval`], everything else ([`set_value::check`] refuses it) as written.
fn set_value(e: &sq::Expr) -> String {
    match e {
        sq::Expr::Identifier(i) => ident(i),
        sq::Expr::Value(v) => match &v.value {
            sq::Value::SingleQuotedString(s) | sq::Value::EscapedStringLiteral(s) | sq::Value::UnicodeStringLiteral(s) => s.clone(),
            sq::Value::DollarQuotedString(s) => s.value.clone(),
            sq::Value::Number(n, _) => set_number(n, false),
            sq::Value::Boolean(b) => b.to_string(),
            other => other.to_string(),
        },
        sq::Expr::UnaryOp { op: op @ (sq::UnaryOperator::Minus | sq::UnaryOperator::Plus), expr } => match expr.as_ref() {
            sq::Expr::Value(sq::ValueWithSpan { value: sq::Value::Number(n, _), .. }) => set_number(n, *op == sq::UnaryOperator::Minus),
            _ => e.to_string(),
        },
        sq::Expr::Interval(iv) => set_interval(iv),
        other => other.to_string(),
    }
}

/// The interval of `SET TIME ZONE INTERVAL '1' HOUR`, as the setting holds it (`flatten_set_variable_args`): read with
/// its unit, and printed without (`INTERVAL '01:00:00'`). One that can't be read stays as written, to fail when it is set.
fn set_interval(iv: &sq::Interval) -> String {
    let literal = set_value(&iv.value);
    let fields = iv.leading_field.as_ref().and_then(|first| {
        let first = expr::datetime_field(first);
        let last = iv.last_field.as_ref().map_or_else(|| first.clone(), expr::datetime_field);
        IntervalRange::between(&first, &last)
    });
    let typmod = fields.map_or(-1, |f| f.typmod(IntervalRange::FULL_PRECISION));
    match pgmem_types::typmod::input(&literal, &Type::Interval, typmod) {
        Ok(Value::Interval(iv)) => format!("INTERVAL '{}'", format_interval(&iv)),
        _ => format!("INTERVAL '{literal}'"),
    }
}

/// A number in a SET value (`flatten_set_variable_args`): an integer constant prints as the
/// integer (`0x10` is `16`), any other number as written.
pub(crate) fn set_number(n: &str, negative: bool) -> String {
    let digits = n.replace('_', "");
    let radix = |r: u32| digits.get(2..).and_then(|d| i64::from_str_radix(d, r).ok());
    let integer = match digits.get(..2).map(str::to_ascii_lowercase).as_deref() {
        Some("0x") => radix(16),
        Some("0o") => radix(8),
        Some("0b") => radix(2),
        _ => digits.parse().ok(),
    };
    match integer.filter(|i| i32::try_from(*i).is_ok()) {
        Some(i) => if negative { -i } else { i }.to_string(),
        None => format!("{}{n}", if negative { "-" } else { "" }),
    }
}

/// A SHOW target: the multi-word names (`TIME ZONE`, `TRANSACTION ISOLATION LEVEL`) are
/// joined with spaces; anything else (`myapp.user_id`) is a dotted parameter name.
fn show_name(parts: &[String]) -> String {
    let spaced = parts.join(" ").to_ascii_lowercase();
    match spaced.as_str() {
        "time zone" | "transaction isolation level" | "session authorization" | "all" => spaced,
        _ if parts.len() == 1 => spaced,
        _ => parts.join(".").to_ascii_lowercase(),
    }
}

pub(crate) fn lower_set(set: sq::Set) -> SqlResult<Statement> {
    Ok(match set {
        sq::Set::SingleAssignment { scope, variable, values, .. } => Statement::Set {
            name: object_name(&variable)?.to_string(),
            value: values.iter().map(set_value).collect(),
            local: matches!(scope, Some(sq::ContextModifier::Local)),
        },
        sq::Set::SetTimeZone { local, value } => Statement::Set { name: "timezone".into(), value: vec![set_value(&value)], local },
        sq::Set::SetNames { charset_name, .. } => {
            Statement::Set { name: "client_encoding".into(), value: vec![ident(&charset_name)], local: false }
        }
        // Only `SET TRANSACTION SNAPSHOT`: `utility` parses the modes.
        sq::Set::SetTransaction { .. } => Statement::Transaction(TransactionStmt::SetTransaction(pgmem_ir::TransactionModes::default())),
        sq::Set::SetRole { context_modifier, role_name } => Statement::Set {
            name: "role".into(),
            value: vec![role_name.as_ref().map_or_else(|| "none".to_owned(), ident)],
            local: matches!(context_modifier, Some(sq::ContextModifier::Local)),
        },
        sq::Set::SetSessionAuthorization(p) => Statement::Set {
            name: "session_authorization".into(),
            value: vec![match p.kind {
                sq::SetSessionAuthorizationParamKind::Default => "default".to_owned(),
                sq::SetSessionAuthorizationParamKind::User(u) => ident(&u),
            }],
            local: matches!(p.scope, sq::ContextModifier::Local),
        },
        _ => Statement::NoOp { tag: "SET".into() },
    })
}

#[cfg(test)]
mod go_port;
#[cfg(test)]
mod tests;
