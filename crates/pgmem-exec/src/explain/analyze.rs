//! EXPLAIN ANALYZE: the rows each node returned. pgmem runs the statement its own way, so what
//! PostgreSQL's executor would have counted is worked out from the plan: it asks each node for a
//! row at a time, so a LIMIT stops the scans below it, and partitions it never gets to are
//! `never executed`. The rows are those of the statement's snapshot, in the order they are stored.

use super::{Node, Plan};
use crate::bind::{Binder, Ctx, Level, Scope};
use crate::eval::{EvalCtx, eval};
use crate::plan::Rel;
use pgmem_catalog::{Catalog, ConstraintKind, Relation, TableDef};
use pgmem_ir::{self as ir, Expr, Statement};
use pgmem_types::{SqlResult, Type, Value};

/// What a node did.
#[derive(Clone, Copy, Default)]
pub(super) struct Actual {
    pub executed: bool,
    /// The rows it returned.
    pub rows: usize,
    /// The rows its filter left out.
    pub removed: usize,
}

/// Whether each row of a table meets the conditions, in the order they are stored.
type Matches<'a> = &'a dyn Fn(&TableDef) -> SqlResult<Option<Vec<bool>>>;

impl Plan {
    /// The node standing for a plan pgmem does not know, which returned `rows`.
    pub(crate) fn unknown_with(rows: usize) -> Plan {
        let mut plan = Plan::unknown();
        plan.actual = Some(Actual { executed: true, rows, removed: 0 });
        plan
    }

    /// The plan with what its nodes do when `stmt` runs in the state of `cx`; `None` when that is
    /// not known.
    pub(crate) fn measured(mut self, catalog: &Catalog, stmt: &Statement, types: &[Type], cx: &EvalCtx) -> SqlResult<Option<Plan>> {
        let Some((alias, selection)) = reads(catalog, stmt) else { return Ok(None) };
        let known = self.count(None, &|table| matches(catalog, table, alias, selection, types, cx))?;
        Ok(known.map(|_| self))
    }

    /// The plan once the statement returned `rows`; `None` if they are not what was worked out.
    pub(crate) fn returned(mut self, rows: usize) -> Option<Plan> {
        let actual = self.actual.as_mut()?;
        if matches!(self.node, Node::Modify { .. }) {
            actual.rows = rows;
        }
        (actual.rows == rows).then_some(self)
    }

    /// Notes what the node does when it is asked for `wanted` rows (`None`: all of them), and
    /// returns how many it has; `None` when that is not known.
    fn count(&mut self, wanted: Option<usize>, matches: Matches) -> SqlResult<Option<usize>> {
        let executed = wanted != Some(0);
        let mut actual = Actual { executed, ..Actual::default() };
        let asked = |n: usize| wanted.map_or(n, |w| w.min(n));
        match &self.node {
            Node::Result { never: false } => return Ok(None),
            Node::Result { never: true } => {}
            Node::SeqScan { table, .. } if executed => {
                let Some(rows) = matches(table)? else { return Ok(None) };
                for holds in rows {
                    if holds {
                        actual.rows += 1;
                    } else {
                        actual.removed += 1;
                    }
                    if wanted == Some(actual.rows) {
                        break;
                    }
                }
            }
            Node::SeqScan { .. } => {}
            // Its memory, which depends on the width of the rows, is part of what is shown.
            Node::Sort { .. } => return Ok(None),
            Node::Append { .. } | Node::LockRows => {
                for child in &mut self.children {
                    let Some(n) = child.count(wanted.map(|w| w - actual.rows), matches)? else { return Ok(None) };
                    actual.rows += n;
                }
            }
            Node::Limit { offset, count } => {
                let (offset, count) = (*offset, *count);
                let below = match count {
                    _ if !executed => Some(0),
                    // It asks for no row, not even those of the offset.
                    Some(0) => Some(0),
                    Some(c) => Some(offset.saturating_add(c)),
                    None => None,
                };
                let Some(n) = self.child(below, matches)? else { return Ok(None) };
                actual.rows = asked(n.saturating_sub(offset));
            }
            Node::Aggregate => {
                if self.child(if executed { None } else { Some(0) }, matches)?.is_none() {
                    return Ok(None);
                }
                actual.rows = asked(1);
            }
            // Its rows are those of RETURNING (`returned`).
            Node::Modify { .. } => {
                if self.child(None, matches)?.is_none() {
                    return Ok(None);
                }
            }
        }
        self.actual = Some(actual);
        Ok(Some(actual.rows))
    }

    fn child(&mut self, wanted: Option<usize>, matches: Matches) -> SqlResult<Option<usize>> {
        self.children.first_mut().map_or(Ok(None), |c| c.count(wanted, matches))
    }
}

/// The name a statement reads its one table by, and its conditions. `None` when something else shows or
/// counts too: the calls of triggers, foreign keys' included, rows that SKIP LOCKED passes over, or those
/// WITH TIES reads after the last one it was asked for.
fn reads<'a>(catalog: &Catalog, stmt: &'a Statement) -> Option<(&'a str, Option<&'a Expr>)> {
    let (name, alias, selection) = match stmt {
        Statement::Query(q) => {
            let ir::SetExpr::Select(s) = &q.body else { return None };
            let [ir::TableRef::Table { name, alias, .. }] = s.from.as_slice() else { return None };
            if q.with_ties || q.locking.iter().any(|l| l.skip_locked) {
                return None;
            }
            return Some((alias.as_ref().map_or(name.base(), |a| &a.name), s.selection.as_ref()));
        }
        Statement::Update(u) => (&u.table, &u.alias, &u.selection),
        Statement::Delete(d) => (&d.table, &d.alias, &d.selection),
        _ => return None,
    };
    let Ok(Some(Relation::Table(table))) = catalog.find_relation(name) else { return None };
    let foreign_key = |t: &TableDef| t.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }));
    let referenced = |t: &TableDef| catalog.tables_referring_to(&t.qualified()).next().is_some();
    let more = |t: &TableDef| {
        foreign_key(t) || !catalog.table_triggers(t.oid).is_empty() || !catalog.table_rules(t.oid).is_empty() || referenced(t)
    };
    // A foreign key that references the partitioned table checks the rows of its partitions.
    let ancestors = catalog.partition_ancestors(table.oid);
    if more(&table)
        || catalog.partition_descendants(table.oid).iter().any(|t| more(t))
        || ancestors.iter().filter_map(|a| catalog.table_by_oid(*a)).any(|t| referenced(t))
    {
        return None;
    }
    Some((alias.as_deref().unwrap_or(name.base()), selection.as_ref()))
}

/// Evaluates the conditions for each row of `table`, without counting it as a scan of the statement.
fn matches(
    catalog: &Catalog,
    table: &TableDef,
    alias: &str,
    selection: Option<&Expr>,
    types: &[Type],
    cx: &EvalCtx,
) -> SqlResult<Option<Vec<bool>>> {
    let alias = ir::TableAlias { name: alias.to_owned(), columns: Vec::new(), column_types: Vec::new() };
    let name = ir::ObjectName(vec![table.schema.clone(), table.name.clone()]);
    let holds = selection.cloned().unwrap_or(Expr::Literal(ir::Literal::Bool(true)));
    let query = ir::Query::from_body(ir::SetExpr::Select(Box::new(ir::Select {
        distinct: ir::Distinct::All,
        projection: vec![ir::SelectItem::Expr { expr: holds, alias: None }],
        from: vec![ir::TableRef::Table { name, alias: Some(alias), only: true, sample: None }],
        selection: None,
        group_by: Vec::new(),
        grouping_sets: None,
        group_items: Vec::new(),
        having: None,
        windows: Vec::new(),
    })));
    let binder = Binder::new(catalog, types);
    let bound = binder.bind_query(&query, &Ctx::new(&Level::new(Scope::default())))?;
    let Rel::Project { input, exprs } = &bound.rel else { return Ok(None) };
    let (Some(scan), [holds]) = (crate::keyscan::Scan::of(input), exprs.as_slice()) else { return Ok(None) };
    let mut out = Vec::new();
    for row in scan.peek(cx) {
        cx.txn.check_interrupts()?;
        out.push(matches!(eval(holds, &row, cx)?, Value::Bool(true)));
    }
    Ok(Some(out))
}
