//! Unique indexes under INSERT, UPDATE and MERGE, checked as Postgres' index insertion does:
//! row by row, index by index, waiting for other transactions' uncommitted changes (#318, #458).
//!
//! A row meets the row versions that hold its key. One another transaction deleted or replaced
//! without committing is waited for, whatever that transaction will do: if it commits, the key
//! is free (or held by the row's new version), if it rolls back, the key is taken. One that is
//! already gone does not count, even when this transaction's snapshot still shows it. Then the
//! row claims its key, waiting for another transaction that inserted the key and has not
//! committed. It holds no claim on the key while it waits for a delete: the deleting transaction
//! may insert the key again. A row of INSERT ... ON CONFLICT claims all its arbiters' keys
//! together or none ([`Inserter::place`]), so one that is skipped leaves no claim. Rows are locked, marked as replaced and their keys claimed one by
//! one, so a statement that waits holds what it did to the rows before.
//!
//! A key committed after the statement's snapshot fails a plain INSERT, UPDATE or MERGE with
//! 23505 at once: Postgres does not run the statement again. (SERIALIZABLE fails with 40001.)
//! ON CONFLICT has to see the row: at READ COMMITTED the statement reruns on a fresh snapshot
//! and skips or updates it, at the stricter levels it fails with 40001.

use super::exclusion::Exclusions;
use super::kept_keys::{KeptKeys, KeyOf, RowsByKey};
use super::{Checks, Written, deferrable, pad, unique_key, unique_violation};
use crate::bind::dml::{ComputedIndex, ExclusionCheck, IndexRule, RowRules, UniqueCheck};
use crate::eval::{EvalCtx, eval, eval_pred};
use crate::plan::Row;
use pgmem_catalog::TableDef;
use pgmem_storage::locks::{Claimed, KeyId};
use pgmem_storage::{Claim, Isolation, RowId};
use pgmem_types::{GroupKey, SqlError, SqlResult, Value, code};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

/// The rows a table held when the statement started, found by unique key: through the storage
/// hash indexes, so one row costs O(1) in the size of the table (#218), or for an expression
/// index through a map read on first use.
pub(super) struct Stored<'a> {
    pub table: &'a TableDef,
    /// The rows by the keys of the expression indexes, which other [`Stored`]s of the statement may share.
    kept: Rc<KeptKeys>,
    /// The maps of `kept` that were brought up to date for this one.
    read: RefCell<HashMap<String, Rc<RowsByKey>>>,
}

impl<'a> Stored<'a> {
    fn new(table: &'a TableDef, kept: Rc<KeptKeys>) -> Stored<'a> {
        Stored { table, kept, read: RefCell::default() }
    }

    /// The rows whose key in `u` is `k`, in heap order; `row` is a row with that key.
    pub fn with_key(&self, u: &UniqueCheck, k: &[GroupKey], row: &Row, ctx: &EvalCtx) -> SqlResult<Vec<(RowId, Row)>> {
        if u.exprs.is_empty() {
            return holding(u, k, ctx.txn.lookup_latest(self.table, &u.columns, &key_values(u, row)), self.table, ctx);
        }
        let read = self.read.borrow().get(&u.name).cloned();
        let by_key = match read {
            Some(by_key) => by_key,
            None => {
                let by_key = self.kept.of(KeyOf::Index(self.table.oid, u.name.clone()));
                by_key.refresh(self.table, ctx.txn, |r| unique_key(u, r, ctx))?;
                self.read.borrow_mut().insert(u.name.clone(), Rc::clone(&by_key));
                by_key
            }
        };
        Ok(by_key.rows(self.table, ctx.txn, k))
    }

    /// Whether a stored row not among `replaced` holds the key and stays.
    fn taken(&self, u: &UniqueCheck, k: &[GroupKey], row: &Row, replaced: &HashSet<RowId>, ctx: &EvalCtx) -> SqlResult<bool> {
        for (id, _) in self.with_key(u, k, row, ctx)? {
            if !replaced.contains(&id) && ctx.txn.row_stays(self.table.oid, id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// A row committed after the statement's snapshot that holds the key.
    fn newer(&self, u: &UniqueCheck, k: &[GroupKey], row: &Row, ctx: &EvalCtx) -> SqlResult<Option<RowId>> {
        let newer = if u.exprs.is_empty() {
            ctx.txn.committed_since_snapshot(self.table, &u.columns, Some(&key_values(u, row)))
        } else {
            ctx.txn.committed_since_snapshot(self.table, &[], None)
        };
        Ok(holding(u, k, newer, self.table, ctx)?.first().map(|(id, _)| *id))
    }

    /// Whether a row committed after the statement's snapshot holds the key and stays.
    fn taken_since(&self, u: &UniqueCheck, k: &[GroupKey], row: &Row, ctx: &EvalCtx) -> SqlResult<bool> {
        while let Some(id) = self.newer(u, k, row, ctx)? {
            if ctx.txn.row_stays(self.table.oid, id)? {
                return Ok(true);
            }
            // It is gone; an update may have left a new version with the key.
            ctx.txn.start_over()?;
        }
        Ok(false)
    }
}

fn key_values(u: &UniqueCheck, row: &Row) -> Vec<Value> {
    u.columns.iter().map(|c| row.get(*c).cloned().unwrap_or(Value::Null)).collect()
}

/// Computes the entry that `row`, which replaces `old` for an update, gets in `index`, if any, and drops it:
/// only its errors matter.
fn compute_entry(index: &ComputedIndex, old: Option<&Row>, row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
    if old.is_some_and(|old| index.entered_by.iter().all(|s| old.get(*s) == row.get(*s))) {
        return Ok(());
    }
    if let Some(p) = &index.predicate
        && !eval_pred(p, row, ctx)?
    {
        return Ok(());
    }
    index.exprs.iter().try_for_each(|e| eval(e, row, ctx).map(drop))
}

/// `rows`, padded, whose key in `u` is `k`.
fn holding(u: &UniqueCheck, k: &[GroupKey], rows: Vec<(RowId, Row)>, table: &TableDef, ctx: &EvalCtx) -> SqlResult<Vec<(RowId, Row)>> {
    let mut out = Vec::new();
    for (id, mut r) in rows {
        pad(&mut r, table);
        if unique_key(u, &r, ctx)?.as_deref() == Some(k) {
            out.push((id, r));
        }
    }
    Ok(out)
}

/// A statement's new row versions going into the unique indexes of its table, in order.
pub(super) struct Inserter<'a> {
    pub rules: &'a RowRules,
    pub stored: Stored<'a>,
    /// The rows come from INSERT ... ON CONFLICT.
    on_conflict: bool,
    /// The stored rows replaced or deleted so far.
    replaced: HashSet<RowId>,
    /// The index names, as [`KeyId`] has them.
    names: Vec<Arc<str>>,
    /// The keys of the rows added so far.
    added: HashSet<Arc<KeyId>>,
    /// The keys [`Inserter::place`] claimed for the next row.
    placed: Vec<Arc<KeyId>>,
    exclusions: Exclusions<'a>,
}

impl<'a> Inserter<'a> {
    pub fn new(rules: &'a RowRules, on_conflict: bool) -> Inserter<'a> {
        Inserter::sharing(rules, on_conflict, Rc::default())
    }

    /// [`Inserter::new`] for one of several that a statement makes for the table: they share `kept`.
    pub fn sharing(rules: &'a RowRules, on_conflict: bool, kept: Rc<KeptKeys>) -> Inserter<'a> {
        let stored = Stored::new(&rules.table, kept);
        Inserter {
            rules,
            stored,
            on_conflict,
            replaced: HashSet::new(),
            names: rules.uniques.iter().map(|u| u.name.as_str().into()).collect(),
            added: HashSet::new(),
            placed: Vec::new(),
            exclusions: Exclusions::new(rules),
        }
    }

    /// The statement deletes stored row `id`.
    pub fn remove(&mut self, id: RowId, ctx: &EvalCtx) {
        ctx.txn.claim_delete(self.rules.table.oid, id);
        self.replaced.insert(id);
    }

    /// Checks and claims the keys of `row`, which replaces the stored row `old` for an update,
    /// in the indexes checked at once and in the exclusion constraints, and computes the entries of
    /// the other indexes for their errors, all in the order of the indexes' creation. Rows not added
    /// yet still hold their old keys, so `SET pos = pos + 1` fails on the transient duplicate as in
    /// Postgres. The statement stores `row` as `id`.
    pub fn add(&mut self, old: Option<(RowId, &Row)>, (id, row): (RowId, &Row), ctx: &EvalCtx) -> SqlResult<()> {
        if let Some((replaced, _)) = old {
            self.remove(replaced, ctx);
        }
        let versions = (old, (id, row));
        let old = old.map(|(_, old)| old);
        let rules = self.rules;
        let placed = std::mem::take(&mut self.placed);
        let excluded = self.exclusions.take_placed();
        for index in &rules.indexes {
            match *index {
                IndexRule::Unique(i) => self.add_key(i, &placed, old, row, ctx)?,
                IndexRule::Computed(i) => compute_entry(&rules.computed[i], old, row, ctx)?,
                IndexRule::Exclusion(i) => self.exclusions.add(i, excluded, versions, &self.replaced, ctx)?,
            }
        }
        Ok(())
    }

    /// [`Inserter::add`] for unique index `i` of the rules; `placed` are the keys claimed for the row before.
    fn add_key(&mut self, i: usize, placed: &[Arc<KeyId>], old: Option<&Row>, row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
        let (table, u) = (&self.rules.table, &self.rules.uniques[i]);
        if deferrable(self.rules, &u.name) {
            return Ok(());
        }
        let Some(k) = unique_key(u, row, ctx)? else { return Ok(()) };
        // A key the row keeps is protected by its row lock.
        let kept = match old {
            Some(old) => unique_key(u, old, ctx)?.as_ref() == Some(&k),
            None => false,
        };
        let id: Arc<KeyId> = Arc::new((table.oid, Arc::clone(&self.names[i]), k));
        if !self.added.insert(Arc::clone(&id)) {
            return Err(unique_violation(table, u, row, ctx));
        }
        if kept || placed.contains(&id) {
            return Ok(());
        }
        if self.stored.taken(u, &id.2, row, &self.replaced, ctx)? {
            return Err(unique_violation(table, u, row, ctx));
        }
        loop {
            let held = ctx.txn.claim_key(&id)? == Claimed::Held;
            if self.stored.newer(u, &id.2, row, ctx)?.is_none() {
                return Ok(());
            }
            if !held {
                ctx.txn.unclaim(&Claim::Key(Arc::clone(&id)));
            }
            if self.stored.taken_since(u, &id.2, row, ctx)? {
                return Err(self.newer_conflict(u, row, ctx));
            }
            ctx.txn.start_over()?;
        }
    }

    /// Whether exclusion constraint `x`, which is not deferrable, refuses `row`. Claims nothing.
    pub fn refused_by(&mut self, x: &ExclusionCheck, row: &Row, ctx: &EvalCtx) -> SqlResult<bool> {
        self.exclusions.refuse(Some(&x.name), row, &self.replaced, ctx)
    }

    /// Waits for another transaction that inserted key `k`, the one of `row` in `u`, without claiming
    /// it, and fails as [`Inserter::place`] does when it has committed the key.
    pub fn await_key(&self, u: &UniqueCheck, k: Vec<GroupKey>, row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
        let id: Arc<KeyId> = Arc::new((self.rules.table.oid, u.name.as_str().into(), k));
        ctx.txn.await_key(&id)?;
        if self.stored.taken_since(u, &id.2, row, ctx)? {
            return Err(self.newer_conflict(u, row, ctx));
        }
        Ok(())
    }

    /// INSERT ... ON CONFLICT: claims the keys of `row` in the arbiter indexes, or without a
    /// target in every index and exclusion constraint. None of them is deferrable:
    /// [`super::arbiters::Arbiters::conflict`] refuses those. The row holds none of the keys
    /// while it waits for another transaction, as in Postgres, which looks for conflicts before
    /// it inserts. False when an exclusion constraint refuses the row; then nothing is claimed.
    /// Call when no stored row has the keys, and before [`Inserter::add`].
    pub fn place(&mut self, row: &Row, arbiters: Option<&[UniqueCheck]>, ctx: &EvalCtx) -> SqlResult<bool> {
        let any = arbiters.is_none() && !self.exclusions.is_empty();
        let mut keys: Vec<(&UniqueCheck, Arc<KeyId>)> = Vec::new();
        for (i, u) in self.rules.uniques.iter().enumerate() {
            if arbiters.is_none_or(|named| named.iter().any(|a| a.name == u.name))
                && let Some(k) = unique_key(u, row, ctx)?
            {
                keys.push((u, Arc::new((self.rules.table.oid, Arc::clone(&self.names[i]), k))));
            }
        }
        let mut wait = any;
        loop {
            if wait {
                for (u, id) in &keys {
                    ctx.txn.await_key(id)?;
                    if self.stored.taken_since(u, &id.2, row, ctx)? {
                        return Err(self.newer_conflict(u, row, ctx));
                    }
                }
            }
            if any && self.exclusions.refuse(None, row, &self.replaced, ctx)? {
                return Ok(false);
            }
            let mut claims = Vec::new();
            if self.claim_all(&keys, any, row, &mut claims, ctx)? {
                self.placed = keys.into_iter().map(|(_, id)| id).collect();
                return Ok(true);
            }
            claims.iter().for_each(|c| ctx.txn.unclaim(c));
            ctx.txn.start_over()?;
            wait = true;
        }
    }

    /// Claims `keys`, and with `any` the exclusion constraints, without waiting, adding what it
    /// claimed to `claims`. False when another transaction was there first.
    fn claim_all(
        &mut self,
        keys: &[(&UniqueCheck, Arc<KeyId>)],
        any: bool,
        row: &Row,
        claims: &mut Vec<Claim>,
        ctx: &EvalCtx,
    ) -> SqlResult<bool> {
        for (u, id) in keys {
            match ctx.txn.try_claim_key(id) {
                Claimed::Busy => return Ok(false),
                Claimed::New => claims.push(Claim::Key(Arc::clone(id))),
                Claimed::Held => {}
            }
            if self.stored.newer(u, &id.2, row, ctx)?.is_some() {
                return Ok(false);
            }
        }
        Ok(!any || self.exclusions.claim(row, &self.replaced, claims, ctx)?)
    }

    /// The error of a key that a row committed after the statement's snapshot holds.
    fn newer_conflict(&self, u: &UniqueCheck, row: &Row, ctx: &EvalCtx) -> SqlError {
        match (ctx.txn.isolation(), self.on_conflict) {
            (Isolation::Serializable, _) | (Isolation::RepeatableRead, true) => {
                SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
            }
            (Isolation::ReadCommitted, true) => ctx.txn.concurrent_key(),
            _ => unique_violation(&self.rules.table, u, row, ctx),
        }
    }

    /// Checks the deferrable constraints (queued for commit when deferred) over `rows`, all the
    /// new row versions.
    pub fn finish(&mut self, rows: &[&Row], ctx: &EvalCtx) -> SqlResult<()> {
        let ck = Checks { env: ctx.env, state: ctx.state };
        for u in self.rules.uniques.iter().filter(|u| deferrable(self.rules, &u.name)) {
            if self.rules.table.constraints.iter().any(|c| c.name == u.name && ck.defer(&self.rules.table, c)) {
                continue;
            }
            let mut added = HashSet::new();
            for row in rows {
                let Some(k) = unique_key(u, row, ctx)? else { continue };
                if self.stored.taken(u, &k, row, &self.replaced, ctx)? || self.stored.taken_since(u, &k, row, ctx)? || !added.insert(k) {
                    return Err(unique_violation(&self.rules.table, u, row, ctx));
                }
            }
        }
        self.exclusions.finish(&self.replaced, ctx)
    }
}

/// Checks `rows`, which this transaction wrote, against deferrable unique constraint `name`, in the
/// latest committed state.
pub(super) fn check_written(rules: &RowRules, name: &str, rows: &[Written], ctx: &EvalCtx) -> SqlResult<()> {
    let table = &rules.table;
    let Some(u) = rules.uniques.iter().find(|u| u.name == name) else { return Ok(()) };
    for &Written { id, old, new: row } in rows {
        let Some(k) = unique_key(u, row, ctx)? else { continue };
        if let Some(old) = old
            && unique_key(u, old, ctx)?.as_ref() == Some(&k)
        {
            continue;
        }
        // A constraint's index has neither expressions nor a predicate. A row that is gone after
        // a wait may have a new version with the key: look again.
        while let Some((other, _)) =
            ctx.txn.lookup_current(table, &u.columns, &key_values(u, row)).into_iter().find(|(other, _)| *other != id)
        {
            if ctx.txn.row_stays(table.oid, other)? {
                return Err(unique_violation(table, u, row, ctx));
            }
            ctx.txn.start_over()?;
        }
    }
    Ok(())
}
