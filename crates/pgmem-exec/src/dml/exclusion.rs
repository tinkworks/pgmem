//! Exclusion constraint enforcement (`EXCLUDE ...`, `WITHOUT OVERLAPS` keys): no two rows
//! whose keys satisfy every operator. NULL keys never conflict. A conflicting row another
//! transaction wrote, deleted or replaced without committing is waited for.

use super::{Checks, display, pad};
use crate::bind::dml::{ExclusionCheck, RowRules};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::plan::Row;
use pgmem_catalog::TableDef;
use pgmem_storage::RowId;
use pgmem_storage::locks::ConstraintId;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::collections::HashSet;

/// The row's key values, or None when the predicate excludes it or a key is NULL.
fn keys(x: &ExclusionCheck, row: &Row, ctx: &EvalCtx) -> SqlResult<Option<Vec<Value>>> {
    if let Some(p) = &x.predicate
        && !eval_pred(p, row, ctx)?
    {
        return Ok(None);
    }
    let mut out = Vec::with_capacity(x.keys.len());
    for k in &x.keys {
        let v = eval(k, row, ctx)?;
        if v.is_null() {
            return Ok(None);
        }
        out.push(v);
    }
    Ok(Some(out))
}

fn conflicts(x: &ExclusionCheck, a: &[Value], b: &[Value], ctx: &EvalCtx) -> SqlResult<bool> {
    for ((op, l), r) in x.ops.iter().zip(a).zip(b) {
        if !(op.f)(&[l.clone(), r.clone()], ctx)?.is_true() {
            return Ok(false);
        }
    }
    Ok(true)
}

fn key_text(vals: &[Value]) -> String {
    vals.iter().map(display).collect::<Vec<_>>().join(", ")
}

/// The first conflicting pair among `rows`.
fn find_conflict(x: &ExclusionCheck, rows: &[(RowId, Row)], ctx: &EvalCtx) -> SqlResult<Option<(Vec<Value>, Vec<Value>)>> {
    let mut seen: Vec<Vec<Value>> = Vec::new();
    for (_, row) in rows {
        let Some(k) = keys(x, row, ctx)? else { continue };
        for other in &seen {
            if conflicts(x, &k, other, ctx)? {
                return Ok(Some((k, other.clone())));
            }
        }
        seen.push(k);
    }
    Ok(None)
}

/// A row and its key.
type Keyed = (RowId, Vec<Value>);

/// The current rows of a table under an exclusion constraint: the latest committed ones and
/// this transaction's own.
struct Current<'a> {
    x: &'a ExclusionCheck,
    table: &'a TableDef,
    con: ConstraintId,
    /// The keys, with the count of commits they were read after.
    keys: Option<(u64, Vec<Keyed>)>,
}

impl<'a> Current<'a> {
    fn new(x: &'a ExclusionCheck, table: &'a TableDef) -> Current<'a> {
        Current { x, table, con: (table.oid, x.name.clone()), keys: None }
    }

    /// The key of a current row that conflicts with `k` and stays, leaving out the rows `mine`
    /// names. Waits for transactions that wrote a conflicting row or are deleting one, as
    /// Postgres' `check_exclusion_or_unique_constraint` does.
    fn conflict(&mut self, k: &[Value], mine: impl Fn(RowId) -> bool, ctx: &EvalCtx) -> SqlResult<Option<Vec<Value>>> {
        'again: loop {
            // The others' uncommitted rows first: one that is not listed any more has been
            // committed before the rows are read, or is gone.
            for other in ctx.txn.excluded_by_others(&self.con) {
                if conflicts(self.x, k, &other.key, ctx)? {
                    ctx.txn.await_excluded(&self.con, other.id)?;
                    continue 'again;
                }
            }
            let commits = ctx.txn.database().commits();
            if self.keys.as_ref().is_none_or(|(at, _)| *at != commits) {
                let mut keyed = Vec::new();
                for (id, mut row) in ctx.txn.scan_current(self.table.oid) {
                    pad(&mut row, self.table);
                    if let Some(k) = keys(self.x, &row, ctx)? {
                        keyed.push((id, k));
                    }
                }
                self.keys = Some((commits, keyed));
            }
            for (id, other) in self.keys.iter().flat_map(|(_, keyed)| keyed) {
                if !mine(*id) && conflicts(self.x, k, other, ctx)? {
                    if ctx.txn.row_stays(self.table.oid, *id)? {
                        return Ok(Some(other.clone()));
                    }
                    continue 'again;
                }
            }
            return Ok(None);
        }
    }
}

/// Checks the exclusion constraints over a statement's new row versions, `rows` (each with the
/// version it replaces), where `replaced` are the rows the statement replaces or deletes.
/// A row is claimed before it is checked, as Postgres checks a row that is already in the
/// index: other transactions wait for a statement that waits. Deferred ones are queued.
pub(super) fn check_exclusions(rules: &RowRules, rows: &[(Option<&Row>, &Row)], replaced: &HashSet<RowId>, ctx: &EvalCtx) -> SqlResult<()> {
    let ck = Checks { env: ctx.env, state: ctx.state };
    for x in &rules.exclusions {
        let mut current = Current::new(x, &rules.table);
        let deferred = rules.table.constraints.iter().any(|c| c.name == x.name && ck.defer(&rules.table, c));
        let mut earlier: Vec<Vec<Value>> = Vec::with_capacity(rows.len());
        for (old, row) in rows {
            let Some(k) = keys(x, row, ctx)? else { continue };
            let old = old.map(|old| keys(x, old, ctx)).transpose()?.flatten();
            // A key the row keeps was checked when it was written.
            let kept = old.is_some_and(|old| old.iter().map(Value::group_key).eq(k.iter().map(Value::group_key)));
            if !kept {
                ctx.txn.claim_excluded(&current.con, k.clone());
            }
            if deferred {
                continue;
            }
            if !kept && let Some(old) = current.conflict(&k, |id| replaced.contains(&id), ctx)? {
                return Err(violation(rules, x, &k, &old));
            }
            for other in &earlier {
                if conflicts(x, &k, other, ctx)? {
                    return Err(violation(rules, x, &k, other));
                }
            }
            earlier.push(k);
        }
    }
    Ok(())
}

/// Checks the rows this transaction wrote against deferred exclusion constraint `name`
/// (COMMIT, SET CONSTRAINTS IMMEDIATE), in the latest committed state.
pub(super) fn check_deferred(rules: &RowRules, name: &str, ctx: &EvalCtx) -> SqlResult<()> {
    let Some(x) = rules.exclusions.iter().find(|x| x.name == name) else { return Ok(()) };
    let mut current = Current::new(x, &rules.table);
    for (id, mut row) in ctx.txn.inserted(rules.table.oid) {
        pad(&mut row, &rules.table);
        if let Some(k) = keys(x, &row, ctx)?
            && let Some(old) = current.conflict(&k, |other| other == id, ctx)?
        {
            return Err(violation(rules, x, &k, &old));
        }
    }
    Ok(())
}

fn violation(rules: &RowRules, x: &ExclusionCheck, new: &[Value], old: &[Value]) -> SqlError {
    let keys = x.columns.iter().map(|c| rules.table.column_index(c));
    let detail = if crate::detail_privileges::key_visible(rules.table.oid, keys) {
        format!("Key ({cols})=({}) conflicts with existing key ({cols})=({}).", key_text(new), key_text(old), cols = x.columns.join(", "))
    } else {
        "Key conflicts with existing key.".to_owned()
    };
    SqlError::new(code::EXCLUSION_VIOLATION, format!("conflicting key value violates exclusion constraint \"{}\"", x.name))
        .with_detail(detail)
        .with_table(&rules.table.name)
        .with_constraint(&x.name)
}

/// Validates exclusion constraint `name` over every row (ADD CONSTRAINT).
pub(crate) fn validate(rules: &RowRules, name: &str, rows: &[(RowId, Row)], ctx: &EvalCtx) -> SqlResult<()> {
    let Some(x) = rules.exclusions.iter().find(|x| x.name == name) else { return Ok(()) };
    let Some((new, old)) = find_conflict(x, rows, ctx)? else { return Ok(()) };
    let cols = x.columns.join(", ");
    let keys = x.columns.iter().map(|c| rules.table.column_index(c));
    let detail = if crate::detail_privileges::key_visible(rules.table.oid, keys) {
        format!("Key ({cols})=({}) conflicts with key ({cols})=({}).", key_text(&old), key_text(&new))
    } else {
        "Key conflicts with key.".to_owned()
    };
    Err(SqlError::new(code::EXCLUSION_VIOLATION, format!("could not create exclusion constraint \"{name}\""))
        .with_detail(detail)
        .with_table(&rules.table.name)
        .with_constraint(name))
}
