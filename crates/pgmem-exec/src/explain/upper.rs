//! What a SELECT does with the rows of its scan: aggregates without GROUP BY, ORDER BY, row locks
//! and LIMIT, where PostgreSQL has one way to do it. An index that could give the order or serve
//! the aggregate leaves the choice to its costs, and GROUP BY and DISTINCT sort or hash by cost:
//! `None` then.

use super::{Context, Node, Plan, Scans, Target};
use crate::bind::expr::USER_FUNCTION;
use crate::deparse::quote_ident;
use crate::plan::{self, AggCall, AggKind};
use pgmem_catalog::GeneratedKind;
use pgmem_ir::{self as ir, Expr, Literal};
use pgmem_types::{Type, Value};
use std::fmt::Write;

/// The nodes above the scan, which `Upper::over` puts there from the inside out.
pub(super) struct Upper {
    aggregate: bool,
    /// The texts of `Sort Key`; empty when nothing is left to sort by.
    sort: Vec<String>,
    /// The slots of all columns ORDER BY names.
    pub(super) sorted: Vec<usize>,
    lock: bool,
    /// The rows LIMIT skips and keeps, where it does something.
    limit: Option<(usize, Option<usize>)>,
}

impl Upper {
    /// The nodes `q` needs over `scans`; `aggs`: its aggregates, if it has any.
    pub(super) fn of(
        q: &ir::Query,
        s: &ir::Select,
        aggs: Option<&[AggCall]>,
        target: &Target,
        scans: &Scans,
        cx: &Context,
    ) -> Option<Upper> {
        if aggs.is_some_and(|aggs| !q.order_by.is_empty() || !plain_aggregates(aggs, scans)) {
            return None;
        }
        let limited = limited(q.limit.as_ref(), false, cx)? | limited(q.offset.as_ref(), true, cx)?;
        let limit = limited.then(|| (rows(q.offset.as_ref(), cx).unwrap_or(0), rows(q.limit.as_ref(), cx)));
        let (sort, sorted) =
            if q.order_by.is_empty() { Default::default() } else { sort_keys(&q.order_by, &s.projection, target, scans, cx)? };
        Some(Upper { aggregate: aggs.is_some(), sort, sorted, lock: !q.locking.is_empty(), limit })
    }

    /// `output`: what a node returns with VERBOSE, and whether a node below it computed that.
    pub(super) fn over(self, scan: Plan, output: &dyn Fn(bool) -> Vec<String>, cx: &Context) -> Plan {
        let mut plan = scan;
        let mut add = |needed: bool, node: Node| {
            if needed {
                let below = std::mem::replace(&mut plan, Plan::unknown());
                let computed = !matches!(node, Node::Aggregate);
                plan = Plan { output: output(computed), ..Plan::over(node, vec![below]) };
            }
        };
        add(self.aggregate, Node::Aggregate);
        add(!self.sort.is_empty(), Node::Sort { keys: self.sort, disabled: !cx.sort });
        add(self.lock, Node::LockRows);
        let (offset, count) = self.limit.unwrap_or_default();
        add(self.limit.is_some(), Node::Limit { offset, count });
        plan
    }
}

/// `limit_needed`: a LIMIT of NULL and an OFFSET of 0 or NULL do nothing, unless they are
/// parameters of a generic plan. `None` for an expression.
fn limited(count: Option<&Expr>, offset: bool, cx: &Context) -> Option<bool> {
    match count {
        None | Some(Expr::Literal(Literal::Null)) => Some(false),
        Some(Expr::Literal(Literal::Integer(n))) => Some(!offset || n.bytes().any(|b| b != b'0')),
        Some(Expr::Param(_)) if cx.generic => Some(true),
        Some(Expr::Param(n)) => match cx.values.get(n.checked_sub(1)?)? {
            Value::Null => Some(false),
            Value::Int2(0) | Value::Int4(0) | Value::Int8(0) => Some(!offset),
            Value::Int2(_) | Value::Int4(_) | Value::Int8(_) => Some(true),
            _ => None,
        },
        Some(_) => None,
    }
}

/// The number of rows a LIMIT or OFFSET that `limited` knows stands for; `None` for NULL.
fn rows(count: Option<&Expr>, cx: &Context) -> Option<usize> {
    match count? {
        Expr::Literal(Literal::Integer(n)) => Some(n.parse().unwrap_or(usize::MAX)),
        Expr::Param(n) => {
            let n = cx.values.get(n.checked_sub(1)?)?.as_i64()?;
            // (The statement fails on a negative one.)
            Some(usize::try_from(n).unwrap_or(0))
        }
        _ => None,
    }
}

/// Whether the aggregates are computed by one `Aggregate` over the scan: none sorts its input,
/// and neither `min(k)` from the first row in order (`preprocess_minmax_aggregates`) nor an
/// index-only scan is another way.
fn plain_aggregates(aggs: &[AggCall], scans: &Scans) -> bool {
    // Those with an `aggsortop`.
    let first = |a: &AggCall| matches!(a.kind, AggKind::Min | AggKind::Max | AggKind::BoolAnd | AggKind::BoolOr | AggKind::User);
    let index_only = scans.read.iter().any(|(table, quals)| {
        let included = |slot: &usize| table.columns.get(*slot).is_some_and(|c| quals.mention(&c.name));
        !table.indexes.is_empty()
            && (quals.is_empty() || aggs.iter().any(first) || table.indexes.iter().any(|i| i.include.iter().any(included)))
    });
    // Rows that a condition makes equal are in order without a sort, and so are those of a constant.
    let in_order = aggs.iter().all(first) && (scans.quals.equates() || aggs.iter().all(of_constant));
    !index_only && !in_order && aggs.iter().all(|a| !a.distinct && a.order_by.is_empty() && a.levels_up == 0)
}

/// Whether the aggregate is of values without a column that PostgreSQL may take for constants
/// (`can_minmax_aggs`): it has no FILTER, and none is a row or calls a function like `now()` or `random()`.
fn of_constant(a: &AggCall) -> bool {
    let row = matches!(a.arg_ty.base(), Type::Record | Type::Composite(_));
    a.filter.is_none() && !row && a.args.iter().all(|e| e.is_constant() && !stays_mutable(e))
}

/// Whether `e` has a call like `now()` or `random()` that folding cannot drop. One that it may drop, as in an
/// arm of a CASE, in AND or OR, or next to what may be NULL, does not count, nor does another function that is
/// not immutable.
fn stays_mutable(e: &plan::Expr) -> bool {
    use plan::Expr::{Array, Call, Case, Cast, Coalesce, IsNull, MinMax, Not};
    match e {
        Call { func, args } if args.is_empty() => !crate::funcs::is_immutable(func),
        // (A user's function may be replaced by a body that does not read the argument.)
        Call { func, args } => {
            func.name != USER_FUNCTION && args.iter().any(stays_mutable) && args.iter().all(|a| never_null(a) || stays_mutable(a))
        }
        Cast { expr, .. } | Not(expr) | IsNull { expr, .. } => stays_mutable(expr),
        Array { items: args, .. } | MinMax { args, .. } => args.iter().any(stays_mutable),
        // What is evaluated first stays unless it is a constant; it may make folding drop the rest.
        Coalesce(args) => args.first().is_some_and(stays_mutable),
        Case { operand: None, whens, .. } => whens.first().is_some_and(|(condition, _)| stays_mutable(condition)),
        _ => false,
    }
}

/// Whether `e` is a constant as written, and not NULL.
fn never_null(e: &plan::Expr) -> bool {
    match e {
        plan::Expr::Const(v) => !v.is_null(),
        plan::Expr::Cast { expr, .. } => never_null(expr),
        _ => false,
    }
}

/// The keys left to sort by: columns only, and only columns and constants in the select list
/// (PostgreSQL may compute anything else after the sort, in a node of its own).
/// With them, the slots of all columns in `order_by`.
fn sort_keys(
    order_by: &[ir::OrderByExpr],
    projection: &[ir::SelectItem],
    target: &Target,
    scans: &Scans,
    cx: &Context,
) -> Option<(Vec<String>, Vec<usize>)> {
    let table = &target.table;
    if table.live_columns().any(|(_, c)| c.generated.is_some() && c.generated_kind == GeneratedKind::Virtual) {
        return None;
    }
    let outputs = outputs(projection, target)?;
    let qualifier = if scans.prefixed? || cx.verbose { format!("{}.", quote_ident(&target.alias)) } else { String::new() };
    let mut seen = Vec::new();
    let mut sorted = Vec::new();
    let mut keys = Vec::new();
    for o in order_by {
        let slot = match &o.expr {
            Expr::Literal(Literal::Integer(n)) => outputs.get(n.parse::<usize>().ok()?.checked_sub(1)?)?.1?,
            // A name is first one of the select list.
            Expr::Column(parts) => match outputs.iter().find(|(name, _)| parts.len() == 1 && *name == parts.first().map(String::as_str)) {
                Some((_, slot)) => (*slot)?,
                None => target.column(parts)?,
            },
            _ => return None,
        };
        let column = table.columns.get(slot)?;
        // A collation other than the database's is part of the key's text.
        if o.using.is_some() || column.collation.is_some() || matches!(column.ty, Type::Name | Type::Domain(_)) {
            return None;
        }
        sorted.push(slot);
        if seen.contains(&slot) || scans.quals.pinned(&column.name)? {
            continue;
        }
        seen.push(slot);
        if keys.is_empty() && scans.read.iter().any(|(t, _)| indexed(t, &column.name)) {
            return None;
        }
        let mut key = format!("{qualifier}{}", quote_ident(&column.name));
        if o.desc {
            key.push_str(" DESC");
        }
        if let Some(first) = o.nulls_first.filter(|first| *first != o.desc) {
            let _ = write!(key, " NULLS {}", if first { "FIRST" } else { "LAST" });
        }
        keys.push(key);
    }
    Some((keys, sorted))
}

/// Whether an index of the table might return its rows in the order of the column.
fn indexed(table: &pgmem_catalog::TableDef, column: &str) -> bool {
    let is_column = |slot: &usize| table.columns.get(*slot).is_some_and(|c| c.name == column);
    table.indexes.iter().any(|i| !i.exprs.is_empty() || i.predicate.is_some() || i.columns.iter().any(is_column))
}

/// The select list: the name of each column and its slot in the table (none for a constant).
/// `None` when it has an expression.
fn outputs<'a>(projection: &'a [ir::SelectItem], target: &'a Target) -> Option<Vec<(Option<&'a str>, Option<usize>)>> {
    let mut out = Vec::new();
    for item in projection {
        match item {
            ir::SelectItem::Wildcard | ir::SelectItem::QualifiedWildcard(_) => {
                out.extend(target.table.live_columns().map(|(slot, c)| (Some(c.name.as_str()), Some(slot))));
            }
            ir::SelectItem::Expr { expr: Expr::Column(parts), alias } => {
                out.push((alias.as_ref().or(parts.last()).map(String::as_str), Some(target.column(parts)?)));
            }
            ir::SelectItem::Expr { expr: Expr::Literal(_) | Expr::Param(_), alias } => out.push((alias.as_deref(), None)),
            ir::SelectItem::Expr { .. } | ir::SelectItem::FieldStar(_) => return None,
        }
    }
    Some(out)
}
