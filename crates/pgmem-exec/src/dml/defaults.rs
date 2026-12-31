//! Defaults that can never be stored. PostgreSQL's planner folds the constant ones of the columns a statement
//! gives no value (`eval_const_expressions`), so `DEFAULT 100000` of a `smallint` fails even when no row
//! is written.

use crate::bind::dml::{InsertPlan, InsertRows, RowRules, UpdatePlan};
use crate::bind::merge::{MergeActionPlan, MergePlan};
use crate::eval::{EvalCtx, eval};
use crate::plan::Expr;
use pgmem_types::{SqlResult, Type};

pub(super) fn check_insert(plan: &InsertPlan, ctx: &EvalCtx) -> SqlResult<()> {
    let given = |slot: usize| {
        let Some(n) = plan.columns.iter().position(|c| *c == slot) else { return false };
        match &plan.rows {
            InsertRows::Values(rows) => rows.iter().all(|r| r.get(n).is_some_and(Option::is_some)),
            InsertRows::Query(_) => true,
            InsertRows::DefaultValues => false,
        }
    };
    (0..plan.rules.defaults.len()).filter(|slot| !given(*slot)).try_for_each(|slot| check(&plan.rules, slot, ctx))?;
    let update = plan.on_conflict.as_ref().and_then(|c| c.update.as_ref());
    update.map_or(Ok(()), |u| check_assigned(&plan.rules, &u.assignments, ctx))
}

pub(super) fn check_update(plan: &UpdatePlan, ctx: &EvalCtx) -> SqlResult<()> {
    check_assigned(&plan.rules, &plan.assignments, ctx)
}

pub(super) fn check_merge(plan: &MergePlan, ctx: &EvalCtx) -> SqlResult<()> {
    plan.clauses.iter().try_for_each(|c| match &c.action {
        MergeActionPlan::Update(assignments) => check_assigned(&plan.rules, assignments, ctx),
        MergeActionPlan::Insert { columns, values, .. } => {
            let given = |slot: usize| {
                let n = columns.iter().position(|c| *c == slot);
                values.as_ref().zip(n).is_some_and(|(v, n)| v.get(n).is_some_and(Option::is_some))
            };
            (0..plan.rules.defaults.len()).filter(|slot| !given(*slot)).try_for_each(|slot| check(&plan.rules, slot, ctx))
        }
        MergeActionPlan::Delete | MergeActionPlan::DoNothing => Ok(()),
    })
}

/// The columns `COPY table (columns)` without rows gives no value.
pub(crate) fn check_others(rules: &RowRules, columns: &[&str], ctx: &EvalCtx) -> SqlResult<()> {
    let others = rules.table.live_columns().filter(|(_, c)| !columns.contains(&c.name.as_str()));
    others.map(|(slot, _)| slot).try_for_each(|slot| check(rules, slot, ctx))
}

fn check_assigned(rules: &RowRules, assignments: &[(usize, Option<Expr>)], ctx: &EvalCtx) -> SqlResult<()> {
    assignments.iter().filter(|(_, e)| e.is_none()).try_for_each(|(slot, _)| check(rules, *slot, ctx))
}

fn check(rules: &RowRules, slot: usize, ctx: &EvalCtx) -> SqlResult<()> {
    match rules.defaults.get(slot) {
        Some(Some(e)) => check_constant(e, ctx),
        _ => Ok(()),
    }
}

/// Evaluates the parts of `e` the planner folds.
pub(crate) fn check_constant(e: &Expr, ctx: &EvalCtx) -> SqlResult<()> {
    match e {
        Expr::Const(_) => Ok(()),
        _ if is_constant(e) => eval(e, &[], ctx).map(drop),
        // Which of their parts are ever computed depends on the others.
        Expr::Case { .. } | Expr::Coalesce(_) | Expr::And(_) | Expr::Or(_) => Ok(()),
        _ => e.children().into_iter().try_for_each(|c| check_constant(c, ctx)),
    }
}

/// Whether `e` is made of constants and immutable builtins only.
fn is_constant(e: &Expr) -> bool {
    let mut constant = true;
    e.walk(&mut |x| {
        constant &= match x {
            Expr::Call { func, .. } => crate::funcs::is_immutable(func),
            Expr::Cast { to, .. } => is_immutable_cast(to),
            Expr::Const(_) | Expr::And(_) | Expr::Or(_) | Expr::Not(_) | Expr::IsNull { .. } | Expr::IsDistinct { .. } => true,
            Expr::Case { .. } | Expr::Coalesce(_) | Expr::MinMax { .. } | Expr::NullIf(..) | Expr::Array { .. } => true,
            _ => false,
        };
    });
    constant
}

/// Whether every conversion to `to` is immutable: not those that read the time zone, `DateStyle` or the catalog, nor
/// one to a domain, whose constraints are checked when a row is made.
fn is_immutable_cast(to: &Type) -> bool {
    use Type::{Array, Bit, Bool, Bpchar, Float4, Float8, Int2, Int4, Int8, Numeric, Text, Uuid, VarBit, Varchar};
    match to {
        Array(element) => is_immutable_cast(element),
        to => matches!(to, Bit | Bool | Bpchar | Float4 | Float8 | Int2 | Int4 | Int8 | Numeric | Text | Uuid | VarBit | Varchar),
    }
}
