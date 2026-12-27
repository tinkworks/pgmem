//! Which row versions the commits after a snapshot replaced without changing the row's key.
//!
//! A `FOR KEY SHARE` lock goes on such an old version (`Txn::lock_version`). Postgres finds the
//! newer ones through the old tuple; here every committed state points to the step that comes
//! after it, so a snapshot keeps the steps it may need, and nobody keeps the ones before it.

use pgmem_catalog::Oid;
use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

/// A row version, and the one that replaced it.
pub(crate) type Replaced = HashMap<(Oid, super::RowId), super::RowId>;

#[derive(Debug)]
struct Step {
    replaced: Replaced,
    next: Lineage,
}

/// A place in the history: the steps from here on.
#[derive(Clone, Debug, Default)]
pub(crate) struct Lineage(Arc<OnceLock<Step>>);

impl Lineage {
    /// Notes what a commit replaced and moves on to the place after it.
    pub(crate) fn advance(&mut self, replaced: Replaced) {
        if replaced.is_empty() {
            return;
        }
        let next = Lineage::default();
        // Only the latest state's place is advanced, under the state's write lock.
        let set = self.0.set(Step { replaced, next: next.clone() });
        debug_assert!(set.is_ok(), "a place in the history has one step after it");
        *self = next;
    }

    /// The latest version of the row whose version here is `id`; `id` when none is known.
    pub(crate) fn latest(&self, table: Oid, id: super::RowId) -> super::RowId {
        let mut at = id;
        let mut place = self;
        while let Some(step) = place.0.get() {
            at = step.replaced.get(&(table, at)).copied().unwrap_or(at);
            place = &step.next;
        }
        at
    }
}

impl Drop for Lineage {
    /// Frees the steps one by one: a long chain would recurse once for each.
    fn drop(&mut self) {
        let mut place = std::mem::take(&mut self.0);
        while let Some(mut step) = Arc::get_mut(&mut place).and_then(OnceLock::take) {
            place = std::mem::take(&mut step.next.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn step(old: u64, new: u64) -> Replaced {
        HashMap::from([((1, old), new)])
    }

    #[test]
    fn a_place_knows_only_the_steps_after_it() {
        let mut now = Lineage::default();
        let start = now.clone();
        now.advance(step(1, 2));
        let middle = now.clone();
        now.advance(Replaced::default());
        now.advance(step(2, 3));
        assert_eq!((start.latest(1, 1), middle.latest(1, 2), now.latest(1, 2)), (3, 3, 2));
        assert_eq!((middle.latest(1, 1), start.latest(9, 1)), (1, 1), "another version, another table");
    }

    #[test]
    fn a_long_history_is_freed_without_recursion() {
        let mut now = Lineage::default();
        let start = now.clone();
        for id in 0..200_000 {
            now.advance(step(id, id + 1));
        }
        assert_eq!(start.latest(1, 0), 200_000);
        drop(start);
        assert_eq!(Arc::strong_count(&now.0), 1);
    }
}
