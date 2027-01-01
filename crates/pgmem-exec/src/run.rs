//! Relational operator execution. Every operator materializes its output: pgmem optimizes for
//! fidelity and simplicity, not speed.

use crate::agg::{Accumulator, run_aggregate};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::join::{Cond, conds, holds, run_where};
use crate::plan::{Expr, Rel, Row, SetOpKind, SortKey};
use crate::window::run_window;
use pgmem_types::{GroupKey, SqlError, SqlResult, Value, code, compare_values, row_key};
use std::cmp::Ordering;
use std::rc::Rc;

/// Plans `rel`, a whole query, and runs it.
pub(crate) fn run_query(rel: Rel, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    run(&crate::fold::query(rel, ctx)?, ctx)
}

pub fn run(rel: &Rel, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    ctx.txn.check_interrupts()?;
    match rel {
        Rel::Values { rows } => rows.iter().map(|r| r.iter().map(|e| eval(e, &[], ctx)).collect()).collect(),
        Rel::Virtual { rows } if rows.fixed => Ok(ctx.catalog_cache.relation(*rows, ctx)?.rows.clone()),
        Rel::Virtual { rows } => rows.compute(ctx),
        Rel::Scan { .. } => Ok(crate::keyscan::Scan::of(rel).map(|s| s.all(ctx)).unwrap_or_default()),
        Rel::ProjectSet { input, srfs, .. } => {
            let mut out = Vec::new();
            for row in run(input, ctx)? {
                out.extend(project_set(&row, srfs, ctx)?);
            }
            Ok(out)
        }
        Rel::FuncScan { srf, args, json_defaults, ordinality } => {
            let vals = args.iter().map(|a| eval(a, &[], ctx)).collect::<SqlResult<Vec<_>>>()?;
            let mut rows = if json_defaults.is_empty() {
                (srf.f)(&vals, ctx)?
            } else {
                crate::funcs::sqljson::json_table_with_defaults(&vals, json_defaults, ctx)?
            };
            if *ordinality {
                for (i, r) in rows.iter_mut().enumerate() {
                    r.push(Value::Int8(i64::try_from(i + 1).unwrap_or(i64::MAX)));
                }
            }
            Ok(rows)
        }
        Rel::Filter { input, .. } if matches!(**input, Rel::Join { .. } | Rel::Virtual { .. }) => run_where(rel, Vec::new(), ctx),
        // PostgreSQL plans no scan for a condition that is never true.
        Rel::Filter { input, pred: Expr::Const(Value::Bool(false) | Value::Null) } if matches!(**input, Rel::Scan { .. }) => Ok(Vec::new()),
        Rel::Filter { input, pred } => {
            if let Some(rows) = crate::keyscan::filtered(rel, ctx)? {
                return Ok(rows);
            }
            let rows = run(input, ctx)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                ctx.txn.check_interrupts()?;
                if eval_pred(pred, &r, ctx)? {
                    out.push(r);
                }
            }
            Ok(out)
        }
        Rel::Barrier { input } => run(input, ctx),
        Rel::Project { input, exprs } => {
            let rows = run(input, ctx)?;
            let project = |r: &Row| {
                ctx.txn.check_interrupts()?;
                exprs.iter().map(|e| eval(e, r, ctx)).collect()
            };
            rows.iter().map(project).collect()
        }
        Rel::Join { .. } => run_where(rel, Vec::new(), ctx),
        Rel::Aggregate { input, group, padded, aggs, sets: None } => run_aggregate(&run(input, ctx)?, group, padded, aggs, ctx),
        Rel::Aggregate { input, group, padded, aggs, sets: Some(sets) } => {
            crate::agg::run_grouping_sets(&run(input, ctx)?, group, padded, sets, aggs, ctx)
        }
        Rel::Window { input, calls, .. } => run_window(run(input, ctx)?, calls, ctx),
        Rel::Sort { input, keys } => {
            let mut rows = run(input, ctx)?;
            sort_rows(&mut rows, keys, ctx)?;
            Ok(rows)
        }
        Rel::Limit { .. } | Rel::LockRows { .. } => {
            let mut out = Vec::new();
            stream(rel, ctx, &mut |r| {
                out.push(r);
                Ok(Flow::More)
            })?;
            Ok(out)
        }
        Rel::Distinct { input, on: None, padded } => Ok(crate::hashorder::distinct(input, run(input, ctx)?, padded)),
        Rel::Distinct { input, on: Some(exprs), .. } => {
            let rows = run(input, ctx)?;
            let mut seen = std::collections::HashSet::new();
            let mut out = Vec::new();
            for r in rows {
                let key: Vec<GroupKey> = exprs.iter().map(|e| eval(e, &r, ctx).map(|v| v.group_key())).collect::<SqlResult<Vec<_>>>()?;
                if seen.insert(key) {
                    out.push(r);
                }
            }
            Ok(out)
        }
        Rel::SetOp { .. } => crate::hashorder::set_op(rel, ctx),
        Rel::CteScan { id } => {
            let materialized = ctx.state.ctes.borrow().get(&id.0).cloned();
            let rows = materialized
                .or_else(|| crate::transition::rows(*id))
                .ok_or_else(|| SqlError::internal(format!("CTE {} not materialized", id.0)))?;
            Ok(rows.as_ref().clone())
        }
        Rel::With { ctes, body } => {
            materialize_ctes(ctes, ctx)?;
            run(body, ctx)
        }
    }
}

fn materialize_ctes(ctes: &[crate::plan::CtePlan], ctx: &EvalCtx) -> SqlResult<()> {
    for cte in ctes {
        let rows = materialize_cte(cte, ctx)?;
        ctx.state.ctes.borrow_mut().insert(cte.id.0, Rc::new(rows));
    }
    Ok(())
}

/// Whether [`stream`]'s consumer wants more rows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Flow {
    More,
    Done,
}

/// The first row of `rel`, if any, evaluating no more than Postgres does to find it.
pub(crate) fn first_row(rel: &Rel, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut first = Vec::new();
    stream(rel, ctx, &mut |r| {
        first.push(r);
        Ok(Flow::Done)
    })?;
    Ok(first)
}

/// Hands the rows of `rel` to `sink` one at a time until it wants no more. What a row needs
/// is evaluated when its turn comes, so volatile functions and errors in the rows after the last
/// one wanted are never reached, as in Postgres, whose executor pulls rows. Operators that need
/// all their input (sorts, aggregates, windows, hashed DISTINCT) read all of it, as do the ones
/// whose early evaluation cannot be seen (scans) and joins.
fn stream(rel: &Rel, ctx: &EvalCtx, sink: &mut dyn FnMut(Row) -> SqlResult<Flow>) -> SqlResult<Flow> {
    match rel {
        Rel::Values { rows } => {
            for r in rows {
                if sink(r.iter().map(|e| eval(e, &[], ctx)).collect::<SqlResult<_>>()?)? == Flow::Done {
                    return Ok(Flow::Done);
                }
            }
            Ok(Flow::More)
        }
        Rel::Filter { input, pred } => {
            let mut conds = conds(pred, ctx);
            let mut input = &**input;
            while let Rel::Filter { input: below, pred } = input {
                conds.splice(0..0, crate::join::conds(pred, ctx));
                input = below;
            }
            let mut keep = |r: Row, conds: &[Cond]| if holds(conds, &r, ctx)? { sink(r) } else { Ok(Flow::More) };
            if matches!(input, Rel::Join { .. } | Rel::Virtual { .. } | Rel::Scan { .. }) {
                // The conditions whose evaluation cannot be seen find the rows; the others wait.
                let rest = conds.split_off(conds.iter().position(|c| !c.is_pure()).unwrap_or(conds.len()));
                for r in run_where(input, conds, ctx)? {
                    if keep(r, &rest)? == Flow::Done {
                        return Ok(Flow::Done);
                    }
                }
                return Ok(Flow::More);
            }
            stream(input, ctx, &mut |r| keep(r, &conds))
        }
        Rel::Barrier { input } => stream(input, ctx, sink),
        Rel::Project { input, exprs } => stream(input, ctx, &mut |r| {
            ctx.txn.check_interrupts()?;
            sink(exprs.iter().map(|e| eval(e, &r, ctx)).collect::<SqlResult<_>>()?)
        }),
        Rel::ProjectSet { input, srfs, .. } => stream(input, ctx, &mut |r| {
            for r in project_set(&r, srfs, ctx)? {
                if sink(r)? == Flow::Done {
                    return Ok(Flow::Done);
                }
            }
            Ok(Flow::More)
        }),
        Rel::Limit { input, limit, offset, ties } => stream_limit(input, limit.as_ref(), offset.as_ref(), ties.as_deref(), ctx, sink),
        Rel::Distinct { input, on: Some(exprs), .. } => {
            let mut seen = std::collections::HashSet::new();
            stream(input, ctx, &mut |r| {
                let key = exprs.iter().map(|e| eval(e, &r, ctx).map(|v| v.group_key())).collect::<SqlResult<Vec<GroupKey>>>()?;
                if seen.insert(key) { sink(r) } else { Ok(Flow::More) }
            })
        }
        Rel::SetOp { op: SetOpKind::Union, all: true, left, right, .. } => match stream(left, ctx, sink)? {
            Flow::Done => Ok(Flow::Done),
            Flow::More => stream(right, ctx, sink),
        },
        Rel::LockRows { input, targets, limit, offset, visible } => {
            let count = |e: &Option<crate::plan::Expr>| -> SqlResult<Option<usize>> {
                Ok(match e {
                    Some(e) => eval(e, &[], ctx)?.as_i64().map(|n| usize::try_from(n.max(0)).unwrap_or(usize::MAX)),
                    None => None,
                })
            };
            let (mut left, mut skip) = (count(limit)?, count(offset)?.unwrap_or(0));
            if left == Some(0) {
                return Ok(Flow::More);
            }
            let mut full = false;
            let end = stream(input, ctx, &mut |row| {
                for t in targets {
                    let (Some(Value::Oid(table)), Some(Value::Tid(block, item))) = (row.get(t.table), row.get(t.row)) else { continue };
                    let name = ctx.txn.catalog().table_by_oid(*table).map(|d| d.name.clone()).unwrap_or_default();
                    let id = (u64::from(*block) << 16) | u64::from(*item);
                    if !ctx.txn.lock_row(*table, &name, id, t.lock.mode, t.lock.wait)? {
                        return Ok(Flow::More);
                    }
                }
                if skip > 0 {
                    skip -= 1;
                    return Ok(Flow::More);
                }
                let flow = sink(row[..*visible].to_vec())?;
                if let Some(left) = &mut left {
                    *left -= 1;
                    full = *left == 0 && flow == Flow::More;
                }
                Ok(if full { Flow::Done } else { flow })
            })?;
            Ok(if full { Flow::More } else { end })
        }
        Rel::With { ctes, body } => {
            materialize_ctes(ctes, ctx)?;
            stream(body, ctx, sink)
        }
        Rel::Virtual { .. }
        | Rel::Scan { .. }
        | Rel::CteScan { .. }
        | Rel::FuncScan { .. }
        | Rel::Join { .. }
        | Rel::Aggregate { .. }
        | Rel::Window { .. }
        | Rel::Sort { .. }
        | Rel::Distinct { on: None, .. }
        | Rel::SetOp { .. } => {
            for r in run(rel, ctx)? {
                if sink(r)? == Flow::Done {
                    return Ok(Flow::Done);
                }
            }
            Ok(Flow::More)
        }
    }
}

/// Runs `f` on each row of `rel` as it comes, evaluating the next one once `f` is done with it.
pub(crate) fn each_row(rel: &Rel, ctx: &EvalCtx, f: &mut dyn FnMut(Row) -> SqlResult<()>) -> SqlResult<()> {
    stream(rel, ctx, &mut |r| {
        f(r)?;
        Ok(Flow::More)
    })?;
    Ok(())
}

/// [`stream`] for LIMIT / OFFSET.
fn stream_limit(
    input: &Rel,
    limit: Option<&Expr>,
    offset: Option<&Expr>,
    ties: Option<&[SortKey]>,
    ctx: &EvalCtx,
    sink: &mut dyn FnMut(Row) -> SqlResult<Flow>,
) -> SqlResult<Flow> {
    let count = |e: Option<&Expr>, what: &str, state: &'static str| -> SqlResult<Option<usize>> {
        let v = e.map_or(Ok(Value::Null), |e| eval(e, &[], ctx))?;
        if v.is_null() {
            return Ok(None);
        }
        let n = v.as_i64().ok_or_else(|| SqlError::internal(format!("{what} must be an integer")))?;
        if n < 0 {
            return Err(SqlError::new(state, format!("{what} must not be negative")));
        }
        Ok(Some(usize::try_from(n).unwrap_or(usize::MAX)))
    };
    let mut skip = count(offset, "OFFSET", "2201X")?.unwrap_or(0);
    let limit = count(limit, "LIMIT", "2201W")?;
    if limit == Some(0) {
        return Ok(Flow::More);
    }
    let mut taken = 0usize;
    let mut last: Option<Vec<GroupKey>> = None;
    // Whether the end came from the limit alone: the consumer still wants rows of what follows.
    let mut full = false;
    let end = stream(input, ctx, &mut |r| {
        if skip > 0 {
            skip -= 1;
            return Ok(Flow::More);
        }
        let key = |r: &Row| ties.unwrap_or_default().iter().map(|k| Ok(eval(&k.expr, r, ctx)?.group_key())).collect::<SqlResult<Vec<_>>>();
        if let Some(last) = &last
            && key(&r)? != *last
        {
            full = true;
            return Ok(Flow::Done);
        }
        taken += 1;
        if limit == Some(taken) {
            if ties.is_some() {
                last = Some(key(&r)?);
            } else {
                full = true;
            }
        }
        let flow = sink(r)?;
        full &= flow == Flow::More;
        Ok(if full { Flow::Done } else { flow })
    })?;
    Ok(if full { Flow::More } else { end })
}

/// The rows the select-list functions `srfs` make of one input row.
fn project_set(row: &Row, srfs: &[(crate::plan::Srf, Vec<Expr>, usize)], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut results = Vec::with_capacity(srfs.len());
    for (srf, args, cols) in srfs {
        let vals = args.iter().map(|a| eval(a, row, ctx)).collect::<SqlResult<Vec<_>>>()?;
        // A multi-column function yields one record per row.
        let values: Vec<Value> = (srf.f)(&vals, ctx)?
            .into_iter()
            .map(|mut r| if *cols == 1 { r.pop().unwrap_or(Value::Null) } else { Value::Record(pgmem_types::usertype::RECORD_OID, r) })
            .collect();
        results.push(values);
    }
    let n = results.iter().map(Vec::len).max().unwrap_or(0);
    Ok((0..n)
        .map(|i| {
            let mut r = row.clone();
            r.extend(results.iter().map(|v| v.get(i).cloned().unwrap_or(Value::Null)));
            r
        })
        .collect())
}

/// Computes a WITH query's rows.
pub(crate) fn materialize_cte(cte: &crate::plan::CtePlan, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    match &cte.recursive {
        None => run(&cte.plan, ctx),
        Some((step, union_all)) => run_recursive(cte, step, *union_all, ctx),
    }
}

fn run_recursive(cte: &crate::plan::CtePlan, step: &Rel, union_all: bool, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut seen = std::collections::HashSet::new();
    let mut all_rows = Vec::new();
    let mut working = Vec::new();
    for r in run(&cte.plan, ctx)? {
        if union_all || seen.insert(row_key(&r, &cte.padded)) {
            all_rows.push(r.clone());
            working.push(r);
        }
    }
    let mut iterations = 0usize;
    while !working.is_empty() {
        iterations += 1;
        if iterations > 1_000_000 {
            return Err(SqlError::new(code::QUERY_CANCELED, "recursive query did not terminate"));
        }
        ctx.state.ctes.borrow_mut().insert(cte.id.0, Rc::new(std::mem::take(&mut working)));
        for r in run(step, ctx)? {
            if union_all || seen.insert(row_key(&r, &cte.padded)) {
                all_rows.push(r.clone());
                working.push(r);
            }
        }
    }
    Ok(all_rows)
}

/// Compares two values for ORDER BY: NULL placement per key, then the type's order.
pub fn compare_sort(a: &Value, b: &Value, desc: bool, nulls_first: bool) -> SqlResult<Ordering> {
    match (a.is_null(), b.is_null()) {
        (true, true) => Ok(Ordering::Equal),
        (true, false) => Ok(if nulls_first { Ordering::Less } else { Ordering::Greater }),
        (false, true) => Ok(if nulls_first { Ordering::Greater } else { Ordering::Less }),
        (false, false) => {
            let o = compare_values(a, b)?;
            Ok(if desc { o.reverse() } else { o })
        }
    }
}

/// Stable sort by keys (evaluated once per row).
pub fn sort_rows(rows: &mut Vec<Row>, keys: &[SortKey], ctx: &EvalCtx) -> SqlResult<()> {
    if keys.is_empty() {
        return Ok(());
    }
    let mut keyed: Vec<(Vec<Value>, Row)> = Vec::with_capacity(rows.len());
    for r in rows.drain(..) {
        let k = keys.iter().map(|k| eval(&k.expr, &r, ctx)).collect::<SqlResult<Vec<_>>>()?;
        keyed.push((k, r));
    }
    let mut err = None;
    keyed.sort_by(|(a, _), (b, _)| {
        for (i, k) in keys.iter().enumerate() {
            match compare_sort(&a[i], &b[i], k.desc, k.nulls_first) {
                Ok(Ordering::Equal) => continue,
                Ok(o) => return o,
                Err(e) => {
                    err.get_or_insert(e);
                    return Ordering::Equal;
                }
            }
        }
        Ordering::Equal
    });
    if let Some(e) = err {
        return Err(e);
    }
    rows.extend(keyed.into_iter().map(|(_, r)| r));
    Ok(())
}

#[allow(dead_code)]
fn unused(_: &Accumulator) {}
