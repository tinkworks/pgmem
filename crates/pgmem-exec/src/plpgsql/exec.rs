//! The PL/pgSQL interpreter (`pl_exec.c`): variables, control flow, exceptions, RAISE, and
//! SQL run through [`crate::functions::Exec`] with variables passed as parameters.

use super::conditions::{condition_code, condition_matches, intern_code};
use super::parse::{Block, Decl, Query, Raise, Stmt};
use crate::functions::Exec;
use crate::plan::Row;
use crate::session::Notice;
use pgmem_ir as ir;
use pgmem_parse::token_sql;
use pgmem_types::context;
use pgmem_types::usertype::Registry;
use pgmem_types::{SqlError, SqlResult, Type, Value, code, usertype};
use sqlparser::dialect::PostgreSqlDialect;
use sqlparser::keywords::Keyword;
use sqlparser::tokenizer::{Token, Tokenizer};
use std::rc::Rc;
use std::sync::Arc;

/// A variable: a scalar, or a row (record / `%ROWTYPE` / NEW / OLD) with named fields.
#[derive(Clone, Debug)]
pub struct Var {
    pub name: String,
    pub ty: Type,
    pub typmod: i32,
    pub value: Value,
    pub constant: bool,
    pub not_null: bool,
    /// Row variables: field names and types (empty until a record is assigned).
    pub fields: Option<Vec<(String, Type)>>,
    /// Row variables: the composite type the fields are of (None: `record`).
    pub row_type: Option<u32>,
    /// Row variables: declared with `row_type`, so that every row is converted to its fields. None
    /// for a `record`, as NEW and OLD are: it takes the columns of the row assigned to it.
    pub declared: Option<Declared>,
}

/// What a variable of a row type is declared with: the function can drop the type and make another
/// of the name.
#[derive(Clone, Debug)]
pub enum Declared {
    /// `t%ROWTYPE`.
    Table(ir::ObjectName),
    /// `t`.
    Type(ir::TypeName),
    /// `t.c%TYPE`.
    Column,
}

impl Var {
    pub fn scalar(name: &str, ty: Type, value: Value) -> Var {
        Var { name: name.to_owned(), ty, typmod: -1, value, constant: false, not_null: false, fields: None, row_type: None, declared: None }
    }

    /// A variable declared with the type `ty`, holding NULL. The fields of a composite type come with
    /// its first row or [`Interp::refresh_fields`].
    fn of_type(name: &str, ty: Type, typmod: i32, declared: Declared) -> Var {
        match ty {
            Type::Record => Var::row(name, Vec::new(), None),
            Type::Composite(oid) => Var { row_type: Some(oid), declared: Some(declared), ..Var::row(name, Vec::new(), None) },
            ty => Var { typmod, ..Var::scalar(name, ty, Value::Null) },
        }
    }

    pub fn row(name: &str, fields: Vec<(String, Type)>, values: Option<Row>) -> Var {
        let value = values.map_or(Value::Null, |v| Value::Record(pgmem_types::usertype::RECORD_OID, v));
        Var {
            name: name.to_owned(),
            ty: Type::Record,
            typmod: -1,
            value,
            constant: false,
            not_null: false,
            fields: Some(fields),
            row_type: None,
            declared: None,
        }
    }

    /// A row variable as one value (`to_jsonb(NEW)`): of its table's row type, or a `record`
    /// that keeps its field names. NULL while the variable holds no row, as NEW does in a
    /// DELETE trigger.
    fn whole_row(&self) -> (Type, Value) {
        let (ty, oid) = match self.row_type {
            Some(oid) => (Type::Composite(oid), oid),
            None => {
                let fields = self.fields.iter().flatten().map(|(name, ty)| usertype::Field {
                    id: 0,
                    name: name.clone(),
                    ty: ty.clone(),
                    typmod: -1,
                    collation: None,
                    ndims: 0,
                });
                (Type::Record, usertype::bless(fields.collect()))
            }
        };
        (ty, self.row_values().map_or(Value::Null, |v| Value::Record(oid, v.clone())))
    }

    fn row_values(&self) -> Option<&Vec<Value>> {
        match &self.value {
            Value::Record(_, v) => Some(v),
            _ => None,
        }
    }
}

pub enum Flow {
    Normal,
    Exit(Option<String>),
    Continue(Option<String>),
    Return,
}

pub struct Interp<'x, 'b, 'a> {
    exec: &'x mut Exec<'b, 'a>,
    /// The transition tables a trigger function's statements may read.
    pub transitions: crate::transition::TransitionTables,
    vars: Vec<Var>,
    /// The types that the last conversion of a row read.
    types: Option<Arc<Registry>>,
    /// What the function returns, for RETURN QUERY (None in a trigger function or a DO block).
    pub returns: Option<&'x pgmem_catalog::FuncReturn>,
    /// The function returns a set (RETURN NEXT / RETURN QUERY accumulate here).
    pub set: Vec<Row>,
    /// The returned value and its type.
    pub result: Option<(Value, Type)>,
    /// The returned row of a trigger or record function.
    pub result_row: Option<Option<Row>>,
    row_count: i64,
    /// The exception a handler is running for (SQLSTATE / SQLERRM, re-raise).
    current_error: Vec<SqlError>,
    savepoints: usize,
}

/// Whether a value can come right after `before`: after an operator, a bracket, a comma or one of
/// these keywords. After anything else (`1 r`, `r.id r`, `x::int r`, `ADD COLUMN r`) a word is a
/// name, and a row variable of that name is left alone.
fn value_follows(before: &[&Token]) -> bool {
    match before {
        [.., Token::Period | Token::DoubleColon, Token::Word(_)] => false,
        [.., Token::Word(w)] => matches!(
            w.keyword,
            Keyword::ALL
                | Keyword::AND
                | Keyword::ANY
                | Keyword::BETWEEN
                | Keyword::BY
                | Keyword::CASE
                | Keyword::DISTINCT
                | Keyword::ELSE
                | Keyword::ESCAPE
                | Keyword::FOR
                | Keyword::FROM
                | Keyword::HAVING
                | Keyword::ILIKE
                | Keyword::IN
                | Keyword::LIKE
                | Keyword::LIMIT
                | Keyword::NOT
                | Keyword::OFFSET
                | Keyword::ON
                | Keyword::OR
                | Keyword::RETURNING
                | Keyword::SELECT
                | Keyword::SOME
                | Keyword::SYMMETRIC
                | Keyword::THEN
                | Keyword::TO
                | Keyword::USING
                | Keyword::VARIADIC
                | Keyword::WHEN
                | Keyword::WHERE
                | Keyword::ZONE
        ),
        [.., last] => !ends_literal(last) && !matches!(last, Token::RParen | Token::RBracket | Token::Placeholder(_)),
        [] => true,
    }
}

/// Whether `tok` is a constant, after which a word can only be an alias.
fn ends_literal(tok: &Token) -> bool {
    matches!(
        tok,
        Token::Number(..)
            | Token::SingleQuotedString(_)
            | Token::DollarQuotedString(_)
            | Token::EscapedStringLiteral(_)
            | Token::UnicodeStringLiteral(_)
            | Token::NationalStringLiteral(_)
            | Token::SingleQuotedByteStringLiteral(_)
            | Token::HexStringLiteral(_)
    )
}

/// What a word of a statement stands for, where that is not up to the variables in scope.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Position {
    /// Anything: a variable, if there is one of that name.
    Value,
    /// Always a name: a relation or alias of a `FROM` list, a column of an `INSERT` list, a `SET`
    /// target, a `USING` column, a `WITH` query, a window, an alias, the type of a cast or constant, the name of
    /// a named argument, any word of a utility statement.
    Name,
    /// A whole `ORDER BY` or `GROUP BY` element, which can name an output column: no row variable.
    Sorted,
    /// A column of `ON CONFLICT (...)`, which Postgres resolves like a column in an expression.
    Inferred,
}

/// One level of parentheses (or a `CASE ... END`) of the statement [`positions`] walks.
#[derive(Clone, Copy, Default)]
struct Level {
    case: bool,
    /// Holds a query or statement, so that `FROM` starts a `FROM` list (not so in
    /// `extract(year FROM r)`).
    query: bool,
    /// In a list of relations: `FROM a, b JOIN c`, `UPDATE a`, `INSERT INTO a`, `FOR UPDATE OF a`.
    from: bool,
    /// In the `ON` condition of a join in that list.
    on: bool,
    /// In an `ORDER BY` or `GROUP BY` list.
    by: bool,
}

impl Level {
    /// Moves to the clause that `keyword` (after the keyword `previous`) starts, if it does.
    fn enter(&mut self, keyword: Keyword, previous: Option<Keyword>) {
        self.query |= matches!(keyword, Keyword::SELECT | Keyword::UPDATE | Keyword::DELETE);
        match keyword {
            Keyword::BY => self.by = true,
            Keyword::FROM if self.query && previous != Some(Keyword::DISTINCT) => {
                (self.from, self.on, self.by) = (true, false, false);
            }
            Keyword::INTO | Keyword::UPDATE | Keyword::JOIN | Keyword::TABLE => (self.from, self.on) = (true, false),
            Keyword::OF if matches!(previous, Some(Keyword::UPDATE | Keyword::SHARE)) => (self.from, self.on) = (true, false),
            Keyword::ON => self.on = true,
            Keyword::SELECT
            | Keyword::SET
            | Keyword::VALUES
            | Keyword::WHERE
            | Keyword::GROUP
            | Keyword::HAVING
            | Keyword::WINDOW
            | Keyword::UNION
            | Keyword::INTERSECT
            | Keyword::EXCEPT
            | Keyword::ORDER
            | Keyword::LIMIT
            | Keyword::OFFSET
            | Keyword::FETCH
            | Keyword::FOR
            | Keyword::RETURNING
            | Keyword::WHEN => (self.from, self.on, self.by) = (false, false, false),
            _ => {}
        }
    }
}

/// How many of `toks` belong to a utility statement, where Postgres replaces no variable: all of
/// them, or those before the query of a `CREATE TABLE ... AS`.
fn utility_prefix(toks: &[&Token]) -> usize {
    let keyword = |k: usize| if let Some(Token::Word(w)) = toks.get(k) { Some(w.keyword) } else { None };
    match keyword(0) {
        None
        | Some(
            Keyword::SELECT
            | Keyword::VALUES
            | Keyword::TABLE
            | Keyword::WITH
            | Keyword::INSERT
            | Keyword::UPDATE
            | Keyword::DELETE
            | Keyword::MERGE
            | Keyword::CALL
            | Keyword::EXPLAIN,
        ) => 0,
        Some(Keyword::CREATE) => {
            let kind = (1..toks.len()).find(|&k| {
                !matches!(keyword(k), Some(Keyword::GLOBAL | Keyword::LOCAL | Keyword::TEMP | Keyword::TEMPORARY | Keyword::UNLOGGED))
            });
            if kind.and_then(keyword) != Some(Keyword::TABLE) {
                return toks.len();
            }
            let mut depth = 0usize;
            for (k, tok) in toks.iter().enumerate() {
                match tok {
                    Token::LParen => depth += 1,
                    Token::RParen => depth = depth.saturating_sub(1),
                    _ if depth == 0 && keyword(k) == Some(Keyword::AS) => return k + 1,
                    _ => {}
                }
            }
            toks.len()
        }
        Some(_) => toks.len(),
    }
}

/// The clauses of one level of parentheses (or a `CASE ... END`) that [`keywords`] walks.
#[derive(Clone, Copy, Default)]
struct Clauses {
    case: bool,
    /// Before the statement that a `WITH` (or `EXPLAIN`) list ends in.
    with: bool,
    /// Holds a query or statement, so that `FOR UPDATE` can follow.
    statement: bool,
    /// After `UPDATE`, before its `SET`: where the word after `UPDATE` stands, which is a table
    /// even when it is spelled `set`.
    update: Option<usize>,
}

/// The keyword each of `toks` (a statement without its whitespace) stands for: `NoKeyword` for a
/// name that is only spelled like one, as Postgres allows after `.` and `AS` (`NEW.set`,
/// `id AS from`), for an alias, and anywhere for words it doesn't reserve (`WHERE update = 1`).
fn keywords(toks: &[&Token]) -> Vec<Keyword> {
    let raw = |k: usize| if let Some(Token::Word(w)) = toks.get(k) { w.keyword } else { Keyword::NoKeyword };
    let is = |k: usize, t: &Token| toks.get(k).is_some_and(|x| *x == t);
    let word = |k: usize| matches!(toks.get(k), Some(Token::Word(_)));
    let query = utility_prefix(toks);
    let mut out: Vec<Keyword> = Vec::with_capacity(toks.len());
    let mut levels = vec![Clauses { with: raw(0) == Keyword::EXPLAIN, ..Clauses::default() }];
    for (k, tok) in toks.iter().enumerate() {
        let before = |n: usize| k.checked_sub(n).map_or(Keyword::NoKeyword, |j| out[j]);
        let after = |t: &Token| k > 0 && is(k - 1, t);
        // `AS (` or `MATERIALIZED (`: the only parentheses that hold a data-modifying statement.
        let opens_with_query = after(&Token::LParen) && matches!(before(2), Keyword::AS | Keyword::MATERIALIZED);
        let depth = levels.len() - 1;
        let level = &mut levels[depth];
        let starts_statement =
            k == 0 || opens_with_query || (level.with && !after(&Token::Comma) && !matches!(before(1), Keyword::WITH | Keyword::RECURSIVE));
        // A name or an opening parenthesis follows, not the end of a select list's element.
        let continues = is(k + 1, &Token::LParen) || (word(k + 1) && raw(k + 1) != Keyword::FROM);
        let keyword = raw(k);
        let stands = match keyword {
            _ if after(&Token::Period) || after(&Token::DoubleColon) => false,
            _ if before(1) == Keyword::AS && k != query => {
                keyword == Keyword::NOT || (keyword == Keyword::MATERIALIZED && is(k + 1, &Token::LParen))
            }
            Keyword::SET => level.update.is_some_and(|table| table != k),
            Keyword::UPDATE => {
                (starts_statement && word(k + 1))
                    || (level.statement && matches!(before(1), Keyword::FOR | Keyword::KEY))
                    || (matches!(before(1), Keyword::DO | Keyword::THEN) && raw(k + 1) == Keyword::SET)
            }
            Keyword::SHARE => level.statement && matches!(before(1), Keyword::FOR | Keyword::KEY),
            Keyword::DELETE => (starts_statement && word(k + 1)) || (before(1) == Keyword::THEN && !level.case),
            Keyword::INSERT => raw(k + 1) == Keyword::INTO || (before(1) == Keyword::THEN && !level.case),
            Keyword::BY => matches!(before(1), Keyword::ORDER | Keyword::GROUP | Keyword::PARTITION),
            Keyword::OF => matches!(before(1), Keyword::UPDATE | Keyword::SHARE),
            Keyword::VALUES | Keyword::CONFLICT => is(k + 1, &Token::LParen),
            Keyword::OVER => after(&Token::RParen),
            Keyword::TABLE | Keyword::JOIN => continues,
            Keyword::CASE => !matches!(toks.get(k + 1), None | Some(Token::Comma | Token::RParen)) && raw(k + 1) != Keyword::FROM,
            // `a IS DISTINCT FROM b`, not `SELECT a distinct FROM t`.
            Keyword::DISTINCT if raw(k + 1) == Keyword::FROM => matches!(before(1), Keyword::IS | Keyword::NOT),
            _ => true,
        };
        let keyword = if stands { keyword } else { Keyword::NoKeyword };
        let doing = matches!(before(1), Keyword::DO | Keyword::THEN);
        let locking = matches!(before(1), Keyword::FOR | Keyword::KEY);
        match (tok, keyword) {
            (Token::LParen | Token::LBracket, _) => levels.push(Clauses::default()),
            (Token::RParen | Token::RBracket, _) => while levels.len() > 1 && levels.pop().is_some_and(|l| l.case) {},
            (_, Keyword::WITH) => level.with |= k == 0 || k == query || after(&Token::LParen),
            (_, Keyword::SET) => level.update = None,
            (_, Keyword::UPDATE) if !locking => {
                // `DO UPDATE SET` names no table.
                let table = if doing { k } else { k + 1 + usize::from(raw(k + 1) == Keyword::ONLY) };
                (level.with, level.statement, level.update) = (false, true, Some(table));
            }
            (_, Keyword::SELECT | Keyword::VALUES | Keyword::INSERT | Keyword::DELETE | Keyword::MERGE | Keyword::TABLE) => {
                (level.with, level.statement) = (false, true);
            }
            (_, Keyword::CASE) => levels.push(Clauses { case: true, ..Clauses::default() }),
            (_, Keyword::END) if level.case => drop(levels.pop()),
            _ => {}
        }
        out.push(keyword);
    }
    out
}

/// The [`Position`] of each of `toks` (a statement without its whitespace).
fn positions(toks: &[&Token]) -> Vec<Position> {
    let keywords = keywords(toks);
    let keyword = |k: usize| keywords.get(k).copied().filter(|w| *w != Keyword::NoKeyword);
    let is = |k: usize, t: &Token| toks.get(k).is_some_and(|x| *x == t);
    let word = |k: usize| matches!(toks.get(k), Some(Token::Word(_)));
    let subquery = |open: usize| {
        is(open + 1, &Token::LParen)
            || matches!(keyword(open + 1), Some(Keyword::SELECT | Keyword::WITH | Keyword::VALUES | Keyword::TABLE))
    };
    // Whether the parentheses at `open` hold a query or a data-modifying statement, not a list of
    // columns (whose first may be named `update`).
    let holds_statement = |open: usize| {
        let modifies = matches!(keyword(open + 1), Some(Keyword::INSERT | Keyword::UPDATE | Keyword::DELETE | Keyword::MERGE));
        (subquery(open) || modifies) && !is(open + 2, &Token::Comma) && !is(open + 2, &Token::RParen)
    };
    // The end of the parentheses opened at `open`, and the first word of each of its elements.
    let elements = |open: usize| {
        let (mut depth, mut first) = (0usize, Vec::new());
        for (k, tok) in toks.iter().enumerate().skip(open) {
            match tok {
                Token::LParen | Token::LBracket => depth += 1,
                Token::RParen | Token::RBracket => depth -= 1,
                _ => {}
            }
            if depth == 0 {
                return (k, first);
            }
            if depth == 1 && (k == open || is(k, &Token::Comma)) && word(k + 1) {
                first.push(k + 1);
            }
        }
        (toks.len(), first)
    };
    // Whether the query of a WITH query starts after `AS` at `k`.
    let with_query = |k: usize| {
        let mut k = k + 1;
        while matches!(keyword(k), Some(Keyword::NOT | Keyword::MATERIALIZED)) {
            k += 1;
        }
        is(k, &Token::LParen) && holds_statement(k)
    };
    let mut out = vec![Position::Value; toks.len()];
    let utility = utility_prefix(toks);
    out[..utility].fill(Position::Name);
    let mut levels = vec![Level { query: true, ..Level::default() }];
    // The depth of the SET clause the walk is in, and whether a target comes next.
    let mut set: Option<usize> = None;
    let mut target = false;
    for (k, tok) in toks.iter().enumerate().skip(utility) {
        let mut names: Vec<usize> = Vec::new();
        let depth = levels.len();
        let level = levels[depth - 1];
        let previous = k.checked_sub(1).and_then(keyword);
        // Whether an item of the list of relations starts at `k`.
        let starts_item = |k: usize| {
            k > 0
                && (is(k - 1, &Token::Comma)
                    || is(k - 1, &Token::LParen)
                    || matches!(keyword(k - 1), Some(Keyword::FROM | Keyword::JOIN | Keyword::LATERAL | Keyword::USING)))
        };
        match tok {
            Token::LParen | Token::LBracket => {
                if std::mem::take(&mut target) {
                    names = elements(k).1;
                }
                let listed = level.from && !level.on;
                // `FROM s t(a, b)`: the columns of an alias, not the arguments of a function or a
                // subquery (`x FROM (SELECT 1, v)`).
                if listed
                    && !starts_item(k)
                    && !holds_statement(k)
                    && k > 1
                    && word(k - 1)
                    && !starts_item(k - 1)
                    && (is(k - 2, &Token::RParen) || (word(k - 2) && keyword(k - 2) != Some(Keyword::TABLESAMPLE)))
                    && previous != Some(Keyword::REPEATABLE)
                {
                    names.extend(elements(k).1);
                }
                // `FROM (a JOIN b ON ...)`.
                levels.push(Level { from: listed && starts_item(k), ..Level::default() });
            }
            Token::RParen | Token::RBracket => {
                while levels.len() > 1 && levels.pop().is_some_and(|l| l.case) {}
                set = set.filter(|d| *d <= levels.len());
            }
            Token::Comma => {
                target = set == Some(depth);
                levels[depth - 1].on = false;
            }
            Token::Word(_) => {
                let current = keywords[k];
                if std::mem::take(&mut target) {
                    names.push(k);
                }
                let ends_element =
                    |k: usize| toks.get(k).is_none_or(|t| matches!(t, Token::Comma | Token::RParen | Token::SemiColon) || word(k));
                if level.from && !level.on {
                    names.push(k);
                } else if level.by && (previous == Some(Keyword::BY) || is(k - 1, &Token::Comma)) && ends_element(k + 1) {
                    out[k] = Position::Sorted;
                } else if k > 0 && (previous == Some(Keyword::AS) || ends_literal(toks[k - 1]))
                    // `x::t`, `t 'x'`.
                    || is(k.wrapping_sub(1), &Token::DoubleColon)
                    || toks.get(k + 1).is_some_and(|t| ends_literal(t))
                    // `f(a => 1)`.
                    || matches!(toks.get(k + 1), Some(Token::RArrow | Token::Assignment))
                {
                    names.push(k);
                }
                levels[depth - 1].enter(current, previous);
                match current {
                    Keyword::CASE => levels.push(Level { case: true, ..Level::default() }),
                    Keyword::END if level.case => drop(levels.pop()),
                    Keyword::SET => (set, target) = (Some(depth), true),
                    Keyword::FROM if k > 0 && keyword(k - 1) == Some(Keyword::DISTINCT) => {}
                    Keyword::FROM | Keyword::WHERE | Keyword::RETURNING | Keyword::WHEN if set == Some(depth) => set = None,
                    Keyword::INSERT => {
                        // `INSERT INTO a.b AS c (...)`, or MERGE's `INSERT (...)`.
                        let mut open = k + 1;
                        if keyword(open) == Some(Keyword::INTO) {
                            open += 2;
                            while is(open, &Token::Period) {
                                open += 2;
                            }
                            if keyword(open) == Some(Keyword::AS) {
                                open += 2;
                            }
                        }
                        if is(open, &Token::LParen) && !subquery(open) {
                            names = elements(open).1;
                        }
                    }
                    Keyword::CONFLICT if is(k + 1, &Token::LParen) => {
                        for e in elements(k + 1).1 {
                            if !is(e + 1, &Token::LParen) && !is(e + 1, &Token::Period) {
                                out[e] = Position::Inferred;
                            }
                        }
                    }
                    Keyword::USING if is(k + 1, &Token::LParen) => {
                        let (end, columns) = elements(k + 1);
                        if (k + 2..end).all(|i| word(i) || is(i, &Token::Comma)) && !subquery(k + 1) {
                            names = columns;
                        }
                    }
                    // `AS t(a, b)`.
                    Keyword::AS if word(k + 1) && is(k + 2, &Token::LParen) && !holds_statement(k + 2) => names = elements(k + 2).1,
                    // `OVER w`, `OVER (w ORDER BY a)`.
                    Keyword::OVER => names.push(if is(k + 1, &Token::LParen) { k + 2 } else { k + 1 }),
                    // `WINDOW w AS (...), w2 AS (w ORDER BY a)`.
                    _ if keyword(k + 1) == Some(Keyword::AS) && is(k + 2, &Token::LParen) && !holds_statement(k + 2) => {
                        names.extend([k, k + 3]);
                    }
                    // `WITH q AS (...)`, `WITH q(a, b) AS (...)`.
                    _ if keyword(k + 1) == Some(Keyword::AS) && with_query(k + 1) => names.push(k),
                    _ if is(k + 1, &Token::LParen) => {
                        let (end, columns) = elements(k + 1);
                        if keyword(end + 1) == Some(Keyword::AS) && with_query(end + 1) {
                            names = columns;
                        }
                    }
                    _ => {}
                }
            }
            _ => {}
        }
        names.into_iter().filter(|n| *n < toks.len()).for_each(|n| out[n] = Position::Name);
    }
    out
}

/// Whether `r.*` between `before` and `after` stands for the row's fields, one by one
/// (`SELECT r.*`, `VALUES (r.*)`), rather than for the row (`f(r.*)`, `r.* IS NULL`).
fn expands_to_fields(before: &[&Token], after: Option<&Token>) -> bool {
    let keyword = |t: &Token| if let Token::Word(w) = t { Some(w.keyword) } else { None };
    let listed = match before {
        [.., call, Token::LParen] => !matches!(call, Token::Word(_)) || matches!(keyword(call), Some(Keyword::VALUES | Keyword::ROW)),
        [.., last] => **last == Token::Comma || keyword(last) == Some(Keyword::SELECT),
        [] => false,
    };
    listed
        && match after {
            None | Some(Token::Comma | Token::RParen | Token::SemiColon) => true,
            Some(t) => matches!(keyword(t), Some(Keyword::FROM | Keyword::WHERE | Keyword::ON | Keyword::RETURNING)),
        }
}

fn is_call(text: &str) -> bool {
    text.trim_start().get(..4).is_some_and(|w| w.eq_ignore_ascii_case("call"))
        && !text.trim_start()[4..].starts_with(|c: char| c.is_alphanumeric() || c == '_')
}

fn tokens(text: &str) -> SqlResult<Vec<Token>> {
    Tokenizer::new(&PostgreSqlDialect {}, text).tokenize().map_err(|e| SqlError::syntax(e.to_string()))
}

impl<'x, 'b, 'a> Interp<'x, 'b, 'a> {
    pub fn new(exec: &'x mut Exec<'b, 'a>, vars: Vec<Var>) -> Self {
        let mut vars = vars;
        vars.push(Var::scalar("found", Type::Bool, Value::Bool(false)));
        Interp {
            exec,
            transitions: Rc::new([]),
            vars,
            types: None,
            returns: None,
            set: Vec::new(),
            result: None,
            result_row: None,
            row_count: 0,
            current_error: Vec::new(),
            savepoints: 0,
        }
    }

    fn var_index(&self, name: &str) -> Option<usize> {
        self.vars.iter().rposition(|v| v.name == name)
    }

    pub fn var(&self, name: &str) -> Option<&Var> {
        self.var_index(name).map(|i| &self.vars[i])
    }

    fn set_found(&mut self, found: bool) {
        if let Some(i) = self.var_index("found") {
            self.vars[i].value = Value::Bool(found);
        }
    }

    // -----------------------------------------------------------------------------------------
    // Expressions and SQL
    // -----------------------------------------------------------------------------------------

    /// Replaces variable references in `text` with `$n` parameters: plain names, `row.field`,
    /// and the function's own `$n`.
    fn substitute(&self, text: &str) -> SqlResult<(String, Vec<Type>, Vec<Value>)> {
        let toks = tokens(text)?;
        let sig: Vec<usize> = toks.iter().enumerate().filter(|(_, t)| !matches!(t, Token::Whitespace(_))).map(|(i, _)| i).collect();
        let positions = positions(&sig.iter().map(|&i| &toks[i]).collect::<Vec<_>>());
        let mut out = String::new();
        let mut types: Vec<Type> = Vec::new();
        let mut values: Vec<Value> = Vec::new();
        let mut keys: Vec<String> = Vec::new();
        let mut param = |key: String, ty: Type, v: Value, types: &mut Vec<Type>, values: &mut Vec<Value>| -> String {
            let n = match keys.iter().position(|k| *k == key) {
                Some(i) => i + 1,
                None => {
                    keys.push(key);
                    types.push(ty);
                    values.push(v);
                    keys.len()
                }
            };
            format!("${n}")
        };
        let mut skip_until = 0usize;
        for (k, &i) in sig.iter().enumerate() {
            // Emit the whitespace between tokens.
            let start = if k == 0 { 0 } else { sig[k - 1] + 1 };
            if i < skip_until {
                continue;
            }
            for t in &toks[start..i] {
                out.push_str(&token_sql(t));
            }
            let prev_dot = k > 0 && toks[sig[k - 1]] == Token::Period;
            let next = |o: usize| sig.get(k + o).map(|&j| &toks[j]);
            let before = || sig[..k].iter().rev().take(2).rev().map(|&j| &toks[j]).collect::<Vec<_>>();
            match &toks[i] {
                Token::Placeholder(p) if p.starts_with('$') => {
                    let n: usize = p[1..].parse().unwrap_or(0);
                    let key = format!("${n}");
                    match self.var(&key) {
                        Some(v) => {
                            let s = param(key, v.ty.clone(), v.value.clone(), &mut types, &mut values);
                            out.push_str(&s);
                        }
                        None => out.push_str(p),
                    }
                }
                Token::Word(w) if !prev_dot && next(1) != Some(&Token::LParen) => {
                    let name = if w.quote_style.is_some() { w.value.clone() } else { w.value.to_lowercase() };
                    match self.var(&name) {
                        Some(_) if positions[k] == Position::Name => out.push_str(&token_sql(&toks[i])),
                        Some(_) if positions[k] == Position::Inferred => {
                            return Err(SqlError::new(code::AMBIGUOUS_COLUMN, format!("column reference \"{name}\" is ambiguous"))
                                .with_detail("It could refer to either a PL/pgSQL variable or a table column."));
                        }
                        // `row.*`.
                        Some(v) if v.fields.is_some() && next(1) == Some(&Token::Period) && next(2) == Some(&Token::Mul) => {
                            if expands_to_fields(&before(), next(3)) {
                                let mut list = Vec::new();
                                for (pos, (field, ty)) in v.fields.iter().flatten().enumerate() {
                                    let value = v.row_values().and_then(|vals| vals.get(pos).cloned()).unwrap_or(Value::Null);
                                    list.push(param(format!("{name}.{field}"), ty.clone(), value, &mut types, &mut values));
                                }
                                out.push_str(&list.join(", "));
                            } else {
                                let (ty, value) = v.whole_row();
                                out.push_str(&param(name, ty, value, &mut types, &mut values));
                            }
                            skip_until = sig[k + 2] + 1;
                        }
                        // `row.field`.
                        Some(v) if v.fields.is_some() && next(1) == Some(&Token::Period) => {
                            let Some(Token::Word(f)) = next(2) else {
                                out.push_str(&token_sql(&toks[i]));
                                continue;
                            };
                            let field = if f.quote_style.is_some() { f.value.clone() } else { f.value.to_lowercase() };
                            if v.row_values().is_none() && v.row_type.is_none() {
                                return Err(SqlError::new(
                                    code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                                    format!("record \"{}\" is not assigned yet", v.name),
                                )
                                .with_detail("The tuple structure of a not-yet-assigned record is indeterminate."));
                            }
                            let fields = v.fields.clone().unwrap_or_default();
                            let Some(pos) = fields.iter().position(|(n, _)| *n == field) else {
                                return Err(SqlError::new(
                                    code::UNDEFINED_COLUMN,
                                    format!("record \"{}\" has no field \"{field}\"", v.name),
                                ));
                            };
                            // A variable of a row type that holds no row has NULL fields.
                            let value = v.row_values().and_then(|vals| vals.get(pos).cloned()).unwrap_or(Value::Null);
                            let s = param(format!("{name}.{field}"), fields[pos].1.clone(), value, &mut types, &mut values);
                            out.push_str(&s);
                            skip_until = sig[k + 2] + 1;
                        }
                        Some(v) if v.fields.is_none() => {
                            let s = param(name, v.ty.clone(), v.value.clone(), &mut types, &mut values);
                            out.push_str(&s);
                        }
                        Some(v) if positions[k] != Position::Sorted && value_follows(&before()) => {
                            let (ty, value) = v.whole_row();
                            let s = param(name, ty, value, &mut types, &mut values);
                            out.push_str(&s);
                        }
                        _ => out.push_str(&token_sql(&toks[i])),
                    }
                }
                t => out.push_str(&token_sql(t)),
            }
        }
        Ok((out, types, values))
    }

    /// Runs one SQL statement (variables substituted). Its errors point into `text`.
    fn run_sql(&mut self, text: &str) -> SqlResult<crate::session::QueryResult> {
        Ok(self.run_text(text, false)?.0)
    }

    /// [`Self::run_sql`], with the types of the variables in the statement; `expression`: it is `SELECT` and an
    /// expression of the function.
    fn run_text(&mut self, text: &str, expression: bool) -> SqlResult<(crate::session::QueryResult, Vec<Type>)> {
        let (sql, types, values) = self.substitute(text)?;
        let r = self.run_substituted(&sql, expression, &types, &values).map_err(|e| pgmem_parse::locate_internal(text, &sql, 0, e))?;
        Ok((r, types))
    }

    fn run_substituted(&mut self, sql: &str, expression: bool, types: &[Type], values: &[Value]) -> SqlResult<crate::session::QueryResult> {
        let mut stmts = pgmem_parse::parse(sql)?;
        if stmts.len() != 1 {
            return Err(SqlError::syntax(format!("syntax error at or near \"{sql}\"")));
        }
        let stmt = stmts.remove(0);
        let r = self.exec.plpgsql_statement(Rc::clone(&self.transitions), expression, &stmt, types, values)?;
        self.row_count = row_count(&r);
        Ok(r)
    }

    /// CALL: the procedure's output arguments are assigned to the variables passed for them.
    fn call(&mut self, text: &str) -> SqlResult<()> {
        let ir::Statement::Call { name, args } = parse_one(text)? else { return self.run_sql(text).map(drop) };
        let (sql, types, _) = self.substitute(text)?;
        let ir::Statement::Call { args: passed, .. } = parse_one(&sql)? else { return self.run_sql(text).map(drop) };
        let outputs = {
            let catalog = self.exec.txn().catalog();
            crate::functions::call_outputs(&name, &passed, &crate::bind::Binder::new(catalog, &types))?
        };
        let mut targets = Vec::with_capacity(outputs.len());
        for o in &outputs {
            let target = match args.get(o.position) {
                Some(ir::Expr::Column(parts)) => Some(parts.join(".")),
                Some(ir::Expr::Param(n)) => Some(format!("${n}")),
                _ => None,
            };
            let root = target.as_ref().and_then(|t| self.var(t.split('.').next().unwrap_or(t)));
            let Some(target) = target.filter(|_| root.is_some_and(|v| !v.constant)) else {
                return Err(SqlError::syntax(format!(
                    "procedure parameter \"{}\" is an output parameter but corresponding argument is not writable",
                    o.name
                )));
            };
            targets.push(target);
        }
        let r = self.run_sql(text)?;
        for ((t, v), c) in targets.iter().zip(r.rows.into_iter().next().unwrap_or_default()).zip(&r.columns) {
            self.assign(t, v, &c.ty)?;
        }
        Ok(())
    }

    /// Evaluates an expression: its value and type.
    fn eval_typed(&mut self, expr: &str) -> SqlResult<(Value, Type)> {
        self.eval_after("", expr)
    }

    /// [`Self::eval_typed`]; `lead` is the source before the expression that Postgres shows with it
    /// in errors (`x := `).
    fn eval_after(&mut self, lead: &str, expr: &str) -> SqlResult<(Value, Type)> {
        const SELECT: &str = "SELECT ";
        let text = format!("{SELECT}{expr}");
        let (r, _) = self.run_text(&text, true).map_err(|e| match e.internal_query() {
            // The position is in the query made up here.
            Some(q) if q.query == text => {
                let before = |s: &str| u32::try_from(s.chars().count()).unwrap_or(0);
                let position = q.position.saturating_sub(before(SELECT)).max(1).saturating_add(before(lead));
                e.moved_to_statement(position).in_query(&format!("{lead}{expr}"), false)
            }
            _ => e,
        })?;
        let ty = r.columns.first().map_or(Type::Unknown, |c| c.ty.clone());
        if r.columns.len() > 1 {
            return Err(SqlError::syntax(format!("query \"SELECT {expr}\" returned {} columns", r.columns.len())));
        }
        Ok((r.rows.into_iter().next().and_then(|r| r.into_iter().next()).unwrap_or(Value::Null), ty))
    }

    fn eval(&mut self, expr: &str) -> SqlResult<Value> {
        Ok(self.eval_typed(expr)?.0)
    }

    /// A condition, converted as an assignment to a `boolean` is (`exec_eval_boolean`). NULL is false.
    pub fn eval_bool(&mut self, expr: &str) -> SqlResult<bool> {
        let (v, from) = self.eval_typed(expr)?;
        Ok(assignment_cast(v, &from, &Type::Bool, -1, None)?.is_true())
    }

    /// The `what` of an integer FOR loop, converted as an assignment to an `integer` is.
    fn eval_bound(&mut self, expr: &str, what: &str) -> SqlResult<i64> {
        let (v, from) = self.eval_typed(expr)?;
        assignment_cast(v, &from, &Type::Int4, -1, None)?
            .as_i64()
            .ok_or_else(|| SqlError::new(code::NULL_VALUE_NOT_ALLOWED, format!("{what} of FOR loop cannot be null")))
    }

    /// Installs the types as the function's statements left them. Those of the calling statement serve until
    /// a statement changes them: a registry finds the tables once, and a trigger function runs for each row.
    fn enter_types(&mut self) -> SqlResult<context::Guard> {
        let mut context = context::current();
        let known = &mut self.types;
        self.exec.with_txn(|txn| {
            let (catalog, uncommitted) = (txn.catalog(), txn.uncommitted_enum_values());
            let is_current = |types: &Arc<Registry>| crate::usertypes::is_registry_of(types, catalog, uncommitted);
            if !is_current(&context.types) {
                let types = known.take().filter(is_current).unwrap_or_else(|| crate::usertypes::registry(catalog, uncommitted));
                context.types = Arc::clone(known.insert(types));
            }
            Ok(())
        })?;
        Ok(context::enter(context))
    }

    /// The row type that variable `i` is declared with, as it is now, if it is. The variable stays as it
    /// is: its fields must keep describing the value it holds until it gets another. The caller has
    /// entered the types ([`Self::enter_types`]).
    fn declared_row_type(&mut self, i: usize) -> SqlResult<Option<Arc<usertype::UserType>>> {
        let (Some(declared), Some(oid)) = (self.vars[i].declared.clone(), self.vars[i].row_type) else { return Ok(None) };
        let ty = match usertype::lookup(oid) {
            Some(ty) => ty,
            // The function dropped the type: another may have its name.
            None => {
                let now = self.exec.with_txn(|txn| match &declared {
                    // PostgreSQL looks the name up as a type's too, so a composite type can take the table's place.
                    Declared::Table(name) => crate::usertypes::lookup_type(txn.catalog(), name)?
                        .map(Some)
                        .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist"))),
                    Declared::Type(name) => Ok(Some(crate::bind::resolve_cast_type(txn.catalog(), name)?.0)),
                    Declared::Column => Ok(None),
                })?;
                let ty = match now {
                    Some(Type::Composite(oid)) => usertype::lookup(oid),
                    // PostgreSQL takes a domain over a composite type, which is not supported here.
                    Some(ty) if !ty.base().is_composite() => {
                        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("type {} is not composite", ty.name())));
                    }
                    _ => None,
                };
                ty.ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type with OID {oid} does not exist")))?
            }
        };
        Ok(Some(ty))
    }

    /// Gives variable `i` the fields of its row type as it is now ([`Self::declared_row_type`]). Only for
    /// a variable that holds no row.
    fn refresh_fields(&mut self, i: usize) -> SqlResult<()> {
        if let Some(ty) = self.declared_row_type(i)? {
            self.set_fields(i, &ty);
        }
        Ok(())
    }

    fn set_fields(&mut self, i: usize, ty: &usertype::UserType) {
        let v = &mut self.vars[i];
        v.row_type = Some(ty.oid);
        let same = |fields: &Vec<(String, Type)>| fields.iter().map(|(n, t)| (n, t)).eq(ty.fields().iter().map(|f| (&f.name, &f.ty)));
        if !v.fields.as_ref().is_some_and(same) {
            v.fields = Some(ty.fields().iter().map(|f| (f.name.clone(), f.ty.clone())).collect());
        }
    }

    /// Stores a row in variable `i` if it is declared with a row type (`exec_move_row_from_fields`): by
    /// position, each value cast to its field's type, NULL for a missing one, and without the extra ones.
    /// `types` are those of the values, where known. A failed cast leaves the value as it was. The caller has
    /// entered the types.
    fn store_converted(&mut self, i: usize, row: Row, types: &[Type]) -> SqlResult<()> {
        let Some(ty) = self.declared_row_type(i)? else { return Ok(()) };
        // Without a row there is no value to misread, and a field read after a failure is of the type as it is now.
        if self.vars[i].row_values().is_none() {
            self.set_fields(i, &ty);
        }
        let values = row.into_iter().chain(std::iter::repeat(Value::Null));
        let types = types.iter().chain(std::iter::repeat(&Type::Unknown));
        let cast = |(f, (v, from)): (&usertype::Field, _)| assignment_cast(v, from, &f.ty, f.typmod, None);
        let row = ty.fields().iter().zip(values.zip(types)).map(cast).collect::<SqlResult<_>>()?;
        self.set_fields(i, &ty);
        self.vars[i].value = Value::Record(usertype::RECORD_OID, row);
        Ok(())
    }

    /// Assigns `value`, of type `from`, to `target` (`x`, `row.field`), with an assignment cast.
    fn assign(&mut self, target: &str, value: Value, from: &Type) -> SqlResult<()> {
        self.assign_from(target, value, from, None)
    }

    /// [`Self::assign`] of the value of `expr`, for an assignment statement.
    fn assign_from(&mut self, target: &str, value: Value, from: &Type, expr: Option<&str>) -> SqlResult<()> {
        let (name, field) = match target.split_once('.') {
            Some((n, f)) => (n.to_owned(), Some(f.to_owned())),
            None => (target.to_owned(), None),
        };
        let i = self.var_index(&name).ok_or_else(|| SqlError::syntax(format!("\"{name}\" is not a known variable")))?;
        if self.vars[i].constant {
            return Err(SqlError::syntax(format!("variable \"{name}\" is declared CONSTANT")));
        }
        let _types = if self.vars[i].fields.is_some() { Some(self.enter_types()?) } else { None };
        // The fields of a row it holds stay as they are until the next row.
        if self.vars[i].row_values().is_none() {
            self.refresh_fields(i)?;
        }
        if field.is_none() && self.vars[i].declared.is_some() {
            return self.assign_declared_row(i, value, from, expr);
        }
        let v = &mut self.vars[i];
        match field {
            Some(f) => {
                let fields = v.fields.clone().ok_or_else(|| SqlError::syntax(format!("\"{name}.{f}\" is not a known variable")))?;
                let pos = fields
                    .iter()
                    .position(|(n, _)| *n == f)
                    .ok_or_else(|| SqlError::new(code::UNDEFINED_COLUMN, format!("record \"{name}\" has no field \"{f}\"")))?;
                let typmod = v.row_type.and_then(usertype::lookup).and_then(|t| t.fields().iter().find(|d| d.name == f).map(|d| d.typmod));
                let value = assignment_cast(value, from, &fields[pos].1, typmod.unwrap_or(-1), expr)?;
                let mut vals = v.row_values().cloned().unwrap_or_else(|| vec![Value::Null; fields.len()]);
                vals.resize(fields.len(), Value::Null);
                vals[pos] = value;
                v.value = Value::Record(pgmem_types::usertype::RECORD_OID, vals);
            }
            None if v.fields.is_some() => {
                // A whole row: a record value.
                if v.not_null && value.is_null() {
                    return Err(null_not_allowed(&name));
                }
                match value {
                    Value::Record(oid, vals) => {
                        // A record takes the shape of the row; a variable of a row type keeps its own.
                        if v.row_type.is_none()
                            && let Some(ty) = usertype::lookup(oid)
                        {
                            v.fields = Some(ty.fields().iter().map(|f| (f.name.clone(), f.ty.clone())).collect());
                        }
                        v.value = Value::Record(pgmem_types::usertype::RECORD_OID, vals);
                    }
                    Value::Null => v.value = Value::Null,
                    _ => return Err(SqlError::datatype_mismatch("cannot assign non-composite value to a record variable".to_owned())),
                }
            }
            None => {
                let value = assignment_cast(value, from, &v.ty, v.typmod, expr)?;
                if v.not_null && value.is_null() {
                    return Err(null_not_allowed(&name));
                }
                v.value = value;
            }
        }
        Ok(())
    }

    /// Assigns a whole row to variable `i`, declared with a row type. The caller has entered the types.
    fn assign_declared_row(&mut self, i: usize, value: Value, from: &Type, expr: Option<&str>) -> SqlResult<()> {
        let (row, types) = match value {
            Value::Null if self.vars[i].not_null => return Err(null_not_allowed(&self.vars[i].name)),
            Value::Null => {
                self.vars[i].value = Value::Null;
                return Ok(());
            }
            Value::Record(oid, row) => (row, field_types(oid)),
            // `r := '(1,x)'`.
            value => {
                let Some(ty) = self.declared_row_type(i)? else { return Ok(()) };
                match assignment_cast(value, from, &ty.as_type(), -1, expr)? {
                    Value::Record(_, row) => (row, field_types(ty.oid)),
                    _ => return Err(SqlError::datatype_mismatch("cannot assign non-composite value to a record variable".to_owned())),
                }
            }
        };
        self.store_converted(i, row, &types)
    }

    /// Assigns a result row to INTO targets: one row variable takes the whole row, scalars
    /// take the columns in order. Without a row, a row variable holds a row of NULLs, not NULL:
    /// one for each of its fields if it is declared with a row type, or for each column if it is
    /// a `record`.
    fn assign_row(&mut self, targets: &[String], cols: &[(String, Type)], row: Option<Row>) -> SqlResult<()> {
        if let [t] = targets
            && let Some(i) = self.var_index(t)
            && self.vars[i].fields.is_some()
        {
            if self.vars[i].constant {
                return Err(SqlError::syntax(format!("variable \"{t}\" is declared CONSTANT")));
            }
            if self.vars[i].declared.is_some() {
                let _types = self.enter_types()?;
                let types: Vec<Type> = cols.iter().map(|(_, ty)| ty.clone()).collect();
                return self.store_converted(i, row.unwrap_or_default(), &types);
            }
            let v = &mut self.vars[i];
            if v.fields.as_deref() != Some(cols) {
                v.fields = Some(cols.to_vec());
                v.row_type = None;
            }
            v.value = Value::Record(usertype::RECORD_OID, row.unwrap_or_else(|| vec![Value::Null; cols.len()]));
            return Ok(());
        }
        let row = row.unwrap_or_else(|| vec![Value::Null; targets.len()]);
        let values = row.into_iter().chain(std::iter::repeat(Value::Null));
        for ((t, v), from) in targets.iter().zip(values).zip(cols.iter().map(|(_, ty)| ty).chain(std::iter::repeat(&Type::Unknown))) {
            self.assign(t, v, from)?;
        }
        Ok(())
    }

    // -----------------------------------------------------------------------------------------
    // Statements
    // -----------------------------------------------------------------------------------------

    pub fn declare(&mut self, d: &Decl) -> SqlResult<()> {
        if let Some(target) = &d.alias {
            let src = self.var(target.trim()).cloned().ok_or_else(|| SqlError::syntax(format!("\"{target}\" is not a known variable")))?;
            self.vars.push(Var { name: d.name.clone(), ..src });
            return Ok(());
        }
        let lower = d.ty.to_lowercase().replace(' ', "");
        let mut var = if lower == "record" {
            Var::row(&d.name, Vec::new(), None)
        } else if let Some(table) = lower.strip_suffix("%rowtype") {
            let name = ir_name(table);
            let oid = self.exec.with_txn(|txn| Ok(txn.catalog().lookup_table(&name)?.oid))?;
            Var::of_type(&d.name, Type::Composite(crate::catalog_views::rowtype_oid_of(oid)), -1, Declared::Table(name))
        } else if let Some(src) = lower.strip_suffix("%type") {
            let (ty, typmod, declared) = self.type_of_reference(src)?;
            Var::of_type(&d.name, ty, typmod, declared)
        } else {
            let probe = parse_one(&format!("SELECT NULL::{}", d.ty))?;
            let r = self.exec.statement(&probe, &[], &[])?;
            let c = r.columns.first().ok_or_else(|| SqlError::internal("type probe"))?;
            // A result column does not tell the modifier of a cast.
            let (typmod, declared) = match sole_expr(&probe) {
                Some(ir::Expr::Cast { ty, .. }) => {
                    let typmod = self.exec.with_txn(|txn| Ok(crate::bind::resolve_cast_type(txn.catalog(), ty)?.1))?;
                    (typmod, Declared::Type(ty.clone()))
                }
                _ => (-1, Declared::Column),
            };
            Var::of_type(&d.name, c.ty.clone(), typmod, declared)
        };
        var.constant = d.constant;
        var.not_null = d.not_null;
        // The default may read an outer variable of the same name.
        let (default, from) = d.default.as_ref().map(|e| self.eval_typed(e)).transpose()?.unwrap_or((Value::Null, Type::Unknown));
        if var.not_null && default.is_null() {
            return Err(SqlError::new(
                code::NULL_VALUE_NOT_ALLOWED,
                format!("variable \"{}\" must have a default value, since it's declared NOT NULL", d.name),
            ));
        }
        let converted = var.declared.is_some();
        if var.fields.is_some() {
            var.value = if converted { Value::Null } else { default.clone() };
        } else {
            var.value = assignment_cast(default.clone(), &from, &var.ty, var.typmod, None)?;
        }
        self.vars.push(var);
        if converted {
            let i = self.vars.len() - 1;
            let _types = self.enter_types()?;
            match default {
                Value::Record(oid, row) => self.store_converted(i, row, &field_types(oid))?,
                Value::Null => self.refresh_fields(i)?,
                _ => return Err(SqlError::datatype_mismatch("cannot assign non-composite value to a record variable".to_owned())),
            }
        }
        Ok(())
    }

    /// `var%TYPE` / `table.column%TYPE`.
    fn type_of_reference(&self, src: &str) -> SqlResult<(Type, i32, Declared)> {
        if let Some(v) = self.var(src) {
            return Ok(match (&v.declared, v.row_type) {
                (Some(declared), Some(oid)) => (Type::Composite(oid), v.typmod, declared.clone()),
                _ => (v.ty.clone(), v.typmod, Declared::Column),
            });
        }
        let (table, column) = src.rsplit_once('.').ok_or_else(|| SqlError::syntax(format!("invalid type name \"{src}%TYPE\"")))?;
        self.exec.with_txn(|txn| {
            let t = txn.catalog().lookup_table(&ir_name(table))?;
            let c = t.column(column).ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\" of relation \"{table}\"")))?;
            Ok((c.ty.clone(), c.typmod, Declared::Column))
        })
    }

    pub fn run_block(&mut self, b: &Block) -> SqlResult<Flow> {
        let mark = self.vars.len();
        let result = self.run_block_inner(b);
        self.vars.truncate(mark);
        result
    }

    fn run_block_inner(&mut self, b: &Block) -> SqlResult<Flow> {
        if b.handlers.is_empty() {
            for d in &b.decls {
                self.declare(d)?;
            }
            return self.run_stmts(&b.body);
        }
        // A block with handlers runs in a subtransaction: an exception undoes its changes.
        let sp = format!("__pgmem_plpgsql_{}", self.savepoints);
        self.savepoints += 1;
        // Reading a query's transaction, the block's writes are those of functions it calls,
        // made in the transaction's writable copy.
        let side = match self.exec {
            Exec::Write { txn, .. } => {
                txn.savepoint(&sp);
                false
            }
            Exec::Read(c) | Exec::Volatile(c) => c.txn.side_savepoint(&sp)?,
        };
        let vars_mark = self.vars.len();
        let deferred_mark = self.exec.state().deferred.borrow().len();
        let names = crate::reg::names_catalog();
        let outcome = (|| {
            for d in &b.decls {
                self.declare(d)?;
            }
            self.run_stmts(&b.body)
        })();
        match outcome {
            Ok(flow) => {
                match self.exec {
                    Exec::Write { txn, .. } => txn.release(&sp)?,
                    Exec::Read(c) | Exec::Volatile(c) => c.txn.side_end(&sp, side, false)?,
                }
                self.savepoints -= 1;
                Ok(flow)
            }
            Err(e) => {
                match self.exec {
                    Exec::Write { txn, .. } => {
                        txn.rollback_to(&sp)?;
                        txn.release(&sp)?;
                    }
                    Exec::Read(c) | Exec::Volatile(c) => c.txn.side_end(&sp, side, true)?,
                }
                self.exec.state().deferred.borrow_mut().truncate(deferred_mark);
                if let Some(catalog) = names {
                    crate::reg::refresh_names(catalog);
                }
                self.savepoints -= 1;
                self.vars.truncate(vars_mark);
                let Some(h) = b.handlers.iter().find(|h| h.conditions.iter().any(|c| condition_matches(c, e.code))) else {
                    return Err(e);
                };
                if e.code == code::QUERY_CANCELED {
                    self.exec.txn().cancel_seen();
                }
                self.current_error.push(e.clone());
                let mark = self.vars.len();
                self.vars.push(Var::scalar("sqlstate", Type::Text, Value::Text(e.code.to_owned())));
                self.vars.push(Var::scalar("sqlerrm", Type::Text, Value::Text(e.message.clone())));
                let r = self.run_stmts(&h.body);
                self.vars.truncate(mark);
                self.current_error.pop();
                r
            }
        }
    }

    fn run_stmts(&mut self, stmts: &[Stmt]) -> SqlResult<Flow> {
        // Also for an empty body, whose loop may have no other end.
        self.exec.txn().check_interrupts()?;
        for s in stmts {
            self.exec.txn().check_interrupts()?;
            match self.run_stmt(s)? {
                Flow::Normal => {}
                other => return Ok(other),
            }
        }
        Ok(Flow::Normal)
    }

    /// Runs a loop body once; Some(flow) when the loop must stop.
    fn loop_iteration(&mut self, label: Option<&String>, body: &[Stmt]) -> SqlResult<Option<Flow>> {
        Ok(match self.run_stmts(body)? {
            Flow::Normal => None,
            Flow::Exit(None) => Some(Flow::Normal),
            Flow::Exit(Some(l)) if Some(&l) == label => Some(Flow::Normal),
            Flow::Continue(None) => None,
            Flow::Continue(Some(l)) if Some(&l) == label => None,
            other => Some(other),
        })
    }

    #[allow(clippy::too_many_lines)]
    fn run_stmt(&mut self, s: &Stmt) -> SqlResult<Flow> {
        match s {
            Stmt::Null => {}
            Stmt::Assign { target, lead, expr } => {
                let (v, from) = self.eval_after(lead, expr)?;
                self.assign_from(target, v, &from, Some(expr))?;
            }
            Stmt::If { branches, otherwise } => {
                for (cond, body) in branches {
                    if self.eval_bool(cond)? {
                        return self.run_stmts(body);
                    }
                }
                return self.run_stmts(otherwise);
            }
            Stmt::Case { subject, whens, otherwise } => {
                let subject = subject.as_ref().map(|e| self.eval_typed(e)).transpose()?;
                for (e, body) in whens {
                    let hit = match &subject {
                        Some((v, _)) => {
                            // `WHEN a, b`: any of the listed values.
                            let mut hit = false;
                            for part in split_top_level(e) {
                                let w = self.eval(&part)?;
                                if !w.is_null() && !v.is_null() && pgmem_types::compare_values(v, &w)?.is_eq() {
                                    hit = true;
                                    break;
                                }
                            }
                            hit
                        }
                        None => self.eval_bool(e)?,
                    };
                    if hit {
                        return self.run_stmts(body);
                    }
                }
                match otherwise {
                    Some(body) => return self.run_stmts(body),
                    None => {
                        return Err(SqlError::new(code::CASE_NOT_FOUND, "case not found").with_hint("CASE statement is missing ELSE part."));
                    }
                }
            }
            Stmt::Loop { label, body } => loop {
                if let Some(f) = self.loop_iteration(label.as_ref(), body)? {
                    return Ok(f);
                }
            },
            Stmt::While { label, cond, body } => {
                while self.eval_bool(cond)? {
                    if let Some(f) = self.loop_iteration(label.as_ref(), body)? {
                        return Ok(f);
                    }
                }
            }
            Stmt::ForInt { label, var, reverse, lo, hi, step, body } => {
                let lo = self.eval_bound(lo, "lower bound")?;
                let hi = self.eval_bound(hi, "upper bound")?;
                let step = match step {
                    Some(s) => self.eval_bound(s, "BY value")?,
                    None => 1,
                };
                if step <= 0 {
                    return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "BY value of FOR loop must be greater than zero"));
                }
                let mark = self.vars.len();
                self.vars.push(Var::scalar(var, Type::Int4, Value::Null));
                // `FOR i IN REVERSE hi..lo` counts down from the first bound.
                let mut i = lo;
                let mut found = false;
                let flow = loop {
                    if (*reverse && i < hi) || (!*reverse && i > hi) {
                        break Flow::Normal;
                    }
                    found = true;
                    let idx = self.vars.len() - 1;
                    self.vars[idx].value = Value::Int4(i32::try_from(i).unwrap_or(i32::MAX));
                    if let Some(f) = self.loop_iteration(label.as_ref(), body)? {
                        break f;
                    }
                    i = if *reverse { i - step } else { i + step };
                };
                self.vars.truncate(mark);
                self.set_found(found);
                return Ok(flow);
            }
            Stmt::ForQuery { label, targets, query, body } => return self.for_query(label.as_ref(), targets, query, body),
            Stmt::ForEach { label, var, array, body } => {
                let (arr, ty) = self.eval_typed(array)?;
                let from = ty.base().element().cloned().unwrap_or(Type::Unknown);
                let items = match arr {
                    Value::Array(items) | Value::BoundedArray(_, items) => {
                        pgmem_types::binary::array_flatten(&items).into_iter().cloned().map(Value::into_item).collect::<Vec<_>>()
                    }
                    Value::Null => return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "FOREACH expression must not be null")),
                    _ => return Err(SqlError::datatype_mismatch("FOREACH expression must yield an array, not type".to_owned())),
                };
                for item in items {
                    self.assign(var, item, &from)?;
                    if let Some(f) = self.loop_iteration(label.as_ref(), body)? {
                        return Ok(f);
                    }
                }
            }
            Stmt::Exit { label, when, cont } => {
                if let Some(w) = when
                    && !self.eval_bool(w)?
                {
                    return Ok(Flow::Normal);
                }
                return Ok(if *cont { Flow::Continue(label.clone()) } else { Flow::Exit(label.clone()) });
            }
            Stmt::Return(e) => {
                match e {
                    // `RETURN NEW` / `RETURN OLD` / `RETURN NULL` from a trigger, or a row.
                    Some(name) if self.var(&name.to_lowercase()).is_some_and(|v| v.fields.is_some()) => {
                        let v = self.var(&name.to_lowercase()).cloned().unwrap_or_else(|| Var::scalar("", Type::Unknown, Value::Null));
                        self.result_row = Some(v.row_values().cloned());
                        let (ty, row) = v.whole_row();
                        self.result = Some((row, ty));
                    }
                    Some(e) => {
                        let (v, from) = self.eval_typed(e)?;
                        if let Some(pgmem_catalog::FuncReturn::Scalar(ty)) = self.returns {
                            check_composite(&v, ty)?;
                        }
                        self.result_row = Some(match &v {
                            Value::Record(_, vals) => Some(vals.clone()),
                            Value::Null => None,
                            other => Some(vec![other.clone()]),
                        });
                        self.result = Some((v, from));
                    }
                    None => {}
                }
                return Ok(Flow::Return);
            }
            Stmt::ReturnNext(e) => {
                let row = match e {
                    Some(name) if self.var(&name.to_lowercase()).is_some_and(|v| v.fields.is_some()) => {
                        let v = self.var(&name.to_lowercase());
                        // A variable of a row type that holds no row has NULL fields.
                        let nulls = || vec![Value::Null; v.and_then(|v| v.fields.as_ref()).map_or(0, Vec::len)];
                        let row = v.and_then(|v| v.row_values().cloned()).unwrap_or_else(nulls);
                        if let (Some(v), Some(Type::Composite(to))) = (v, self.set_of()) {
                            super::returned::row(v.whole_row().1, to, "wrong record type supplied in RETURN NEXT")?;
                        }
                        row
                    }
                    Some(e) => {
                        let (v, from) = self.eval_typed(e)?;
                        let to = self.set_of();
                        let v = match &to {
                            Some(to) => {
                                check_composite(&v, to)?;
                                returned_value(v, &from, to)?
                            }
                            None => v,
                        };
                        match (v, to) {
                            (Value::Record(_, vals), _) => vals,
                            (Value::Null, Some(Type::Composite(to))) => vec![Value::Null; field_types(to).len()],
                            (v, _) => vec![v],
                        }
                    }
                    // OUT parameters form the row.
                    None => self.vars.iter().filter(|v| v.name.starts_with("out:")).map(|v| v.value.clone()).collect(),
                };
                self.set.push(row);
            }
            Stmt::ReturnQuery(q) => {
                let (r, variables) = self.run_query(q)?;
                if let Some(ret) = self.returns.filter(|_| r.returns_rows) {
                    super::returned::check(ret, &r.columns, &variables)?;
                }
                self.set_found(!r.rows.is_empty());
                self.set.extend(r.rows);
            }
            Stmt::Raise(r) => self.raise(r)?,
            Stmt::Assert { cond, message } => {
                if !self.eval_bool(cond)? {
                    let msg = match message {
                        Some(m) => display(&self.eval(m)?)?,
                        None => "assertion failed".to_owned(),
                    };
                    return Err(SqlError::new(code::ASSERT_FAILURE, msg));
                }
            }
            Stmt::Perform(q) => {
                let r = self.run_sql(&format!("SELECT {q}"))?;
                self.set_found(!r.rows.is_empty());
            }
            Stmt::Sql { text, into: None } if is_call(text) => self.call(text)?,
            Stmt::Sql { text, into } => {
                let r = self.run_sql(text)?;
                match into {
                    Some((targets, strict)) => {
                        let cols: Vec<(String, Type)> = r.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
                        let n = r.rows.len();
                        if *strict && n == 0 {
                            return Err(SqlError::new(code::NO_DATA_FOUND, "query returned no rows"));
                        }
                        if *strict && n > 1 {
                            return Err(SqlError::new(code::TOO_MANY_ROWS, "query returned more than one row")
                                .with_hint("Make sure the query returns a single row, or use LIMIT 1."));
                        }
                        self.set_found(n > 0);
                        self.assign_row(targets, &cols, r.rows.into_iter().next())?;
                    }
                    None => {
                        let affected = row_count(&r) > 0 || !r.rows.is_empty();
                        if r.tag.starts_with("INSERT")
                            || r.tag.starts_with("UPDATE")
                            || r.tag.starts_with("DELETE")
                            || r.tag.starts_with("MERGE")
                        {
                            self.set_found(affected);
                        } else if r.returns_rows {
                            return Err(SqlError::syntax("query has no destination for result data")
                                .with_hint("If you want to discard the results of a SELECT, use PERFORM instead."));
                        }
                    }
                }
            }
            Stmt::Execute { sql, into, using } => {
                let text = display(&self.eval(sql)?)?;
                let r = self.run_dynamic(&text, using)?;
                if let Some((targets, strict)) = into {
                    let cols: Vec<(String, Type)> = r.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
                    if *strict && r.rows.len() != 1 {
                        return Err(if r.rows.is_empty() {
                            SqlError::new(code::NO_DATA_FOUND, "query returned no rows")
                        } else {
                            SqlError::new(code::TOO_MANY_ROWS, "query returned more than one row")
                        });
                    }
                    self.assign_row(targets, &cols, r.rows.into_iter().next())?;
                }
            }
            Stmt::GetDiagnostics { stacked, items } => {
                for (var, item) in items {
                    let v = if *stacked {
                        let e = self.current_error.last().cloned().ok_or_else(|| {
                            SqlError::new(
                                code::STACKED_DIAGNOSTICS_ACCESSED_WITHOUT_ACTIVE_HANDLER,
                                "GET STACKED DIAGNOSTICS cannot be used outside an exception handler",
                            )
                        })?;
                        match item.as_str() {
                            "returned_sqlstate" => Value::Text(e.code.to_owned()),
                            "message_text" => Value::Text(e.message.clone()),
                            "pg_exception_detail" => Value::Text(e.detail().unwrap_or_default().to_owned()),
                            "pg_exception_hint" => Value::Text(e.hint().unwrap_or_default().to_owned()),
                            _ => Value::Text(String::new()),
                        }
                    } else {
                        match item.as_str() {
                            "row_count" => Value::Int8(self.row_count),
                            _ => Value::Null,
                        }
                    };
                    self.assign(var, v, &Type::Unknown)?;
                }
            }
            Stmt::Block(b) => {
                return match self.run_block(b)? {
                    Flow::Exit(Some(l)) if Some(&l) == b.label.as_ref() => Ok(Flow::Normal),
                    other => Ok(other),
                };
            }
        }
        Ok(Flow::Normal)
    }

    /// The type of the items of the set that the function returns; of a domain, its base type.
    fn set_of(&self) -> Option<Type> {
        match self.returns {
            Some(pgmem_catalog::FuncReturn::SetOf(ty)) => Some(ty.base()),
            _ => None,
        }
    }

    /// `FOR targets IN query LOOP body END LOOP`.
    fn for_query(&mut self, label: Option<&String>, targets: &[String], query: &Query, body: &[Stmt]) -> SqlResult<Flow> {
        let (r, _) = self.run_query(query)?;
        let cols: Vec<(String, Type)> = r.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        let mut found = false;
        for row in r.rows {
            found = true;
            self.loop_targets(targets, &cols, row)?;
            if let Some(f) = self.loop_iteration(label, body)? {
                self.set_found(true);
                return Ok(f);
            }
        }
        // No row: the target is NULL, as after an INTO.
        if !found && !matches!(targets, [t] if self.var(t).is_none()) {
            self.assign_row(targets, &cols, None)?;
        }
        self.set_found(found);
        Ok(Flow::Normal)
    }

    fn loop_targets(&mut self, targets: &[String], cols: &[(String, Type)], row: Row) -> SqlResult<()> {
        // An undeclared single loop variable is an implicit record.
        if let [t] = targets
            && self.var(t).is_none()
        {
            self.vars.push(Var::row(t, cols.to_vec(), None));
        }
        self.assign_row(targets, cols, Some(row))
    }

    /// The rows of `q`, and the types of the variables in it (the `USING` values of `EXECUTE` are none).
    fn run_query(&mut self, q: &Query) -> SqlResult<(crate::session::QueryResult, Vec<Type>)> {
        match q {
            Query::Static(sql) => self.run_text(sql, false),
            Query::Dynamic { sql, using } => {
                let text = display(&self.eval(sql)?)?;
                Ok((self.run_dynamic(&text, using)?, Vec::new()))
            }
        }
    }

    /// `EXECUTE text USING args`: the text runs as is, `$n` are the USING values.
    fn run_dynamic(&mut self, text: &str, using: &[String]) -> SqlResult<crate::session::QueryResult> {
        let mut types = Vec::new();
        let mut values = Vec::new();
        for u in using {
            let (v, t) = self.eval_typed(u)?;
            types.push(t);
            values.push(v);
        }
        let mut stmts = pgmem_parse::parse(text).map_err(|e| e.in_query(text, false))?;
        if stmts.len() != 1 {
            return Err(SqlError::syntax("cannot insert multiple commands into a prepared statement"));
        }
        let r = self
            .exec
            .plpgsql_statement(Rc::clone(&self.transitions), false, &stmts.remove(0), &types, &values)
            .map_err(|e| pgmem_parse::locate_internal(text, text, 0, e))?;
        self.row_count = row_count(&r);
        Ok(r)
    }

    fn raise(&mut self, r: &Raise) -> SqlResult<()> {
        if r.reraise {
            return Err(self.current_error.last().cloned().ok_or_else(|| {
                SqlError::new(code::RAISE_EXCEPTION, "RAISE without parameters cannot be used outside an exception handler")
            })?);
        }
        let mut message = match &r.message {
            Some(fmt) => {
                let mut args = Vec::new();
                for a in &r.args {
                    let v = self.eval(a)?;
                    args.push(if v.is_null() { "<NULL>".to_owned() } else { display(&v)? });
                }
                format_raise(fmt, &args)
            }
            None => r.condition.clone().unwrap_or_default().trim_start_matches("sqlstate:").to_owned(),
        };
        let mut errcode: &'static str = match &r.condition {
            Some(c) => condition_code(c)
                .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("unrecognized exception condition \"{c}\"")))?,
            None => code::RAISE_EXCEPTION,
        };
        let (mut detail, mut hint) = (None, None);
        for (opt, e) in &r.options {
            let v = display(&self.eval(e)?)?;
            match opt.as_str() {
                "message" => message = v,
                "detail" => detail = Some(v),
                "hint" => hint = Some(v),
                "errcode" => {
                    errcode = if v.len() == 5 && v.chars().all(|c| c.is_ascii_alphanumeric()) {
                        intern_code(&v.to_uppercase())
                    } else {
                        condition_code(&v.to_lowercase())
                            .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("unrecognized exception condition \"{v}\"")))?
                    };
                }
                "column" | "constraint" | "datatype" | "table" | "schema" => {}
                other => return Err(SqlError::syntax(format!("unrecognized RAISE statement option \"{other}\""))),
            }
        }
        if r.level == "EXCEPTION" {
            let mut e = SqlError::new(errcode, message);
            if let Some(d) = detail {
                e = e.with_detail(d);
            }
            if let Some(h) = hint {
                e = e.with_hint(h);
            }
            return Err(e);
        }
        let (severity, code): (&'static str, &'static str) = match r.level.as_str() {
            "WARNING" => ("WARNING", "01000"),
            "NOTICE" => ("NOTICE", "00000"),
            "INFO" => ("INFO", "00000"),
            // LOG and DEBUG are below client_min_messages (notice) by default.
            _ => return Ok(()),
        };
        self.exec.state().notices.borrow_mut().push(Notice { severity, code, message });
        Ok(())
    }
}

/// `%` placeholders replaced by the arguments; `%%` is a literal `%`.
fn format_raise(fmt: &str, args: &[String]) -> String {
    let mut out = String::new();
    let mut args = args.iter();
    let mut chars = fmt.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '%' {
            if chars.peek() == Some(&'%') {
                chars.next();
                out.push('%');
            } else if let Some(a) = args.next() {
                out.push_str(a);
            }
        } else {
            out.push(c);
        }
    }
    out
}

/// A value's text output (`::text`).
pub fn display(v: &Value) -> SqlResult<String> {
    Ok(match v {
        Value::Null => String::new(),
        Value::Bool(b) => (if *b { "t" } else { "f" }).to_owned(),
        other => pgmem_types::text::encode(other, &other.natural_type())?,
    })
}

fn row_count(r: &crate::session::QueryResult) -> i64 {
    r.tag.rsplit(' ').next().and_then(|n| n.parse().ok()).unwrap_or(0)
}

fn parse_one(sql: &str) -> SqlResult<pgmem_ir::Statement> {
    let mut s = pgmem_parse::parse(sql)?;
    if s.len() != 1 {
        return Err(SqlError::syntax(format!("syntax error at or near \"{sql}\"")));
    }
    Ok(s.remove(0))
}

/// The expression of `SELECT expr`.
fn sole_expr(s: &ir::Statement) -> Option<&ir::Expr> {
    let ir::Statement::Query(q) = s else { return None };
    let ir::SetExpr::Select(select) = &q.body else { return None };
    match select.projection.as_slice() {
        [ir::SelectItem::Expr { expr, .. }] => Some(expr),
        _ => None,
    }
}

/// The types of the fields of a row whose type is `oid`; none if it doesn't tell.
fn field_types(oid: u32) -> Vec<Type> {
    usertype::lookup(oid).map_or_else(Vec::new, |ty| ty.fields().iter().map(|f| f.ty.clone()).collect())
}

/// The value a variable or field of type `ty` takes from one of type `from` (`unknown`: the value tells). An assignment statement gives the type to an untyped
/// literal, so the fields of an `interval` say what a bare number counts (`v := '1'`). Any other string is
/// read as a plain interval, which the fields then cut.
fn assignment_cast(value: Value, from: &Type, ty: &Type, typmod: i32, expr: Option<&str>) -> SqlResult<Value> {
    if value.is_null() {
        return Ok(value);
    }
    let value = match vector_cast(value, &from.base(), &ty.base())? {
        Vector::Done(value) => return Ok(value),
        Vector::Convert(value) => value,
    };
    let value = match (value, expr) {
        (Value::Text(s), Some(expr)) if ty.base() == Type::Interval => match sole_expr(&parse_one(&format!("SELECT {expr}"))?) {
            Some(ir::Expr::Literal(ir::Literal::String(_))) => crate::cast::decode(&s, ty, typmod)?,
            _ => Value::Text(s),
        },
        (value, _) => value,
    };
    let through_text = |value: &Value| crate::cast::cast_value_ctx(Value::Text(display(value)?), ty, typmod, false);
    // Without a cast it may use, PL/pgSQL converts the text of the value (`get_cast_hashentry`).
    if explicit_only(&value, ty) {
        return through_text(&value);
    }
    match crate::cast::cast_value_ctx(value.clone(), ty, typmod, false) {
        Err(e) if e.code == code::CANNOT_COERCE => through_text(&value),
        converted => converted,
    }
}

/// What [`vector_cast`] makes of a value.
enum Vector {
    /// It is of the target type.
    Done(Value),
    /// It still needs the conversion that any other value gets.
    Convert(Value),
}

/// Converts from and to `int2vector` and `oidvector`. They are held as arrays, so only the types (base types) tell.
/// An array takes the elements of one, from subscript 0 on; anything else is converted through text, as
/// PostgreSQL has no cast of an array to one (`find_coercion_pathway`).
fn vector_cast(value: Value, from: &Type, to: &Type) -> SqlResult<Vector> {
    let is_vector = |ty: &Type| matches!(ty, Type::Int2Vector | Type::OidVector);
    Ok(match (value, to) {
        // Also arrays of them, whose items are vectors.
        (value, _) if from == to && (is_vector(to) || to.element().is_some_and(is_vector)) => Vector::Done(value),
        (Value::Array(items), Type::Array(_)) if is_vector(from) => Vector::Convert(Value::BoundedArray(vec![0], items)),
        (value @ Value::Array(_), _) if is_vector(from) => Vector::Convert(Value::Text(pgmem_types::text::encode(&value, from)?)),
        (value @ (Value::Array(_) | Value::BoundedArray(..)), _) if is_vector(to) => Vector::Convert(Value::Text(display(&value)?)),
        (value, _) => Vector::Convert(value),
    })
}

/// The value `v` of type `from` that a function returns, as the type `ty` of its result. A scalar is converted
/// (`exec_cast_value`); the row of a composite type must have that type's attributes, and that of a `record`
/// stays as it is.
pub(super) fn returned_value(v: Value, from: &Type, ty: &Type) -> SqlResult<Value> {
    match ty.base() {
        Type::Record => Ok(v),
        Type::Composite(to) => super::returned::row(v, to, "returned record type does not match expected record type"),
        _ => assignment_cast(v, from, ty, -1, None),
    }
}

/// Refuses a value that is no row as the result of a function that returns rows of the type `ty`.
fn check_composite(v: &Value, ty: &Type) -> SqlResult<()> {
    if matches!(ty.base(), Type::Composite(_) | Type::Record) && !matches!(v, Value::Record(..) | Value::Null) {
        let message = "cannot return non-composite value from function returning composite type";
        return Err(SqlError::datatype_mismatch(message.to_owned()));
    }
    Ok(())
}

/// Whether `value` converts to `to` only by a cast that is explicit only (`castcontext` `e`, built in or of the
/// hstore extension), which an assignment can't use, or is an array of such values. Also yes where PostgreSQL
/// has no cast but `cast_value_ctx` converts, or fails with another error: `smallint` to `boolean` or `bit`,
/// `varbit` to an integer, a row to another row type, `jsonb` to a `date`. A `"char"` needs no arm: it is held
/// as text. A `boolean` has casts to the string types, which spell it out, but not to `name` or `json`.
fn explicit_only(value: &Value, to: &Type) -> bool {
    let to = &to.base();
    match (value, to) {
        (Value::Array(items) | Value::BoundedArray(_, items), Type::Array(elem)) => {
            // Inner dimensions are nested arrays of the same type.
            items.iter().any(|i| explicit_only(i, if matches!(i, Value::Array(_)) { to } else { elem }))
        }
        // An element that is itself an array, of a domain over an array.
        (Value::ArrayElement(array), to) => explicit_only(array, to),
        (Value::HStore(_), Type::Json | Type::Jsonb) | (Value::Array(_) | Value::BoundedArray(..), Type::HStore) => true,
        (Value::Int2(_) | Value::Int4(_) | Value::Int8(_), Type::Bool | Type::Bit)
        | (Value::Bool(_), Type::Int4 | Type::Name | Type::Json) => true,
        (Value::Bit(_), Type::Int4 | Type::Int8) | (Value::Range(_), Type::Multirange(_)) => true,
        // Only `json` and the string types have a cast from `jsonb` that an assignment can use.
        (Value::Jsonb(_), to) => {
            !matches!(to, Type::Jsonb | Type::Json | Type::Text | Type::Varchar | Type::Bpchar | Type::Name | Type::Char | Type::CiText)
        }
        // A row of another type, also of a child table or an anonymous `ROW(...)`.
        (Value::Record(from, _), Type::Composite(oid)) => from != oid,
        _ => false,
    }
}

fn null_not_allowed(name: &str) -> SqlError {
    SqlError::new(code::NULL_VALUE_NOT_ALLOWED, format!("null value cannot be assigned to variable \"{name}\" declared NOT NULL"))
}

fn ir_name(s: &str) -> pgmem_ir::ObjectName {
    pgmem_ir::ObjectName(s.split('.').map(|p| p.trim_matches('"').to_owned()).collect())
}

/// `WHEN a, b, c` of a simple CASE: the comma-separated expressions.
fn split_top_level(e: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut depth = 0i32;
    let mut cur = String::new();
    let mut quote = false;
    for c in e.chars() {
        match c {
            '\'' => quote = !quote,
            '(' if !quote => depth += 1,
            ')' if !quote => depth -= 1,
            ',' if !quote && depth == 0 => {
                out.push(std::mem::take(&mut cur));
                continue;
            }
            _ => {}
        }
        cur.push(c);
    }
    out.push(cur);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every keyword that `keywords`, `positions` or `Level::enter` gives a meaning.
    const KEYWORDS: &str = "all and as by case conflict cross delete distinct do else end except explain fetch for from \
        group having insert intersect into is join key lateral limit materialized merge not of offset on only or order over \
        partition recursive repeatable returning select set share table tablesample then union update using values when \
        where window with";

    /// Asserts that each `v` in `sql` can be a variable, and each `n` can't.
    fn check(sql: &str) {
        let all = tokens(sql).expect("the statement tokenizes");
        let toks: Vec<&Token> = all.iter().filter(|t| !matches!(t, Token::Whitespace(_))).collect();
        for (tok, position) in toks.iter().zip(positions(&toks)) {
            match tok.to_string().as_str() {
                "v" => assert!(position != Position::Name, "a variable is taken for a name in: {sql}"),
                "n" => assert!(position == Position::Name, "a name is taken for a variable in: {sql}"),
                _ => {}
            }
        }
    }

    #[test]
    fn columns_and_aliases_spelled_like_keywords_start_no_clause() {
        for k in KEYWORDS.split_whitespace() {
            for form in [
                "SELECT w.@ > v",
                "SELECT w.@, v",
                "SELECT abs(w.@) + v, (w.@, v)",
                "SELECT 1 AS @, v FROM s, n WHERE id = v",
                "SELECT w.@, v FROM s, n JOIN n ON w.@ = v AND v = 1 WHERE w.@ = v",
                "SELECT 1 FROM s AS @, n WHERE id = v",
                "UPDATE s SET a = w.@, n = v FROM s2, n WHERE w.@ = v",
                "WITH u AS (UPDATE s SET n = w.@ + v FROM s2, n WHERE w.@ = v RETURNING w.@, v) SELECT v FROM u, n",
                "SELECT CASE WHEN w.@ = v THEN w.@ ELSE v END, v FROM s, n",
            ] {
                check(&form.replace('@', k));
            }
        }
    }

    #[test]
    fn unreserved_words_are_columns_where_no_clause_starts() {
        for k in ["by", "conflict", "delete", "insert", "key", "materialized", "of", "over", "set", "share", "update", "values"] {
            for form in [
                "SELECT @ = v, @, v FROM s, n WHERE @ = v AND (@, 1) = (v, 1)",
                "UPDATE s SET @ = v, n = @ + v WHERE @ = v",
                "INSERT INTO s (@, n) VALUES (v, v) ON CONFLICT (id) DO UPDATE SET @ = v, n = v WHERE @ = v",
                "MERGE INTO s USING n ON @ = v WHEN MATCHED AND @ = v THEN UPDATE SET @ = v, n = v \
                 WHEN NOT MATCHED THEN INSERT (@, n) VALUES (v, v)",
                "UPDATE @ SET n = v",
                "SELECT v FROM @, n WHERE id = v FOR UPDATE OF @, n",
                "WITH @ AS (SELECT a, v), n AS (SELECT v) UPDATE s SET n = v FROM @, n WHERE id = v",
            ] {
                check(&form.replace('@', k));
            }
        }
    }
}
