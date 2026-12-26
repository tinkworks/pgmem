//! Rules (`make_ruledef`): their conditions and actions. `dml` analyzes and prints the actions that
//! modify data.

use super::node::{Analyzer, CteScope, Level, Rte, ScopeCol};
use super::pg::{quote_ident, quote_literal};
use super::print::{INDENT_STD, Printer};
use super::query::base_refname;
use pgmem_catalog::{Catalog, RuleDef, TableDef};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, Type};
use std::cell::OnceCell;

fn scope_cols(table: &TableDef, hidden: bool) -> Vec<ScopeCol> {
    table.live_columns().map(|(_, c)| ScopeCol { name: c.name.clone(), ty: c.ty.clone(), typmod: c.typmod, hidden }).collect()
}

/// The FROM names of the query a rule's condition prints with (`getInsertSelectQuery`).
fn action_names(action: Option<&ir::Statement>) -> Vec<String> {
    let mut out = Vec::new();
    let mut from = |refs: &[ir::TableRef]| refs.iter().for_each(|t| base_refname(t, &mut out));
    let mut target = None;
    let mut of_query = |q: &ir::Query| {
        if let ir::SetExpr::Select(s) = &q.body {
            from(&s.from);
        }
    };
    match action {
        Some(ir::Statement::Query(q)) => of_query(q),
        Some(ir::Statement::Insert(i)) => match &i.source {
            ir::InsertSource::Query(q) => of_query(q),
            _ => target = Some((&i.table, &i.alias)),
        },
        Some(ir::Statement::Update(u)) => {
            from(&u.from);
            target = Some((&u.table, &u.alias));
        }
        Some(ir::Statement::Delete(d)) => {
            from(&d.using);
            target = Some((&d.table, &d.alias));
        }
        _ => {}
    }
    out.extend(target.map(|(name, alias)| alias.clone().unwrap_or_else(|| name.base().to_owned())));
    out
}

/// An analyzer whose outermost level is the rows of a rule on `table`.
fn rule_analyzer<'a>(catalog: &'a Catalog, table: &TableDef, more: Vec<String>, display_path: Vec<String>) -> Analyzer<'a> {
    let row = |name: &str| Rte {
        qualifier: name.to_owned(),
        refname: name.to_owned(),
        cols: scope_cols(table, true),
        row_type: Type::Composite(crate::catalog_views::rowtype_oid_of(table.oid)),
        is_value: false,
    };
    let names = ["new".to_owned(), "old".to_owned()].into_iter().chain(more).collect();
    Analyzer {
        catalog,
        levels: vec![Level { rtes: vec![row("new"), row("old")], names, ctes: Vec::<CteScope>::new(), ..Level::default() }],
        display_path: Some(display_path),
        function_path: None,
        root: None,
        function_items: OnceCell::new(),
        param_types: Vec::new(),
        arguments: None,
        keep_unknown: None,
    }
}

/// The condition of a rule and its actions, as `pg_get_ruledef` prints them after `WHERE` and
/// `DO [INSTEAD]`.
pub fn deparse_rule_parts(catalog: &Catalog, rule: &RuleDef) -> SqlResult<(Option<String>, String)> {
    let Some(table) = crate::rules::event_table(catalog, rule.table) else { return Ok((None, String::new())) };
    super::guarded(|| {
        let path = pgmem_types::context::search_path().entries;
        let printer = || Printer::new(true, catalog, Some(&rule.search_path));
        let condition = rule.condition.as_ref().map(|e| {
            let mut a = rule_analyzer(catalog, &table, action_names(rule.actions.first()), path.clone());
            let node = rule.in_context(|| a.boolean(e));
            let mut p = printer();
            p.shift(INDENT_STD);
            p.expr(&node, false);
            p.buf
        });
        let mut actions = Vec::new();
        for action in &rule.actions {
            if let ir::Statement::Notify { channel, payload } = action {
                let payload = payload.as_ref().map(|p| format!(", {}", quote_literal(p))).unwrap_or_default();
                actions.push(format!("\n NOTIFY {}{payload}", quote_ident(channel)));
                continue;
            }
            let mut a = rule_analyzer(catalog, &table, Vec::new(), path.clone());
            let q = rule.in_context(|| match action {
                ir::Statement::Query(q) => a.query(q, true),
                other => a.dml(other),
            });
            let mut p = printer();
            p.query_def(&q, None, true, 0);
            actions.push(p.buf);
        }
        let actions = match actions.as_slice() {
            [] => "NOTHING".to_owned(),
            [one] => one.clone(),
            several => format!("({}\n)", several.join(";\n") + ";"),
        };
        Ok((condition, actions))
    })
}

/// A rule as `pg_get_ruledef(oid, pretty)` prints it.
pub fn deparse_rule(catalog: &Catalog, rule: &RuleDef, pretty: bool) -> SqlResult<String> {
    let (condition, actions) = super::with_pretty(pretty, || deparse_rule_parts(catalog, rule))?;
    let on = catalog.relation_by_oid(rule.table).map(|r| {
        if pretty {
            super::relation_name(catalog, r.schema(), r.name())
        } else {
            format!("{}.{}", quote_ident(r.schema()), quote_ident(r.name()))
        }
    });
    Ok(format!(
        "CREATE RULE {} AS\n    ON {} TO {}{} DO {}{actions};",
        quote_ident(&rule.name),
        crate::rules::event_name(rule.event),
        on.unwrap_or_default(),
        condition.map(|c| format!("\n   WHERE {c}")).unwrap_or_default(),
        if rule.instead { "INSTEAD " } else { "" },
    )
    // A line break takes the spaces before it.
    .replace(" \n NOTIFY", "\n NOTIFY"))
}
