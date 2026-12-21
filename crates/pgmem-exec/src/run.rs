//! Relational operator execution. Every operator materializes its output: pgmem optimizes for
//! fidelity and simplicity, not speed.

use crate::agg::{Accumulator, run_aggregate};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::join::run_where;
use crate::plan::{Rel, Row, SortKey};
use crate::window::run_window;
use pgmem_types::{GroupKey, SqlError, SqlResult, Value, code, compare_values};
use std::cmp::Ordering;
use std::rc::Rc;

pub fn run(rel: &Rel, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    match rel {
        Rel::Values { rows } => rows.iter().map(|r| r.iter().map(|e| eval(e, &[], ctx)).collect()).collect(),
        Rel::Virtual { rows } if rows.fixed => Ok(ctx.catalog_cache.relation(*rows, ctx)?.rows.clone()),
        Rel::Virtual { rows } => rows.compute(ctx),
        Rel::Scan { table, slots, missing, system, inherit } => Ok({
            ctx.txn.note_read(*table);
            // A partitioned table's rows are its leaf partitions' (each row's tableoid is its
            // partition's); an inheritance parent's are its own and its children's.
            let stored = crate::partition::scan(ctx.txn, *table)
                .or_else(|| if *inherit { crate::inherit::scan(ctx.txn, *table) } else { None })
                .unwrap_or_else(|| ctx.txn.scan(*table).into_iter().map(|(id, r)| (*table, id, r)).collect());
            stored
                .into_iter()
                .map(|(oid, id, stored)| {
                    let mut row: Row =
                        slots.iter().zip(missing).map(|(s, m)| stored.get(*s).cloned().unwrap_or_else(|| m.clone())).collect();
                    if *system {
                        row.extend(crate::dml::system_values(oid, Some(id), 0));
                    }
                    row
                })
                .collect()
        }),
        Rel::ProjectSet { input, srfs } => {
            let rows = run(input, ctx)?;
            let mut out = Vec::new();
            for row in rows {
                let mut results = Vec::with_capacity(srfs.len());
                for (srf, args, cols) in srfs {
                    let vals = args.iter().map(|a| eval(a, &row, ctx)).collect::<SqlResult<Vec<_>>>()?;
                    let produced = (srf.f)(&vals, ctx)?;
                    // A multi-column function yields one record per row.
                    let values: Vec<Value> =
                        produced
                            .into_iter()
                            .map(|mut r| {
                                if *cols == 1 {
                                    r.pop().unwrap_or(Value::Null)
                                } else {
                                    Value::Record(pgmem_types::usertype::RECORD_OID, r)
                                }
                            })
                            .collect();
                    results.push(values);
                }
                let n = results.iter().map(Vec::len).max().unwrap_or(0);
                for i in 0..n {
                    let mut r = row.clone();
                    r.extend(results.iter().map(|v| v.get(i).cloned().unwrap_or(Value::Null)));
                    out.push(r);
                }
            }
            Ok(out)
        }
        Rel::FuncScan { srf, args, ordinality } => {
            let vals = args.iter().map(|a| eval(a, &[], ctx)).collect::<SqlResult<Vec<_>>>()?;
            let mut rows = (srf.f)(&vals, ctx)?;
            if *ordinality {
                for (i, r) in rows.iter_mut().enumerate() {
                    r.push(Value::Int8(i64::try_from(i + 1).unwrap_or(i64::MAX)));
                }
            }
            Ok(rows)
        }
        Rel::Filter { input, .. } if matches!(**input, Rel::Join { .. } | Rel::Virtual { .. }) => run_where(rel, Vec::new(), ctx),
        Rel::Filter { input, pred } => {
            let rows = run(input, ctx)?;
            let mut out = Vec::with_capacity(rows.len());
            for r in rows {
                if eval_pred(pred, &r, ctx)? {
                    out.push(r);
                }
            }
            Ok(out)
        }
        Rel::Project { input, exprs } => {
            let rows = run(input, ctx)?;
            rows.iter().map(|r| exprs.iter().map(|e| eval(e, r, ctx)).collect()).collect()
        }
        Rel::Join { .. } => run_where(rel, Vec::new(), ctx),
        Rel::Aggregate { input, group, aggs, sets: None } => run_aggregate(&run(input, ctx)?, group, aggs, ctx),
        Rel::Aggregate { input, group, aggs, sets: Some(sets) } => crate::agg::run_grouping_sets(&run(input, ctx)?, group, sets, aggs, ctx),
        Rel::Window { input, calls } => run_window(run(input, ctx)?, calls, ctx),
        Rel::Sort { input, keys } => {
            let mut rows = run(input, ctx)?;
            sort_rows(&mut rows, keys, ctx)?;
            Ok(rows)
        }
        Rel::Limit { input, limit, offset, ties } => {
            let rows = run(input, ctx)?;
            let off = match offset {
                None => 0,
                Some(e) => match eval(e, &[], ctx)? {
                    Value::Null => 0,
                    v => {
                        let n = v.as_i64().ok_or_else(|| SqlError::internal("OFFSET must be an integer"))?;
                        if n < 0 {
                            return Err(SqlError::new("2201X", "OFFSET must not be negative"));
                        }
                        usize::try_from(n).unwrap_or(usize::MAX)
                    }
                },
            };
            let lim = match limit {
                None => None,
                Some(e) => match eval(e, &[], ctx)? {
                    Value::Null => None,
                    v => {
                        let n = v.as_i64().ok_or_else(|| SqlError::internal("LIMIT must be an integer"))?;
                        if n < 0 {
                            return Err(SqlError::new("2201W", "LIMIT must not be negative"));
                        }
                        Some(usize::try_from(n).unwrap_or(usize::MAX))
                    }
                },
            };
            let mut rows: Vec<Row> = rows.into_iter().skip(off).collect();
            if let Some(n) = lim
                && n < rows.len()
            {
                let mut end = n;
                if let Some(keys) = ties
                    && n > 0
                {
                    let key = |r: &Row| keys.iter().map(|k| eval(&k.expr, r, ctx)).collect::<SqlResult<Vec<_>>>();
                    let last = key(&rows[n - 1])?;
                    while end < rows.len() && key(&rows[end])?.iter().zip(&last).all(|(a, b)| a.group_key() == b.group_key()) {
                        end += 1;
                    }
                }
                rows.truncate(end);
            }
            Ok(rows)
        }
        Rel::Distinct { input, on: None } => Ok(crate::hashorder::distinct(input, run(input, ctx)?)),
        Rel::Distinct { input, on: Some(exprs) } => {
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
            let rows = ctx.state.ctes.borrow().get(id).cloned().ok_or_else(|| SqlError::internal(format!("CTE {id} not materialized")))?;
            Ok(rows.as_ref().clone())
        }
        Rel::LockRows { input, targets, mode, wait, limit, offset, visible } => {
            let rows = run(input, ctx)?;
            let count = |e: &Option<crate::plan::Expr>| -> SqlResult<Option<usize>> {
                Ok(match e {
                    Some(e) => eval(e, &[], ctx)?.as_i64().map(|n| usize::try_from(n.max(0)).unwrap_or(usize::MAX)),
                    None => None,
                })
            };
            let (limit, offset) = (count(limit)?, count(offset)?.unwrap_or(0));
            let mut out = Vec::new();
            let mut skipped = 0;
            'rows: for row in rows {
                if limit.is_some_and(|l| out.len() >= l) {
                    break;
                }
                for (t, c) in targets {
                    let (Some(Value::Oid(table)), Some(Value::Tid(block, item))) = (row.get(*t), row.get(*c)) else { continue };
                    let name = ctx.txn.catalog().table_by_oid(*table).map(|d| d.name.clone()).unwrap_or_default();
                    let id = (u64::from(*block) << 16) | u64::from(*item);
                    if !ctx.txn.lock_row(*table, &name, id, *mode, *wait)? {
                        continue 'rows;
                    }
                }
                if skipped < offset {
                    skipped += 1;
                    continue;
                }
                out.push(row[..*visible].to_vec());
            }
            Ok(out)
        }
        Rel::With { ctes, body } => {
            for cte in ctes {
                let rows = match &cte.recursive {
                    None => run(&cte.plan, ctx)?,
                    Some((step, union_all)) => run_recursive(cte.id, &cte.plan, step, *union_all, ctx)?,
                };
                ctx.state.ctes.borrow_mut().insert(cte.id, Rc::new(rows));
            }
            run(body, ctx)
        }
    }
}

/// Computes a WITH query's rows.
pub(crate) fn materialize_cte(cte: &crate::plan::CtePlan, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    match &cte.recursive {
        None => run(&cte.plan, ctx),
        Some((step, union_all)) => run_recursive(cte.id, &cte.plan, step, *union_all, ctx),
    }
}

fn run_recursive(id: usize, base: &Rel, step: &Rel, union_all: bool, ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut seen = std::collections::HashSet::new();
    let mut all_rows = Vec::new();
    let mut working = Vec::new();
    for r in run(base, ctx)? {
        if union_all || seen.insert(r.iter().map(Value::group_key).collect::<Vec<_>>()) {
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
        ctx.state.ctes.borrow_mut().insert(id, Rc::new(std::mem::take(&mut working)));
        for r in run(step, ctx)? {
            if union_all || seen.insert(r.iter().map(Value::group_key).collect::<Vec<_>>()) {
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
