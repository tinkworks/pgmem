//! Rewrites of expressions together with the plans of their subqueries, which see the
//! enclosing query's row through outer references (`Expr::Outer`): an aggregate of an
//! enclosing level bound inside a subquery, and the outer references of a grouped query's
//! subqueries, which must read the grouped row.

use crate::plan::{AggCall, CtePlan, Expr, FrameBound, Func, Rel, SortKey, SubqueryKind, WinCall};
use pgmem_types::SqlResult;

/// Called on each node with its subquery nesting depth (0 for the expression itself, 1 inside
/// one of its subqueries' plans, ...): `Some` replaces the node, `None` descends into it.
pub(crate) type Visit<'a> = dyn FnMut(&Expr, usize) -> SqlResult<Option<Expr>> + 'a;

/// Rewrites `e` and every expression of the subquery plans it holds.
pub(crate) fn rewrite_expr(e: Expr, k: usize, f: &mut Visit) -> SqlResult<Expr> {
    if let Some(r) = f(&e, k)? {
        return Ok(r);
    }
    Ok(match e {
        Expr::Subquery { id, names, plan, kind, correlated } => {
            let kind = match kind {
                SubqueryKind::Quantified { probe, cmp, all } => {
                    SubqueryKind::Quantified { probe: Box::new(rewrite_expr(*probe, k, f)?), cmp, all }
                }
                other => other,
            };
            Expr::Subquery { id, names, plan: Box::new(rewrite_rel(*plan, k + 1, f)?), kind, correlated }
        }
        // An aggregate of an enclosing level has its arguments in that level's terms.
        Expr::AggCall(a) if a.levels_up == 0 => Expr::AggCall(Box::new(rewrite_agg(*a, k, f)?)),
        Expr::WindowCall(w) => Expr::WindowCall(Box::new(rewrite_win(*w, k, f)?)),
        other => super::select::map_children(other, &mut |c| rewrite_expr(c, k, f))?,
    })
}

fn exprs(v: Vec<Expr>, k: usize, f: &mut Visit) -> SqlResult<Vec<Expr>> {
    v.into_iter().map(|e| rewrite_expr(e, k, f)).collect()
}

fn opt(e: Option<Expr>, k: usize, f: &mut Visit) -> SqlResult<Option<Expr>> {
    e.map(|e| rewrite_expr(e, k, f)).transpose()
}

fn keys(v: Vec<SortKey>, k: usize, f: &mut Visit) -> SqlResult<Vec<SortKey>> {
    v.into_iter().map(|s| Ok(SortKey { expr: rewrite_expr(s.expr, k, f)?, ..s })).collect()
}

pub(crate) fn rewrite_agg(mut a: AggCall, k: usize, f: &mut Visit) -> SqlResult<AggCall> {
    a.args = exprs(a.args, k, f)?;
    a.filter = opt(a.filter, k, f)?;
    a.order_by = keys(a.order_by, k, f)?;
    Ok(a)
}

fn rewrite_win(mut w: WinCall, k: usize, f: &mut Visit) -> SqlResult<WinCall> {
    w.args = exprs(w.args, k, f)?;
    w.partition_by = exprs(w.partition_by, k, f)?;
    w.order_by = keys(w.order_by, k, f)?;
    w.agg = w.agg.map(|a| rewrite_agg(a, k, f)).transpose()?;
    let bound = |b: FrameBound, f: &mut Visit| -> SqlResult<FrameBound> {
        Ok(match b {
            FrameBound::Preceding(e) => FrameBound::Preceding(rewrite_expr(e, k, f)?),
            FrameBound::Following(e) => FrameBound::Following(rewrite_expr(e, k, f)?),
            other => other,
        })
    };
    w.frame.start = bound(w.frame.start, f)?;
    w.frame.end = bound(w.frame.end, f)?;
    w.frame.range_offsets = exprs(w.frame.range_offsets, k, f)?;
    w.frame.range_key = opt(w.frame.range_key, k, f)?;
    Ok(w)
}

/// Rewrites every expression of a plan whose rows are evaluated at nesting depth `k` (the
/// right side of a lateral join sees its left row as one more enclosing level).
pub(crate) fn rewrite_rel(rel: Rel, k: usize, f: &mut Visit) -> SqlResult<Rel> {
    let b = |r: Box<Rel>, k: usize, f: &mut Visit| -> SqlResult<Box<Rel>> { Ok(Box::new(rewrite_rel(*r, k, f)?)) };
    Ok(match rel {
        leaf @ (Rel::Virtual { .. } | Rel::Scan { .. } | Rel::CteScan { .. }) => leaf,
        Rel::Values { rows } => Rel::Values { rows: rows.into_iter().map(|r| exprs(r, k, f)).collect::<SqlResult<_>>()? },
        Rel::ProjectSet { input, width, srfs } => Rel::ProjectSet {
            input: b(input, k, f)?,
            width,
            srfs: srfs.into_iter().map(|(s, args, n)| Ok((s, exprs(args, k, f)?, n))).collect::<SqlResult<_>>()?,
        },
        Rel::FuncScan { srf, args, json_defaults, ordinality } => {
            Rel::FuncScan { srf, args: exprs(args, k, f)?, json_defaults: exprs(json_defaults, k, f)?, ordinality }
        }
        Rel::Filter { input, pred } => Rel::Filter { input: b(input, k, f)?, pred: rewrite_expr(pred, k, f)? },
        Rel::Barrier { input } => Rel::Barrier { input: b(input, k, f)? },
        Rel::Project { input, exprs: es } => Rel::Project { input: b(input, k, f)?, exprs: exprs(es, k, f)? },
        Rel::Join { kind, left, right, on, lateral, left_width, right_width } => Rel::Join {
            kind,
            left: b(left, k, f)?,
            right: b(right, if lateral { k + 1 } else { k }, f)?,
            on: opt(on, k, f)?,
            lateral,
            left_width,
            right_width,
        },
        Rel::Aggregate { input, group, padded, aggs, sets } => Rel::Aggregate {
            input: b(input, k, f)?,
            group: exprs(group, k, f)?,
            padded,
            aggs: aggs.into_iter().map(|a| rewrite_agg(a, k, f)).collect::<SqlResult<_>>()?,
            sets,
        },
        Rel::Window { input, width, calls } => {
            Rel::Window { input: b(input, k, f)?, width, calls: calls.into_iter().map(|w| rewrite_win(w, k, f)).collect::<SqlResult<_>>()? }
        }
        Rel::Sort { input, keys: ks } => Rel::Sort { input: b(input, k, f)?, keys: keys(ks, k, f)? },
        Rel::Limit { input, limit, offset, ties } => Rel::Limit {
            input: b(input, k, f)?,
            limit: opt(limit, k, f)?,
            offset: opt(offset, k, f)?,
            ties: ties.map(|t| keys(t, k, f)).transpose()?,
        },
        Rel::Distinct { input, on, padded } => {
            Rel::Distinct { input: b(input, k, f)?, on: on.map(|o| exprs(o, k, f)).transpose()?, padded }
        }
        Rel::SetOp { op, all, left, right, padded } => Rel::SetOp { op, all, left: b(left, k, f)?, right: b(right, k, f)?, padded },
        Rel::LockRows { input, targets, limit, offset, visible } => {
            Rel::LockRows { input: b(input, k, f)?, targets, limit: opt(limit, k, f)?, offset: opt(offset, k, f)?, visible }
        }
        Rel::With { ctes, body } => Rel::With {
            ctes: ctes
                .into_iter()
                .map(|c| {
                    Ok(CtePlan {
                        id: c.id,
                        materialized: c.materialized,
                        padded: c.padded,
                        plan: rewrite_rel(c.plan, k, f)?,
                        recursive: c.recursive.map(|(r, all)| Ok::<_, pgmem_types::SqlError>((rewrite_rel(r, k, f)?, all))).transpose()?,
                    })
                })
                .collect::<SqlResult<_>>()?,
            body: b(body, k, f)?,
        },
    })
}

/// The query level an aggregate call belongs to, counted out from where it appears: the
/// nearest level its arguments, FILTER and ORDER BY reference (0 when they reference none).
pub(crate) fn agg_level(a: &AggCall) -> usize {
    // The visitor never fails.
    nearest_level(|note| drop(rewrite_agg(a.clone(), 0, note)))
}

/// Likewise the level of `GROUPING(args)`.
pub(crate) fn grouping_level(args: &[Expr]) -> usize {
    nearest_level(|note| drop(exprs(args.to_vec(), 0, note)))
}

/// The nearest level the expressions `visit` hands its visitor reference (0 when none).
fn nearest_level(visit: impl FnOnce(&mut Visit)) -> usize {
    let mut level: Option<usize> = None;
    let mut note = |e: &Expr, k: usize| -> SqlResult<Option<Expr>> {
        let at = match e {
            Expr::Col(_) if k == 0 => Some(0),
            Expr::Outer { depth, .. } if *depth >= k => Some(depth - k),
            _ => None,
        };
        if let Some(at) = at {
            level = Some(level.map_or(at, |l: usize| l.min(at)));
        }
        Ok(None)
    };
    visit(&mut note);
    level.unwrap_or(0)
}

/// Whether `a` and `b` are one aggregate, computed once (see [`same_subqueries`]).
pub(crate) fn same_agg(a: &AggCall, b: &AggCall) -> bool {
    let subqueries = |a: &AggCall| subqueries(|f| rewrite_agg(a.clone(), 0, f).map(drop));
    a == b && same_subqueries(&subqueries(a), &subqueries(b))
}

/// Likewise two window calls.
pub(crate) fn same_window(a: &WinCall, b: &WinCall) -> bool {
    let subqueries = |w: &WinCall| subqueries(|f| rewrite_win(w.clone(), 0, f).map(drop));
    a == b && same_subqueries(&subqueries(a), &subqueries(b))
}

/// Likewise two set-returning calls.
pub(crate) fn same_srf(a: &Expr, b: &Expr) -> bool {
    let subqueries = |e: &Expr| subqueries(|f| rewrite_expr(e.clone(), 0, f).map(drop));
    a == b && same_subqueries(&subqueries(a), &subqueries(b))
}

/// Whether equal calls with these [`subqueries`] are one call: if a volatile function runs in
/// a subquery of theirs, only the same call is, not two copies of it.
fn same_subqueries(a: &(Vec<usize>, bool), b: &(Vec<usize>, bool)) -> bool {
    !a.1 || a.0 == b.0
}

/// The ids of the subqueries `visit` reaches, and whether a volatile function runs in one.
fn subqueries(visit: impl FnOnce(&mut Visit) -> SqlResult<()>) -> (Vec<usize>, bool) {
    let (mut ids, mut volatile) = (Vec::new(), false);
    // The visitor never fails.
    let _ = visit(&mut |e, k| {
        match e {
            Expr::Subquery { id, .. } => ids.push(id.0),
            Expr::Call { func, .. } if k > 0 => volatile |= is_volatile(func),
            _ => {}
        }
        Ok(None)
    });
    (ids, volatile)
}

fn is_volatile(func: &Func) -> bool {
    func.name == super::expr::USER_FUNCTION || crate::catalog_views::builtin_function_volatile(func.name)
}

/// Whether `e` calls a volatile function itself, not in a subquery.
pub(crate) fn calls_volatile(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| found |= matches!(x, Expr::Call { func, .. } if is_volatile(func)));
    found
}

/// Whether `e` can differ between the input rows of its query: it, or a subquery of it, reads
/// one of their columns, or it calls a volatile function itself. A bare column of an enclosing
/// query counts too: Postgres treats it as any other column, but not an expression over it.
pub(crate) fn varies_by_row(e: &Expr) -> bool {
    let mut found = calls_volatile(e) || matches!(e, Expr::Outer { .. });
    // The visitor never fails.
    let _ = rewrite_expr(e.clone(), 0, &mut |x, k| {
        found |= match x {
            Expr::Col(_) => k == 0,
            Expr::Outer { depth, .. } => k > 0 && *depth == k,
            _ => false,
        };
        Ok(None)
    });
    found
}

/// Whether `e`, or a subquery of it, reads a column of its own query's rows (Postgres'
/// `contain_vars_of_level(e, 0)`). A column of a query further out does not count.
pub(crate) fn reads_own_column(e: &Expr) -> bool {
    let mut found = false;
    // The visitor never fails.
    let _ = rewrite_expr(e.clone(), 0, &mut |x, k| note_own_column(x, k, &mut found));
    found
}

fn note_own_column(e: &Expr, k: usize, found: &mut bool) -> SqlResult<Option<Expr>> {
    match e {
        Expr::Col(_) => *found |= k == 0,
        Expr::Outer { depth, .. } => *found |= *depth == k,
        // The arguments of an enclosing level's aggregate are in that level's terms.
        Expr::AggCall(a) if (1..=k).contains(&a.levels_up) => {
            rewrite_agg((**a).clone(), k - a.levels_up, &mut |x, k| note_own_column(x, k, found))?;
        }
        Expr::Grouping { args, levels_up, .. } if (1..=k).contains(levels_up) => {
            exprs(args.clone(), k - levels_up, &mut |x, k| note_own_column(x, k, found))?;
        }
        // The query's own window definitions are not part of the call.
        Expr::WindowCall(w) if k == 0 => {
            exprs(w.args.clone(), k, &mut |x, k| note_own_column(x, k, found))?;
            if let Some(a) = &w.agg {
                rewrite_agg(a.clone(), k, &mut |x, k| note_own_column(x, k, found))?;
            }
            return Ok(Some(e.clone()));
        }
        _ => {}
    }
    Ok(None)
}

/// Rebases an aggregate's arguments onto the level `up` levels out, which it belongs to.
pub(crate) fn rebase_agg(a: AggCall, up: usize) -> SqlResult<AggCall> {
    rewrite_agg(a, 0, &mut |e, k| Ok(rebased(e, k, up)))
}

/// Likewise the arguments of a GROUPING().
pub(crate) fn rebase_exprs(args: Vec<Expr>, up: usize) -> SqlResult<Vec<Expr>> {
    exprs(args, 0, &mut |e, k| Ok(rebased(e, k, up)))
}

fn rebased(e: &Expr, k: usize, up: usize) -> Option<Expr> {
    match e {
        Expr::Outer { depth, idx } if *depth >= k + up => {
            Some(if *depth == up { Expr::Col(*idx) } else { Expr::Outer { depth: depth - up, idx: *idx } })
        }
        _ => None,
    }
}

/// Whether `e` reads anything of an enclosing query (a column, or an aggregate of that level).
fn references_outside(e: &Expr) -> bool {
    let mut found = false;
    let _ = rewrite_expr(e.clone(), 0, &mut |x, k| {
        found |= match x {
            Expr::Outer { depth, .. } => *depth > k,
            Expr::AggCall(a) => a.levels_up > k,
            Expr::Grouping { levels_up, .. } => *levels_up > k,
            _ => false,
        };
        Ok(None)
    });
    found
}

/// An EXISTS subquery's plan without the parts that cannot change whether it returns a row:
/// its select list, ORDER BY, DISTINCT, a positive constant LIMIT and a GROUP BY without
/// aggregates (Postgres' `simplify_EXISTS_query`), so their volatile functions do not run.
/// Kept when the query aggregates, has window functions, set-returning functions in its
/// select list, HAVING, OFFSET or a locking clause, or when a dropped expression references an
/// enclosing query (which the enclosing query's grouping checks still need to see).
///
/// Also returns the plan as it was, when anything was dropped.
pub(crate) fn simplify_exists(rel: Rel) -> (Rel, Option<Rel>) {
    if !exists_simplifiable(&rel, references_outside) {
        return (rel, None);
    }
    (strip_exists(rel.clone()), Some(rel))
}

/// [`simplify_exists`] once the enclosing query is bound, when it no longer matters what a dropped
/// expression references. Also whether the subquery is one that can be simplified.
pub(crate) fn simplify_bound_exists(rel: Rel) -> (Rel, bool) {
    match rel {
        Rel::With { ctes, body } => {
            let (body, simple) = simplify_bound_exists(*body);
            (Rel::With { ctes, body: Box::new(body) }, simple)
        }
        rel if exists_simplifiable(&rel, |_| false) => (strip_exists(rel), true),
        rel => (rel, false),
    }
}

fn strip_exists(rel: Rel) -> Rel {
    match rel {
        Rel::Limit { input, .. } | Rel::Distinct { input, .. } | Rel::Sort { input, .. } => strip_exists(*input),
        Rel::Project { input, .. } if is_layer(&input) => strip_exists(*input),
        Rel::Project { input, .. } => match *input {
            Rel::Aggregate { input, .. } => Rel::Project { input, exprs: Vec::new() },
            other => Rel::Project { input: Box::new(other), exprs: Vec::new() },
        },
        other => other,
    }
}

/// The nodes a SELECT puts over its select list's input.
fn is_layer(rel: &Rel) -> bool {
    matches!(rel, Rel::Limit { .. } | Rel::Distinct { .. } | Rel::Sort { .. } | Rel::Project { .. })
}

/// `keeps` says which expressions cannot be dropped.
fn exists_simplifiable(rel: &Rel, keeps: fn(&Expr) -> bool) -> bool {
    match rel {
        Rel::Limit { input, limit, offset: None, .. } => {
            let positive = match limit {
                None => true,
                Some(Expr::Const(v)) => v.is_null() || v.as_i64().is_some_and(|n| n > 0),
                Some(_) => false,
            };
            positive && exists_simplifiable(input, keeps)
        }
        Rel::Distinct { input, on, .. } => on.iter().flatten().all(|e| !keeps(e)) && exists_simplifiable(input, keeps),
        Rel::Sort { input, keys } => keys.iter().all(|k| !keeps(&k.expr)) && exists_simplifiable(input, keeps),
        Rel::Project { input, exprs } => {
            exprs.iter().all(|e| !keeps(e))
                && if is_layer(input) { exists_simplifiable(input, keeps) } else { base_simplifiable(input, keeps) }
        }
        _ => false,
    }
}

/// The input of the select list: the query's FROM and WHERE, or a GROUP BY without
/// aggregates over them.
fn base_simplifiable(rel: &Rel, keeps: fn(&Expr) -> bool) -> bool {
    match rel {
        Rel::Aggregate { aggs, sets: None, group, .. } => aggs.is_empty() && group.iter().all(|g| !keeps(g)),
        Rel::Aggregate { .. } | Rel::Window { .. } | Rel::ProjectSet { .. } | Rel::LockRows { .. } | Rel::SetOp { .. } => false,
        // HAVING.
        Rel::Filter { input, .. } => !matches!(**input, Rel::Aggregate { .. }),
        _ => true,
    }
}
