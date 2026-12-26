//! `CREATE / ALTER / DROP / COMMENT ON AGGREGATE`, following gram.y's `DefineStmt`, `aggr_args` and
//! `old_aggr_definition`.

use crate::catalogddl::{any_name, behavior, comment, eat, list, name, role, string, word_at};
use crate::funcddl::{bare_arg, signature_types};
use pgmem_ir::{
    AggregateArgs, AggregateOption, AlterFunctionAction, CommentTarget, CreateAggregate, FunctionArg, ObjectName, RoutineKind, Statement,
    TypeName,
};
use pgmem_types::SqlResult;
use sqlparser::ast as sq;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

type RawArg = (pgmem_ir::FunctionArgMode, Option<sq::Ident>, sq::DataType);

pub(crate) enum AggDdl {
    /// `CREATE AGGREGATE` with its arguments and how many are before `ORDER BY`.
    Create(CreateAggregate, Vec<RawArg>, Option<usize>),
    Other(Statement),
}

pub(crate) fn lower(d: AggDdl) -> SqlResult<Statement> {
    let (mut ca, args, direct) = match d {
        AggDdl::Create(ca, args, direct) => (ca, args, direct),
        AggDdl::Other(s) => return Ok(s),
    };
    if let Some(a) = &mut ca.args {
        let arg = |(mode, name, ty): RawArg| {
            Ok(FunctionArg { mode, name: name.as_ref().map(crate::ident), ty: crate::expr::lower_type(&ty)?, default: None })
        };
        *a = AggregateArgs { args: args.into_iter().map(arg).collect::<SqlResult<_>>()?, direct };
    }
    Ok(Statement::CreateAggregate(Box::new(ca)))
}

fn lowered<T>(r: SqlResult<T>) -> Result<T, ParserError> {
    r.map_err(|e| ParserError::ParserError(e.message))
}

pub(crate) fn try_parse(p: &mut Parser) -> Result<Option<AggDdl>, ParserError> {
    if eat(p, "CREATE AGGREGATE") {
        return create(p, false).map(Some);
    }
    if eat(p, "CREATE OR REPLACE AGGREGATE") {
        return create(p, true).map(Some);
    }
    Ok(Some(AggDdl::Other(if eat(p, "ALTER AGGREGATE") {
        let (name, types) = named(p)?;
        let action = if eat(p, "RENAME TO") {
            AlterFunctionAction::RenameTo(self::name(p)?)
        } else if eat(p, "SET SCHEMA") {
            AlterFunctionAction::SetSchema(self::name(p)?)
        } else if eat(p, "OWNER TO") {
            AlterFunctionAction::OwnerTo(role(p)?)
        } else {
            return p.expected("RENAME, SET or OWNER", p.peek_token());
        };
        Statement::AlterFunction { name, types: Some(types), kind: RoutineKind::Aggregate, actions: vec![action] }
    } else if eat(p, "DROP AGGREGATE") {
        let if_exists = eat(p, "IF EXISTS");
        let items = list(p, |p| named(p).map(|(name, types)| (name, Some(types))))?;
        Statement::DropFunction { items, if_exists, cascade: behavior(p), kind: RoutineKind::Aggregate }
    } else if eat(p, "COMMENT ON AGGREGATE") {
        let (name, types) = named(p)?;
        comment(p, CommentTarget::Aggregate(types), name)?
    } else {
        return Ok(None);
    })))
}

/// `name (arguments)`, which names an aggregate.
fn named(p: &mut Parser) -> Result<(ObjectName, Vec<TypeName>), ParserError> {
    let name = any_name(p)?;
    Ok((name, lowered(signature_types(signature(p)?))?))
}

/// The argument types of `aggr_args`.
pub(crate) fn signature(p: &mut Parser) -> Result<Vec<sq::DataType>, ParserError> {
    Ok(arguments(p)?.0.into_iter().map(|(_, _, ty)| ty).collect())
}

/// `aggr_args`: `(*)`, `(args)`, `(ORDER BY args)` or `(args ORDER BY args)`, with the number of
/// arguments before `ORDER BY`.
fn arguments(p: &mut Parser) -> Result<(Vec<RawArg>, Option<usize>), ParserError> {
    p.expect_token(&Token::LParen)?;
    let mut args = Vec::new();
    let mut direct = None;
    if !p.consume_token(&Token::Mul) {
        if !word_at(p, 0, "ORDER") {
            args = list(p, bare_arg)?;
        }
        if eat(p, "ORDER BY") {
            direct = Some(args.len());
            args.extend(list(p, bare_arg)?);
        }
    }
    p.expect_token(&Token::RParen)?;
    Ok((args, direct))
}

fn create(p: &mut Parser, or_replace: bool) -> Result<AggDdl, ParserError> {
    let name = any_name(p)?;
    // The old syntax has the options alone; no argument is followed by `=`.
    let old = matches!(p.peek_nth_token(1).token, Token::Word(_)) && p.peek_nth_token(2).token == Token::Eq;
    let (raw, direct) = if old { (Vec::new(), None) } else { arguments(p)? };
    let args = (!old).then(|| AggregateArgs { args: Vec::new(), direct: None });
    p.expect_token(&Token::LParen)?;
    let options = list(p, option)?;
    p.expect_token(&Token::RParen)?;
    Ok(AggDdl::Create(CreateAggregate { name, or_replace, args, options }, raw, direct))
}

/// `name [= value]` (gram.y `def_elem`).
fn option(p: &mut Parser) -> Result<(String, Option<AggregateOption>), ParserError> {
    let name = name(p)?;
    if !p.consume_token(&Token::Eq) {
        return Ok((name, None));
    }
    let token = p.peek_token();
    let value = match token.token {
        Token::Word(_) if matches!(name.as_str(), "basetype" | "stype" | "stype1" | "mstype") => {
            let ty = p.parse_data_type()?;
            AggregateOption::Type(lowered(signature_types(vec![ty]))?.remove(0))
        }
        Token::Word(_) if eat(p, "OPERATOR") => {
            p.expect_token(&Token::LParen)?;
            let mut parts = Vec::new();
            while matches!(p.peek_token().token, Token::Word(_)) {
                parts.push(self::name(p)?);
                p.expect_token(&Token::Period)?;
            }
            parts.push(operator(p)?);
            p.expect_token(&Token::RParen)?;
            AggregateOption::Name(ObjectName(parts))
        }
        Token::Word(_) => AggregateOption::Name(any_name(p)?),
        Token::Number(n, _) => {
            p.next_token();
            AggregateOption::Text(n)
        }
        Token::SingleQuotedString(_) | Token::EscapedStringLiteral(_) | Token::DollarQuotedString(_) => AggregateOption::Text(string(p)?),
        Token::Minus if matches!(p.peek_nth_token(1).token, Token::Number(..)) => {
            p.next_token();
            AggregateOption::Text(format!("-{}", p.next_token().token))
        }
        _ => AggregateOption::Name(ObjectName(vec![operator(p)?])),
    };
    Ok((name, Some(value)))
}

/// An operator, which sqlparser can have split into several tokens.
fn operator(p: &mut Parser) -> Result<String, ParserError> {
    let mut op = String::new();
    loop {
        let text = p.peek_token().token.to_string();
        if text.is_empty() || !text.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c)) {
            break;
        }
        op.push_str(&text);
        p.next_token();
    }
    if op.is_empty() { p.expected("an option value", p.peek_token()) } else { Ok(op) }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn created(sql: &str) -> CreateAggregate {
        match crate::parse_one(sql) {
            Ok(Statement::CreateAggregate(ca)) => *ca,
            other => panic!("{sql}: {other:?}"),
        }
    }

    #[test]
    fn arguments_and_the_order_by_among_them() {
        let direct = |args: &str| {
            let ca = created(&format!("CREATE AGGREGATE s.a{args} (sfunc = f, stype = int)"));
            ca.args.map(|a| (a.args.len(), a.direct))
        };
        assert_eq!(direct("(*)"), Some((0, None)));
        assert_eq!(direct("(int, VARIADIC v text[])"), Some((2, None)));
        assert_eq!(direct("(ORDER BY int)"), Some((1, Some(0))));
        assert_eq!(direct("(p double precision, float8 ORDER BY x int, int)"), Some((4, Some(2))));
        assert_eq!(direct(""), None);
    }

    #[test]
    fn option_values() {
        let ca =
            created("CREATE AGGREGATE a(int) (SFUNC = s.f, stype = int[], sspace = 8, initcond = '{}', finalfunc_extra, sortop = <<<)");
        let name = |parts: &[&str]| Some(AggregateOption::Name(ObjectName(parts.iter().map(|p| (*p).to_owned()).collect())));
        let find = |n: &str| ca.options.iter().find(|(o, _)| o == n).map(|(_, v)| v.clone());
        assert_eq!(find("sfunc"), Some(name(&["s", "f"])));
        assert!(matches!(find("stype"), Some(Some(AggregateOption::Type(t))) if t.array_dims == 1));
        assert_eq!(find("sspace"), Some(Some(AggregateOption::Text("8".into()))));
        assert_eq!(find("finalfunc_extra"), Some(None));
        assert_eq!(find("sortop"), Some(name(&["<<<"])));
        let ca = created("CREATE AGGREGATE a(int) (sfunc = f, stype = int, sortop = OPERATOR(pg_catalog.<))");
        assert_eq!(ca.options[2].1, name(&["pg_catalog", "<"]));
    }

    #[test]
    fn a_default_is_a_syntax_error() {
        let e = crate::parse_one("CREATE AGGREGATE a(int DEFAULT 1) (sfunc = f, stype = int)");
        assert_eq!(e.err().map(|e| e.message).as_deref(), Some("syntax error at or near \"DEFAULT\""));
    }
}
