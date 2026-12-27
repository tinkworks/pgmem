//! How deep a statement may nest before it is refused with Postgres' 54001 (`stack depth limit
//! exceeded`) instead of overflowing the stack, which aborts the process.
//!
//! Four bounds, each scaled by the thread's stack budget ([`pgmem_types::stack::budget`]):
//!
//! - [`parser`]: sqlparser counts the levels it recurses (`row(row(...))`, nested subqueries)
//!   and stops at the limit it is given, [`max_parse_depth`].
//! - [`precheck`]: sqlparser builds a chain of infix operators (`1+1+...+1`, `a OR b OR ...`,
//!   `UNION ALL ...`) in a loop, so the tree it returns can be far deeper than its own
//!   recursion limit, and dropping or spanning that tree recurses once per level. Before
//!   parsing, a bound on the depth from the tokens (no chain is longer than its operators)
//!   refuses the few statements whose tree could not be dropped.
//! - [`Deeper`]: lowering counts how deep the expression it builds is, chains included (they
//!   are lowered iteratively), and stops at [`max_expr_depth`], so every later recursive pass
//!   over the statement (binding, evaluation, deparsing, `Drop`, `Clone`) has a bounded depth.
//!   Long `AND`/`OR` chains are lowered as balanced trees, as deep as their logarithm: Postgres
//!   keeps them as one flat list, which never nests.
//! - [`pgmem_types::stack::check`] in the recursive functions, for nesting whose frames are large.

use pgmem_types::{SqlResult, stack};
use std::cell::Cell;

/// Stack allowed per level of a lowered expression: what binding, evaluating and the walks
/// that do not check the stack take per level, with room to spare.
const BYTES_PER_EXPR_LEVEL: usize = 4096;

/// Stack allowed per token of a statement, for the depth sqlparser's tree may reach (dropping
/// it takes about 32 bytes a token in a release build).
const BYTES_PER_TOKEN: usize = 128;

/// Stack allowed per token when error positions are collected: sqlparser's `span()` takes
/// about 1 KB a level of a chain in a release build.
const BYTES_PER_SPANNED_TOKEN: usize = 4096;

/// Stack allowed per level sqlparser counts. Of 80 nested shapes, `a join (b join (...` takes the
/// most in a debug build, 160 KB, and `a join (select * from a join (...` in a release build,
/// 26 KB (x86-64 Linux, 2026-12-27).
const BYTES_PER_PARSE_LEVEL: usize = if cfg!(debug_assertions) { 176 << 10 } else { 32 << 10 };

/// The least number of levels sqlparser may recurse, its own default.
const MIN_PARSE_DEPTH: usize = 50;

/// How deep sqlparser may recurse from here: over 2,200 levels at the top of a server thread's
/// stack, fewer in a function or trigger, whose callers are already on it. It counts one level
/// for `(`, `NOT` or `CASE`, and two for `(1 + (`, `NOT (` or a subquery.
fn max_parse_depth() -> usize {
    (stack::budget().saturating_sub(stack::used()) / BYTES_PER_PARSE_LEVEL).max(MIN_PARSE_DEPTH)
}

/// A parser for the stack that is left. Every use of sqlparser starts here, for its recursion limit.
pub(crate) fn parser() -> sqlparser::parser::Parser<'static> {
    sqlparser::parser::Parser::new(&crate::dialect::PgDialect).with_recursion_limit(max_parse_depth())
}

/// How deep a lowered expression may nest on this thread: 18432 levels on the server's
/// threads in a release build, 256 on a thread with the default budget.
pub(crate) fn max_expr_depth() -> usize {
    stack::budget() / BYTES_PER_EXPR_LEVEL
}

thread_local! {
    static DEPTH: Cell<usize> = const { Cell::new(0) };
}

/// Counts `levels` of nesting until dropped; errors past [`max_expr_depth`] or when the stack
/// runs low.
pub(crate) struct Deeper(usize);

impl Deeper {
    pub(crate) fn enter(levels: usize) -> SqlResult<Deeper> {
        let depth = DEPTH.with(|d| {
            let n = d.get().saturating_add(levels);
            d.set(n);
            n
        });
        let guard = Deeper(levels);
        if depth > max_expr_depth() {
            return Err(stack::depth_error());
        }
        stack::check()?;
        Ok(guard)
    }
}

impl Drop for Deeper {
    fn drop(&mut self) {
        DEPTH.with(|d| d.set(d.get().saturating_sub(self.0)));
    }
}

/// An upper bound on how deep a tree parsed from `sql` can nest. A node deeper than
/// sqlparser's own recursion limit only comes from a chain it builds in a loop (infix
/// operators, `::`, subscripts), and every link of a chain has an operator token. So this
/// counts the tokens that can start a level: operators, punctuation and keywords, not
/// literals or identifiers, which are leaves. A comma or semicolon ends what a node at its
/// parenthesis level can span, and so does a `WHEN`, `THEN` or `ELSE` directly inside a
/// `CASE`: its branches are its children side by side. A node inside parentheses (or a
/// `CASE ... END`) is under every node of the enclosing level (a chain wraps what precedes
/// it, so the tokens after the parenthesis count too).
pub(crate) fn token_depth(sql: &str) -> usize {
    use sqlparser::dialect::PostgreSqlDialect;
    use sqlparser::keywords::Keyword;
    use sqlparser::tokenizer::{Token, Tokenizer};
    #[derive(PartialEq)]
    enum Open {
        Paren,
        Case,
    }
    let Ok(tokens) = Tokenizer::new(&PostgreSqlDialect {}, sql).tokenize() else {
        // The parser reports the error from the same tokenizer.
        return 0;
    };
    // Regions of tokens between separators at one level: (parent, count).
    let mut regions: Vec<(Option<usize>, usize)> = vec![(None, 0)];
    // What is open, and the region it was opened in.
    let mut open: Vec<(Open, usize)> = Vec::new();
    let mut current = 0;
    for t in &tokens {
        let keyword = match t {
            Token::Word(w) if w.quote_style.is_none() => w.keyword,
            _ => Keyword::NoKeyword,
        };
        match t {
            Token::Whitespace(_) | Token::EOF => {}
            Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::DoubleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::NationalStringLiteral(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::HexStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_) => {}
            Token::Word(_) if keyword == Keyword::NoKeyword => {}
            Token::LParen | Token::LBracket => {
                regions[current].1 += 1;
                open.push((Open::Paren, current));
                regions.push((Some(current), 0));
                current = regions.len() - 1;
            }
            Token::Word(_) if keyword == Keyword::CASE => {
                regions[current].1 += 1;
                open.push((Open::Case, current));
                regions.push((Some(current), 0));
                current = regions.len() - 1;
            }
            Token::RParen | Token::RBracket => {
                // Closes the innermost parenthesis, and any CASE left open inside it.
                while let Some((kind, at)) = open.pop() {
                    current = at;
                    if kind == Open::Paren {
                        break;
                    }
                }
                regions[current].1 += 1;
            }
            Token::Word(_) if keyword == Keyword::END && open.last().is_some_and(|(k, _)| *k == Open::Case) => {
                if let Some((_, at)) = open.pop() {
                    current = at;
                }
                regions[current].1 += 1;
            }
            Token::Word(_)
                if matches!(keyword, Keyword::WHEN | Keyword::THEN | Keyword::ELSE)
                    && open.last().is_some_and(|(k, _)| *k == Open::Case) =>
            {
                let parent = regions[current].0;
                regions.push((parent, 1));
                current = regions.len() - 1;
            }
            Token::Comma | Token::SemiColon => {
                let parent = regions[current].0;
                regions.push((parent, 1));
                current = regions.len() - 1;
            }
            _ => regions[current].1 += 1,
        }
    }
    // Parents come before their children.
    let mut total = vec![0usize; regions.len()];
    let mut deepest = 0;
    for (i, (parent, count)) in regions.iter().enumerate() {
        total[i] = parent.map_or(0, |p| total[p]).saturating_add(*count);
        deepest = deepest.max(total[i]);
    }
    deepest
}

/// Refuses (54001) a statement whose parsed tree could be too deep to drop on this thread.
pub(crate) fn precheck(sql: &str) -> SqlResult<()> {
    let limit = stack::budget() / BYTES_PER_TOKEN;
    // A token is at least one byte.
    if sql.len() <= limit || token_depth(sql) <= limit {
        return Ok(());
    }
    Err(stack::depth_error())
}

/// Whether error positions may be collected for `sql` (which walks sqlparser's spans, see
/// [`BYTES_PER_SPANNED_TOKEN`]).
pub(crate) fn may_collect(sql: &str) -> bool {
    let limit = stack::budget() / BYTES_PER_SPANNED_TOKEN;
    sql.len() <= limit || token_depth(sql) <= limit
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_depth_is_reset_by_commas_and_summed_through_parentheses() {
        // Literals and identifiers are leaves: only `select` counts.
        assert_eq!(token_depth("select 1"), 1);
        assert_eq!(token_depth("select a + b + c"), 3);
        // `select`, `(`, `)`, `+` at the top and `+` inside.
        assert_eq!(token_depth("select (1+1)+1"), 4 + 1);
        // `values ( )` and `, 2` inside.
        assert_eq!(token_depth("values (1, 2), (3, 4)"), 3 + 1);
        assert!(token_depth(&format!("insert into t values {}", vec!["(1, 'a')"; 1000].join(", "))) < 10);
        assert!(token_depth(&format!("select {}", vec!["1"; 1000].join("+"))) >= 1000);
        // A CASE is a parenthesis whose branches are separated like a list's items.
        assert_eq!(token_depth("select case when x = 1 then y + 1 else 0 end + 1"), 4 + 2);
        assert_eq!(token_depth("select (case when x then 1) + 1 + 1"), 5 + 2, "a `)` closes what it opened");
        assert!(token_depth(&format!("select case when x then {} end", vec!["1"; 1000].join("+"))) >= 1000);
    }

    /// Parses on a 2 MiB thread, the stack `cargo test` gives a test (a stack overflow aborts).
    fn parse_small(sql: String) -> SqlResult<Vec<pgmem_ir::Statement>> {
        std::thread::Builder::new().stack_size(2 << 20).spawn(move || crate::parse(&sql)).expect("spawn").join().expect("no stack overflow")
    }

    fn depth_of(e: &pgmem_ir::Expr) -> usize {
        match e {
            pgmem_ir::Expr::And(l, r) | pgmem_ir::Expr::Or(l, r) | pgmem_ir::Expr::Binary { left: l, right: r, .. } => {
                1 + depth_of(l).max(depth_of(r))
            }
            _ => 1,
        }
    }

    fn projection(stmts: &[pgmem_ir::Statement]) -> &pgmem_ir::Expr {
        let [pgmem_ir::Statement::Query(q)] = stmts else { panic!("{stmts:?}") };
        let pgmem_ir::SetExpr::Select(s) = &q.body else { panic!("{q:?}") };
        let [pgmem_ir::SelectItem::Expr { expr, .. }] = s.projection.as_slice() else { panic!("{s:?}") };
        expr
    }

    #[test]
    fn regression_a_long_chain_is_lowered_without_recursing_along_it() {
        let chain = |op: &str, n: usize| format!("select {}", vec!["1"; n].join(op));
        let stmts = parse_small(chain("+", 175)).expect("175 terms");
        assert_eq!(depth_of(projection(&stmts)), 175);
        for n in [max_expr_depth() + 1, 50_000, 500_000] {
            assert_eq!(parse_small(chain("+", n)).expect_err("too deep").code, "54001", "{n}");
            assert_eq!(
                parse_small(format!("select abs({}), 1", chain("+", n).trim_start_matches("select "))).expect_err("too deep").code,
                "54001"
            );
        }
    }

    #[test]
    fn regression_a_case_with_many_branches_is_not_refused() {
        // A CASE's branches are its children, side by side: 1,500 of them were refused.
        for n in [1_500, 3_000, 12_000] {
            let whens: String = (0..n).map(|i| format!(" when x = {i} then {i}")).collect();
            let sql = format!("select case{whens} else -1 end from t");
            assert!(token_depth(&sql) < 16, "{n}: {}", token_depth(&sql));
            parse_small(sql).unwrap_or_else(|e| panic!("{n} branches: {e:?}"));
        }
    }

    #[test]
    fn a_long_and_or_chain_is_lowered_as_a_balanced_tree() {
        let stmts = parse_small(format!("select {}", vec!["true"; 2000].join(" and "))).expect("2000 terms");
        assert_eq!(depth_of(projection(&stmts)), 12);
        let stmts = parse_small(format!("select {}", vec!["true"; 30].join(" or "))).expect("30 terms");
        assert_eq!(depth_of(projection(&stmts)), 30, "a short chain keeps the grammar's shape");
    }
}
