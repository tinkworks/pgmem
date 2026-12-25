//! MERGE planning: every expression is bound over the target row (with its system columns)
//! followed by the source row.

use super::dml::{RowRules, bind_assignments, lookup_table, target_scope};
use super::{Binder, Clause, Ctx, Level, Scope, coerce_assignment};
use crate::plan::{Expr, OutCol, Rel};
use pgmem_catalog::TableDef;
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, code};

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
    pub rules: RowRules,
    /// `ONLY`: the target's inheritance children are not merged into.
    pub only: bool,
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
    let table = lookup_table(b, &m.table)?;
    let (mut plan, reads) = b.tracking_target_reads(table.oid, || bind_actions(b, m, &table, outer))?;
    plan.policies = b.rls_merge(&table, reads, !m.returning.is_empty())?;
    Ok(plan)
}

/// The plan without the target's policies.
fn bind_actions(b: &Binder, m: &ir::Merge, table: &std::sync::Arc<TableDef>, outer: &Ctx) -> SqlResult<MergePlan> {
    b.lock_table_and_indexes(table, crate::lock_levels::ROW_EXCLUSIVE)?;
    if !m.only {
        b.lock_inherit_children(table, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    let qualifier = m.alias.clone().unwrap_or_else(|| table.name.clone());
    let rules = b.bind_row_rules(table)?;
    let tscope = target_scope(table, &qualifier);
    let width = tscope.width();
    let empty = Level::new(Scope::default());
    let (source, sscope) = b.bind_from(std::slice::from_ref(&m.source), &outer.from_item(&[&empty]))?;
    let source_width = sscope.width();
    let mut cols = tscope.cols.clone();
    cols.extend(sscope.cols.iter().cloned());
    let mut star = tscope.star.clone();
    star.extend(sscope.star.iter().map(|i| i + width));
    let level = Level::new(Scope { cols, star });
    let ctx = outer.from_item(&[&level]);
    let on = b.bind_predicate(&m.on, "JOIN/ON", &ctx.with_clause(Clause::JoinOn))?;
    let mut clauses = Vec::with_capacity(m.clauses.len());
    for c in &m.clauses {
        let condition = c.condition.as_ref().map(|e| b.bind_predicate(e, "WHEN", &ctx.with_clause(Clause::Where))).transpose()?;
        let action = match &c.action {
            ir::MergeAction::Delete => MergeActionPlan::Delete,
            ir::MergeAction::DoNothing => MergeActionPlan::DoNothing,
            ir::MergeAction::Update(assignments) => MergeActionPlan::Update(bind_assignments(b, table, assignments, &ctx)?),
            ir::MergeAction::Insert { columns, values, overriding_system_value } => {
                let slots: Vec<usize> = if columns.is_empty() {
                    // Without a column list, the values fill the leading columns.
                    let n = values.as_ref().map_or(usize::MAX, Vec::len);
                    table.live_columns().map(|(i, _)| i).take(n).collect()
                } else {
                    let mut out = Vec::new();
                    for c in columns {
                        let idx = table
                            .column_index(c)
                            .ok_or_else(|| SqlError::undefined_column(&format!("\"{c}\" of relation \"{}\"", table.name)))?;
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
                        let mut bound = Vec::with_capacity(vals.len());
                        for (e, &slot) in vals.iter().zip(&slots) {
                            if matches!(e, ir::Expr::Default) {
                                bound.push(None);
                                continue;
                            }
                            let col = &table.columns[slot];
                            let (x, t) = b.bind_expr(e, &vctx)?;
                            bound.push(Some(coerce_assignment(b, x, &t, &col.ty, col.typmod, &col.name)?));
                        }
                        Some(bound)
                    }
                };
                MergeActionPlan::Insert { columns: slots, values, overriding_system_value: *overriding_system_value }
            }
        };
        clauses.push(MergeClausePlan { kind: c.kind, condition, action });
    }
    let (returning, returning_cols) = b.bind_returning(&m.returning, &ctx, table)?;
    Ok(MergePlan {
        rules,
        only: m.only,
        source,
        source_width,
        on,
        clauses,
        returning,
        returning_cols,
        policies: super::rls::MergePolicies::default(),
    })
}
