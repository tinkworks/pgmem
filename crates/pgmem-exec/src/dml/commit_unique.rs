//! The commit-time re-check of unique indexes on expressions or with a predicate (#317).
//!
//! An INSERT waits for a concurrent inserter of the same key (`key_wait`, #318) and fails
//! at the statement. This is the backstop for writers that claim no key (MERGE, referential
//! actions): storage re-checks plain-column unique indexes at COMMIT against the latest
//! committed rows; it cannot evaluate expressions or predicates, so it calls this for every
//! table a committing transaction inserted into. The later committer fails with 23505.

use super::{pad, unique_key, unique_violation};
use crate::bind::Binder;
use crate::eval::{EvalCtx, StatementState};
use crate::plan::Row;
use crate::session::SessionEnv;
use pgmem_storage::{CommitTable, Txn};
use pgmem_types::{GroupKey, SqlResult, Value};
use std::collections::HashSet;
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
    for u in rules.uniques.iter().filter(|u| !u.exprs.is_empty() || u.predicate.is_some()) {
        // The inserted rows in the index, in insertion (row id) order.
        let mut keys = HashSet::new();
        let mut mine: Vec<(Vec<GroupKey>, Row)> = Vec::new();
        for (_, r) in table.inserted() {
            let row = padded(r);
            let Some(k) = unique_key(u, &row, &ctx)? else { continue };
            if !keys.insert(k.clone()) {
                return Err(unique_violation(&def, u, &row, &ctx));
            }
            mine.push((k, row));
        }
        if mine.is_empty() {
            continue;
        }
        if u.exprs.is_empty() {
            // A partial index on columns: look the key up, then apply the predicate.
            for (k, row) in &mine {
                let vals: Vec<Value> = u.columns.iter().map(|c| row[*c].clone()).collect();
                for (_, other) in table.committed_with_key(&u.columns, &vals) {
                    if unique_key(u, &padded(other), &ctx)?.as_ref() == Some(k) {
                        return Err(unique_violation(&def, u, row, &ctx));
                    }
                }
            }
        } else {
            let mut committed = HashSet::new();
            for (_, other) in table.committed() {
                if let Some(k) = unique_key(u, &padded(other), &ctx)? {
                    committed.insert(k);
                }
            }
            if let Some((_, row)) = mine.iter().find(|(k, _)| committed.contains(k)) {
                return Err(unique_violation(&def, u, row, &ctx));
            }
        }
    }
    Ok(())
}
