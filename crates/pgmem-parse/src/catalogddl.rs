//! `CREATE / ALTER / DROP COLLATION` and `... EVENT TRIGGER` (plus `COMMENT ON` them), `ALTER RULE`
//! and `COMMENT ON RULE`, parsed here
//! following Postgres' grammar (gram.y `DefineStmt`, `AlterCollationStmt`,
//! `CreateEventTrigStmt`, `AlterEventTrigStmt`); names come from sqlparser's parser.

use crate::{ident, object_name};
use pgmem_ir::{
    AlterCollationAction, AlterEventTriggerAction, CollationValue, CommentTarget, CreateCollation, CreateEventTrigger, ObjectName,
    Statement,
};
use sqlparser::parser::{Parser, ParserError};
use sqlparser::tokenizer::Token;

pub(crate) fn word_at(p: &Parser, n: usize, w: &str) -> bool {
    matches!(&p.peek_nth_token(n).token, Token::Word(x) if x.quote_style.is_none() && x.value.eq_ignore_ascii_case(w))
}

/// Consumes the words of `phrase` if they come next.
pub(crate) fn eat(p: &mut Parser, phrase: &str) -> bool {
    let words = phrase.split(' ');
    if !words.clone().enumerate().all(|(i, w)| word_at(p, i, w)) {
        return false;
    }
    words.for_each(|_| {
        p.next_token();
    });
    true
}

pub(crate) fn expect(p: &mut Parser, w: &str) -> Result<(), ParserError> {
    if eat(p, w) { Ok(()) } else { p.expected(w, p.peek_token()) }
}

pub(crate) fn string(p: &mut Parser) -> Result<String, ParserError> {
    let token = p.next_token();
    match token.token {
        Token::SingleQuotedString(s) | Token::EscapedStringLiteral(s) => Ok(s),
        Token::DollarQuotedString(d) => Ok(d.value),
        _ => p.expected("a string constant", token),
    }
}

pub(crate) fn name(p: &mut Parser) -> Result<String, ParserError> {
    Ok(ident(&p.parse_identifier()?))
}

pub(crate) fn any_name(p: &mut Parser) -> Result<ObjectName, ParserError> {
    let name = p.parse_object_name(false)?;
    object_name(&name).map_err(|e| ParserError::ParserError(e.message))
}

pub(crate) fn list<T>(p: &mut Parser, item: impl Fn(&mut Parser) -> Result<T, ParserError>) -> Result<Vec<T>, ParserError> {
    let mut out = vec![item(p)?];
    while p.consume_token(&Token::Comma) {
        out.push(item(p)?);
    }
    Ok(out)
}

/// `CASCADE | RESTRICT`: whether CASCADE was given.
pub(crate) fn behavior(p: &mut Parser) -> bool {
    let cascade = eat(p, "CASCADE");
    if !cascade {
        eat(p, "RESTRICT");
    }
    cascade
}

pub(crate) fn role(p: &mut Parser) -> Result<String, ParserError> {
    Ok(if eat(p, "CURRENT_USER") || eat(p, "CURRENT_ROLE") {
        "current_user".to_owned()
    } else if eat(p, "SESSION_USER") {
        "session_user".to_owned()
    } else {
        name(p)?
    })
}

pub(crate) fn comment(p: &mut Parser, target: CommentTarget, name: ObjectName) -> Result<Statement, ParserError> {
    expect(p, "IS")?;
    let text = if eat(p, "NULL") { None } else { Some(string(p)?) };
    Ok(Statement::Comment { target, name, text })
}

/// The objects whose comment is parsed here because sqlparser takes no `$$...$$` for its text.
const COMMENT_ON: &[(&str, CommentTarget)] = &[
    ("COMMENT ON TABLE", CommentTarget::Table),
    ("COMMENT ON COLUMN", CommentTarget::Column),
    ("COMMENT ON VIEW", CommentTarget::View),
    ("COMMENT ON MATERIALIZED VIEW", CommentTarget::MaterializedView),
    ("COMMENT ON SEQUENCE", CommentTarget::Sequence),
    ("COMMENT ON INDEX", CommentTarget::Index),
    ("COMMENT ON SCHEMA", CommentTarget::Schema),
    ("COMMENT ON TYPE", CommentTarget::Type),
    ("COMMENT ON DOMAIN", CommentTarget::Domain),
];

pub(crate) fn try_parse(p: &mut Parser) -> Result<Option<Statement>, ParserError> {
    Ok(Some(if eat(p, "CREATE COLLATION") {
        create_collation(p)?
    } else if eat(p, "ALTER COLLATION") {
        alter_collation(p)?
    } else if eat(p, "DROP COLLATION") {
        let if_exists = eat(p, "IF EXISTS");
        let names = list(p, any_name)?;
        Statement::DropCollation { names, if_exists, cascade: behavior(p) }
    } else if let Some((_, target)) = COMMENT_ON.iter().find(|(words, _)| eat(p, words)) {
        let name = any_name(p)?;
        comment(p, target.clone(), name)?
    } else if eat(p, "COMMENT ON COLLATION") {
        let name = any_name(p)?;
        comment(p, CommentTarget::Collation, name)?
    } else if eat(p, "CREATE EVENT TRIGGER") {
        create_event_trigger(p)?
    } else if eat(p, "ALTER EVENT TRIGGER") {
        alter_event_trigger(p)?
    } else if eat(p, "ALTER RULE") {
        let rule = name(p)?;
        expect(p, "ON")?;
        let table = any_name(p)?;
        expect(p, "RENAME")?;
        expect(p, "TO")?;
        Statement::RenameRule { name: rule, table, new_name: name(p)? }
    } else if eat(p, "COMMENT ON RULE") {
        let rule = ObjectName(vec![name(p)?]);
        expect(p, "ON")?;
        let table = any_name(p)?;
        comment(p, CommentTarget::Rule(table), rule)?
    } else if eat(p, "DROP EVENT TRIGGER") {
        let if_exists = eat(p, "IF EXISTS");
        let names = list(p, name)?;
        // Nothing depends on an event trigger.
        behavior(p);
        Statement::DropEventTrigger { names, if_exists }
    } else if eat(p, "COMMENT ON EVENT TRIGGER") {
        let name = ObjectName(vec![name(p)?]);
        comment(p, CommentTarget::EventTrigger, name)?
    } else {
        return Ok(None);
    }))
}

fn create_collation(p: &mut Parser) -> Result<Statement, ParserError> {
    let if_not_exists = eat(p, "IF NOT EXISTS");
    let name = any_name(p)?;
    let options = if eat(p, "FROM") {
        vec![("from".to_owned(), Some(CollationValue::Name(any_name(p)?)))]
    } else {
        p.expect_token(&Token::LParen)?;
        let options = list(p, collation_option)?;
        p.expect_token(&Token::RParen)?;
        options
    };
    Ok(Statement::CreateCollation(Box::new(CreateCollation { name, if_not_exists, options })))
}

/// `name [= value]` (gram.y `def_elem`).
fn collation_option(p: &mut Parser) -> Result<(String, Option<CollationValue>), ParserError> {
    let name = name(p)?;
    if !p.consume_token(&Token::Eq) {
        return Ok((name, None));
    }
    let token = p.peek_token();
    let value = match token.token {
        Token::Word(_) => CollationValue::Name(any_name(p)?),
        Token::Number(n, _) => {
            p.next_token();
            CollationValue::Text(n)
        }
        _ => CollationValue::Text(string(p)?),
    };
    Ok((name, Some(value)))
}

fn alter_collation(p: &mut Parser) -> Result<Statement, ParserError> {
    let collation = any_name(p)?;
    let action = if eat(p, "REFRESH VERSION") {
        AlterCollationAction::RefreshVersion
    } else if eat(p, "RENAME TO") {
        AlterCollationAction::RenameTo(name(p)?)
    } else if eat(p, "SET SCHEMA") {
        AlterCollationAction::SetSchema(name(p)?)
    } else if eat(p, "OWNER TO") {
        AlterCollationAction::OwnerTo(role(p)?)
    } else {
        return p.expected("REFRESH, RENAME, SET or OWNER", p.peek_token());
    };
    Ok(Statement::AlterCollation { name: collation, action })
}

fn create_event_trigger(p: &mut Parser) -> Result<Statement, ParserError> {
    let trigger = name(p)?;
    expect(p, "ON")?;
    let event = name(p)?;
    let mut filters = Vec::new();
    if eat(p, "WHEN") {
        loop {
            let variable = name(p)?;
            expect(p, "IN")?;
            p.expect_token(&Token::LParen)?;
            let values = list(p, string)?;
            p.expect_token(&Token::RParen)?;
            filters.push((variable, values));
            if !eat(p, "AND") {
                break;
            }
        }
    }
    expect(p, "EXECUTE")?;
    if !eat(p, "PROCEDURE") {
        expect(p, "FUNCTION")?;
    }
    let function = any_name(p)?;
    p.expect_token(&Token::LParen)?;
    p.expect_token(&Token::RParen)?;
    Ok(Statement::CreateEventTrigger(Box::new(CreateEventTrigger { name: trigger, event, filters, function })))
}

fn alter_event_trigger(p: &mut Parser) -> Result<Statement, ParserError> {
    let trigger = name(p)?;
    let action = if eat(p, "DISABLE") {
        AlterEventTriggerAction::SetEnabled('D')
    } else if eat(p, "ENABLE REPLICA") {
        AlterEventTriggerAction::SetEnabled('R')
    } else if eat(p, "ENABLE ALWAYS") {
        AlterEventTriggerAction::SetEnabled('A')
    } else if eat(p, "ENABLE") {
        AlterEventTriggerAction::SetEnabled('O')
    } else if eat(p, "RENAME TO") {
        AlterEventTriggerAction::RenameTo(name(p)?)
    } else if eat(p, "OWNER TO") {
        AlterEventTriggerAction::OwnerTo(role(p)?)
    } else {
        return p.expected("ENABLE, DISABLE, RENAME or OWNER", p.peek_token());
    };
    Ok(Statement::AlterEventTrigger { name: trigger, action })
}
