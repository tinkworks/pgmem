//! The arbiters of INSERT ... ON CONFLICT: the indexes a proposed row must not clash with.
//!
//! Postgres' `ExecCheckIndexConstraints` tries them per row, in the order of the indexes' OIDs, and
//! refuses a deferrable constraint when it gets to it. So a row that clashes with an earlier arbiter
//! is still skipped or updated, and a statement without rows succeeds.

use super::unique::Inserter;
use super::{deferrable, indexed, unique_key};
use crate::bind::OnConflictPlan;
use crate::bind::dml::{ExclusionCheck, RowRules, UniqueCheck};
use crate::eval::EvalCtx;
use crate::plan::Row;
use pgmem_storage::RowId;
use pgmem_types::{SqlError, SqlResult, code};
use std::collections::BTreeMap;

enum Arbiter<'a> {
    Unique(&'a UniqueCheck),
    /// Only one that comes before a deferrable arbiter: [`Inserter::place`] checks the others.
    Exclusion(&'a ExclusionCheck),
}

/// What a proposed row clashes with.
pub(super) enum Conflict {
    /// A stored row, in its latest version.
    Stored(RowId, Row),
    /// A row this statement inserts.
    Added,
    /// A row an exclusion constraint compares it to.
    Excluded,
}

pub(super) struct Arbiters<'a> {
    rules: &'a RowRules,
    /// In the order of their OIDs, up to the first deferrable one.
    usable: Vec<Arbiter<'a>>,
    /// The first deferrable constraint among them.
    deferrable: Option<&'a str>,
}

impl<'a> Arbiters<'a> {
    pub fn new(rules: &'a RowRules, plan: &'a OnConflictPlan) -> Arbiters<'a> {
        let table = &rules.table;
        let oid = |name: &str| table.indexes.iter().find(|i| i.name == name).map(|i| i.oid);
        let mut all: Vec<_> = match &plan.arbiters {
            Some(named) => named.iter().map(|u| (oid(&u.name), u.name.as_str(), Arbiter::Unique(u))).collect(),
            None => {
                let uniques = rules.uniques.iter().map(|u| (oid(&u.name), u.name.as_str(), Arbiter::Unique(u)));
                uniques.chain(rules.exclusions.iter().map(|x| (oid(&x.name), x.name.as_str(), Arbiter::Exclusion(x)))).collect()
            }
        };
        all.sort_by_key(|(oid, ..)| *oid);
        let first = all.iter().position(|(_, name, _)| deferrable(rules, name));
        let refused = first.map(|at| all[at].1);
        all.truncate(first.unwrap_or(all.len()));
        let usable = all.into_iter().map(|(.., a)| a).filter(|a| refused.is_some() || matches!(a, Arbiter::Unique(_))).collect();
        Arbiters { rules, usable, deferrable: refused }
    }

    /// The first conflict of `row` with a stored row or one of this statement: `updated` are the new
    /// versions of the rows it updated, `pending` the rows it inserts.
    pub fn conflict(
        &self,
        inserter: &mut Inserter,
        updated: &BTreeMap<RowId, Row>,
        pending: &[Row],
        row: &Row,
        ctx: &EvalCtx,
    ) -> SqlResult<Option<Conflict>> {
        for a in &self.usable {
            let u = match a {
                Arbiter::Unique(u) => u,
                Arbiter::Exclusion(x) => {
                    if inserter.refused_by(x, row, ctx)? {
                        return Ok(Some(Conflict::Excluded));
                    }
                    continue;
                }
            };
            let Some(k) = unique_key(u, row, ctx)? else { continue };
            let stored = indexed::first_match(&inserter.stored, updated, u, &k, row, ctx)?;
            if let Some(index) = self.rules.table.indexes.iter().find(|i| i.name == u.name) {
                ctx.txn.count_index_scans(self.rules.table.oid, index.oid, 1, usize::from(stored.is_some()));
            }
            if let Some((id, r)) = stored {
                return Ok(Some(Conflict::Stored(id, r)));
            }
            for r in pending {
                if unique_key(u, r, ctx)?.as_ref() == Some(&k) {
                    return Ok(Some(Conflict::Added));
                }
            }
            // Another transaction's uncommitted key decides whether the row gets to the
            // deferrable constraint; without one, `Inserter::place` waits.
            if self.deferrable.is_some() {
                inserter.await_key(u, k, row, ctx)?;
            }
        }
        match self.deferrable {
            Some(name) => Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
            )
            .with_table(&self.rules.table.name)
            .with_constraint(name)),
            None => Ok(None),
        }
    }
}
