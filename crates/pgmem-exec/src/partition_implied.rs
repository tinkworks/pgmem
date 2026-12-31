//! Whether the constraints of a table show that all its rows belong in a partition, so `ATTACH PARTITION`
//! need not read them (`PartConstraintImpliedByRelConstraint`): the documented way to attach a large table
//! without a scan. PostgreSQL proves more than this does, which knows keys of one column, compared with
//! constants. Where it cannot tell, the rows are read.

use crate::bind::{Binder, Ctx, Level, Scope};
use crate::eval::{EvalCtx, eval};
use crate::partition::KeyOrder;
use crate::row_checks::conjuncts;
use pgmem_catalog::{ColumnDef, ConstraintKind, PartitionBound, PartitionKey, PartitionKeyPart, RangeDatum, TableDef};
use pgmem_ir::Expr;
use pgmem_types::{SqlResult, Value};
use std::cmp::Ordering;

/// What the CHECK constraints say of the key column.
#[derive(Default)]
struct Known {
    not_null: bool,
    /// `column op constant`.
    compared: Vec<(String, Value)>,
    /// `column IN (constants)`.
    listed: Vec<Vec<Value>>,
}

pub(crate) fn implied(
    b: &Binder,
    (parent, key): (&TableDef, &PartitionKey),
    bound: &PartitionBound,
    part: &TableDef,
    ctx: &EvalCtx,
) -> SqlResult<bool> {
    let [PartitionKeyPart::Column(slot)] = key.parts.as_slice() else { return Ok(false) };
    let name = &parent.columns[*slot].name;
    let Some((_, column)) = part.live_columns().find(|(_, c)| c.name == *name) else { return Ok(false) };
    let mut known = Known { not_null: column.not_null && column.not_null_validated, ..Known::default() };
    for con in part.constraints.iter().filter(|c| c.validated) {
        if let ConstraintKind::Check { expr } = &con.kind {
            conjuncts(expr).into_iter().for_each(|e| known.learn(e, column, b, ctx));
        }
    }
    let order = KeyOrder::of(b, parent, key)?;
    let cmp = |a: &Value, b: &Value| order.cmp_bounds(&[RangeDatum::Value(a.clone())], &[RangeDatum::Value(b.clone())]);
    Ok(match bound {
        PartitionBound::Range { from, to } => {
            let above = |lo: &Value| known.compared.iter().any(|(op, v)| matches!(op.as_str(), ">=" | ">" | "=") && cmp(v, lo).is_ge());
            let below = |hi: &Value| {
                known.compared.iter().any(|(op, v)| match op.as_str() {
                    "<" => cmp(v, hi).is_le(),
                    "<=" | "=" => cmp(v, hi).is_lt(),
                    _ => false,
                })
            };
            let from = match from.first() {
                Some(RangeDatum::Value(lo)) => above(lo),
                Some(RangeDatum::MinValue) => true,
                _ => false,
            };
            let to = match to.first() {
                Some(RangeDatum::Value(hi)) => below(hi),
                Some(RangeDatum::MaxValue) => true,
                _ => false,
            };
            known.not_null && from && to
        }
        PartitionBound::List(values) => {
            let taken = |v: &Value| values.iter().any(|o| !o.is_null() && cmp(v, o) == Ordering::Equal);
            let equal = known.compared.iter().any(|(op, v)| op == "=" && taken(v));
            (known.not_null || values.iter().any(Value::is_null)) && (equal || known.listed.iter().any(|l| l.iter().all(taken)))
        }
        PartitionBound::Default | PartitionBound::Hash { .. } => false,
    })
}

impl Known {
    fn learn(&mut self, e: &Expr, column: &ColumnDef, b: &Binder, ctx: &EvalCtx) {
        let is_column = |e: &Expr| matches!(e, Expr::Column(c) if c.last() == Some(&column.name));
        let value = |e: &Expr| constant(e, column, b, ctx);
        match e {
            Expr::IsNull { expr, negated: true } if is_column(expr) => self.not_null = true,
            Expr::Binary { op, left, right } if is_column(left) => self.compared.extend(value(right).map(|v| (op.as_str().to_owned(), v))),
            Expr::Binary { op, left, right } if is_column(right) => {
                let turned = match op.as_str() {
                    "<" => ">",
                    "<=" => ">=",
                    ">" => "<",
                    ">=" => "<=",
                    other => other,
                };
                self.compared.extend(value(left).map(|v| (turned.to_owned(), v)));
            }
            Expr::Between { expr, low, high, negated: false, symmetric: false } if is_column(expr) => {
                self.compared.extend(value(low).map(|v| (">=".to_owned(), v)));
                self.compared.extend(value(high).map(|v| ("<=".to_owned(), v)));
            }
            Expr::InList { expr, list, negated: false } if is_column(expr) => {
                self.listed.extend(list.iter().map(value).collect::<Option<Vec<_>>>());
            }
            _ => {}
        }
    }
}

/// The value of a constant that is one of the column's type; None for anything else.
fn constant(e: &Expr, column: &ColumnDef, b: &Binder, ctx: &EvalCtx) -> Option<Value> {
    fn fixed(e: &Expr) -> bool {
        match e {
            Expr::Literal(_) | Expr::TypedString { .. } => true,
            Expr::Cast { expr, .. } | Expr::Unary { expr, .. } => fixed(expr),
            _ => false,
        }
    }
    if !fixed(e) {
        return None;
    }
    let level = Level::new(Scope::default());
    let (bound, ty) = b.bind_expr(e, &Ctx::new(&level)).ok()?;
    let v = eval(&bound, &[], ctx).ok().filter(|v| !v.is_null())?;
    if ty == column.ty.base() {
        return Some(v);
    }
    // An untyped literal, or a number of another width. One that rounds says something else.
    let cast = crate::cast::cast_value_ctx(v.clone(), &column.ty.base(), -1, false).ok()?;
    let same = ty == pgmem_types::Type::Unknown || pgmem_types::compare_values(&cast, &v).is_ok_and(Ordering::is_eq);
    same.then_some(cast)
}
