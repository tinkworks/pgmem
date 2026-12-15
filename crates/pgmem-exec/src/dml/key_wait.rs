//! In-flight unique keys (#318): a statement that inserts a key another transaction inserted
//! and has not committed waits for that transaction, as Postgres' index insertion does.
//!
//! Before applying its rows, an INSERT (or an UPDATE that changes a key) claims the keys of
//! its non-deferrable unique indexes. A claim another transaction holds is waited for; once
//! it ends, the statement reruns on a fresh snapshot (READ COMMITTED), which now shows the
//! committed row: a plain INSERT fails with 23505 at the statement, ON CONFLICT skips or
//! updates. A key committed after the statement's snapshot but before its claim is caught
//! the same way, by looking it up among the rows committed since the snapshot.
//!
//! REPEATABLE READ and SERIALIZABLE do not rerun: a key another transaction committed
//! (before or while this one waited) fails a plain INSERT with 23505 at REPEATABLE READ, as
//! Postgres' index check does, and with 40001 under SERIALIZABLE or for ON CONFLICT, whose
//! arbiter cannot see the row.

use super::{deferrable, pad, unique_key, unique_violation};
use crate::bind::dml::RowRules;
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_storage::Isolation;
use pgmem_types::{SqlError, SqlResult, Value, code};

/// Claims the unique keys of `rows` (each new row, with the version it replaces for an
/// update: a key it keeps is already protected by the row lock). `on_conflict`: the rows
/// come from INSERT ... ON CONFLICT.
pub(crate) fn claim(rules: &RowRules, rows: &[(&Row, Option<&Row>)], on_conflict: bool, ctx: &EvalCtx) -> SqlResult<()> {
    let table = &rules.table;
    let mut keys = Vec::new();
    let mut probes = Vec::new();
    for u in rules.uniques.iter().filter(|u| !deferrable(rules, u)) {
        for (row, old) in rows {
            let Some(k) = unique_key(u, row, ctx)? else { continue };
            if let Some(old) = old
                && unique_key(u, old, ctx)?.as_ref() == Some(&k)
            {
                continue;
            }
            keys.push((u.name.clone(), k.clone()));
            probes.push((u, k, *row));
        }
    }
    if keys.is_empty() {
        return Ok(());
    }
    let read_committed = ctx.txn.isolation() == Isolation::ReadCommitted;
    if ctx.txn.claim_keys(table.oid, keys)? && read_committed {
        return Err(ctx.txn.concurrent_key());
    }
    for (u, k, row) in probes {
        let committed = if u.exprs.is_empty() {
            let vals: Vec<Value> = u.columns.iter().map(|c| row.get(*c).cloned().unwrap_or(Value::Null)).collect();
            ctx.txn.committed_since_snapshot(table, &u.columns, Some(&vals))
        } else {
            ctx.txn.committed_since_snapshot(table, &[], None)
        };
        for (_, mut other) in committed {
            pad(&mut other, table);
            if unique_key(u, &other, ctx)?.as_ref() == Some(&k) {
                return Err(match ctx.txn.isolation() {
                    Isolation::ReadCommitted => ctx.txn.concurrent_key(),
                    Isolation::RepeatableRead if !on_conflict => unique_violation(table, u, row, ctx),
                    _ => SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"),
                });
            }
        }
    }
    Ok(())
}
