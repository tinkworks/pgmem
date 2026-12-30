//! Row lookups through the storage hash indexes, so a single-row statement costs O(1) in the
//! size of its table (#218) instead of a pass over every row.

use super::unique::Stored;
use super::unique_key;
use crate::bind::dml::UniqueCheck;
use crate::eval::EvalCtx;
use crate::keyscan::keyed_alike;
use crate::plan::{Expr, Row};
use pgmem_catalog::TableDef;
use pgmem_storage::RowId;
use pgmem_types::{GroupKey, SqlResult, Value};
use std::collections::BTreeMap;

/// The first row (in heap order) whose key in `u` is `k`, as ON CONFLICT searches for it;
/// `row` is a row with that key, `updated` the new versions of the rows the statement has
/// updated. Waits for transactions that are deleting a row with the key; a row that is gone
/// is not found.
pub(super) fn first_match(
    stored: &Stored,
    updated: &BTreeMap<RowId, Row>,
    u: &UniqueCheck,
    k: &[GroupKey],
    row: &Row,
    ctx: &EvalCtx,
) -> SqlResult<Option<(RowId, Row)>> {
    let mut found = None;
    for (id, r) in stored.with_key(u, k, row, ctx)? {
        if !updated.contains_key(&id) && ctx.txn.row_stays(stored.table.oid, id)? {
            found = Some((id, r));
            break;
        }
    }
    for (id, r) in updated {
        if found.as_ref().is_some_and(|(f, _)| f < id) {
            break;
        }
        if unique_key(u, r, ctx)?.as_deref() == Some(k) {
            return Ok(Some((*id, r.clone())));
        }
    }
    Ok(found)
}

/// A `column = constant` conjunct of a WHERE over `table`'s rows that an index lookup can
/// answer: (column slot, value). Conditions before it do not run on the rows left out:
/// PostgreSQL runs the cheapest condition first, so `10 / x > 0 AND id = 3` fails only on row 3.
pub(super) fn probe(table: &TableDef, filter: &Expr, ctx: &EvalCtx) -> Option<(usize, Value)> {
    #[cfg(test)]
    if crate::keyscan::tests::disabled() {
        return None;
    }
    match filter {
        Expr::And(parts) => parts.iter().find_map(|p| probe(table, p, ctx)),
        Expr::Call { func, args } if *func == crate::funcs::EQ && args.len() == 2 => {
            let (slot, other) = match (&args[0], &args[1]) {
                (Expr::Col(i), e) | (e, Expr::Col(i)) => (*i, e),
                _ => return None,
            };
            let v = match other {
                Expr::Const(v) => v.clone(),
                Expr::Param(p) => ctx.params.get(*p)?.clone(),
                _ => return None,
            };
            let col = table.columns.get(slot)?;
            (!col.dropped && keyed_alike(col, &v)).then_some((slot, v))
        }
        _ => None,
    }
}
