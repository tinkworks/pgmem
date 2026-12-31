//! MERGE planning: every expression is bound over the target row (with its system columns)
//! followed by the source row. When the target is a view, over the view's row instead
//! ([`super::merge_view`]).

use super::dml::{RowRules, bind_assignments, check_inserted, check_updated, lookup_table, target_scope};
use super::merge_view::{self, MergeView, ViewTarget};
use super::{Binder, Clause, Ctx, Level, Scope, coerce_assignment};
use crate::plan::{Expr, OutCol, Rel};
use crate::stored_names;
use pgmem_catalog::{Relation, TableDef};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

#[derive(Clone, Debug)]
pub enum MergeActionPlan {
    /// Assignments over the combined row; `None` is `SET col = DEFAULT`.
    Update(Vec<(usize, Option<Expr>)>),
    Delete,
    DoNothing,
    /// Target slots and their values (`None` = DEFAULT); `values: None` is DEFAULT VALUES.
    Insert {
        columns: Vec<usize>,
        values: Option<Vec<Option<Expr>>>,
        overriding_system_value: bool,
    },
}

#[derive(Clone, Debug)]
pub struct MergeClausePlan {
    pub kind: ir::MergeMatch,
    pub condition: Option<Expr>,
    pub action: MergeActionPlan,
}

#[derive(Clone, Debug)]
pub struct MergePlan {
    /// The target's; a view written by INSTEAD OF triggers has none.
    pub rules: RowRules,
    /// The rows of a target view with INSTEAD OF triggers, which fire instead of writing.
    pub instead_of: Option<Rel>,
    /// The view the statement names, unless the target is the relation it names.
    pub view: Option<MergeView>,
    /// `ONLY`: the target's inheritance children are not merged into.
    pub only: bool,
    /// The columns before the source's in the row the expressions read.
    pub target_width: usize,
    pub source: Rel,
    pub source_width: usize,
    pub on: Expr,
    pub clauses: Vec<MergeClausePlan>,
    pub returning: Vec<Expr>,
    pub returning_cols: Vec<OutCol>,
    /// Row-level security of the target.
    pub policies: super::rls::MergePolicies,
}

pub fn bind_merge(b: &Binder, m: &ir::Merge, outer: &Ctx) -> SqlResult<MergePlan> {
    crate::transition::check_target(&m.table)?;
    let _marks = b.marking_rows(true);
    match b.catalog.find_relation(&m.table)? {
        Some(Relation::View(v)) => {
            let vt = merge_view::resolve(b, m, v)?;
            let shown = Arc::clone(&vt.shown);
            let (mut plan, reads) = b.tracking_target_reads(shown.oid, || bind_actions(b, m, &shown, Some(&vt), outer))?;
            if vt.scan.is_none() {
                plan.policies = vt.as_owner(b, || b.rls_merge(&vt.table, reads, !m.returning.is_empty()))?;
            }
            plan.instead_of = vt.scan;
            plan.view = (!vt.view.levels.is_empty()).then_some(vt.view);
            return Ok(plan);
        }
        Some(Relation::Table(t)) if t.matview.is_some() => {
            return Err(SqlError::feature_not_supported(format!("cannot execute MERGE on relation \"{}\"", t.name))
                .with_detail("This operation is not supported for materialized views."));
        }
        _ => {}
    }
    let table = lookup_table(b, &m.table)?;
    let (mut plan, reads) = b.tracking_target_reads(table.oid, || bind_actions(b, m, &table, None, outer))?;
    plan.policies = b.rls_merge(&table, reads, !m.returning.is_empty())?;
    Ok(plan)
}

/// The plan without the target's policies. `table` is the relation the statement names, whose
/// columns its expressions read; `view` when that is a view, what it stands for.
fn bind_actions(b: &Binder, m: &ir::Merge, table: &Arc<TableDef>, view: Option<&ViewTarget>, outer: &Ctx) -> SqlResult<MergePlan> {
    let target = view.map_or(table, |v| &v.table);
    let only = view.map_or(m.only, |v| v.only);
    if view.is_none_or(|v| v.scan.is_none()) {
        b.lock_table_pruned(target, crate::lock_levels::ROW_EXCLUSIVE, only, None)?;
        if !only {
            b.lock_inherit_children(target, crate::lock_levels::ROW_EXCLUSIVE)?;
        }
    }
    let qualifier = m.alias.clone().unwrap_or_else(|| m.table.base().to_owned());
    let mut rules = b.bind_row_rules(target)?;
    let tscope = if view.is_some() { merge_view::shown_scope(table, &qualifier) } else { target_scope(table, &qualifier) };
    let tscope = stored_names::name_target(tscope, &m.table, table, table);
    let width = tscope.width();
    let empty = Level::new(Scope::default());
    let (source, sscope) = b.bind_from(std::slice::from_ref(&m.source), &outer.from_item(&[&empty]))?;
    let sscope = sscope.without_merged();
    let source_width = sscope.width();
    let mut cols = tscope.cols.clone();
    cols.extend(sscope.cols.iter().cloned());
    // `*` lists the source's columns first, as Postgres' namespace has them.
    let mut star: Vec<usize> = sscope.star.iter().map(|i| i + width).collect();
    star.extend(&tscope.star);
    let level = Level::new(Scope { cols, star });
    let ctx = outer.from_item(&[&level]);
    let on = b.bind_predicate(&m.on, "JOIN/ON", &ctx.with_clause(Clause::JoinOn))?;
    // Before the actions: a parameter gets its type from its first use.
    let (returning, returning_cols) = b.bind_returning(&m.returning, &ctx, table)?;
    let mut clauses = Vec::with_capacity(m.clauses.len());
    for c in &m.clauses {
        let condition = c.condition.as_ref().map(|e| b.bind_predicate(e, "WHEN", &ctx.with_clause(Clause::MergeWhen))).transpose()?;
        let action = match &c.action {
            ir::MergeAction::Delete => MergeActionPlan::Delete,
            ir::MergeAction::DoNothing => MergeActionPlan::DoNothing,
            ir::MergeAction::Update(assignments) => {
                let bound = bind_assignments(b, (&m.table, table), assignments, &ctx)?;
                MergeActionPlan::Update(match view {
                    Some(v) => target_assignments(b, v, bound)?,
                    None => bound,
                })
            }
            ir::MergeAction::Insert { columns, values, overriding_system_value } => {
                let slots: Vec<usize> = if columns.is_empty() {
                    // Without a column list, the values fill the leading columns.
                    let n = values.as_ref().map_or(usize::MAX, Vec::len);
                    table.live_columns().map(|(i, _)| i).take(n).collect()
                } else {
                    let mut out = Vec::new();
                    for c in columns {
                        let idx = stored_names::listed_slot(&m.table, table, c).ok_or_else(|| {
                            SqlError::undefined_column(&format!("\"{c}\" of relation \"{}\"", table.name))
                                .about(pgmem_types::ErrorRef::Target(c.clone()))
                        })?;
                        if out.contains(&idx) {
                            return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{c}\" specified more than once")));
                        }
                        out.push(idx);
                    }
                    out
                };
                // DEFAULT VALUES inserts no column of the statement's own.
                for &slot in slots.iter().filter(|_| values.is_some()) {
                    b.note_target_use(table.oid, i16::try_from(slot + 1).unwrap_or(i16::MAX), 'a');
                }
                let values = match values {
                    None => None,
                    Some(vals) => {
                        if vals.len() > slots.len() {
                            return Err(SqlError::syntax("INSERT has more expressions than target columns"));
                        }
                        if vals.len() < slots.len() {
                            return Err(SqlError::syntax("INSERT has more target columns than expressions"));
                        }
                        let vctx = ctx.with_clause(Clause::Values);
                        // The whole row is bound before a column gives a parameter its type.
                        let row = vals
                            .iter()
                            .map(|e| if matches!(e, ir::Expr::Default) { Ok(None) } else { b.bind_expr(e, &vctx).map(Some) })
                            .collect::<SqlResult<Vec<_>>>()?;
                        let mut bound = Vec::with_capacity(vals.len());
                        for (value, &slot) in row.into_iter().zip(&slots) {
                            let Some((x, t)) = value else {
                                bound.push(None);
                                continue;
                            };
                            let col = &table.columns[slot];
                            bound.push(Some(coerce_assignment(b, x, &t, &col.ty, col.typmod, &col.name)?));
                        }
                        Some(bound)
                    }
                };
                let slots = match view {
                    // Without values no column is the statement's own.
                    Some(_) if values.is_none() => Vec::new(),
                    Some(v) => target_slots(v, &slots)?,
                    None => slots,
                };
                MergeActionPlan::Insert { columns: slots, values, overriding_system_value: *overriding_system_value }
            }
        };
        clauses.push(MergeClausePlan { kind: c.kind, condition, action });
    }
    for clause in &clauses {
        match &clause.action {
            MergeActionPlan::Update(assignments) => check_updated(b, target, assignments)?,
            MergeActionPlan::Insert { columns, values: Some(values), overriding_system_value } => {
                let given = columns.iter().zip(values).filter(|(_, v)| v.is_some()).map(|(slot, _)| *slot);
                check_inserted(b, target, given, *overriding_system_value)?;
            }
            _ => {}
        }
    }
    if let Some(v) = view
        && clauses.iter().any(|c| matches!(c.action, MergeActionPlan::Insert { .. }))
    {
        b.default_through_views(&mut rules, &v.columns_by_view(), "merge into")?;
    }
    Ok(MergePlan {
        rules,
        instead_of: None,
        view: None,
        only,
        target_width: width,
        source,
        source_width,
        on,
        clauses,
        returning,
        returning_cols,
        policies: super::rls::MergePolicies::default(),
    })
}

/// The target's slots that view columns `slots` write, each once.
fn target_slots(view: &ViewTarget, slots: &[usize]) -> SqlResult<Vec<usize>> {
    let mut out: Vec<usize> = Vec::with_capacity(slots.len());
    for &slot in slots {
        let to = view.target_slot(slot)?;
        if out.contains(&to) {
            return Err(SqlError::syntax(format!("multiple assignments to same column \"{}\"", view.table.columns[to].name)));
        }
        out.push(to);
    }
    Ok(out)
}

/// The assignments to a view's columns as ones to the target's. DEFAULT is the view column's
/// ([`Binder::view_default`]).
fn target_assignments(b: &Binder, view: &ViewTarget, bound: Vec<(usize, Option<Expr>)>) -> SqlResult<Vec<(usize, Option<Expr>)>> {
    let slots = target_slots(view, &bound.iter().map(|(slot, _)| *slot).collect::<Vec<_>>())?;
    let mut out = Vec::with_capacity(bound.len());
    for (to, (shown, value)) in slots.into_iter().zip(bound) {
        let value = value.map_or_else(|| b.view_default(&view.shown.columns[shown]), Ok)?;
        out.push((to, Some(value)));
    }
    Ok(out)
}
