//! `CREATE [OR REPLACE] FUNCTION / PROCEDURE`, `DROP FUNCTION / PROCEDURE / ROUTINE`, `CALL`,
//! `DO`, `CREATE [OR REPLACE] TRIGGER` and `DROP TRIGGER`, parsed here following Postgres'
//! grammar (gram.y `CreateFunctionStmt`, `DoStmt`, `CreateTrigStmt`); names, types and
//! expressions come from sqlparser's parser.

use crate::expr::{lower_expr, lower_type};
use crate::{ident, object_name};
use pgmem_ir::{
    AlterFunctionAction, CreateFunction, CreateTrigger, FunctionArg, FunctionArgMode, FunctionConfig, FunctionReturns, RoutineKind,
    StandardBody, Statement, TriggerTiming,
};
use pgmem_types::{ErrorRef, SqlError, SqlResult, code};
use sqlparser::ast as sq;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

/// A statement parsed here (pieces still sqlparser values).
pub(crate) enum FuncDdl {
    CreateFunction(Box<RawFunction>),
    AlterFunction {
        name: sq::ObjectName,
        types: Option<Vec<sq::DataType>>,
        kind: RoutineKind,
        action: RawAlter,
    },
    DropFunction {
        items: Vec<(sq::ObjectName, Option<Vec<sq::DataType>>)>,
        if_exists: bool,
        cascade: bool,
        kind: RoutineKind,
    },
    Call {
        name: sq::ObjectName,
        args: Vec<sq::Expr>,
    },
    Do {
        language: String,
        body: String,
    },
    CreateTrigger(Box<RawTrigger>),
    RenameTrigger {
        name: sq::Ident,
        table: sq::ObjectName,
        new_name: sq::Ident,
    },
    DropTrigger {
        name: sq::Ident,
        table: sq::ObjectName,
        if_exists: bool,
        cascade: bool,
    },
    /// `COMMENT ON {FUNCTION | PROCEDURE | ROUTINE | CONSTRAINT | TRIGGER} ...`.
    Comment {
        target: CommentOn,
        name: sq::ObjectName,
        text: Option<String>,
    },
}

pub(crate) enum RawAlter {
    Attrs(Attrs),
    Rename(String),
    SetSchema(String),
    Owner(String),
    DependsOn { extension: String, remove: bool },
}

/// The function attributes `CREATE` and `ALTER FUNCTION` share (gram.y `common_func_opt_item`);
/// a repeated one is `conflicting or redundant options`, reported when lowered.
#[derive(Default)]
pub(crate) struct Attrs {
    volatility: Option<char>,
    strict: Option<bool>,
    security_definer: Option<bool>,
    leakproof: Option<bool>,
    parallel: Option<String>,
    cost: Option<f64>,
    rows: Option<f64>,
    config: Vec<FunctionConfig>,
    conflict: bool,
}

fn set_once<T>(slot: &mut Option<T>, v: T, conflict: &mut bool) {
    *conflict |= slot.is_some();
    *slot = Some(v);
}

fn number(p: &mut Parser) -> Result<f64, ParserError> {
    let neg = p.consume_token(&Token::Minus);
    let _ = !neg && p.consume_token(&Token::Plus);
    match p.next_token().token {
        Token::Number(n, _) => {
            n.parse::<f64>().map(|v| if neg { -v } else { v }).map_err(|_| ParserError::ParserError(format!("invalid number {n}")))
        }
        other => p.expected("a numeric constant", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
    }
}

/// A `SET` value: a string, identifier, keyword or number (`FunctionSetResetClause`).
fn set_value(p: &mut Parser) -> Result<String, ParserError> {
    if matches!(p.peek_token().token, Token::Minus | Token::Plus) {
        let neg = p.consume_token(&Token::Minus);
        let _ = p.consume_token(&Token::Plus);
        let n = match p.next_token().token {
            Token::Number(n, _) => n,
            other => return p.expected("a numeric constant", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
        };
        return Ok(crate::set_number(&n, neg));
    }
    match p.next_token().token {
        Token::Word(w) => Ok(if w.quote_style.is_some() { w.value } else { w.value.to_lowercase() }),
        Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) => Ok(s),
        Token::DollarQuotedString(d) => Ok(d.value),
        Token::Number(n, _) => Ok(crate::set_number(&n, false)),
        other => p.expected("a value", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
    }
}

impl Attrs {
    /// Parses one attribute when the next tokens start one.
    fn parse_one(&mut self, p: &mut Parser) -> Result<bool, ParserError> {
        let c = &mut self.conflict;
        if eat(p, "IMMUTABLE") {
            set_once(&mut self.volatility, 'i', c);
        } else if eat(p, "STABLE") {
            set_once(&mut self.volatility, 's', c);
        } else if eat(p, "VOLATILE") {
            set_once(&mut self.volatility, 'v', c);
        } else if eat(p, "STRICT") {
            set_once(&mut self.strict, true, c);
        } else if word_at(p, 0, "RETURNS") && word_at(p, 1, "NULL") {
            for _ in 0..5 {
                p.next_token();
            }
            set_once(&mut self.strict, true, c);
        } else if word_at(p, 0, "CALLED") && word_at(p, 1, "ON") {
            for _ in 0..4 {
                p.next_token();
            }
            set_once(&mut self.strict, false, c);
        } else if word_at(p, 0, "EXTERNAL") || word_at(p, 0, "SECURITY") {
            let _ = eat(p, "EXTERNAL");
            expect(p, "SECURITY")?;
            let definer = if eat(p, "DEFINER") {
                true
            } else {
                expect(p, "INVOKER")?;
                false
            };
            set_once(&mut self.security_definer, definer, c);
        } else if word_at(p, 0, "NOT") && word_at(p, 1, "LEAKPROOF") {
            p.next_token();
            p.next_token();
            set_once(&mut self.leakproof, false, c);
        } else if eat(p, "LEAKPROOF") {
            set_once(&mut self.leakproof, true, c);
        } else if eat(p, "PARALLEL") {
            let v = p.parse_identifier()?.value;
            set_once(&mut self.parallel, v, c);
        } else if eat(p, "COST") {
            let v = number(p)?;
            set_once(&mut self.cost, v, c);
        } else if eat(p, "ROWS") {
            let v = number(p)?;
            set_once(&mut self.rows, v, c);
        } else if word_at(p, 0, "SET") && !word_at(p, 1, "SCHEMA") {
            p.next_token();
            let n = p.parse_object_name(false)?;
            let name = object_name(&n).map_err(|e| ParserError::ParserError(e.message))?.0.join(".");
            if eat(p, "FROM") {
                expect(p, "CURRENT")?;
                self.config.push(FunctionConfig::FromCurrent(name));
            } else {
                if !eat(p, "TO") {
                    p.expect_token(&Token::Eq)?;
                }
                if eat(p, "DEFAULT") {
                    self.config.push(FunctionConfig::Reset(name));
                } else {
                    let mut vals = vec![set_value(p)?];
                    while p.consume_token(&Token::Comma) {
                        vals.push(set_value(p)?);
                    }
                    self.config.push(FunctionConfig::Set(name, vals));
                }
            }
        } else if eat(p, "RESET") {
            if eat(p, "ALL") {
                self.config.push(FunctionConfig::ResetAll);
            } else {
                let n = p.parse_object_name(false)?;
                let name = object_name(&n).map_err(|e| ParserError::ParserError(e.message))?.0.join(".");
                self.config.push(FunctionConfig::Reset(name));
            }
        } else {
            return Ok(false);
        }
        Ok(true)
    }

    /// The first error among the attributes (`conflicting or redundant options`, a bad
    /// `PARALLEL`, `COST` or `ROWS` value).
    fn check(&self) -> SqlResult<()> {
        if self.conflict {
            return Err(SqlError::syntax("conflicting or redundant options"));
        }
        if let Some(v) = &self.parallel {
            parallel_code(v)?;
        }
        if self.cost.is_some_and(|c| c <= 0.0) {
            return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "COST must be positive"));
        }
        if self.rows.is_some_and(|r| r <= 0.0) {
            return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "ROWS must be positive"));
        }
        Ok(())
    }

    fn parallel(&self) -> SqlResult<Option<char>> {
        self.parallel.as_deref().map(parallel_code).transpose()
    }
}

fn parallel_code(v: &str) -> SqlResult<char> {
    match v.to_ascii_lowercase().as_str() {
        "safe" => Ok('s'),
        "restricted" => Ok('r'),
        "unsafe" => Ok('u'),
        _ => Err(SqlError::syntax("parameter \"parallel\" must be SAFE, RESTRICTED, or UNSAFE")),
    }
}

pub(crate) enum CommentOn {
    Function(Option<Vec<sq::DataType>>),
    Constraint(sq::ObjectName),
    DomainConstraint(sq::ObjectName),
    Trigger(sq::ObjectName),
    Policy(sq::ObjectName),
}

pub(crate) struct RawFunction {
    name: sq::ObjectName,
    or_replace: bool,
    procedure: bool,
    args: Vec<(FunctionArgMode, Option<sq::Ident>, sq::DataType, Option<sq::Expr>)>,
    returns: Option<RawReturns>,
    language: Option<String>,
    body: Option<String>,
    /// `RETURN expr` / `BEGIN ATOMIC ... END`.
    standard_body: Option<StandardBody>,
    attrs: Attrs,
}

enum RawReturns {
    Type(sq::DataType),
    SetOf(sq::DataType),
    Table(Vec<(sq::Ident, sq::DataType)>),
}

pub(crate) struct RawTrigger {
    name: sq::Ident,
    or_replace: bool,
    timing: TriggerTiming,
    insert: bool,
    delete: bool,
    truncate: bool,
    update: Option<Vec<sq::Ident>>,
    table: sq::ObjectName,
    for_each_row: bool,
    when: Option<TriggerWhen>,
    function: sq::ObjectName,
    args: Vec<String>,
    constraint: bool,
    constraint_from: Option<sq::ObjectName>,
    /// The `[NOT] DEFERRABLE` / `INITIALLY ...` clauses in order of appearance.
    attrs: Vec<TriggerTimingClause>,
    transitions: Vec<(bool, bool, sq::Ident)>,
}

/// A trigger's WHEN condition.
struct TriggerWhen {
    text: String,
    /// Its tokens: the character offset in `text` and the place in the statement.
    tokens: Vec<(u32, sqlparser::tokenizer::Location)>,
}

#[derive(Clone, Copy, PartialEq)]
enum TriggerTimingClause {
    Deferrable,
    NotDeferrable,
    InitiallyImmediate,
    InitiallyDeferred,
}

fn word_at(p: &Parser, n: usize, w: &str) -> bool {
    matches!(&p.peek_nth_token(n).token, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w))
}

fn eat(p: &mut Parser, w: &str) -> bool {
    if word_at(p, 0, w) {
        p.next_token();
        true
    } else {
        false
    }
}

fn expect(p: &mut Parser, w: &str) -> Result<(), ParserError> {
    if eat(p, w) { Ok(()) } else { p.expected(w, p.peek_token()) }
}

fn at_end(p: &Parser) -> bool {
    matches!(p.peek_token().token, Token::SemiColon | Token::EOF)
}

/// A string constant: `'...'` (with `E'...'` escapes) or `$tag$...$tag$`.
fn string(p: &mut Parser) -> Result<String, ParserError> {
    match p.next_token().token {
        Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) => Ok(s),
        Token::DollarQuotedString(d) => Ok(d.value),
        other => p.expected("a string constant", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
    }
}

/// Whether `CREATE [OR REPLACE] [CONSTRAINT] TRIGGER` comes next.
pub(crate) fn at_create_trigger(p: &Parser) -> bool {
    let at = if word_at(p, 1, "OR") && word_at(p, 2, "REPLACE") { 3 } else { 1 };
    word_at(p, 0, "CREATE") && word_at(p, at + usize::from(word_at(p, at, "CONSTRAINT")), "TRIGGER")
}

pub(crate) fn try_parse(p: &mut Parser) -> Result<Option<FuncDdl>, ParserError> {
    if word_at(p, 0, "CREATE") {
        let (or_replace, at) = if word_at(p, 1, "OR") && word_at(p, 2, "REPLACE") { (true, 3) } else { (false, 1) };
        if word_at(p, at, "FUNCTION") || word_at(p, at, "PROCEDURE") {
            for _ in 0..at {
                p.next_token();
            }
            let procedure = eat(p, "PROCEDURE");
            if !procedure {
                p.next_token();
            }
            return create_function(p, or_replace, procedure).map(|f| Some(FuncDdl::CreateFunction(Box::new(f))));
        }
        let constraint = word_at(p, at, "CONSTRAINT");
        if word_at(p, at + usize::from(constraint), "TRIGGER") {
            for _ in 0..=at + usize::from(constraint) {
                p.next_token();
            }
            return create_trigger(p, or_replace, constraint).map(|t| Some(FuncDdl::CreateTrigger(Box::new(t))));
        }
        return Ok(None);
    }
    if word_at(p, 0, "ALTER") && (word_at(p, 1, "FUNCTION") || word_at(p, 1, "PROCEDURE") || word_at(p, 1, "ROUTINE")) {
        return alter_function(p);
    }
    if word_at(p, 0, "DROP") && (word_at(p, 1, "FUNCTION") || word_at(p, 1, "PROCEDURE") || word_at(p, 1, "ROUTINE")) {
        p.next_token();
        let kind = if eat(p, "FUNCTION") {
            RoutineKind::Function
        } else if eat(p, "PROCEDURE") {
            RoutineKind::Procedure
        } else {
            p.next_token();
            RoutineKind::Routine
        };
        return drop_function(p, kind).map(Some);
    }
    if word_at(p, 0, "ALTER") && word_at(p, 1, "TRIGGER") {
        p.next_token();
        p.next_token();
        let name = p.parse_identifier()?;
        expect(p, "ON")?;
        let table = p.parse_object_name(false)?;
        expect(p, "RENAME")?;
        expect(p, "TO")?;
        let new_name = p.parse_identifier()?;
        return Ok(Some(FuncDdl::RenameTrigger { name, table, new_name }));
    }
    if word_at(p, 0, "DROP") && word_at(p, 1, "TRIGGER") {
        p.next_token();
        p.next_token();
        let if_exists = eat(p, "IF") && eat(p, "EXISTS");
        let name = p.parse_identifier()?;
        expect(p, "ON")?;
        let table = p.parse_object_name(false)?;
        let cascade = eat(p, "CASCADE");
        let _ = eat(p, "RESTRICT");
        return Ok(Some(FuncDdl::DropTrigger { name, table, if_exists, cascade }));
    }
    if word_at(p, 0, "COMMENT")
        && word_at(p, 1, "ON")
        && ["FUNCTION", "PROCEDURE", "ROUTINE", "CONSTRAINT", "TRIGGER", "POLICY"].iter().any(|w| word_at(p, 2, w))
    {
        p.next_token();
        p.next_token();
        let routine = !(word_at(p, 0, "CONSTRAINT") || word_at(p, 0, "TRIGGER") || word_at(p, 0, "POLICY"));
        let trigger = word_at(p, 0, "TRIGGER");
        let policy = word_at(p, 0, "POLICY");
        p.next_token();
        let name = p.parse_object_name(false)?;
        let target = if routine {
            let args = if p.consume_token(&Token::LParen) {
                let mut ts = Vec::new();
                if !p.consume_token(&Token::RParen) {
                    loop {
                        let (mode, _, ty, _) = function_arg(p)?;
                        if mode != FunctionArgMode::Out {
                            ts.push(ty);
                        }
                        if p.consume_token(&Token::RParen) {
                            break;
                        }
                        p.expect_token(&Token::Comma)?;
                    }
                }
                Some(ts)
            } else {
                None
            };
            CommentOn::Function(args)
        } else {
            expect(p, "ON")?;
            let domain = eat(p, "DOMAIN");
            let table = p.parse_object_name(false)?;
            if domain && !(trigger || policy) {
                CommentOn::DomainConstraint(table)
            } else if trigger {
                CommentOn::Trigger(table)
            } else if policy {
                CommentOn::Policy(table)
            } else {
                CommentOn::Constraint(table)
            }
        };
        expect(p, "IS")?;
        let text = if eat(p, "NULL") { None } else { Some(string(p)?) };
        return Ok(Some(FuncDdl::Comment { target, name, text }));
    }
    if word_at(p, 0, "CALL") {
        p.next_token();
        let name = p.parse_object_name(false)?;
        p.expect_token(&Token::LParen)?;
        let mut args = Vec::new();
        if !p.consume_token(&Token::RParen) {
            loop {
                args.push(p.parse_expr()?);
                if p.consume_token(&Token::RParen) {
                    break;
                }
                p.expect_token(&Token::Comma)?;
            }
        }
        return Ok(Some(FuncDdl::Call { name, args }));
    }
    if word_at(p, 0, "DO")
        && matches!(p.peek_nth_token(1).token, Token::SingleQuotedString(_) | Token::DollarQuotedString(_) | Token::EscapedStringLiteral(_))
        || word_at(p, 0, "DO") && word_at(p, 1, "LANGUAGE")
    {
        p.next_token();
        let mut language = "plpgsql".to_owned();
        if eat(p, "LANGUAGE") {
            language = p.parse_identifier()?.value.to_lowercase();
        }
        let body = string(p)?;
        if eat(p, "LANGUAGE") {
            language = p.parse_identifier()?.value.to_lowercase();
        }
        return Ok(Some(FuncDdl::Do { language, body }));
    }
    Ok(None)
}

fn arg_mode(p: &mut Parser) -> FunctionArgMode {
    if eat(p, "INOUT") {
        FunctionArgMode::InOut
    } else if eat(p, "IN") {
        if eat(p, "OUT") { FunctionArgMode::InOut } else { FunctionArgMode::In }
    } else if eat(p, "OUT") {
        FunctionArgMode::Out
    } else if eat(p, "VARIADIC") {
        FunctionArgMode::Variadic
    } else {
        FunctionArgMode::In
    }
}

/// `[mode] [name] type [{DEFAULT | =} expr]`: a name is present when a type follows it.
pub(crate) fn function_arg(p: &mut Parser) -> Result<(FunctionArgMode, Option<sq::Ident>, sq::DataType, Option<sq::Expr>), ParserError> {
    let (mode, name, ty) = bare_arg(p)?;
    let default = if eat(p, "DEFAULT") || p.consume_token(&Token::Eq) { Some(p.parse_expr()?) } else { None };
    Ok((mode, name, ty, default))
}

/// `[mode] [name] type`.
pub(crate) fn bare_arg(p: &mut Parser) -> Result<(FunctionArgMode, Option<sq::Ident>, sq::DataType), ParserError> {
    let mode = arg_mode(p);
    // `name type`: the second token starts a type (a word, not `,` `)` `DEFAULT` `=` `[` `(`).
    let named = matches!(p.peek_token().token, Token::Word(_))
        && matches!(&p.peek_nth_token(1).token, Token::Word(w) if !w.value.eq_ignore_ascii_case("default"))
        && !(word_at(p, 0, "double") && word_at(p, 1, "precision"))
        && !(word_at(p, 0, "character") && word_at(p, 1, "varying"))
        && !(word_at(p, 0, "bit") && word_at(p, 1, "varying"))
        // The arguments of an ordered-set aggregate: `(float8 ORDER BY int)`.
        && !(word_at(p, 1, "order") && word_at(p, 2, "by"))
        && !((word_at(p, 0, "timestamp") || word_at(p, 0, "time")) && (word_at(p, 1, "with") || word_at(p, 1, "without")))
        && !matches!(p.peek_nth_token(1).token, Token::Period);
    let name = if named { Some(p.parse_identifier()?) } else { None };
    Ok((mode, name, p.parse_data_type()?))
}

fn create_function(p: &mut Parser, or_replace: bool, procedure: bool) -> Result<RawFunction, ParserError> {
    let name = p.parse_object_name(false)?;
    p.expect_token(&Token::LParen)?;
    let mut args = Vec::new();
    if !p.consume_token(&Token::RParen) {
        loop {
            args.push(function_arg(p)?);
            if p.consume_token(&Token::RParen) {
                break;
            }
            p.expect_token(&Token::Comma)?;
        }
    }
    let mut f = RawFunction {
        name,
        or_replace,
        procedure,
        args,
        returns: None,
        language: None,
        body: None,
        standard_body: None,
        attrs: Attrs::default(),
    };
    if eat(p, "RETURNS") {
        f.returns = Some(if eat(p, "SETOF") {
            RawReturns::SetOf(p.parse_data_type()?)
        } else if word_at(p, 0, "TABLE") && p.peek_nth_token(1).token == Token::LParen {
            p.next_token();
            p.next_token();
            let mut cols = Vec::new();
            loop {
                let n = p.parse_identifier()?;
                cols.push((n, p.parse_data_type()?));
                if p.consume_token(&Token::RParen) {
                    break;
                }
                p.expect_token(&Token::Comma)?;
            }
            RawReturns::Table(cols)
        } else {
            RawReturns::Type(p.parse_data_type()?)
        });
    }
    function_options(p, &mut f)?;
    Ok(f)
}

/// Nothing follows a SQL-standard body.
fn end_of_statement(p: &Parser) -> Result<(), ParserError> {
    if at_end(p) { Ok(()) } else { p.expected("end of statement", p.peek_token()) }
}

/// Parses an expression and returns its text.
fn expr_text(p: &mut Parser) -> Result<String, ParserError> {
    let start = p.index();
    p.parse_expr()?;
    Ok((start..p.index()).map(|i| crate::tokens::token_sql(&p.token_at(i).token)).collect())
}

fn function_options(p: &mut Parser, f: &mut RawFunction) -> Result<(), ParserError> {
    while !at_end(p) {
        if eat(p, "LANGUAGE") {
            f.language = Some(match p.next_token().token {
                Token::Word(w) => w.value.to_lowercase(),
                Token::SingleQuotedString(s) => s.to_lowercase(),
                other => return p.expected("a language name", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
            });
        } else if f.attrs.parse_one(p)? || eat(p, "WINDOW") {
        } else if eat(p, "SUPPORT") {
            p.parse_object_name(false)?;
        } else if eat(p, "AS") {
            f.body = Some(string(p)?);
            if p.consume_token(&Token::Comma) {
                string(p)?;
            }
        } else if eat(p, "RETURN") {
            f.standard_body = Some(StandardBody::Return(format!("SELECT {}", expr_text(p)?)));
            return end_of_statement(p);
        } else if word_at(p, 0, "BEGIN") && word_at(p, 1, "ATOMIC") {
            // SQL-standard body: statements up to the matching END.
            p.next_token();
            p.next_token();
            let mut text = String::new();
            let mut depth = 0usize;
            loop {
                let t = p.next_token();
                match &t.token {
                    Token::EOF => return p.expected("END", t),
                    Token::Word(w) if w.quote_style.is_some() => {}
                    Token::Word(w) if w.value.eq_ignore_ascii_case("end") && depth == 0 => break,
                    Token::Word(w) if w.value.eq_ignore_ascii_case("case") => depth += 1,
                    Token::Word(w) if w.value.eq_ignore_ascii_case("end") => depth -= 1,
                    _ => {}
                }
                match &t.token {
                    // The body is parsed on its own, without what this parse recorded.
                    Token::Word(w) if let Some(e) = crate::conflict_expr(&w.value) => text.push_str(&format!("({e})")),
                    other => text.push_str(&crate::tokens::token_sql(other)),
                }
                text.push(' ');
            }
            f.standard_body = Some(StandardBody::Atomic(text));
            return end_of_statement(p);
        } else {
            return p.expected("a function option", p.peek_token());
        }
    }
    Ok(())
}

/// `ALTER {FUNCTION | PROCEDURE | ROUTINE} name [(args)] {action ... | RENAME TO n | SET SCHEMA n |
/// OWNER TO role | [NO] DEPENDS ON EXTENSION n}`.
fn alter_function(p: &mut Parser) -> Result<Option<FuncDdl>, ParserError> {
    p.next_token();
    let kind = if eat(p, "FUNCTION") {
        RoutineKind::Function
    } else if eat(p, "PROCEDURE") {
        RoutineKind::Procedure
    } else {
        p.next_token();
        RoutineKind::Routine
    };
    let name = p.parse_object_name(false)?;
    let types = if p.consume_token(&Token::LParen) {
        let mut ts = Vec::new();
        if !p.consume_token(&Token::RParen) {
            loop {
                let (mode, _, ty, _) = function_arg(p)?;
                if mode != FunctionArgMode::Out {
                    ts.push(ty);
                }
                if p.consume_token(&Token::RParen) {
                    break;
                }
                p.expect_token(&Token::Comma)?;
            }
        }
        Some(ts)
    } else {
        None
    };
    let action = if eat(p, "RENAME") {
        expect(p, "TO")?;
        RawAlter::Rename(ident(&p.parse_identifier()?))
    } else if word_at(p, 0, "SET") && word_at(p, 1, "SCHEMA") {
        p.next_token();
        p.next_token();
        RawAlter::SetSchema(ident(&p.parse_identifier()?))
    } else if eat(p, "OWNER") {
        expect(p, "TO")?;
        RawAlter::Owner(match p.next_token().token {
            Token::Word(w) if w.quote_style.is_some() => w.value,
            Token::Word(w) => w.value.to_lowercase(),
            other => return p.expected("a role name", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
        })
    } else if word_at(p, 0, "DEPENDS") || (word_at(p, 0, "NO") && word_at(p, 1, "DEPENDS")) {
        let remove = eat(p, "NO");
        p.next_token();
        expect(p, "ON")?;
        expect(p, "EXTENSION")?;
        RawAlter::DependsOn { extension: ident(&p.parse_identifier()?), remove }
    } else {
        let mut a = Attrs::default();
        let mut any = false;
        while a.parse_one(p)? {
            any = true;
        }
        if !any {
            return p.expected("an ALTER FUNCTION action", p.peek_token());
        }
        let _ = eat(p, "RESTRICT");
        RawAlter::Attrs(a)
    };
    Ok(Some(FuncDdl::AlterFunction { name, types, kind, action }))
}

fn drop_function(p: &mut Parser, kind: RoutineKind) -> Result<FuncDdl, ParserError> {
    let if_exists = eat(p, "IF") && eat(p, "EXISTS");
    let mut items = Vec::new();
    loop {
        let name = p.parse_object_name(false)?;
        let types = if p.consume_token(&Token::LParen) {
            let mut ts = Vec::new();
            if !p.consume_token(&Token::RParen) {
                loop {
                    let (mode, _, ty, _) = function_arg(p)?;
                    // OUT arguments are not part of the signature.
                    if mode != FunctionArgMode::Out {
                        ts.push(ty);
                    }
                    if p.consume_token(&Token::RParen) {
                        break;
                    }
                    p.expect_token(&Token::Comma)?;
                }
            }
            Some(ts)
        } else {
            None
        };
        items.push((name, types));
        if !p.consume_token(&Token::Comma) {
            break;
        }
    }
    let cascade = eat(p, "CASCADE");
    let _ = eat(p, "RESTRICT");
    Ok(FuncDdl::DropFunction { items, if_exists, cascade, kind })
}

fn create_trigger(p: &mut Parser, or_replace: bool, constraint: bool) -> Result<RawTrigger, ParserError> {
    let name = p.parse_identifier()?;
    // A constraint trigger is AFTER only.
    let timing = if constraint {
        expect(p, "AFTER")?;
        TriggerTiming::After
    } else if eat(p, "BEFORE") {
        TriggerTiming::Before
    } else if eat(p, "AFTER") {
        TriggerTiming::After
    } else if eat(p, "INSTEAD") {
        expect(p, "OF")?;
        TriggerTiming::InsteadOf
    } else {
        return p.expected("BEFORE, AFTER or INSTEAD OF", p.peek_token());
    };
    let mut t = RawTrigger {
        name,
        or_replace,
        timing,
        insert: false,
        delete: false,
        truncate: false,
        update: None,
        table: sq::ObjectName(Vec::new()),
        for_each_row: false,
        when: None,
        function: sq::ObjectName(Vec::new()),
        args: Vec::new(),
        constraint,
        constraint_from: None,
        attrs: Vec::new(),
        transitions: Vec::new(),
    };
    loop {
        if eat(p, "INSERT") {
            t.insert = true;
        } else if eat(p, "DELETE") {
            t.delete = true;
        } else if eat(p, "TRUNCATE") {
            t.truncate = true;
        } else if eat(p, "UPDATE") {
            let mut cols = Vec::new();
            if eat(p, "OF") {
                loop {
                    cols.push(p.parse_identifier()?);
                    if !p.consume_token(&Token::Comma) {
                        break;
                    }
                }
            }
            t.update = Some(cols);
        } else {
            return p.expected("INSERT, UPDATE, DELETE or TRUNCATE", p.peek_token());
        }
        if !eat(p, "OR") {
            break;
        }
    }
    expect(p, "ON")?;
    t.table = p.parse_object_name(false)?;
    if constraint {
        // `[FROM table] [[NOT] DEFERRABLE | INITIALLY {DEFERRED | IMMEDIATE}]... FOR EACH ROW [WHEN (...)]`.
        if eat(p, "FROM") {
            t.constraint_from = Some(p.parse_object_name(false)?);
        }
        loop {
            if eat(p, "NOT") {
                expect(p, "DEFERRABLE")?;
                t.attrs.push(TriggerTimingClause::NotDeferrable);
            } else if eat(p, "DEFERRABLE") {
                t.attrs.push(TriggerTimingClause::Deferrable);
            } else if eat(p, "INITIALLY") {
                t.attrs.push(if eat(p, "DEFERRED") {
                    TriggerTimingClause::InitiallyDeferred
                } else {
                    expect(p, "IMMEDIATE")?;
                    TriggerTimingClause::InitiallyImmediate
                });
            } else {
                break;
            }
        }
        expect(p, "FOR")?;
        expect(p, "EACH")?;
        expect(p, "ROW")?;
        t.for_each_row = true;
        if eat(p, "WHEN") {
            t.when = Some(trigger_when(p)?);
        }
    } else {
        loop {
            if eat(p, "REFERENCING") {
                loop {
                    let new = if eat(p, "NEW") {
                        true
                    } else if eat(p, "OLD") {
                        false
                    } else {
                        break;
                    };
                    let table = if eat(p, "TABLE") {
                        true
                    } else {
                        expect(p, "ROW")?;
                        false
                    };
                    let _ = eat(p, "AS");
                    t.transitions.push((new, table, p.parse_identifier()?));
                }
            } else if eat(p, "FOR") {
                let _ = eat(p, "EACH");
                t.for_each_row = eat(p, "ROW");
                if !t.for_each_row {
                    expect(p, "STATEMENT")?;
                }
            } else if eat(p, "WHEN") {
                t.when = Some(trigger_when(p)?);
            } else {
                break;
            }
        }
    }
    expect(p, "EXECUTE")?;
    if !eat(p, "FUNCTION") {
        expect(p, "PROCEDURE")?;
    }
    t.function = p.parse_object_name(false)?;
    p.expect_token(&Token::LParen)?;
    if !p.consume_token(&Token::RParen) {
        loop {
            t.args.push(match p.next_token().token {
                Token::SingleQuotedString(s) => s,
                Token::Number(n, _) => n,
                Token::Word(w) => w.value,
                other => return p.expected("a trigger argument", sqlparser::tokenizer::TokenWithSpan::wrap(other)),
            });
            if p.consume_token(&Token::RParen) {
                break;
            }
            p.expect_token(&Token::Comma)?;
        }
    }
    Ok(t)
}

fn trigger_when(p: &mut Parser) -> Result<TriggerWhen, ParserError> {
    p.expect_token(&Token::LParen)?;
    let start = p.index();
    let text = expr_text(p)?;
    let mut tokens = Vec::new();
    let mut offset = 0u32;
    for i in start..p.index() {
        let t = p.token_at(i);
        if !matches!(t.token, Token::Whitespace(_)) {
            tokens.push((offset, t.span.start));
        }
        let length = crate::tokens::token_sql(&t.token).chars().count();
        offset = offset.saturating_add(u32::try_from(length).unwrap_or(u32::MAX));
    }
    p.expect_token(&Token::RParen)?;
    Ok(TriggerWhen { text, tokens })
}

/// The argument types naming an existing function (`DROP FUNCTION f(int)`); Postgres gives
/// an unknown one no position.
pub(crate) fn signature_types(types: Vec<sq::DataType>) -> SqlResult<Vec<pgmem_ir::TypeName>> {
    crate::quietly(crate::QUIET_TYPES, || types.iter().map(lower_type).collect())
}

fn lower_returns(r: RawReturns) -> SqlResult<FunctionReturns> {
    Ok(match r {
        RawReturns::Type(t) => FunctionReturns::Type(crate::quietly(crate::QUIET_TYPES, || lower_type(&t))?),
        RawReturns::SetOf(t) => FunctionReturns::SetOf(crate::quietly(crate::QUIET_TYPES, || lower_type(&t))?),
        RawReturns::Table(cols) => {
            FunctionReturns::Table(cols.into_iter().map(|(n, t)| Ok((ident(&n), lower_type(&t)?))).collect::<SqlResult<Vec<_>>>()?)
        }
    })
}

/// `(deferrable, initially_deferred)` of a constraint trigger's clauses, with the grammar's
/// checks (`ConstraintAttributeSpec`): INITIALLY DEFERRED implies DEFERRABLE.
fn trigger_timing(clauses: &[TriggerTimingClause]) -> SqlResult<(bool, bool)> {
    use TriggerTimingClause::{Deferrable, InitiallyDeferred, InitiallyImmediate, NotDeferrable};
    let has = |c| clauses.contains(&c);
    if has(NotDeferrable) && has(InitiallyDeferred) {
        return Err(SqlError::syntax("constraint declared INITIALLY DEFERRED must be DEFERRABLE"));
    }
    if (has(Deferrable) && has(NotDeferrable)) || (has(InitiallyImmediate) && has(InitiallyDeferred)) {
        return Err(SqlError::syntax("conflicting constraint properties"));
    }
    let initially_deferred = has(InitiallyDeferred);
    Ok((has(Deferrable) || initially_deferred, initially_deferred))
}

pub(crate) fn lower(d: FuncDdl) -> SqlResult<Statement> {
    Ok(match d {
        FuncDdl::CreateFunction(f) => {
            let f = *f;
            f.attrs.check()?;
            let parallel = f.attrs.parallel()?;
            let args = f
                .args
                .into_iter()
                .map(|(mode, name, ty, default)| {
                    Ok(FunctionArg {
                        mode,
                        name: name.as_ref().map(ident),
                        ty: lower_type(&ty)?,
                        default: default.map(lower_expr).transpose()?,
                    })
                })
                .collect::<SqlResult<Vec<_>>>()?;
            // A SQL-standard body is SQL.
            let language = f.language.or_else(|| f.standard_body.is_some().then(|| "sql".to_owned()));
            Statement::CreateFunction(Box::new(CreateFunction {
                name: object_name(&f.name)?,
                or_replace: f.or_replace,
                procedure: f.procedure,
                args,
                returns: f.returns.map(lower_returns).transpose()?,
                language,
                body: f.body,
                standard_body: f.standard_body,
                volatility: f.attrs.volatility,
                strict: f.attrs.strict.unwrap_or(false),
                security_definer: f.attrs.security_definer.unwrap_or(false),
                leakproof: f.attrs.leakproof.unwrap_or(false),
                parallel,
                cost: f.attrs.cost,
                rows: f.attrs.rows,
                config: f.attrs.config,
            }))
        }
        FuncDdl::AlterFunction { name, types, kind, action } => {
            let actions = match action {
                RawAlter::Rename(n) => vec![AlterFunctionAction::RenameTo(n)],
                RawAlter::SetSchema(n) => vec![AlterFunctionAction::SetSchema(n)],
                RawAlter::Owner(r) => vec![AlterFunctionAction::OwnerTo(r)],
                RawAlter::DependsOn { extension, remove } => vec![AlterFunctionAction::DependsOnExtension { extension, remove }],
                RawAlter::Attrs(a) => {
                    a.check()?;
                    let mut out = Vec::new();
                    out.extend(a.volatility.map(AlterFunctionAction::Volatility));
                    out.extend(a.strict.map(AlterFunctionAction::Strict));
                    out.extend(a.security_definer.map(AlterFunctionAction::SecurityDefiner));
                    out.extend(a.leakproof.map(AlterFunctionAction::Leakproof));
                    out.extend(a.config.iter().cloned().map(AlterFunctionAction::Config));
                    out.extend(a.cost.map(AlterFunctionAction::Cost));
                    out.extend(a.rows.map(AlterFunctionAction::Rows));
                    out.extend(a.parallel()?.map(AlterFunctionAction::Parallel));
                    out
                }
            };
            Statement::AlterFunction { name: object_name(&name)?, types: types.map(signature_types).transpose()?, kind, actions }
        }
        FuncDdl::DropFunction { items, if_exists, cascade, kind } => Statement::DropFunction {
            items: items
                .into_iter()
                .map(|(n, ts)| Ok((object_name(&n)?, ts.map(signature_types).transpose()?)))
                .collect::<SqlResult<Vec<_>>>()?,
            if_exists,
            cascade,
            kind,
        },
        FuncDdl::Call { name, args } => {
            Statement::Call { name: object_name(&name)?, args: args.into_iter().map(lower_expr).collect::<SqlResult<Vec<_>>>()? }
        }
        FuncDdl::Do { language, body } => Statement::Do { language, body },
        FuncDdl::CreateTrigger(t) => {
            let t = *t;
            if t.constraint && t.or_replace {
                return Err(SqlError::feature_not_supported("CREATE OR REPLACE CONSTRAINT TRIGGER is not supported"));
            }
            let (deferrable, initially_deferred) = trigger_timing(&t.attrs)?;
            let transitions = t
                .transitions
                .iter()
                .map(|(is_new, is_table, name)| pgmem_ir::TriggerTransition { is_new: *is_new, is_table: *is_table, name: ident(name) })
                .collect();
            let (name, table) = (ident(&t.name), object_name(&t.table)?);
            let when = t.when.map(|when| {
                if crate::collecting() {
                    for (offset, at) in when.tokens {
                        crate::note_ref(ErrorRef::trigger_when(&name, table.base(), &when.text, offset), at);
                    }
                }
                when.text
            });
            Statement::CreateTrigger(Box::new(CreateTrigger {
                name,
                or_replace: t.or_replace,
                timing: t.timing,
                insert: t.insert,
                delete: t.delete,
                truncate: t.truncate,
                update: t.update.map(|cols| cols.iter().map(ident).collect()),
                table,
                for_each_row: t.for_each_row,
                when,
                function: object_name(&t.function)?,
                args: t.args,
                constraint: t.constraint,
                constraint_from: t.constraint_from.as_ref().map(object_name).transpose()?,
                deferrable,
                initially_deferred,
                transitions,
            }))
        }
        FuncDdl::Comment { target, name, text } => {
            let target = match target {
                CommentOn::Function(args) => pgmem_ir::CommentTarget::Function(args.map(signature_types).transpose()?),
                CommentOn::Constraint(t) => pgmem_ir::CommentTarget::Constraint(object_name(&t)?),
                CommentOn::DomainConstraint(t) => pgmem_ir::CommentTarget::DomainConstraint(object_name(&t)?),
                CommentOn::Trigger(t) => pgmem_ir::CommentTarget::Trigger(object_name(&t)?),
                CommentOn::Policy(t) => pgmem_ir::CommentTarget::Policy(object_name(&t)?),
            };
            Statement::Comment { target, name: object_name(&name)?, text }
        }
        FuncDdl::RenameTrigger { name, table, new_name } => {
            Statement::RenameTrigger { name: ident(&name), table: object_name(&table)?, new_name: ident(&new_name) }
        }
        FuncDdl::DropTrigger { name, table, if_exists, cascade } => {
            Statement::DropTrigger { name: ident(&name), table: object_name(&table)?, if_exists, cascade }
        }
    })
}
