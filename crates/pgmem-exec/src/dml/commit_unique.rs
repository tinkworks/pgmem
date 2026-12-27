//! The commit-time re-check of unique indexes on expressions or with a predicate (#317).
//!
//! An INSERT waits for a concurrent inserter of the same key (`unique`, #318) and fails
//! at the statement. This is the backstop for writers that claim no key (referential actions,
//! deferrable constraints): storage re-checks plain-column unique indexes at COMMIT against
//! the latest committed rows; it cannot evaluate expressions or predicates, so it calls this
//! for every table a committing transaction inserted into. The later committer fails with 23505.

use super::{pad, unique_key, unique_violation};
use crate::bind::Binder;
use crate::eval::{EvalCtx, StatementState};
use crate::plan::Row;
use crate::session::SessionEnv;
use pgmem_storage::{CommitTable, Txn};
use pgmem_types::{GroupKey, SqlResult, Value};
use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::Arc;

/// Fails when a row `table`'s transaction inserted has the key of another of its rows, or of
/// a committed row it keeps, in a unique index on expressions or with a predicate.
pub(crate) fn recheck(txn: &Txn, table: &CommitTable, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let def = table.def();
    if !def.indexes.iter().any(|i| i.unique && i.ready && (!i.exprs.is_empty() || i.predicate.is_some())) {
        return Ok(());
    }
    // Details show what the current role may read, as in the statement that inserted.
    let catalog = Arc::new(txn.catalog().clone());
    crate::detail_privileges::as_reader(&catalog, env, || recheck_indexes(txn, table, env, state))
}

fn recheck_indexes(txn: &Txn, table: &CommitTable, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let def = Arc::new(table.def().clone());
    let rules = Binder::new(txn.catalog(), &[]).bind_row_rules(&def)?;
    let ctx = EvalCtx::new(txn, &[], env, state);
    let padded = |r: &Row| {
        let mut r = r.clone();
        pad(&mut r, &def);
        r
    };
    let mut mine_to_store = Vec::new();
    for u in rules.uniques.iter().filter(|u| !u.exprs.is_empty() || u.predicate.is_some()) {
        let mut hasher = DefaultHasher::new();
        format!("{u:?}").hash(&mut hasher);
        let rule_hash = hasher.finish();
        let cache = txn.database().expr_keys(def.oid, rule_hash);
        // The inserted rows in the index, in insertion (row id) order.
        let mut keys = HashSet::new();
        let mut mine: Vec<(u64, Vec<GroupKey>, Row)> = Vec::new();
        let mut mine_entries = HashMap::new();
        for (id, r) in table.inserted() {
            let row = padded(r);
            let Some(k) = unique_key(u, &row, &ctx)? else {
                mine_entries.insert(id, None);
                continue;
            };
            if !keys.insert(k.clone()) {
                return Err(unique_violation(&def, u, &row, &ctx));
            }
            mine_entries.insert(id, Some(k.clone()));
            mine.push((id, k, row));
        }
        if mine.is_empty() {
            continue;
        }
        if u.exprs.is_empty() {
            // A partial index on columns: look the key up, then apply the predicate.
            for (_, k, row) in &mine {
                let vals: Vec<Value> = u.columns.iter().map(|c| row[*c].clone()).collect();
                for (_, other) in table.committed_with_key(&u.columns, &vals) {
                    if unique_key(u, &padded(other), &ctx)?.as_ref() == Some(k) {
                        return Err(unique_violation(&def, u, row, &ctx));
                    }
                }
            }
        } else {
            let mut committed = HashSet::new();
            let mut to_store = HashMap::new();
            for (id, other) in table.committed() {
                let key = match cache.get(&id) {
                    Some(key) => key.clone(),
                    None => {
                        let key = unique_key(u, &padded(other), &ctx)?;
                        to_store.insert(id, key.clone());
                        key
                    }
                };
                if let Some(k) = key {
                    committed.insert(k);
                }
            }
            // Existing rows have valid keys even if this commit fails.
            txn.database().store_expr_keys(def.oid, rule_hash, to_store);
            if let Some((_, _, row)) = mine.iter().find(|(_, k, _)| committed.contains(k)) {
                return Err(unique_violation(&def, u, row, &ctx));
            }
            mine_to_store.push((rule_hash, mine_entries));
        }
    }
    // An inserted row id is committed only if every unique rule recheck succeeded.
    for (rule_hash, entries) in mine_to_store {
        txn.database().store_expr_keys(def.oid, rule_hash, entries);
    }
    Ok(())
}
