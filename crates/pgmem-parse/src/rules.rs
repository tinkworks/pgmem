//! `CREATE RULE` and `DROP RULE`. The actions a rule can have are those of gram.y's
//! `RuleActionStmt`: queries, INSERT, UPDATE, DELETE and NOTIFY.

use crate::expr::lower_expr;
use crate::{ident, keyword_location, lower_statement, object_name, syntax_error_at, unsupported};
use pgmem_ir::{CreateRule, RuleEvent, Statement};
use pgmem_types::{SqlError, SqlResult};
use sqlparser::ast as sq;
use sqlparser::tokenizer::Location;

thread_local! {
    static LOWERING: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub(crate) fn clear() {
    LOWERING.set(false);
}

/// Whether the statement being lowered is an action of a rule.
pub(crate) fn lowering() -> bool {
    LOWERING.with(std::cell::Cell::get)
}

fn lower_actions(list: Vec<sq::Statement>, after: Location) -> SqlResult<Vec<Statement>> {
    LOWERING.with(|l| l.set(true));
    let actions = list.into_iter().map(|s| lower_action(s, after)).collect();
    LOWERING.with(|l| l.set(false));
    actions
}

/// `after` is where the relation is named, before the actions.
fn lower_action(s: sq::Statement, after: Location) -> SqlResult<Statement> {
    use sq::Statement as S;
    let into = matches!(&s, S::Query(q) if matches!(q.body.as_ref(), sq::SetExpr::Select(s) if s.into.is_some()));
    if into {
        return Err(SqlError::syntax("SELECT ... INTO is not allowed here"));
    }
    if matches!(s, S::Query(_) | S::Insert(_) | S::Update(_) | S::Delete(_) | S::NOTIFY { .. }) {
        return lower_statement(s);
    }
    let text = s.to_string();
    let word = text.split_whitespace().next().unwrap_or_default();
    Err(keyword_location(after, word).map_or_else(|| unsupported(&format!("{word} in a rule")), syntax_error_at))
}

pub(crate) fn lower_create(r: sq::CreateRule) -> SqlResult<Statement> {
    let after = r.name.span.end;
    let actions = match r.action {
        sq::CreateRuleAction::Nothing => Vec::new(),
        sq::CreateRuleAction::Statement(s) => vec![*s],
        sq::CreateRuleAction::Statements(list) => list,
    };
    Ok(Statement::CreateRule(Box::new(CreateRule {
        name: ident(&r.name),
        or_replace: r.or_replace,
        event: match r.event {
            sq::CreateRuleEvent::Select => RuleEvent::Select,
            sq::CreateRuleEvent::Insert => RuleEvent::Insert,
            sq::CreateRuleEvent::Update => RuleEvent::Update,
            sq::CreateRuleEvent::Delete => RuleEvent::Delete,
        },
        table: object_name(&r.table_name)?,
        condition: r.condition.map(lower_expr).transpose()?,
        instead: r.do_kind == Some(sq::CreateRuleDoKind::Instead),
        actions: lower_actions(actions, after)?,
    })))
}

pub(crate) fn lower_drop(r: &sq::DropRule) -> SqlResult<Statement> {
    Ok(Statement::DropRule { name: ident(&r.name), table: object_name(&r.table_name)?, if_exists: r.if_exists })
}
