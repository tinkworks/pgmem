//! Row locks (`SELECT ... FOR UPDATE / NO KEY UPDATE / SHARE / KEY SHARE`, and the locks
//! UPDATE and DELETE take) and relation locks (`LOCK TABLE`, and the locks statements take
//! implicitly), shared by every session and owned by transactions, plus the unique keys
//! transactions have inserted but not committed.
//!
//! A conflicting row lock waits for its holders' transactions to end (NOWAIT fails at once,
//! SKIP LOCKED skips the row), as does a second inserter of an in-flight unique key; see
//! [`crate::wait`]. Relation locks are recorded for `pg_locks` and NOWAIT but never wait.

use pgmem_catalog::Oid;
use pgmem_types::{GroupKey, SqlResult};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};

use crate::RowId;
use crate::wait::{WaitGraph, WaitKind, WaitLimits, wait_until_free};

/// Row lock strengths, weakest first.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum RowLockMode {
    KeyShare = 0,
    Share = 1,
    NoKeyUpdate = 2,
    Update = 3,
}

impl RowLockMode {
    /// Postgres' row-level lock conflict table: two modes conflict when their strengths add
    /// up to at least NO KEY UPDATE + SHARE.
    fn conflicts(self, other: RowLockMode) -> bool {
        self as u8 + other as u8 >= 3
    }
}

/// Table lock modes, `ACCESS SHARE` (1) to `ACCESS EXCLUSIVE` (8).
pub type TableLockMode = u8;

/// Postgres' table-level lock conflict table.
fn table_conflicts(a: TableLockMode, b: TableLockMode) -> bool {
    const CONFLICTS: [u8; 9] = [0, 0b1000_0000, 0b1100_0000, 0b1111_0000, 0b1111_1000, 0b1110_1100, 0b1111_1100, 0b1111_1110, 0b1111_1111];
    // Bit (mode - 1) of row `a` is set when `a` conflicts with `mode`.
    a <= 8 && (1..=8).contains(&b) && CONFLICTS[usize::from(a)] & (1 << (b - 1)) != 0
}

/// Postgres' name for a table lock mode, as `pg_locks.mode` shows it.
pub fn table_mode_name(mode: TableLockMode) -> &'static str {
    match mode {
        1 => "AccessShareLock",
        2 => "RowShareLock",
        3 => "RowExclusiveLock",
        4 => "ShareUpdateExclusiveLock",
        5 => "ShareLock",
        6 => "ShareRowExclusiveLock",
        7 => "ExclusiveLock",
        _ => "AccessExclusiveLock",
    }
}

/// Postgres' heavyweight lock name for a tuple lock mode, as `pg_locks.mode` shows it.
pub fn row_mode_name(mode: RowLockMode) -> &'static str {
    match mode {
        RowLockMode::KeyShare => "AccessShareLock",
        RowLockMode::Share => "RowShareLock",
        RowLockMode::NoKeyUpdate => "ExclusiveLock",
        RowLockMode::Update => "AccessExclusiveLock",
    }
}

/// One holder of a row lock.
#[derive(Clone, Copy, Debug)]
struct RowHolder {
    owner: u64,
    pid: i32,
    mode: RowLockMode,
}

/// A unique key a transaction inserted and has not committed: (table, index name, key).
pub type KeyId = (Oid, String, Vec<GroupKey>);

/// Row locks and in-flight unique keys, under one mutex so one condition variable wakes
/// every waiter when a transaction releases either.
#[derive(Default)]
struct RowState {
    rows: HashMap<(Oid, RowId), Vec<RowHolder>>,
    /// The owning transaction and its backend.
    keys: HashMap<KeyId, (u64, i32)>,
    /// What each waiting backend asked for, so a release that leaves the holder's
    /// transaction running (ROLLBACK TO, an error under a savepoint) can recompute the
    /// waiters' edges in the wait-for graph at once.
    waiting: HashMap<i32, Want>,
}

/// A row lock or unique key a backend waits for.
#[derive(Clone, Debug)]
enum Want {
    Row { table: Oid, id: RowId, mode: RowLockMode, owner: u64 },
    Key { key: KeyId, owner: u64 },
}

impl RowState {
    /// The backends holding what `want` asks for, and the lock as a deadlock report names it.
    fn blockers(&self, want: &Want) -> (Vec<i32>, String) {
        match want {
            Want::Row { table, id, mode, owner } => {
                let hs = self.rows.get(&(*table, *id)).map(Vec::as_slice).unwrap_or_default();
                let holders: Vec<&RowHolder> = hs.iter().filter(|h| h.owner != *owner && h.mode.conflicts(*mode)).collect();
                let what = holders.first().map(|h| format!("ShareLock on transaction {}", h.owner)).unwrap_or_default();
                (holders.iter().map(|h| h.pid).collect(), what)
            }
            Want::Key { key, owner } => match self.keys.get(key) {
                Some((o, p)) if o != owner => (vec![*p], format!("ShareLock on transaction {o}")),
                _ => (Vec::new(), String::new()),
            },
        }
    }

    /// The blockers of `pid`'s request, recording it as waiting while it is blocked.
    fn wait_for(&mut self, pid: i32, want: &Want) -> (Vec<i32>, String) {
        let b = self.blockers(want);
        if b.0.is_empty() {
            self.waiting.remove(&pid);
        } else {
            self.waiting.insert(pid, want.clone());
        }
        b
    }

    /// Recomputes every waiter's edge after a release.
    fn refresh_waiters(&self, graph: &WaitGraph) {
        for (pid, want) in &self.waiting {
            graph.set_blockers(*pid, self.blockers(want).0);
        }
    }
}

/// The outcome of a row lock request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acquired {
    /// Granted; `waited` when the request first waited for another transaction.
    Granted { waited: bool },
    /// Another transaction holds a conflicting lock (only for NOWAIT and SKIP LOCKED).
    Busy,
}

/// One granted relation lock, as `pg_locks` lists it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RelationLock {
    pub relation: Oid,
    pub pid: i32,
    pub mode: TableLockMode,
}

/// A row or unique-key lock request currently blocked by another transaction.
#[derive(Clone, Debug)]
pub enum LockWant {
    Row { pid: i32, table: Oid, id: RowId, mode: RowLockMode, owner: u64 },
    Key { pid: i32, owner: u64 },
}

#[derive(Default)]
struct TableLocks {
    /// Holders by relation: (owning transaction, backend pid, mode).
    by_relation: HashMap<Oid, Vec<(u64, i32, TableLockMode)>>,
    /// Each transaction's relation locks in the order taken (ROLLBACK TO releases the later
    /// ones); one entry per (relation, mode), as Postgres counts a re-acquired lock once.
    by_owner: HashMap<u64, Vec<(Oid, TableLockMode)>>,
}

#[derive(Default)]
pub struct LockTable {
    rows: Mutex<RowState>,
    /// Signalled whenever row locks or keys are released.
    released: Condvar,
    tables: Mutex<TableLocks>,
}

impl std::fmt::Debug for LockTable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LockTable").finish_non_exhaustive()
    }
}

fn guard<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl LockTable {
    /// Every blocked row or unique-key request, with the requested lock identity.
    pub fn waiting(&self) -> Vec<LockWant> {
        let st = guard(&self.rows);
        st.waiting
            .iter()
            .map(|(pid, want)| match want {
                Want::Row { table, id, mode, owner } => LockWant::Row { pid: *pid, table: *table, id: *id, mode: *mode, owner: *owner },
                Want::Key { owner, .. } => LockWant::Key { pid: *pid, owner: *owner },
            })
            .collect()
    }

    /// Locks a row for transaction `owner` of backend `pid`. A conflicting lock is waited
    /// for (`wait` = Block, within `limits`) or reported as [`Acquired::Busy`].
    #[allow(clippy::too_many_arguments)]
    pub fn acquire_row(
        &self,
        owner: u64,
        pid: i32,
        (table, id): (Oid, RowId),
        mode: RowLockMode,
        wait: crate::LockWait,
        limits: &WaitLimits,
        graph: &WaitGraph,
    ) -> SqlResult<Acquired> {
        let want = Want::Row { table, id, mode, owner };
        let mut st = guard(&self.rows);
        let waited = if wait == crate::LockWait::Block {
            let waited = wait_until_free(st, &self.released, graph, pid, WaitKind::Transaction, limits, |st| st.wait_for(pid, &want));
            let (g, waited) = self.done_waiting(pid, waited)?;
            st = g;
            waited
        } else {
            if !st.blockers(&want).0.is_empty() {
                return Ok(Acquired::Busy);
            }
            false
        };
        st.rows.entry((table, id)).or_default().push(RowHolder { owner, pid, mode });
        Ok(Acquired::Granted { waited })
    }

    /// Records that `owner` inserted unique key `key`, first waiting for another
    /// transaction that inserted it to end. Returns whether it waited; false also when
    /// `owner` already held it.
    pub fn claim_key(&self, owner: u64, pid: i32, key: &KeyId, limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<bool> {
        let want = Want::Key { key: key.clone(), owner };
        let st = guard(&self.rows);
        let waited = wait_until_free(st, &self.released, graph, pid, WaitKind::Transaction, limits, |st| st.wait_for(pid, &want));
        let (mut st, waited) = self.done_waiting(pid, waited)?;
        st.keys.entry(key.clone()).or_insert((owner, pid));
        Ok(waited)
    }

    /// Forgets `pid`'s request when its wait failed (timeout, deadlock).
    fn done_waiting<'a>(&'a self, pid: i32, r: SqlResult<(MutexGuard<'a, RowState>, bool)>) -> SqlResult<(MutexGuard<'a, RowState>, bool)> {
        if r.is_err() {
            guard(&self.rows).waiting.remove(&pid);
        }
        r
    }

    /// Whether `owner` holds key `key` (it claimed it before).
    pub fn holds_key(&self, owner: u64, key: &KeyId) -> bool {
        guard(&self.rows).keys.get(key).is_some_and(|(o, _)| *o == owner)
    }

    /// Releases keys `owner` claimed (ROLLBACK TO).
    pub fn release_keys(&self, owner: u64, keys: &[KeyId], graph: &WaitGraph) {
        let mut st = guard(&self.rows);
        for k in keys {
            if st.keys.get(k).is_some_and(|(o, _)| *o == owner) {
                st.keys.remove(k);
            }
        }
        st.refresh_waiters(graph);
        drop(st);
        self.released.notify_all();
    }

    pub fn table_conflict(&self, owner: u64, table: Oid, mode: TableLockMode) -> bool {
        guard(&self.tables).by_relation.get(&table).is_some_and(|hs| hs.iter().any(|(o, _, m)| *o != owner && table_conflicts(*m, mode)))
    }

    /// Grants `owner` (a transaction of backend `pid`) a relation lock, once per mode.
    pub fn grant_table(&self, owner: u64, pid: i32, table: Oid, mode: TableLockMode) {
        let mut t = guard(&self.tables);
        let held = t.by_owner.entry(owner).or_default();
        if held.contains(&(table, mode)) {
            return;
        }
        held.push((table, mode));
        t.by_relation.entry(table).or_default().push((owner, pid, mode));
    }

    /// How many relation locks `owner` holds (a savepoint's mark).
    pub fn table_lock_count(&self, owner: u64) -> usize {
        guard(&self.tables).by_owner.get(&owner).map_or(0, Vec::len)
    }

    /// Releases the relation locks `owner` took after it held `keep` of them.
    pub fn release_tables_from(&self, owner: u64, keep: usize) {
        let mut t = guard(&self.tables);
        let released: Vec<_> = t.by_owner.get_mut(&owner).map(|h| h.drain(keep.min(h.len())..).collect()).unwrap_or_default();
        for (table, mode) in released {
            if let Some(hs) = t.by_relation.get_mut(&table) {
                hs.retain(|(o, _, m)| !(*o == owner && *m == mode));
                if hs.is_empty() {
                    t.by_relation.remove(&table);
                }
            }
        }
    }

    /// Every granted relation lock, ordered by relation, pid and mode.
    pub fn relation_locks(&self) -> Vec<RelationLock> {
        let t = guard(&self.tables);
        let mut out: Vec<RelationLock> = t
            .by_relation
            .iter()
            .flat_map(|(rel, hs)| hs.iter().map(|(_, pid, mode)| RelationLock { relation: *rel, pid: *pid, mode: *mode }))
            .collect();
        out.sort_by_key(|l| (l.relation, l.pid, l.mode));
        out
    }

    /// Releases the row locks `owner` took (one entry per grant).
    pub fn release_rows(&self, owner: u64, held: &[(Oid, RowId, RowLockMode)], graph: &WaitGraph) {
        let mut st = guard(&self.rows);
        for (t, id, mode) in held {
            if let Some(hs) = st.rows.get_mut(&(*t, *id)) {
                if let Some(i) = hs.iter().position(|h| h.owner == owner && h.mode == *mode) {
                    hs.remove(i);
                }
                if hs.is_empty() {
                    st.rows.remove(&(*t, *id));
                }
            }
        }
        st.refresh_waiters(graph);
        drop(st);
        self.released.notify_all();
    }

    /// Releases every lock and key `owner` (a transaction of backend `pid`) holds:
    /// transaction end.
    pub fn release_all(&self, owner: u64, pid: i32, graph: &WaitGraph) {
        let mut st = guard(&self.rows);
        st.rows.retain(|_, hs| {
            hs.retain(|h| h.owner != owner);
            !hs.is_empty()
        });
        st.keys.retain(|_, (o, _)| *o != owner);
        st.refresh_waiters(graph);
        // Before waking anyone: a waiter checking for a deadlock must not see this
        // transaction as a blocker any more.
        graph.transaction_ended(pid);
        drop(st);
        self.released.notify_all();
        let mut t = guard(&self.tables);
        t.by_owner.remove(&owner);
        t.by_relation.retain(|_, hs| {
            hs.retain(|(o, _, _)| *o != owner);
            !hs.is_empty()
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn row_conflicts_follow_postgres() {
        use RowLockMode::*;
        assert!(!KeyShare.conflicts(NoKeyUpdate));
        assert!(KeyShare.conflicts(Update));
        assert!(!Share.conflicts(Share));
        assert!(Share.conflicts(NoKeyUpdate));
        assert!(NoKeyUpdate.conflicts(NoKeyUpdate));
    }

    /// #318 review: releasing some locks without ending the transaction (ROLLBACK TO, an
    /// error under a savepoint) updates the waiters' edges at once, so a deadlock check in
    /// between cannot find a cycle through a lock that is gone.
    #[test]
    fn a_partial_release_refreshes_the_waiters_edges() {
        use crate::LockWait;
        let t = std::sync::Arc::new(LockTable::default());
        let graph = std::sync::Arc::new(WaitGraph::default());
        let limits = WaitLimits::default();
        // Transactions 1 (pid 10) and 3 (pid 30) share the row; 2 (pid 20) wants it exclusively.
        for (owner, pid) in [(1, 10), (3, 30)] {
            t.acquire_row(owner, pid, (100, 1), RowLockMode::Share, LockWait::Block, &limits, &graph).expect("share");
        }
        let waiter = {
            let (t, graph) = (std::sync::Arc::clone(&t), std::sync::Arc::clone(&graph));
            std::thread::spawn(move || {
                t.acquire_row(2, 20, (100, 1), RowLockMode::Update, LockWait::Block, &WaitLimits::default(), &graph).expect("update")
            })
        };
        while graph.blockers_of(20).is_none_or(|b| b.len() != 2) {
            std::thread::yield_now();
        }
        t.release_rows(1, &[(100, 1, RowLockMode::Share)], &graph);
        assert_eq!(graph.blockers_of(20), Some(vec![30]), "pid 10 no longer blocks");
        t.release_all(3, 30, &graph);
        assert_eq!(waiter.join().expect("waiter"), Acquired::Granted { waited: true });
    }

    #[test]
    fn table_conflicts_follow_postgres() {
        // ACCESS SHARE only conflicts with ACCESS EXCLUSIVE.
        assert!(!table_conflicts(1, 7));
        assert!(table_conflicts(1, 8));
        // SHARE ROW EXCLUSIVE conflicts with ROW EXCLUSIVE, not with ROW SHARE.
        assert!(table_conflicts(6, 3));
        assert!(!table_conflicts(6, 2));
        assert!(!table_conflicts(5, 5));
        assert!(table_conflicts(5, 3));
    }

    #[test]
    fn relation_locks_are_counted_once_and_released_from_a_mark() {
        let t = LockTable::default();
        t.grant_table(1, 10, 100, 5);
        t.grant_table(1, 10, 100, 5);
        let mark = t.table_lock_count(1);
        assert_eq!(mark, 1);
        t.grant_table(1, 10, 100, 8);
        t.grant_table(1, 10, 101, 1);
        assert!(t.table_conflict(2, 100, 1));
        t.release_tables_from(1, mark);
        assert_eq!(t.relation_locks(), vec![RelationLock { relation: 100, pid: 10, mode: 5 }]);
        assert!(!t.table_conflict(2, 100, 1));
        t.release_all(1, 10, &WaitGraph::default());
        assert!(t.relation_locks().is_empty());
    }
}
