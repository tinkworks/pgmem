//! `CREATE DOMAIN`, `ALTER DOMAIN`, `DROP DOMAIN`, `DROP TYPE`, `ALTER TYPE` and `CREATE TYPE ... AS RANGE`,
//! parsed here because
//! sqlparser covers them only partly (no `NOT NULL` domain constraints, no `ALTER DOMAIN`, no
//! `ALTER TYPE ... ATTRIBUTE`). The statement structure follows Postgres' grammar (gram.y
//! `CreateDomainStmt`, `AlterDomainStmt`, `AlterEnumStmt`, `AlterCompositeTypeStmt`); the
//! pieces (names, data types, expressions) come from sqlparser's own parser and are lowered
//! with the shared lowering functions.

use crate::expr::{lower_expr, lower_type};
use crate::{ident, object_name};
use pgmem_ir::{
    AlterDomain, AlterDomainAction, AlterType, AlterTypeAction, CreateDomain, CreateType, CreateTypeKind, DomainNotNull, Drop, ObjectType,
    RangeAttribute, Statement, TypeAttributeAction,
};
use pgmem_types::SqlResult;
use sqlparser::ast as sq;
use sqlparser::keywords::Keyword;
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

const REDUNDANT_NOT_NULL: &str = "redundant NOT NULL constraint definition";

/// A statement parsed here, with its sqlparser pieces not yet lowered.
pub(crate) enum TypeDdl {
    CreateDomain {
        name: sq::ObjectName,
        ty: sq::DataType,
        default: Option<sq::Expr>,
        collation: Option<sq::ObjectName>,
        /// The constraint's name and how many CHECKs come before it.
        not_null: Option<(Option<sq::Ident>, usize)>,
        checks: Vec<(Option<sq::Ident>, sq::Expr)>,
        /// A constraint marked NO INHERIT on a domain: (is_check, declaration start).
        no_inherit: Option<(bool, sqlparser::tokenizer::Location)>,
        /// A grammar-level conflict Postgres reports after parsing: message and position.
        conflict: Option<(&'static str, sqlparser::tokenizer::Location)>,
        /// Where the base type starts.
        ty_at: sqlparser::tokenizer::Location,
    },
    AlterDomain {
        name: sq::ObjectName,
        action: DomainAction,
    },
    /// `DROP {TYPE|DOMAIN}`: each name, and whether it is written as an array type.
    Drop {
        object_type: ObjectType,
        names: Vec<(sq::ObjectName, bool)>,
        if_exists: bool,
        cascade: bool,
    },
    AlterType {
        name: sq::ObjectName,
        action: TypeAction,
    },
    CreateRange {
        name: sq::ObjectName,
        attributes: Vec<(sq::Ident, RangeValue)>,
    },
    /// `ALTER {TABLE|VIEW|SEQUENCE|TYPE|DOMAIN} [IF EXISTS] name SET SCHEMA new_schema`.
    SetSchema {
        object_type: pgmem_ir::ObjectType,
        name: sq::ObjectName,
        if_exists: bool,
        schema: sq::Ident,
    },
}

/// The value of a `CREATE TYPE ... AS RANGE` attribute.
pub(crate) enum RangeValue {
    Type(sq::DataType),
    Name(sq::ObjectName),
    /// A quoted name (`subtype = 'int4'`).
    Text(String),
    Number,
    Missing,
}

pub(crate) enum DomainAction {
    SetDefault(sq::Expr),
    DropDefault,
    SetNotNull,
    DropNotNull,
    AddCheck { name: Option<sq::Ident>, expr: sq::Expr, not_valid: bool },
    AddNotNull(Option<sq::Ident>),
    BadAddNotNull { message: &'static str, at: sqlparser::tokenizer::Location },
    DropConstraint { name: sq::Ident, if_exists: bool },
    RenameConstraint { from: sq::Ident, to: sq::Ident },
    ValidateConstraint(sq::Ident),
    Rename(sq::Ident),
    NoOp,
}

pub(crate) enum TypeAction {
    AddValue { value: String, if_not_exists: bool, neighbor: Option<(bool, String)> },
    RenameValue { from: String, to: String },
    Rename(sq::Ident),
    Attributes(Vec<AttributeAction>),
    RenameAttribute { from: sq::Ident, to: sq::Ident, cascade: bool },
    NoOp,
}

pub(crate) enum AttributeAction {
    Add { name: sq::Ident, ty: sq::DataType, collation: Option<sq::ObjectName>, cascade: bool },
    Drop { name: sq::Ident, if_exists: bool, cascade: bool },
    AlterType { name: sq::Ident, ty: sq::DataType, collation: Option<sq::ObjectName>, cascade: bool },
}

fn is_word(p: &Parser, n: usize, kw: Keyword) -> bool {
    matches!(&p.peek_nth_token(n).token, Token::Word(w) if w.keyword == kw)
}

/// Consumes `kw ATTRIBUTE` (sqlparser has no ATTRIBUTE keyword).
fn parse_attribute_action(p: &mut Parser, kw: Keyword) -> bool {
    let attr = matches!(&p.peek_nth_token(1).token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("attribute"));
    if is_word(p, 0, kw) && attr {
        p.next_token();
        p.next_token();
        return true;
    }
    false
}

/// Whether the next tokens start an `ADD | DROP | ALTER ATTRIBUTE` action.
fn is_attribute_action(p: &Parser) -> bool {
    [Keyword::ADD, Keyword::DROP, Keyword::ALTER].iter().any(|kw| {
        is_word(p, 0, *kw)
            && matches!(&p.peek_nth_token(1).token, Token::Word(w) if w.quote_style.is_none() && w.value.eq_ignore_ascii_case("attribute"))
    })
}

/// `[RESTRICT | CASCADE]`: whether it is CASCADE.
fn cascade(p: &mut Parser) -> bool {
    matches!(p.parse_one_of_keywords(&[Keyword::RESTRICT, Keyword::CASCADE]), Some(Keyword::CASCADE))
}

fn attribute_action(p: &mut Parser) -> Result<AttributeAction, ParserError> {
    fn collate(p: &mut Parser) -> Result<Option<sq::ObjectName>, ParserError> {
        if p.parse_keyword(Keyword::COLLATE) { p.parse_object_name(false).map(Some) } else { Ok(None) }
    }
    if parse_attribute_action(p, Keyword::ADD) {
        let name = p.parse_identifier()?;
        let ty = p.parse_data_type()?;
        let collation = collate(p)?;
        Ok(AttributeAction::Add { name, ty, collation, cascade: cascade(p) })
    } else if parse_attribute_action(p, Keyword::DROP) {
        let if_exists = p.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
        let name = p.parse_identifier()?;
        Ok(AttributeAction::Drop { name, if_exists, cascade: cascade(p) })
    } else {
        parse_attribute_action(p, Keyword::ALTER);
        let name = p.parse_identifier()?;
        let _ = p.parse_keywords(&[Keyword::SET, Keyword::DATA]);
        p.expect_keyword(Keyword::TYPE)?;
        let ty = p.parse_data_type()?;
        let collation = collate(p)?;
        Ok(AttributeAction::AlterType { name, ty, collation, cascade: cascade(p) })
    }
}

/// Parses one of this module's statements if the parser is positioned at one.
/// Whether the statement ahead is `ALTER <kind> [IF EXISTS] [ONLY] name SET SCHEMA ...`;
/// returns the object type and the number of tokens before the name.
fn set_schema_ahead(p: &Parser) -> Option<(pgmem_ir::ObjectType, usize)> {
    use pgmem_ir::ObjectType as O;
    if !is_word(p, 0, Keyword::ALTER) {
        return None;
    }
    let (kind, mut i) = match &p.peek_nth_token(1).token {
        Token::Word(w) if w.keyword == Keyword::TABLE => (O::Table, 2),
        Token::Word(w) if w.keyword == Keyword::VIEW => (O::View, 2),
        Token::Word(w) if w.keyword == Keyword::SEQUENCE => (O::Sequence, 2),
        Token::Word(w) if w.keyword == Keyword::TYPE => (O::Type, 2),
        Token::Word(w) if w.keyword == Keyword::DOMAIN => (O::Domain, 2),
        Token::Word(w) if w.keyword == Keyword::MATERIALIZED && is_word(p, 2, Keyword::VIEW) => (O::View, 3),
        _ => return None,
    };
    let start = i;
    if is_word(p, i, Keyword::IF) && is_word(p, i + 1, Keyword::EXISTS) {
        i += 2;
    }
    if is_word(p, i, Keyword::ONLY) {
        i += 1;
    }
    // name [. name [. name]]
    loop {
        if !matches!(&p.peek_nth_token(i).token, Token::Word(_)) {
            return None;
        }
        i += 1;
        if p.peek_nth_token(i).token == Token::Period {
            i += 1;
        } else {
            break;
        }
    }
    (is_word(p, i, Keyword::SET) && is_word(p, i + 1, Keyword::SCHEMA)).then_some((kind, start))
}

/// Whether the statement ahead is `CREATE TYPE name AS RANGE`.
fn create_range_ahead(p: &Parser) -> bool {
    if !is_word(p, 0, Keyword::CREATE) || !is_word(p, 1, Keyword::TYPE) {
        return false;
    }
    let mut i = 2;
    while matches!(&p.peek_nth_token(i).token, Token::Word(_)) {
        i += 1;
        if p.peek_nth_token(i).token != Token::Period {
            return is_word(p, i, Keyword::AS) && is_word(p, i + 1, Keyword::RANGE);
        }
        i += 1;
    }
    false
}

/// `CREATE TYPE name AS RANGE (attribute = value, ...)`, positioned at the name.
fn create_range(p: &mut Parser) -> Result<TypeDdl, ParserError> {
    let name = p.parse_object_name(false)?;
    p.expect_keywords(&[Keyword::AS, Keyword::RANGE])?;
    p.expect_token(&Token::LParen)?;
    let attributes = p.parse_comma_separated(|p| {
        let attribute = p.parse_identifier()?;
        if !p.consume_token(&Token::Eq) {
            return Ok((attribute, RangeValue::Missing));
        }
        let value = match p.peek_token().token {
            Token::SingleQuotedString(s) => {
                p.next_token();
                RangeValue::Text(s)
            }
            Token::Number(..) => {
                p.next_token();
                RangeValue::Number
            }
            _ if ident(&attribute) == "subtype" => RangeValue::Type(p.parse_data_type()?),
            _ => RangeValue::Name(p.parse_object_name(false)?),
        };
        Ok((attribute, value))
    })?;
    p.expect_token(&Token::RParen)?;
    Ok(TypeDdl::CreateRange { name, attributes })
}

pub(crate) fn try_parse(p: &mut Parser) -> Result<Option<TypeDdl>, ParserError> {
    if let Some((object_type, skip)) = set_schema_ahead(p) {
        for _ in 0..skip {
            p.next_token();
        }
        let if_exists = p.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
        let _ = p.parse_keyword(Keyword::ONLY);
        let name = p.parse_object_name(false)?;
        p.expect_keywords(&[Keyword::SET, Keyword::SCHEMA])?;
        let schema = p.parse_identifier()?;
        return Ok(Some(TypeDdl::SetSchema { object_type, name, if_exists, schema }));
    }
    let domain = is_word(p, 1, Keyword::DOMAIN);
    let stmt = if is_word(p, 0, Keyword::CREATE) && domain {
        p.next_token();
        p.next_token();
        create_domain(p)?
    } else if is_word(p, 0, Keyword::ALTER) && domain {
        p.next_token();
        p.next_token();
        alter_domain(p)?
    } else if is_word(p, 0, Keyword::DROP) && domain {
        p.next_token();
        p.next_token();
        drop_types(p, ObjectType::Domain)?
    } else if is_word(p, 0, Keyword::DROP) && is_word(p, 1, Keyword::TYPE) {
        p.next_token();
        p.next_token();
        drop_types(p, ObjectType::Type)?
    } else if is_word(p, 0, Keyword::ALTER) && is_word(p, 1, Keyword::TYPE) {
        p.next_token();
        p.next_token();
        alter_type(p)?
    } else if create_range_ahead(p) {
        p.next_token();
        p.next_token();
        create_range(p)?
    } else {
        return Ok(None);
    };
    Ok(Some(stmt))
}

fn create_domain(p: &mut Parser) -> Result<TypeDdl, ParserError> {
    let name = p.parse_object_name(false)?;
    let _ = p.parse_keyword(Keyword::AS);
    let ty_at = p.peek_token().span.start;
    let ty = p.parse_data_type()?;
    let mut default = None;
    let mut collation = None;
    let mut not_null = None;
    let mut checks = Vec::new();
    let mut no_inherit = None;
    let mut conflict = None;
    let mut saw_null = false;
    loop {
        let decl_at = p.peek_token().span.start;
        let at = decl_at;
        if p.parse_keyword(Keyword::COLLATE) {
            if collation.is_some() {
                conflict = conflict.or(Some(("multiple COLLATE clauses not allowed", at)));
            }
            collation = Some(p.parse_object_name(false)?);
            continue;
        }
        if is_word(p, 0, Keyword::DEFAULT) {
            if default.is_some() {
                conflict = conflict.or(Some(("multiple default expressions", at)));
            }
            default = Some(default_expr(p)?);
            continue;
        }
        let constraint_name = if p.parse_keyword(Keyword::CONSTRAINT) { Some(p.parse_identifier()?) } else { None };
        let at = p.peek_token().span.start;
        if p.parse_keywords(&[Keyword::NOT, Keyword::NULL]) {
            if saw_null {
                conflict = conflict.or(Some(("conflicting NULL/NOT NULL constraints", at)));
            } else if not_null.is_some() {
                conflict = conflict.or(Some((REDUNDANT_NOT_NULL, decl_at)));
            }
            not_null = Some((constraint_name, checks.len()));
            if p.parse_keywords(&[Keyword::NO, Keyword::INHERIT]) {
                no_inherit = no_inherit.or(Some((false, decl_at)));
            }
        } else if p.parse_keyword(Keyword::NULL) {
            saw_null = true;
            if not_null.is_some() {
                conflict = conflict.or(Some(("conflicting NULL/NOT NULL constraints", at)));
            }
        } else if p.parse_keyword(Keyword::CHECK) {
            p.expect_token(&Token::LParen)?;
            let expr = p.parse_expr()?;
            p.expect_token(&Token::RParen)?;
            checks.push((constraint_name, expr));
            if p.parse_keywords(&[Keyword::NO, Keyword::INHERIT]) {
                no_inherit = no_inherit.or(Some((true, decl_at)));
            }
        } else if constraint_name.is_some() {
            return p.expected("NOT NULL, NULL or CHECK", p.peek_token());
        } else {
            break;
        }
    }
    Ok(TypeDdl::CreateDomain { name, ty, default, collation, not_null, checks, no_inherit, conflict, ty_at })
}

/// `DEFAULT b_expr`: the expression stops before a following `NOT NULL`, `NULL` or `COLLATE`
/// (Postgres' grammar uses `b_expr` there, so `DEFAULT 1 NOT NULL` is a default and a
/// constraint, not `1 IS NOT NULL`). sqlparser parses column options that way; the parser is
/// positioned at `DEFAULT`.
fn default_expr(p: &mut Parser) -> Result<sq::Expr, ParserError> {
    match p.parse_optional_column_option()? {
        Some(sq::ColumnOption::Default(e)) => Ok(e),
        _ => p.expected("a DEFAULT expression", p.peek_token()),
    }
}

fn alter_domain(p: &mut Parser) -> Result<TypeDdl, ParserError> {
    let name = p.parse_object_name(false)?;
    let action = if p.parse_keywords(&[Keyword::SET, Keyword::DEFAULT]) {
        DomainAction::SetDefault(p.parse_expr()?)
    } else if p.parse_keywords(&[Keyword::DROP, Keyword::DEFAULT]) {
        DomainAction::DropDefault
    } else if p.parse_keywords(&[Keyword::SET, Keyword::NOT, Keyword::NULL]) {
        DomainAction::SetNotNull
    } else if p.parse_keywords(&[Keyword::DROP, Keyword::NOT, Keyword::NULL]) {
        DomainAction::DropNotNull
    } else if p.parse_keyword(Keyword::ADD) {
        let cname = if p.parse_keyword(Keyword::CONSTRAINT) { Some(p.parse_identifier()?) } else { None };
        if p.parse_keywords(&[Keyword::NOT, Keyword::NULL]) {
            let (mut not_valid_at, mut no_inherit_at) = (None, None);
            loop {
                let at = p.peek_token().span.start;
                if p.parse_keywords(&[Keyword::NOT, Keyword::VALID]) {
                    not_valid_at = not_valid_at.or(Some(at));
                } else if p.parse_keywords(&[Keyword::NO, Keyword::INHERIT]) {
                    no_inherit_at = no_inherit_at.or(Some(at));
                } else {
                    break;
                }
            }
            if let Some(at) = not_valid_at {
                DomainAction::BadAddNotNull { message: "NOT NULL constraints cannot be marked NOT VALID", at }
            } else if let Some(at) = no_inherit_at {
                DomainAction::BadAddNotNull { message: "NOT NULL constraints cannot be marked NO INHERIT", at }
            } else {
                DomainAction::AddNotNull(cname)
            }
        } else {
            p.expect_keyword(Keyword::CHECK)?;
            p.expect_token(&Token::LParen)?;
            let expr = p.parse_expr()?;
            p.expect_token(&Token::RParen)?;
            let mut not_valid = false;
            loop {
                if p.parse_keywords(&[Keyword::NOT, Keyword::VALID]) {
                    not_valid = true;
                } else if p.parse_keywords(&[Keyword::NO, Keyword::INHERIT]) {
                    // Domains have no inheritance; Postgres accepts and ignores it.
                } else {
                    break;
                }
            }
            DomainAction::AddCheck { name: cname, expr, not_valid }
        }
    } else if p.parse_keywords(&[Keyword::DROP, Keyword::CONSTRAINT]) {
        let if_exists = p.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
        let cname = p.parse_identifier()?;
        let _ = p.parse_one_of_keywords(&[Keyword::RESTRICT, Keyword::CASCADE]);
        DomainAction::DropConstraint { name: cname, if_exists }
    } else if p.parse_keywords(&[Keyword::RENAME, Keyword::CONSTRAINT]) {
        let from = p.parse_identifier()?;
        p.expect_keyword(Keyword::TO)?;
        DomainAction::RenameConstraint { from, to: p.parse_identifier()? }
    } else if p.parse_keywords(&[Keyword::VALIDATE, Keyword::CONSTRAINT]) {
        DomainAction::ValidateConstraint(p.parse_identifier()?)
    } else if p.parse_keywords(&[Keyword::RENAME, Keyword::TO]) {
        DomainAction::Rename(p.parse_identifier()?)
    } else if p.parse_keywords(&[Keyword::OWNER, Keyword::TO]) || p.parse_keywords(&[Keyword::SET, Keyword::SCHEMA]) {
        p.parse_identifier()?;
        DomainAction::NoOp
    } else {
        return p.expected("an ALTER DOMAIN action", p.peek_token());
    };
    Ok(TypeDdl::AlterDomain { name, action })
}

fn drop_types(p: &mut Parser, object_type: ObjectType) -> Result<TypeDdl, ParserError> {
    let if_exists = p.parse_keywords(&[Keyword::IF, Keyword::EXISTS]);
    let names = p.parse_comma_separated(|p| {
        let name = p.parse_object_name(false)?;
        // `[]`, `[3]`, `[][]` and `ARRAY` all name the one array type.
        let mut array = p.parse_keyword(Keyword::ARRAY);
        while p.consume_token(&Token::LBracket) {
            if !p.consume_token(&Token::RBracket) {
                p.parse_literal_uint()?;
                p.expect_token(&Token::RBracket)?;
            }
            array = true;
        }
        Ok((name, array))
    })?;
    let cascade = matches!(p.parse_one_of_keywords(&[Keyword::RESTRICT, Keyword::CASCADE]), Some(Keyword::CASCADE));
    Ok(TypeDdl::Drop { object_type, names, if_exists, cascade })
}

fn alter_type(p: &mut Parser) -> Result<TypeDdl, ParserError> {
    let name = p.parse_object_name(false)?;
    let action = if p.parse_keywords(&[Keyword::ADD, Keyword::VALUE]) {
        let if_not_exists = p.parse_keywords(&[Keyword::IF, Keyword::NOT, Keyword::EXISTS]);
        let value = p.parse_literal_string()?;
        let neighbor = if p.parse_keyword(Keyword::BEFORE) {
            Some((true, p.parse_literal_string()?))
        } else if p.parse_keyword(Keyword::AFTER) {
            Some((false, p.parse_literal_string()?))
        } else {
            None
        };
        TypeAction::AddValue { value, if_not_exists, neighbor }
    } else if p.parse_keywords(&[Keyword::RENAME, Keyword::VALUE]) {
        let from = p.parse_literal_string()?;
        p.expect_keyword(Keyword::TO)?;
        TypeAction::RenameValue { from, to: p.parse_literal_string()? }
    } else if p.parse_keywords(&[Keyword::RENAME, Keyword::TO]) {
        TypeAction::Rename(p.parse_identifier()?)
    } else if parse_attribute_action(p, Keyword::RENAME) {
        let from = p.parse_identifier()?;
        p.expect_keyword(Keyword::TO)?;
        let to = p.parse_identifier()?;
        TypeAction::RenameAttribute { from, to, cascade: cascade(p) }
    } else if is_attribute_action(p) {
        // gram.y `alter_type_cmds`: comma-separated, each with its own RESTRICT / CASCADE.
        let mut actions = Vec::new();
        loop {
            actions.push(attribute_action(p)?);
            if !p.consume_token(&Token::Comma) {
                break;
            }
        }
        TypeAction::Attributes(actions)
    } else if p.parse_keywords(&[Keyword::OWNER, Keyword::TO]) || p.parse_keywords(&[Keyword::SET, Keyword::SCHEMA]) {
        p.parse_identifier()?;
        TypeAction::NoOp
    } else {
        return p.expected("an ALTER TYPE action", p.peek_token());
    };
    Ok(TypeDdl::AlterType { name, action })
}

pub(crate) fn lower(stmt: TypeDdl) -> SqlResult<Statement> {
    Ok(match stmt {
        TypeDdl::SetSchema { object_type, name, if_exists, schema } => {
            Statement::SetSchema { object_type, name: object_name(&name)?, if_exists, schema: ident(&schema) }
        }
        TypeDdl::CreateRange { name, attributes } => {
            let mut lowered: Vec<(String, RangeAttribute)> = Vec::with_capacity(attributes.len());
            for (attribute, value) in attributes {
                let n = ident(&attribute);
                if lowered.iter().any(|(seen, _)| *seen == n) {
                    let e = pgmem_types::SqlError::syntax("conflicting or redundant options");
                    return Err(match crate::position_in_parsed(attribute.span.start) {
                        Some(p) => e.with_position(p),
                        None => e,
                    });
                }
                let value = match value {
                    RangeValue::Type(ty) => RangeAttribute::Type(crate::quietly(crate::QUIET_TYPES, || lower_type(&ty))?),
                    RangeValue::Text(s) if n == "subtype" => RangeAttribute::Type(pgmem_ir::TypeName::simple(s)),
                    RangeValue::Text(s) => RangeAttribute::Name(pgmem_ir::ObjectName(vec![s])),
                    RangeValue::Name(o) => RangeAttribute::Name(object_name(&o)?),
                    RangeValue::Number => RangeAttribute::Number,
                    RangeValue::Missing => RangeAttribute::Missing,
                };
                lowered.push((n, value));
            }
            Statement::CreateType(Box::new(CreateType { name: object_name(&name)?, kind: CreateTypeKind::Range(lowered) }))
        }
        TypeDdl::CreateDomain { conflict: Some((message, at)), .. } => {
            let code =
                if message == REDUNDANT_NOT_NULL { pgmem_types::code::INVALID_OBJECT_DEFINITION } else { pgmem_types::code::SYNTAX_ERROR };
            let e = pgmem_types::SqlError::new(code, message);
            return Err(match crate::position_in_parsed(at) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
        TypeDdl::CreateDomain { no_inherit: Some((is_check, at)), .. } => {
            let message = if is_check {
                "check constraints for domains cannot be marked NO INHERIT"
            } else {
                "not-null constraints for domains cannot be marked NO INHERIT"
            };
            let e = pgmem_types::SqlError::new(pgmem_types::code::INVALID_OBJECT_DEFINITION, message);
            return Err(match crate::position_in_parsed(at) {
                Some(p) => e.with_position(p),
                None => e,
            });
        }
        TypeDdl::CreateDomain { name, ty, default, collation, not_null, checks, no_inherit: None, conflict: None, ty_at } => {
            let ty = lower_type(&ty)?;
            // The base type, for errors about the domain as a whole (`COLLATE` on a type
            // without collations).
            crate::note_ref(pgmem_types::ErrorRef::Type(ty.schema.iter().chain([&ty.name]).cloned().collect::<Vec<_>>().join(".")), ty_at);
            Statement::CreateDomain(Box::new(CreateDomain {
                name: object_name(&name)?,
                ty,
                default: default.map(lower_expr).transpose()?,
                collation: collation.as_ref().map(object_name).transpose()?,
                not_null: not_null.map(|(name, after_checks)| DomainNotNull { name: name.as_ref().map(ident), after_checks }),
                checks: checks
                    .into_iter()
                    .map(|(n, e)| Ok((n.as_ref().map(ident), crate::quietly(crate::QUIET_EXPRS, || lower_expr(e))?)))
                    .collect::<SqlResult<Vec<_>>>()?,
            }))
        }
        TypeDdl::AlterDomain { name, action } => {
            let action = match action {
                DomainAction::SetDefault(e) => AlterDomainAction::SetDefault(crate::quietly(crate::QUIET_EXPRS, || lower_expr(e))?),
                DomainAction::DropDefault => AlterDomainAction::DropDefault,
                DomainAction::SetNotNull => AlterDomainAction::SetNotNull { name: None },
                DomainAction::AddNotNull(name) => AlterDomainAction::SetNotNull { name: name.as_ref().map(ident) },
                DomainAction::BadAddNotNull { message, at } => {
                    let e = pgmem_types::SqlError::feature_not_supported(message);
                    return Err(match crate::position_in_parsed(at) {
                        Some(p) => e.with_position(p),
                        None => e,
                    });
                }
                DomainAction::DropNotNull => AlterDomainAction::DropNotNull,
                DomainAction::AddCheck { name, expr, not_valid } => AlterDomainAction::AddCheck {
                    name: name.as_ref().map(ident),
                    expr: crate::quietly(crate::QUIET_EXPRS, || lower_expr(expr))?,
                    not_valid,
                },
                DomainAction::DropConstraint { name, if_exists } => AlterDomainAction::DropConstraint { name: ident(&name), if_exists },
                DomainAction::RenameConstraint { from, to } => AlterDomainAction::RenameConstraint { from: ident(&from), to: ident(&to) },
                DomainAction::ValidateConstraint(n) => AlterDomainAction::ValidateConstraint(ident(&n)),
                DomainAction::Rename(n) => AlterDomainAction::Rename(ident(&n)),
                DomainAction::NoOp => AlterDomainAction::NoOp,
            };
            Statement::AlterDomain(Box::new(AlterDomain { name: object_name(&name)?, action }))
        }
        TypeDdl::Drop { object_type, names, if_exists, cascade } => Statement::Drop(Box::new(Drop {
            object_type,
            arrays: if names.iter().any(|(_, array)| *array) { names.iter().map(|(_, array)| *array).collect() } else { Vec::new() },
            names: names.iter().map(|(name, _)| object_name(name)).collect::<SqlResult<Vec<_>>>()?,
            if_exists,
            cascade,
            concurrently: false,
        })),
        TypeDdl::AlterType { name, action } => {
            let action = match action {
                TypeAction::AddValue { value, if_not_exists, neighbor } => AlterTypeAction::AddValue { value, if_not_exists, neighbor },
                TypeAction::RenameValue { from, to } => AlterTypeAction::RenameValue { from, to },
                TypeAction::Rename(n) => AlterTypeAction::Rename(ident(&n)),
                TypeAction::Attributes(actions) => AlterTypeAction::Attributes(
                    actions
                        .into_iter()
                        .map(|a| {
                            let collation = |c: Option<sq::ObjectName>| c.map(|c| object_name(&c)).transpose();
                            Ok(match a {
                                AttributeAction::Add { name, ty, collation: c, cascade } => {
                                    TypeAttributeAction::Add { name: ident(&name), ty: lower_type(&ty)?, collation: collation(c)?, cascade }
                                }
                                AttributeAction::Drop { name, if_exists, cascade } => {
                                    TypeAttributeAction::Drop { name: ident(&name), if_exists, cascade }
                                }
                                AttributeAction::AlterType { name, ty, collation: c, cascade } => TypeAttributeAction::AlterType {
                                    name: ident(&name),
                                    ty: lower_type(&ty)?,
                                    collation: collation(c)?,
                                    cascade,
                                },
                            })
                        })
                        .collect::<SqlResult<Vec<_>>>()?,
                ),
                TypeAction::RenameAttribute { from, to, cascade } => {
                    AlterTypeAction::RenameAttribute { from: ident(&from), to: ident(&to), cascade }
                }
                TypeAction::NoOp => AlterTypeAction::NoOp,
            };
            Statement::AlterType(Box::new(AlterType { name: object_name(&name)?, action }))
        }
    })
}
