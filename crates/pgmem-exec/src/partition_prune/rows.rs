//! Comparisons of two rows as PostgreSQL's parser makes them, before the planner sees them
//! (`make_row_comparison_op`): the `=` of two rows is the AND of `=` on their fields, `<>` the OR of
//! `<>`, and `IN` and `NOT IN` compare with one row after the other (`transformAExprIn`). Rows of
//! several fields under `<`, `<=`, `>` and `>=` stay whole (`RowCompareExpr`), which prunes nothing.

use super::casts::type_name;
use super::steps::Op;
use pgmem_ir::{Expr, OperatorName};
use pgmem_types::Type;

/// Splits the row comparisons in `e`. What is split stays as it is when this runs again.
pub(crate) fn split_rows(e: &mut Expr) {
    e.walk_mut(&mut |x| {
        let split = match x {
            Expr::Binary { op, left, right } => compare(op, left, right),
            Expr::InList { expr, list, negated } if matches!(**expr, Expr::Row(_)) => {
                let op = if *negated { "<>" } else { "=" }.into();
                let rows: Option<Vec<Expr>> = list.iter().map(|item| compare(&op, expr, item)).collect();
                rows.and_then(|rows| joined(rows, *negated))
            }
            _ => None,
        };
        if let Some(split) = split {
            *x = split;
        }
    });
}

/// `left op right` by its fields; None when it is no comparison of two rows, or stays whole.
fn compare(op: &OperatorName, left: &Expr, right: &Expr) -> Option<Expr> {
    let (Expr::Row(l), Expr::Row(r)) = (left, right) else { return None };
    let by_field = matches!(Op::parse(op)?, Op::Eq | Op::Ne);
    if l.len() != r.len() || (l.len() > 1 && !by_field) {
        return None;
    }
    let fields = l.iter().zip(r).map(|(l, r)| {
        let (l, r) = match (l, r) {
            (Expr::Row(_), Expr::Row(_)) => (record(l), record(r)),
            _ => (l.clone(), r.clone()),
        };
        Expr::Binary { op: op.clone(), left: Box::new(l), right: Box::new(r) }
    });
    joined(fields.collect(), Op::parse(op)? != Op::Ne)
}

/// A row that is a field of another is compared as one value (`record_eq`), not by its own fields.
fn record(row: &Expr) -> Expr {
    Expr::Cast { expr: Box::new(row.clone()), ty: type_name(&Type::Record) }
}

/// The AND (`and`) or OR of `conditions`, None without any: as deep as the logarithm of their number,
/// as the parser lowers a long run of them, since what reads the tree recurses once per level.
pub(super) fn joined(mut conditions: Vec<Expr>, and: bool) -> Option<Expr> {
    while conditions.len() > 1 {
        let mut next = Vec::with_capacity(conditions.len().div_ceil(2));
        let mut rest = conditions.into_iter();
        while let Some(a) = rest.next() {
            next.push(match rest.next() {
                Some(b) if and => Expr::And(Box::new(a), Box::new(b)),
                Some(b) => Expr::Or(Box::new(a), Box::new(b)),
                None => a,
            });
        }
        conditions = next;
    }
    conditions.pop()
}
