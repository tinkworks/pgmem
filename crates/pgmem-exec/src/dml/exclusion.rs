//! Exclusion constraint enforcement (`EXCLUDE ...`, `WITHOUT OVERLAPS` keys): no two rows
//! whose keys satisfy every operator. NULL keys never conflict. A conflicting row another
//! transaction wrote, deleted or replaced without committing is waited for.

use super::{Checks, Written, display, pad};
use crate::bind::dml::{ExclusionCheck, RowRules};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::plan::Row;
use crate::triggers::Stored;
use pgmem_catalog::TableDef;
use pgmem_storage::locks::ConstraintId;
use pgmem_storage::{Claim, Isolation, RowId};
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::collections::{HashMap, HashSet};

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

fn same_key(a: &[Value], b: &[Value]) -> bool {
    a.iter().map(Value::group_key).eq(b.iter().map(Value::group_key))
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
    /// The keys, with the table's version they were read at.
    keys: Option<(u64, Vec<Keyed>)>,
    /// The versions whose place in the index these have ([`Stored::InPlace`]).
    places: HashMap<RowId, RowId>,
}

impl<'a> Current<'a> {
    fn new(x: &'a ExclusionCheck, table: &'a TableDef) -> Current<'a> {
        Current { x, table, con: (table.oid, x.name.clone()), keys: None, places: HashMap::new() }
    }

    /// Reads the keys unless they were read since the table last changed. Whether it did.
    fn read(&mut self, ctx: &EvalCtx) -> SqlResult<bool> {
        let version = ctx.txn.committed_version(self.table.oid);
        if self.keys.as_ref().is_some_and(|(at, _)| *at == version) {
            return Ok(false);
        }
        let mut keyed = Vec::new();
        for (id, mut row) in ctx.txn.scan_current(self.table.oid) {
            pad(&mut row, self.table);
            if let Some(k) = keys(self.x, &row, ctx)? {
                keyed.push((id, k));
            }
        }
        if !self.places.is_empty() {
            keyed.sort_by_key(|(id, _)| *self.places.get(id).unwrap_or(id));
        }
        self.keys = Some((version, keyed));
        Ok(true)
    }

    /// A row last read that conflicts with `k`, leaving out the rows `mine` names.
    fn first(&self, k: &[Value], mine: impl Fn(RowId) -> bool, ctx: &EvalCtx) -> SqlResult<Option<&Keyed>> {
        for row in self.keys.iter().flat_map(|(_, keyed)| keyed) {
            if !mine(row.0) && conflicts(self.x, k, &row.1, ctx)? {
                return Ok(Some(row));
            }
        }
        Ok(None)
    }

    /// A current row that conflicts with `k` and stays, leaving out the rows `mine`
    /// names. Waits for transactions that wrote a conflicting row or are deleting one, as
    /// Postgres' `check_exclusion_or_unique_constraint` does. Rows claimed after `claimed`,
    /// the entry of the row with `k`, do not count: they are checked against it.
    fn conflict(&mut self, k: &[Value], claimed: Option<u64>, mine: impl Fn(RowId) -> bool, ctx: &EvalCtx) -> SqlResult<Option<Keyed>> {
        let mut again = false;
        'again: loop {
            if std::mem::replace(&mut again, true) {
                ctx.txn.start_over()?;
            }
            // The others' uncommitted rows first: one that is not listed any more has been
            // committed before the rows are read, or is gone.
            for other in ctx.txn.excluded_by_others(&self.con) {
                if claimed.is_none_or(|id| other.id < id) && conflicts(self.x, k, &other.key, ctx)? {
                    ctx.txn.await_excluded(&self.con, other.id)?;
                    continue 'again;
                }
            }
            self.read(ctx)?;
            let Some((id, other)) = self.first(k, &mine, ctx)? else { return Ok(None) };
            if ctx.txn.row_stays(self.table.oid, *id)? {
                return Ok(Some((*id, other.clone())));
            }
        }
    }
}

/// One constraint, with the keys of the statement's new rows so far.
struct Checked<'a> {
    current: Current<'a>,
    /// Checked at the end of the statement or at commit, not row by row.
    deferrable: bool,
    /// Each key, and whether the row kept it from the version it replaced.
    added: Vec<(Vec<Value>, bool)>,
}

impl Checked<'_> {
    /// Whether `k` conflicts with a row stored before it, also one that another transaction has not committed:
    /// waits for none (`CEOUC_NOWAIT`).
    fn meets(&mut self, k: &[Value], replaced: &HashSet<RowId>, ctx: &EvalCtx) -> SqlResult<bool> {
        for (earlier, _) in &self.added {
            if conflicts(self.current.x, k, earlier, ctx)? {
                return Ok(true);
            }
        }
        // As in `Current::conflict`: a row not listed any more is among the ones read next.
        for other in ctx.txn.excluded_by_others(&self.current.con) {
            if conflicts(self.current.x, k, &other.key, ctx)? {
                return Ok(true);
            }
        }
        self.current.read(ctx)?;
        Ok(self.current.first(k, |id| replaced.contains(&id), ctx)?.is_some())
    }

    /// A key that conflicts with `k` among the statement's first `n` new rows or the current
    /// ones (then with the row's id), waiting as [`Current::conflict`] does.
    fn conflict(
        &mut self,
        k: &[Value],
        claimed: Option<u64>,
        n: usize,
        replaced: &HashSet<RowId>,
        ctx: &EvalCtx,
    ) -> SqlResult<Option<(Option<RowId>, Vec<Value>)>> {
        for (earlier, _) in &self.added[..n] {
            if conflicts(self.current.x, k, earlier, ctx)? {
                return Ok(Some((None, earlier.clone())));
            }
        }
        Ok(self.current.conflict(k, claimed, |id| replaced.contains(&id), ctx)?.map(|(id, other)| (Some(id), other)))
    }
}

/// A statement's new row versions under the exclusion constraints of its table, in order. A row
/// is claimed before it is checked, as Postgres checks a row that is already in the index:
/// other transactions wait for a statement that waits.
pub(super) struct Exclusions<'a> {
    rules: &'a RowRules,
    each: Vec<Checked<'a>>,
    /// The next row was claimed by [`Exclusions::claim`].
    placed: bool,
}

impl<'a> Exclusions<'a> {
    pub fn new(rules: &'a RowRules) -> Exclusions<'a> {
        let deferrable = |x: &ExclusionCheck| rules.table.constraints.iter().any(|c| c.name == x.name && c.deferrable);
        let checked =
            |x: &'a ExclusionCheck| Checked { current: Current::new(x, &rules.table), deferrable: deferrable(x), added: Vec::new() };
        Exclusions { rules, each: rules.exclusions.iter().map(checked).collect(), placed: false }
    }

    /// Whether [`Exclusions::claim`] claimed the next row; the one after it is not.
    pub fn take_placed(&mut self) -> bool {
        std::mem::take(&mut self.placed)
    }

    /// Claims `row`, which the statement stores as `id` and which replaces `old` for an update, in
    /// constraint `i` of the rules, and checks it there unless the constraint is deferrable; of a deferred
    /// one it notes whether the row conflicts now. `placed` is what [`Exclusions::take_placed`] said
    /// of the row, `replaced` are the rows the statement has replaced or deleted.
    pub fn add(
        &mut self,
        i: usize,
        placed: bool,
        (old, (id, row)): (Option<(RowId, &Row)>, (RowId, &Row)),
        replaced: &HashSet<RowId>,
        ctx: &EvalCtx,
    ) -> SqlResult<()> {
        let c = &mut self.each[i];
        if placed && !c.deferrable {
            return Ok(());
        }
        let x = c.current.x;
        let Some(k) = keys(x, row, ctx)? else { return Ok(()) };
        let constraint = self.rules.table.constraints.iter().find(|con| con.name == x.name);
        if let Some(con) = constraint.filter(|con| ctx.env.constraint_modes.deferred(con)) {
            let in_place = old.filter(|(_, old)| self.rules.excluded_by.iter().all(|s| old.get(*s) == row.get(*s)));
            let stored = match in_place {
                Some((from, _)) => Some(Stored::InPlace { from, id }),
                None => c.meets(&k, replaced, ctx)?.then_some(Stored::Conflicting(id)),
            };
            ctx.state.stored.borrow_mut().extend(stored.map(|s| (con.oid, s)));
        }
        let old = old.map(|(_, old)| keys(x, old, ctx)).transpose()?.flatten();
        // A key the row keeps was checked when it was written.
        let kept = old.is_some_and(|old| same_key(&old, &k));
        if !kept {
            let claim = ctx.txn.claim_excluded(&c.current.con, k.clone());
            let n = c.added.len();
            if !c.deferrable
                && let Some((_, other)) = c.conflict(&k, Some(claim), n, replaced, ctx)?
            {
                return Err(violation(self.rules, x, &k, &other));
            }
        }
        c.added.push((k, kept));
        Ok(())
    }

    /// Whether there are none.
    pub fn is_empty(&self) -> bool {
        self.each.is_empty()
    }

    /// Whether one of the constraints that are not deferrable, or just the one named `only`,
    /// refuses `row`. Claims nothing, also while it waits.
    pub fn refuse(&mut self, only: Option<&str>, row: &Row, replaced: &HashSet<RowId>, ctx: &EvalCtx) -> SqlResult<bool> {
        for c in self.each.iter_mut().filter(|c| !c.deferrable && only.is_none_or(|name| c.current.x.name == name)) {
            let Some(k) = keys(c.current.x, row, ctx)? else { continue };
            let kept = ctx.txn.kept_excluded(&c.current.con, &k);
            let Some((id, _)) = c.conflict(&k, kept, c.added.len(), replaced, ctx)? else { continue };
            // A row committed after the transaction's snapshot cannot be the reason to skip.
            if ctx.txn.isolation() != Isolation::ReadCommitted && id.is_some_and(|id| !ctx.txn.in_snapshot(self.rules.table.oid, id)) {
                return Err(super::concurrent_update());
            }
            return Ok(true);
        }
        Ok(false)
    }

    /// Claims `row`, which [`Exclusions::refuse`] let pass, without waiting, and adds what it
    /// claimed to `claims`. False when a conflicting row has come in between: rows committed
    /// since are read again while the claim is held, so other commits don't matter. Of two rows
    /// that come at the same time the one that claims later gives way, so that neither blocks
    /// the other (Postgres' speculative insertion).
    pub fn claim(&mut self, row: &Row, replaced: &HashSet<RowId>, claims: &mut Vec<Claim>, ctx: &EvalCtx) -> SqlResult<bool> {
        let mut placed = Vec::new();
        for (i, c) in self.each.iter_mut().enumerate().filter(|(_, c)| !c.deferrable) {
            let Some(k) = keys(c.current.x, row, ctx)? else { continue };
            let con = &c.current.con;
            let id = ctx.txn.claim_excluded(con, k.clone());
            claims.push(Claim::Excluded(con.clone(), id));
            for other in ctx.txn.excluded_by_others(con) {
                if other.id < id && conflicts(c.current.x, &k, &other.key, ctx)? {
                    return Ok(false);
                }
            }
            // As in `Current::conflict`: a row not listed any more is among the ones read now.
            if c.current.read(ctx)? && c.current.first(&k, |id| replaced.contains(&id), ctx)?.is_some() {
                return Ok(false);
            }
            placed.push((i, k));
        }
        for (i, k) in placed {
            self.each[i].added.push((k, false));
        }
        self.placed = true;
        Ok(true)
    }

    /// Checks the deferrable constraints over all the rows; deferred ones are queued.
    pub fn finish(&mut self, replaced: &HashSet<RowId>, ctx: &EvalCtx) -> SqlResult<()> {
        let ck = Checks { env: ctx.env, state: ctx.state };
        for c in self.each.iter_mut().filter(|c| c.deferrable) {
            let x = c.current.x;
            if self.rules.table.constraints.iter().any(|con| con.name == x.name && ck.defer(&self.rules.table, con)) {
                continue;
            }
            for i in 0..c.added.len() {
                let (k, kept) = c.added[i].clone();
                if !kept && let Some((_, other)) = c.conflict(&k, None, i, replaced, ctx)? {
                    return Err(violation(self.rules, x, &k, &other));
                }
            }
        }
        Ok(())
    }
}

/// Checks `rows`, in the order this transaction wrote them, against deferrable exclusion constraint
/// `name`, in the latest committed state. As in Postgres, those that `stored` says met a conflict come
/// first, in the order they met it, and may be refused for any row. Of two others that conflict the later
/// one is refused: the earlier one met no conflict.
pub(super) fn check_written(rules: &RowRules, name: &str, rows: &[Written], stored: &[Stored], ctx: &EvalCtx) -> SqlResult<()> {
    let Some(x) = rules.exclusions.iter().find(|x| x.name == name) else { return Ok(()) };
    let mut keyed = Vec::with_capacity(rows.len());
    for row in rows {
        let Some(k) = keys(x, row.new, ctx)? else { continue };
        let old = row.old.map(|old| keys(x, old, ctx)).transpose()?.flatten();
        if !old.is_some_and(|old| same_key(&old, &k)) {
            keyed.push((row.id, k));
        }
    }
    let mut current = Current::new(x, &rules.table);
    // When the check of each row version was due.
    let mut due: HashMap<RowId, usize> = HashMap::new();
    for (n, s) in stored.iter().enumerate() {
        match s {
            Stored::Conflicting(id) => {
                due.insert(*id, n);
            }
            Stored::InPlace { from, id } => {
                due.extend(due.get(from).copied().map(|n| (*id, n)));
                let place = *current.places.get(from).unwrap_or(from);
                current.places.insert(*id, place);
            }
        }
    }
    let (mut met, keyed): (Vec<Keyed>, Vec<Keyed>) = keyed.into_iter().partition(|(id, _)| due.contains_key(id));
    met.sort_by_key(|(id, _)| due.get(id));
    for (id, k) in met {
        if let Some((_, old)) = current.conflict(&k, None, |other| other == id, ctx)? {
            return Err(violation(rules, x, &k, &old));
        }
    }
    // The row itself, and those after it, which are checked against it.
    let mut unchecked: HashSet<RowId> = keyed.iter().map(|(id, _)| *id).collect();
    for (id, k) in keyed {
        let found = current.conflict(&k, None, |other| unchecked.contains(&other), ctx)?;
        unchecked.remove(&id);
        if let Some((_, old)) = found {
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
