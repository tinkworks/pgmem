//! Advisory locks (`pg_advisory_lock` and friends): one lock table shared by every session.
//! Locks are re-entrant per session and either session-level (held until unlocked or the
//! session ends) or transaction-level (released when the transaction ends). A session never
//! conflicts with itself; exclusive conflicts with anything another session holds, shared
//! only with another session's exclusive.

use crate::wait::{Blocked, WaitGraph, WaitKind, WaitLimits, wait_until_free};
use pgmem_types::SqlResult;
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

/// `pg_locks`' identification of an advisory lock: a bigint key is (high, low, 1), a pair of
/// int4 keys is (first, second, 2).
pub type AdvisoryKey = (u32, u32, u16);

#[derive(Clone, Debug)]
struct Holder {
    pid: i32,
    shared: bool,
    xact: bool,
    count: u32,
}

/// One held lock, as `pg_locks` lists it.
#[derive(Clone, Debug)]
pub struct HeldLock {
    pub key: AdvisoryKey,
    pub pid: i32,
    pub shared: bool,
}

/// An advisory lock request currently blocked by another session.
#[derive(Clone, Copy, Debug)]
pub struct WantedLock {
    pub key: AdvisoryKey,
    pub pid: i32,
    pub shared: bool,
}

#[derive(Default)]
pub struct AdvisoryLocks {
    table: Mutex<HashMap<AdvisoryKey, Vec<Holder>>>,
    released: Condvar,
    /// The lock each waiting backend wants (key, shared), so a release can recompute the
    /// waiters' edges in the wait graph at once. Lock order: `table`, then this.
    wanted: Mutex<HashMap<i32, (AdvisoryKey, bool)>>,
}

impl std::fmt::Debug for AdvisoryLocks {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AdvisoryLocks").finish_non_exhaustive()
    }
}

fn conflicts(holders: &[Holder], pid: i32, shared: bool) -> bool {
    holders.iter().any(|h| h.pid != pid && (!shared || !h.shared))
}

/// The other sessions whose locks on `key` block `pid`.
fn blocking(t: &HashMap<AdvisoryKey, Vec<Holder>>, key: AdvisoryKey, pid: i32, shared: bool) -> Vec<i32> {
    let hs = t.get(&key).map(Vec::as_slice).unwrap_or_default();
    hs.iter().filter(|h| h.pid != pid && (!shared || !h.shared)).map(|h| h.pid).collect()
}

/// What blocks `pid`'s request, with the lock as a deadlock report names it.
fn blocked(t: &HashMap<AdvisoryKey, Vec<Holder>>, key: AdvisoryKey, pid: i32, shared: bool) -> Blocked {
    let mode = if shared { "ShareLock" } else { "ExclusiveLock" };
    Blocked::holders(blocking(t, key, pid, shared), format!("{mode} on advisory lock [0,{},{},{}]", key.0, key.1, key.2))
}

impl AdvisoryLocks {
    fn lock_table(&self) -> MutexGuard<'_, HashMap<AdvisoryKey, Vec<Holder>>> {
        self.table.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn grant(holders: &mut Vec<Holder>, pid: i32, shared: bool, xact: bool) {
        match holders.iter_mut().find(|h| h.pid == pid && h.shared == shared && h.xact == xact) {
            Some(h) => h.count += 1,
            None => holders.push(Holder { pid, shared, xact, count: 1 }),
        }
    }

    /// `pg_try_advisory_*lock*`: takes the lock if no other session's lock conflicts.
    pub fn try_lock(&self, key: AdvisoryKey, pid: i32, shared: bool, xact: bool) -> bool {
        let mut t = self.lock_table();
        let holders = t.entry(key).or_default();
        if conflicts(holders, pid, shared) {
            return false;
        }
        Self::grant(holders, pid, shared, xact);
        true
    }

    /// `pg_advisory_*lock*`: waits until the lock can be taken, within `limits`
    /// (`lock_timeout`, deadlock detection with the row locks in `graph`).
    pub fn lock(&self, key: AdvisoryKey, pid: i32, shared: bool, xact: bool, limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<()> {
        let blockers = |t: &mut HashMap<AdvisoryKey, Vec<Holder>>| blocked(t, key, pid, shared);
        self.wanted_map().insert(pid, (key, shared));
        let waited =
            wait_until_free(self.lock_table(), &self.released, graph, pid, WaitKind::Advisory, limits, blockers, |_| graph.wake_tables());
        self.wanted_map().remove(&pid);
        let (mut t, _) = waited?;
        Self::grant(t.entry(key).or_default(), pid, shared, xact);
        Ok(())
    }

    fn wanted_map(&self) -> MutexGuard<'_, HashMap<i32, (AdvisoryKey, bool)>> {
        self.wanted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// After a release: each waiter's edges are its remaining blockers, before any waiter
    /// runs, so a deadlock check never follows an edge to a lock already given up.
    fn refresh_waiters(&self, t: &HashMap<AdvisoryKey, Vec<Holder>>, graph: &WaitGraph) {
        for (pid, (key, shared)) in self.wanted_map().iter() {
            graph.set_blockers(*pid, &blocking(t, *key, *pid, *shared));
        }
    }

    /// What blocks a request, which counts as waiting while something does (the lock model).
    #[cfg(test)]
    pub(crate) fn ask(&self, key: AdvisoryKey, pid: i32, shared: bool) -> Blocked {
        let b = blocked(&self.lock_table(), key, pid, shared);
        if b.holders.is_empty() {
            self.wanted_map().remove(&pid);
        } else {
            self.wanted_map().insert(pid, (key, shared));
        }
        b
    }

    /// `pid`'s request failed (the lock model).
    #[cfg(test)]
    pub(crate) fn forget(&self, pid: i32) {
        self.wanted_map().remove(&pid);
    }

    /// `pg_advisory_unlock[_shared]`: releases one session-level hold; false if none.
    pub fn unlock(&self, key: AdvisoryKey, pid: i32, shared: bool, graph: &WaitGraph) -> bool {
        let mut t = self.lock_table();
        let Some(holders) = t.get_mut(&key) else { return false };
        let Some(i) = holders.iter().position(|h| h.pid == pid && h.shared == shared && !h.xact) else { return false };
        holders[i].count -= 1;
        if holders[i].count == 0 {
            holders.remove(i);
        }
        if holders.is_empty() {
            t.remove(&key);
        }
        self.refresh_waiters(&t, graph);
        drop(t);
        self.released.notify_all();
        true
    }

    /// Releases `pid`'s session-level locks (`pg_advisory_unlock_all`, session end) or its
    /// transaction-level ones (transaction end).
    pub fn release(&self, pid: i32, xact: bool, graph: &WaitGraph) {
        let mut t = self.lock_table();
        for holders in t.values_mut() {
            holders.retain(|h| h.pid != pid || h.xact != xact);
        }
        t.retain(|_, h| !h.is_empty());
        self.refresh_waiters(&t, graph);
        drop(t);
        self.released.notify_all();
    }

    pub fn held(&self) -> Vec<HeldLock> {
        let t = self.lock_table();
        let mut out: Vec<HeldLock> =
            t.iter().flat_map(|(key, hs)| hs.iter().map(|h| HeldLock { key: *key, pid: h.pid, shared: h.shared })).collect();
        out.sort_by_key(|l| (l.key, l.pid, l.shared));
        out.dedup_by_key(|l| (l.key, l.pid, l.shared));
        out
    }

    /// Wakes every waiter (a cancel request reached one); see `LockTable::wake_all`.
    pub fn wake_all(&self) {
        drop(self.lock_table());
        self.released.notify_all();
    }

    /// Every blocked advisory request.
    pub fn waiting(&self) -> Vec<WantedLock> {
        self.wanted_map().iter().map(|(pid, (key, shared))| WantedLock { key: *key, pid: *pid, shared: *shared }).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    /// #318 delta review, finding C: an advisory unlock or release recomputes the waiters'
    /// edges at once, as a row-lock release does, so a deadlock check never follows an edge
    /// to a lock already given up.
    #[test]
    fn an_advisory_release_refreshes_the_waiters_edges() {
        let locks = Arc::new(AdvisoryLocks::default());
        let graph = Arc::new(WaitGraph::default());
        let key = (0, 7, 1);
        // Sessions 10 and 30 share the key (10 at both levels); 20 wants it exclusively.
        assert!(locks.try_lock(key, 10, true, false));
        assert!(locks.try_lock(key, 10, true, true));
        assert!(locks.try_lock(key, 30, true, false));
        let waiter = {
            let (locks, graph) = (Arc::clone(&locks), Arc::clone(&graph));
            std::thread::spawn(move || locks.lock(key, 20, false, false, &WaitLimits::default(), &graph))
        };
        let cap = std::time::Instant::now() + std::time::Duration::from_secs(30);
        while graph.blockers_of(20).is_none_or(|b| b.len() != 3) {
            assert!(!waiter.is_finished(), "the waiter returned instead of blocking");
            assert!(std::time::Instant::now() < cap, "the waiter never blocked");
            std::thread::yield_now();
        }
        assert!(locks.unlock(key, 10, true, &graph));
        assert_eq!(graph.blockers_of(20), Some(vec![10, 30]), "one hold of pid 10 is gone");
        locks.release(10, true, &graph);
        assert_eq!(graph.blockers_of(20), Some(vec![30]), "pid 10 no longer blocks");
        locks.release(30, false, &graph);
        assert_eq!(waiter.join().expect("waiter"), Ok(()));
    }
}
