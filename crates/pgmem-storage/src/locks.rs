//! Row locks (`SELECT ... FOR UPDATE / NO KEY UPDATE / SHARE / KEY SHARE`, and the locks
//! UPDATE and DELETE take) and relation locks (`LOCK TABLE`, and the locks statements take
//! implicitly), shared by every session and owned by transactions, plus what transactions
//! have written but not committed ([`Claim`]), which other transactions' snapshots do not
//! show and their constraint checks must wait for.
//!
//! A conflicting row lock waits for its holders' transactions to end (NOWAIT fails at once,
//! SKIP LOCKED skips the row), as do a second inserter of an in-flight unique key and a
//! constraint check that meets a row being deleted; see [`crate::wait`]. The sessions that wait
//! for one row stand in line, as Postgres' tuple lock makes them: only the first waits for the
//! holders, and it gets the row before the ones behind it. The line is for one version of the row:
//! when a transaction that replaced or deleted it commits, all of them leave, and a READ COMMITTED
//! request goes on to the new version as a new wait ([`RowRequest::follows`]). A conflicting
//! relation lock waits too, in Postgres' queue order: a request also waits behind an earlier
//! waiter whose mode it conflicts with, unless it already holds a lock that conflicts with
//! that waiter's.

use pgmem_catalog::Oid;
use pgmem_types::{GroupKey, SqlResult, Value};
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::hash::{BuildHasherDefault, Hasher};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

use crate::RowId;
use crate::wait::{Blocked, QueuedWait, WaitGraph, WaitKind, WaitLimits, wait_until_free};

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
pub(crate) fn table_conflicts(a: TableLockMode, b: TableLockMode) -> bool {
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
    /// The grant this is, or is a copy of on a later version of the row.
    grant: u64,
}

/// A unique key a transaction inserted and has not committed: (table, index name, key).
pub type KeyId = (Oid, Arc<str>, Vec<GroupKey>);

/// The outcome of [`LockTable::try_claim_key`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Claimed {
    /// The key was free.
    New,
    /// The transaction had claimed it before.
    Held,
    /// Another transaction holds it.
    Busy,
}

/// An uncommitted effect of a transaction that other transactions' constraint checks wait
/// for. It is released when the effect is undone (ROLLBACK TO) or the transaction ends.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Claim {
    /// It inserted this unique key.
    Key(Arc<KeyId>),
    /// It deleted this row version, or replaced it by an UPDATE.
    Delete(Oid, RowId),
    /// It wrote a row under this exclusion constraint: the [`Excluded`] entry's id.
    Excluded(ConstraintId, u64),
}

/// An exclusion constraint: (table, constraint name).
pub type ConstraintId = (Oid, String);

/// The key of an uncommitted row under an exclusion constraint. Which keys conflict is for
/// the constraint's operators to say, so other transactions evaluate them.
#[derive(Clone, Debug)]
pub struct Excluded {
    pub id: u64,
    owner: u64,
    pid: i32,
    pub key: Arc<Vec<Value>>,
}

/// Hashes row versions. pgmem hands out their numbers itself, so it does not need the standard
/// hasher's guard against keys chosen to collide, which costs a large DELETE a sixth of its time.
#[derive(Default)]
struct RowHasher(u64);

impl Hasher for RowHasher {
    fn write(&mut self, bytes: &[u8]) {
        bytes.iter().for_each(|b| self.write_u64(u64::from(*b)));
    }

    fn write_u32(&mut self, n: u32) {
        self.write_u64(u64::from(n));
    }

    fn write_u64(&mut self, n: u64) {
        self.0 = (self.0.rotate_left(5) ^ n).wrapping_mul(0x9e37_79b9_7f4a_7c15);
    }

    fn finish(&self) -> u64 {
        self.0
    }
}

/// A map by (table, row version).
type ByRow<T> = HashMap<(Oid, RowId), T, BuildHasherDefault<RowHasher>>;

/// In-flight unique keys: the transaction that owns each, and its backend.
#[derive(Default)]
struct Keys {
    owners: HashMap<Arc<KeyId>, (u64, i32)>,
    /// Those of system catalogs (table 0) by transaction. Every DDL statement reads the other
    /// transactions', whatever its own has claimed.
    of_catalogs: HashMap<u64, HashSet<Arc<KeyId>>>,
}

impl Keys {
    fn get(&self, key: &KeyId) -> Option<&(u64, i32)> {
        self.owners.get(key)
    }

    /// Gives `owner` the key unless a transaction has it.
    fn claim(&mut self, owner: u64, pid: i32, key: &Arc<KeyId>) -> Claimed {
        match self.owners.entry(Arc::clone(key)) {
            Entry::Vacant(v) => {
                v.insert((owner, pid));
                if key.0 == 0 {
                    self.of_catalogs.entry(owner).or_default().insert(Arc::clone(key));
                }
                Claimed::New
            }
            Entry::Occupied(o) if o.get().0 == owner => Claimed::Held,
            Entry::Occupied(_) => Claimed::Busy,
        }
    }

    fn release(&mut self, owner: u64, key: &Arc<KeyId>) {
        if self.owners.get(key).is_some_and(|(o, _)| *o == owner) {
            self.owners.remove(key);
            if let Some(keys) = self.of_catalogs.get_mut(&owner) {
                keys.remove(key);
            }
        }
    }

    fn release_all(&mut self, owner: u64) {
        self.owners.retain(|_, (o, _)| *o != owner);
        self.of_catalogs.remove(&owner);
    }

    /// The keys of system catalogs that transactions other than `owner` have.
    fn of_catalogs_by_others(&self, owner: u64) -> impl Iterator<Item = &KeyId> {
        self.of_catalogs.iter().filter(move |(o, _)| **o != owner).flat_map(|(_, keys)| keys).map(|k| &**k)
    }
}

/// Row locks and in-flight unique keys, under one mutex so one condition variable wakes
/// every waiter when a transaction releases either.
#[derive(Default)]
struct RowState {
    rows: ByRow<Vec<RowHolder>>,
    keys: Keys,
    /// Row versions deleted or replaced, by the transactions (and their backends) that did.
    /// Not every deleter holds a row lock, and a row lock alone does not mean a delete.
    deletes: ByRow<Vec<(u64, i32)>>,
    excluded: HashMap<ConstraintId, Vec<Excluded>>,
    /// The new version of each row a running transaction replaced (the transaction, and the
    /// version's id): a lock another one takes on the old version holds on the new one too.
    replaced: ByRow<(u64, RowId)>,
    next_grant: u64,
    /// Where a grant (of the transaction) has copies on later row versions.
    copies: HashMap<u64, (u64, Vec<(Oid, RowId)>)>,
    next_excluded: u64,
    /// What each waiting backend asked for, so a release that leaves the holder's
    /// transaction running (ROLLBACK TO, an error under a savepoint) can recompute the
    /// waiters' edges in the wait-for graph at once.
    waiting: HashMap<i32, Waiter>,
    next_place: u64,
}

/// A backend that waits.
#[derive(Debug)]
struct Waiter {
    want: Want,
    /// Its place in the line for the row (lower first): Postgres' tuple lock, asked for or held.
    place: Option<u64>,
    /// The version that replaced the one it waits for, noted when the transaction that wrote it
    /// ended. It means nothing unless that transaction committed.
    next: Option<RowId>,
}

/// A request for a row lock by transaction `owner` of backend `pid`.
#[derive(Clone, Copy, Debug)]
pub struct RowRequest {
    pub owner: u64,
    pub pid: i32,
    pub row: (Oid, RowId),
    pub mode: RowLockMode,
    /// The request came here from an earlier version of the row, which had been replaced.
    pub follows: bool,
}

impl RowRequest {
    fn want(&self) -> Want {
        Want::Row { table: self.row.0, id: self.row.1, mode: self.mode, owner: self.owner, follows: self.follows }
    }
}

/// What a backend waits for: a row lock, a unique key, or the end of another transaction's
/// uncommitted delete or excluded row.
#[derive(Clone, Debug)]
enum Want {
    Row { table: Oid, id: RowId, mode: RowLockMode, owner: u64, follows: bool },
    Key { key: Arc<KeyId>, owner: u64 },
    Delete { row: (Oid, RowId), owner: u64 },
    Excluded { con: ConstraintId, id: u64, owner: u64 },
}

impl RowState {
    /// Row version `id` and the later ones that another transaction than `owner` has made of
    /// it without committing: a lock on the row is a lock on all of them.
    fn versions(&self, table: Oid, id: RowId, owner: u64) -> impl Iterator<Item = RowId> + '_ {
        std::iter::successors(Some(id), move |at| {
            self.replaced.get(&(table, *at)).filter(|(updater, _)| *updater != owner).map(|(_, new)| *new)
        })
    }

    /// Puts a copy of `holder` on a later version of the row it locked.
    fn copy_to(&mut self, row: (Oid, RowId), holder: RowHolder) {
        self.rows.entry(row).or_default().push(holder);
        self.copies.entry(holder.grant).or_insert((holder.owner, Vec::new())).1.push(row);
    }

    /// Takes one grant off a row version.
    fn drop_grant(&mut self, row: (Oid, RowId), grant: u64) {
        if let Some(hs) = self.rows.get_mut(&row) {
            hs.retain(|h| h.grant != grant);
            if hs.is_empty() {
                self.rows.remove(&row);
            }
        }
    }

    /// What is in the way of `pid`'s request: the backends ahead of it in the line for a row, or
    /// else the ones holding what it asks for.
    fn blockers(&self, pid: i32, want: &Want) -> Blocked {
        let ahead = self.ahead(pid, want);
        if let (Want::Row { table, id, mode, .. }, false) = (want, ahead.is_empty()) {
            let what =
                format!("{} on tuple ({},{}) of relation {table} of database 5", row_mode_name(*mode), (id >> 16) as u32, id & 0xffff);
            return Blocked { in_line: true, ..Blocked::holders(ahead, what) };
        }
        let placed = self.waiting.get(&pid).is_some_and(|w| w.place.is_some());
        let replacing = if placed { None } else { self.replacing(want) };
        let (holders, what) = replacing.unwrap_or_else(|| self.holders(want));
        Blocked::holders(holders, what)
    }

    /// For a request that follows a row to this version: the transaction that is deleting or
    /// replacing it in turn, if any. Postgres (`heapam_tuple_lock`) waits for that one whatever
    /// the lock modes are, and before it gets in line.
    fn replacing(&self, want: &Want) -> Option<(Vec<i32>, String)> {
        let Want::Row { table, id, owner, follows: true, .. } = want else { return None };
        let by = self.holders(&Want::Delete { row: (*table, *id), owner: *owner });
        (!by.0.is_empty()).then_some(by)
    }

    /// Whether a request that may not wait finds something in the way. The line isn't.
    fn is_busy(&self, want: &Want) -> bool {
        self.replacing(want).is_some() || !self.holders(want).0.is_empty()
    }

    /// The version a transaction that has not released its locks yet replaced `row` by: the last
    /// one it made.
    fn next_version(&self, (table, id): (Oid, RowId)) -> Option<RowId> {
        let (updater, _) = *self.replaced.get(&(table, id))?;
        let next = |at: &RowId| self.replaced.get(&(table, *at)).filter(|(u, _)| *u == updater).map(|(_, new)| *new);
        std::iter::successors(next(&id), next).last()
    }

    /// `owner` ends: notes for the waiters which versions it replaced theirs by.
    fn note_next_versions(&mut self, owner: u64) {
        let mut noted = Vec::new();
        for (pid, w) in &self.waiting {
            if let Want::Row { table, id, .. } = &w.want
                && self.replaced.get(&(*table, *id)).is_some_and(|(o, _)| *o == owner)
            {
                noted.push((*pid, self.next_version((*table, *id))));
            }
        }
        for (pid, next) in noted {
            if let Some(w) = self.waiting.get_mut(&pid) {
                w.next = next;
            }
        }
    }

    /// `pid` wants a row version that a committed transaction replaced or deleted. Once nobody is
    /// ahead of it in line it stops asking; None while it isn't its turn. As in Postgres the
    /// waiters go on one after the other, which nothing holds up any more. Returns the version
    /// that replaced this one, if known.
    fn leave_outdated(&mut self, pid: i32, want: &Want, graph: &WaitGraph) -> Option<Option<RowId>> {
        let Want::Row { table, id, .. } = want else { return None };
        if !self.ahead(pid, want).is_empty() {
            return None;
        }
        let left = self.waiting.remove(&pid);
        if left.is_some() {
            self.refresh_waiters(graph);
        }
        Some(self.next_version((*table, *id)).or(left.and_then(|w| w.next)))
    }

    /// The backends ahead of `pid` in the line for the row it wants, in a mode that conflicts:
    /// Postgres' tuple lock modes conflict as the row lock modes they stand for do.
    fn ahead(&self, pid: i32, want: &Want) -> Vec<i32> {
        let Want::Row { table, id, mode, .. } = want else { return Vec::new() };
        let Some(place) = self.waiting.get(&pid).and_then(|w| w.place) else { return Vec::new() };
        let is_ahead = |w: &Waiter| {
            let Want::Row { table: t, id: i, mode: m, .. } = &w.want else { return false };
            (t, i) == (table, id) && m.conflicts(*mode) && w.place.is_some_and(|p| p < place)
        };
        self.waiting.iter().filter(|(_, w)| is_ahead(w)).map(|(p, _)| *p).collect()
    }

    /// Whether a request that must wait gets in line: for a row version others hold. Not when its
    /// transaction already has a weaker lock on it: the first in line may wait for that one.
    fn lines_up(&self, want: &Want) -> bool {
        let Want::Row { table, id, mode, owner, .. } = want else { return false };
        let holders = self.rows.get(&(*table, *id)).map(Vec::as_slice).unwrap_or_default();
        holders.iter().any(|h| h.mode.conflicts(*mode)) && holders.iter().all(|h| h.owner != *owner)
    }

    /// The backends holding what `want` asks for, and the lock as a deadlock report names it.
    fn holders(&self, want: &Want) -> (Vec<i32>, String) {
        match want {
            Want::Row { table, id, mode, owner, .. } => {
                let holders: Vec<&RowHolder> = self
                    .versions(*table, *id, *owner)
                    .filter_map(|v| self.rows.get(&(*table, v)))
                    .flatten()
                    .filter(|h| h.owner != *owner && h.mode.conflicts(*mode))
                    .collect();
                let what = holders.first().map(|h| format!("ShareLock on transaction {}", h.owner)).unwrap_or_default();
                (holders.iter().map(|h| h.pid).collect(), what)
            }
            Want::Key { key, owner } => match self.keys.get(key) {
                Some((o, p)) if o != owner => (vec![*p], format!("ShareLock on transaction {o}")),
                _ => (Vec::new(), String::new()),
            },
            Want::Delete { row, owner } => {
                let deleters = self.deletes.get(row).map(Vec::as_slice).unwrap_or_default();
                let others: Vec<&(u64, i32)> = deleters.iter().filter(|(o, _)| o != owner).collect();
                let what = others.first().map(|(o, _)| format!("ShareLock on transaction {o}")).unwrap_or_default();
                (others.iter().map(|(_, p)| *p).collect(), what)
            }
            Want::Excluded { con, id, .. } => match self.excluded.get(con).and_then(|es| es.iter().find(|e| e.id == *id)) {
                Some(e) => (vec![e.pid], format!("ShareLock on transaction {}", e.owner)),
                None => (Vec::new(), String::new()),
            },
        }
    }

    fn release(&mut self, owner: u64, claim: &Claim) {
        match claim {
            Claim::Key(k) => {
                self.keys.release(owner, k);
            }
            Claim::Delete(table, id) => {
                if let Some(ds) = self.deletes.get_mut(&(*table, *id)) {
                    ds.retain(|(o, _)| *o != owner);
                    if ds.is_empty() {
                        self.deletes.remove(&(*table, *id));
                    }
                }
            }
            Claim::Excluded(con, id) => {
                if let Some(es) = self.excluded.get_mut(con) {
                    es.retain(|e| e.id != *id);
                    if es.is_empty() {
                        self.excluded.remove(con);
                    }
                }
            }
        }
    }

    /// The blockers of `pid`'s request, recording it as waiting while it is blocked.
    fn wait_for(&mut self, pid: i32, want: &Want) -> Blocked {
        if self.waiting.get(&pid).is_none_or(|w| w.place.is_none()) {
            if !self.is_busy(want) {
                self.waiting.remove(&pid);
                return Blocked::nothing();
            }
            let place = (self.replacing(want).is_none() && self.lines_up(want)).then_some(self.next_place);
            self.next_place += u64::from(place.is_some());
            self.waiting.insert(pid, Waiter { want: want.clone(), place, next: None });
        }
        let b = self.blockers(pid, want);
        if b.holders.is_empty() {
            self.waiting.remove(&pid);
        }
        b
    }

    /// Recomputes every waiter's edge after a release.
    fn refresh_waiters(&self, graph: &WaitGraph) {
        for (pid, w) in &self.waiting {
            graph.set_blockers(*pid, &self.blockers(*pid, &w.want).holders);
        }
    }
}

/// The outcome of a relation lock request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Acquired {
    /// Granted; `waited` when the request first waited for another transaction.
    Granted { waited: bool },
    /// Another transaction holds a conflicting lock (only for NOWAIT).
    Busy,
}

/// The outcome of a row lock request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowAcquired {
    /// Granted; `waited` when the request first waited for another transaction.
    Granted { waited: bool },
    /// Another transaction holds a conflicting lock (only for NOWAIT and SKIP LOCKED).
    Busy,
    /// Not locked: a committed transaction replaced this version by `next`, or deleted it.
    /// `next` is also None when the version was outdated before this request came.
    Gone { next: Option<RowId> },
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
    Row {
        pid: i32,
        table: Oid,
        id: RowId,
        mode: RowLockMode,
        owner: u64,
    },
    Key {
        pid: i32,
        owner: u64,
    },
    /// A relation lock request blocked by another transaction's lock or an earlier waiter.
    Relation {
        pid: i32,
        table: Oid,
        mode: TableLockMode,
    },
}

#[derive(Default)]
struct TableLocks {
    /// Holders by relation: (owning transaction, backend pid, mode).
    by_relation: HashMap<Oid, Vec<(u64, i32, TableLockMode)>>,
    /// Each transaction's relation locks in the order taken (ROLLBACK TO releases the later
    /// ones); one entry per (relation, mode), as Postgres counts a re-acquired lock once.
    by_owner: HashMap<u64, Vec<(Oid, TableLockMode)>>,
}

impl TableLocks {
    fn holds(&self, owner: u64, table: Oid, mode: TableLockMode) -> bool {
        // Few transactions hold a lock on one relation; one that creates a schema holds many.
        self.by_relation.get(&table).is_some_and(|holders| holders.iter().any(|(o, _, m)| (*o, *m) == (owner, mode)))
    }

    /// The request as the wait queue records it.
    fn request(&self, owner: u64, pid: i32, table: Oid, mode: TableLockMode) -> QueuedWait {
        let held = self.by_relation.get(&table).map(Vec::as_slice).unwrap_or_default();
        QueuedWait { pid, owner, relation: table, mode, held: held.iter().filter(|(o, _, _)| *o == owner).map(|(_, _, m)| *m).collect() }
    }

    /// The backends holding a lock that conflicts with `req`.
    fn holders(&self, req: &QueuedWait) -> Vec<i32> {
        let holders = self.by_relation.get(&req.relation).map(Vec::as_slice).unwrap_or_default();
        let mut pids: Vec<i32> =
            holders.iter().filter(|(o, _, m)| *o != req.owner && table_conflicts(*m, req.mode)).map(|(_, p, _)| *p).collect();
        pids.sort_unstable();
        pids.dedup();
        pids
    }

    /// What `req` waits for: holders of conflicting locks and, unless `req`'s transaction holds
    /// a lock on the relation that conflicts with their request, earlier waiters with a
    /// conflicting mode (Postgres keeps the queue first-come first-served). Also the lock as
    /// a deadlock report names it.
    fn blockers(&self, req: &QueuedWait, graph: &WaitGraph) -> Blocked {
        let what = format!("{} on relation {} of database 5", table_mode_name(req.mode), req.relation);
        Blocked { queued: !graph.queue_blockers(req).is_empty(), ..Blocked::holders(self.holders(req), what) }
    }

    /// The blockers of `req`, queued while it is blocked and dequeued once it is not.
    fn wait_for(&self, req: &QueuedWait, graph: &WaitGraph) -> Blocked {
        let b = self.blockers(req, graph);
        if b.holders.is_empty() && !b.queued {
            graph.dequeue(req.pid);
        } else {
            graph.enqueue(req);
        }
        b
    }

    /// Recomputes every waiter's holders after a release.
    fn refresh_waiters(&self, graph: &WaitGraph) {
        for w in graph.queued() {
            graph.set_blockers(w.pid, &self.holders(&w));
        }
    }

    /// Grants a lock, which the requests queued behind this one wait for from now on.
    fn grant(&mut self, (owner, pid): (u64, i32), table: Oid, mode: TableLockMode, graph: &WaitGraph) {
        if self.holds(owner, table, mode) {
            return;
        }
        self.by_owner.entry(owner).or_default().push((table, mode));
        self.by_relation.entry(table).or_default().push((owner, pid, mode));
        graph.granted(owner, pid, table, mode);
    }
}

#[derive(Default)]
pub struct LockTable {
    rows: Mutex<RowState>,
    /// Signalled whenever row locks or keys are released.
    released: Condvar,
    tables: Mutex<TableLocks>,
    /// Signalled whenever relation locks are released or a request leaves the queue.
    table_released: Condvar,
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
    /// Wakes every waiter (a cancel request reached one): each takes its mutex before it
    /// sleeps, so taking it here first leaves no waiter between its check and its sleep.
    pub fn wake_all(&self) {
        drop(guard(&self.rows));
        self.released.notify_all();
        self.wake_tables();
    }

    /// Wakes the relation lock waiters.
    pub fn wake_tables(&self) {
        drop(guard(&self.tables));
        self.table_released.notify_all();
    }

    /// Every blocked request, with the requested lock identity. A waiter whose blockers are
    /// gone but that has not woken yet is not blocked, as in Postgres, where the release
    /// itself grants the lock.
    pub fn waiting(&self, graph: &WaitGraph) -> Vec<LockWant> {
        let st = guard(&self.rows);
        let mut out: Vec<LockWant> = st
            .waiting
            .iter()
            .filter(|(pid, w)| !st.blockers(**pid, &w.want).holders.is_empty())
            .map(|(pid, w)| match &w.want {
                Want::Row { table, id, mode, owner, .. } => LockWant::Row { pid: *pid, table: *table, id: *id, mode: *mode, owner: *owner },
                Want::Key { owner, .. } | Want::Delete { owner, .. } | Want::Excluded { owner, .. } => {
                    LockWant::Key { pid: *pid, owner: *owner }
                }
            })
            .collect();
        drop(st);
        out.extend(graph.queued().iter().map(|w| LockWant::Relation { pid: w.pid, table: w.relation, mode: w.mode }));
        out
    }

    /// Locks a row version. A conflicting lock is waited for (`wait` = Block, within `limits`) or
    /// reported as [`RowAcquired::Busy`]. `is_current` says whether the version is still one to
    /// lock; it is asked each time the request looks, with the row locks' mutex held. When it is
    /// not, nobody can lock it any more, and the requests for it end in the order of the line.
    pub fn acquire_row(
        &self,
        req: &RowRequest,
        wait: crate::LockWait,
        limits: &WaitLimits,
        graph: &WaitGraph,
        is_current: impl Fn() -> bool,
    ) -> SqlResult<RowAcquired> {
        let &RowRequest { owner, pid, row: (table, id), mode, .. } = req;
        let want = req.want();
        let (mut st, waited) = if wait == crate::LockWait::Block {
            let mut gone = None;
            let look = |st: &mut RowState| {
                if !is_current() {
                    gone = st.leave_outdated(pid, &want, graph);
                    if gone.is_some() {
                        return Blocked::nothing();
                    }
                }
                st.wait_for(pid, &want)
            };
            let (st, waited) = self.wait_until(pid, look, limits, graph)?;
            if let Some(next) = gone {
                drop(st);
                if waited {
                    self.released.notify_all();
                }
                return Ok(RowAcquired::Gone { next });
            }
            (st, waited)
        } else {
            let st = guard(&self.rows);
            if !is_current() {
                return Ok(RowAcquired::Gone { next: st.next_version(req.row) });
            }
            if st.is_busy(&want) {
                return Ok(RowAcquired::Busy);
            }
            (st, false)
        };
        st.next_grant += 1;
        let holder = RowHolder { owner, pid, mode, grant: st.next_grant };
        let later: Vec<RowId> = st.versions(table, id, owner).skip(1).collect();
        st.rows.entry((table, id)).or_default().push(holder);
        for v in later {
            st.copy_to((table, v), holder);
        }
        if waited {
            // The next in line waits for this transaction now.
            st.refresh_waiters(graph);
            drop(st);
            self.released.notify_all();
        }
        Ok(RowAcquired::Granted { waited })
    }

    /// Records that `owner` inserted unique key `key` unless another transaction holds it.
    pub fn try_claim_key(&self, owner: u64, pid: i32, key: &Arc<KeyId>) -> Claimed {
        guard(&self.rows).keys.claim(owner, pid, key)
    }

    /// The single text keys of the index `index` of a system catalog that transactions other than
    /// `owner` hold.
    pub fn catalog_keys_of_others(&self, owner: u64, index: &str) -> Vec<String> {
        let st = guard(&self.rows);
        st.keys
            .of_catalogs_by_others(owner)
            .filter(|id| *id.1 == *index)
            .filter_map(|id| match id.2.as_slice() {
                [GroupKey::Text(s)] => Some(s.clone()),
                _ => None,
            })
            .collect()
    }

    /// Waits until no transaction but `owner` holds unique key `key`.
    pub fn await_key(&self, owner: u64, pid: i32, key: &Arc<KeyId>, limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<()> {
        self.wait_for(pid, &Want::Key { key: Arc::clone(key), owner }, limits, graph).map(|_| ())
    }

    /// [`LockTable::await_key`], then records that `owner` inserted the key.
    pub fn claim_key(&self, owner: u64, pid: i32, key: &Arc<KeyId>, limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<()> {
        let (mut st, _) = self.wait_for(pid, &Want::Key { key: Arc::clone(key), owner }, limits, graph)?;
        st.keys.claim(owner, pid, key);
        Ok(())
    }

    /// Waits until nothing is in the way of `want`. Returns the state, still locked, and
    /// whether it waited; a failed wait (timeout, deadlock) leaves no request behind.
    fn wait_for(&self, pid: i32, want: &Want, limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<(MutexGuard<'_, RowState>, bool)> {
        self.wait_until(pid, |st| st.wait_for(pid, want), limits, graph)
    }

    /// [`LockTable::wait_for`], where `look` finds out what is in the way.
    fn wait_until(
        &self,
        pid: i32,
        look: impl FnMut(&mut RowState) -> Blocked,
        limits: &WaitLimits,
        graph: &WaitGraph,
    ) -> SqlResult<(MutexGuard<'_, RowState>, bool)> {
        let r =
            wait_until_free(guard(&self.rows), &self.released, graph, pid, WaitKind::Transaction, limits, look, |_| graph.wake_tables());
        if r.is_err() {
            let mut st = guard(&self.rows);
            if st.waiting.remove(&pid).is_some_and(|w| w.place.is_some()) {
                st.refresh_waiters(graph);
                drop(st);
                self.released.notify_all();
            }
        }
        r
    }

    /// Records that `owner` deleted or replaced a row version; false when it already had.
    pub fn mark_delete(&self, owner: u64, pid: i32, row: (Oid, RowId)) -> bool {
        let mut st = guard(&self.rows);
        let deleters = st.deletes.entry(row).or_default();
        let new = !deleters.iter().any(|(o, _)| *o == owner);
        if new {
            deleters.push((owner, pid));
        }
        new
    }

    /// Waits until no transaction but `owner` has an uncommitted delete of a row version.
    pub fn await_delete(&self, owner: u64, pid: i32, row: (Oid, RowId), limits: &WaitLimits, graph: &WaitGraph) -> SqlResult<()> {
        self.wait_for(pid, &Want::Delete { row, owner }, limits, graph).map(|_| ())
    }

    /// Records the key of a row `owner` writes under an exclusion constraint; returns the
    /// entry's id.
    pub fn add_excluded(&self, owner: u64, pid: i32, con: &ConstraintId, key: Vec<Value>) -> u64 {
        let mut st = guard(&self.rows);
        st.next_excluded += 1;
        let id = st.next_excluded;
        st.excluded.entry(con.clone()).or_default().push(Excluded { id, owner, pid, key: Arc::new(key) });
        id
    }

    /// The uncommitted rows of `owner` under an exclusion constraint.
    pub fn excluded_by(&self, owner: u64, con: &ConstraintId) -> Vec<Excluded> {
        guard(&self.rows).excluded.get(con).map(|es| es.iter().filter(|e| e.owner == owner).cloned().collect()).unwrap_or_default()
    }

    /// The uncommitted rows of transactions other than `owner` under an exclusion constraint.
    pub fn excluded_by_others(&self, owner: u64, con: &ConstraintId) -> Vec<Excluded> {
        guard(&self.rows).excluded.get(con).map(|es| es.iter().filter(|e| e.owner != owner).cloned().collect()).unwrap_or_default()
    }

    /// Waits until the entry `id` of an exclusion constraint is released.
    pub fn await_excluded(
        &self,
        owner: u64,
        pid: i32,
        con: &ConstraintId,
        id: u64,
        limits: &WaitLimits,
        graph: &WaitGraph,
    ) -> SqlResult<()> {
        self.wait_for(pid, &Want::Excluded { con: con.clone(), id, owner }, limits, graph).map(|_| ())
    }

    /// Whether `owner` holds a lock on the row at least as strong as `mode`.
    pub fn holds_row(&self, owner: u64, row: (Oid, RowId), mode: RowLockMode) -> bool {
        guard(&self.rows).rows.get(&row).is_some_and(|hs| hs.iter().any(|h| h.owner == owner && h.mode >= mode))
    }

    /// `owner` replaced row version `old` by `new`: other transactions' locks on the row (KEY
    /// SHARE, the only ones an UPDATE does not wait for) hold on its new version too, whether
    /// taken before the UPDATE or while `owner` runs, as Postgres locks a row's later versions.
    pub fn carry_row_locks(&self, owner: u64, table: Oid, old: RowId, new: RowId) {
        let mut st = guard(&self.rows);
        let held: Vec<RowHolder> =
            st.rows.get(&(table, old)).map(|hs| hs.iter().filter(|h| h.owner != owner).copied().collect()).unwrap_or_default();
        for h in held {
            st.copy_to((table, new), h);
        }
        st.replaced.insert((table, old), (owner, new));
    }

    /// Of the row versions `ids`, those `owner` replaced without changing their keys, with the
    /// last version it made. As in Postgres (`HEAP_KEYS_UPDATED`) the lock it held says so: an
    /// UPDATE that changes a key takes FOR UPDATE, and after that lock any UPDATE counts as one.
    /// `remains` says which versions the transaction leaves behind: an update of one of those was
    /// undone (ROLLBACK TO), though `replaced` still has it.
    pub fn kept_keys(
        &self,
        owner: u64,
        table: Oid,
        ids: impl Iterator<Item = RowId>,
        remains: impl Fn(RowId) -> bool,
    ) -> Vec<(RowId, RowId)> {
        let st = guard(&self.rows);
        let next = |at: RowId| {
            let new = st.replaced.get(&(table, at)).filter(|(updater, _)| *updater == owner).map(|(_, new)| *new)?;
            let mine = st.rows.get(&(table, at)).into_iter().flatten().filter(|h| h.owner == owner).map(|h| h.mode).max();
            Some((new, mine.is_some_and(|mode| mode < RowLockMode::Update)))
        };
        let kept = |id: RowId| {
            let (mut last, mut kept) = next(id)?;
            while !remains(last) {
                let (new, same_key) = next(last)?;
                (last, kept) = (new, kept && same_key);
            }
            kept.then_some((id, last))
        };
        ids.filter_map(kept).collect()
    }

    /// Releases what `owner` claimed (ROLLBACK TO, a statement undone).
    pub fn release_claims(&self, owner: u64, claims: &[Claim], graph: &WaitGraph) {
        if claims.is_empty() {
            return;
        }
        let mut st = guard(&self.rows);
        for c in claims {
            st.release(owner, c);
        }
        st.refresh_waiters(graph);
        drop(st);
        self.released.notify_all();
    }

    /// Grants `owner` (a transaction of backend `pid`) a relation lock, once per mode, first
    /// waiting (`wait` = Block, within `limits`) for conflicting locks and earlier
    /// conflicting requests, or reporting [`Acquired::Busy`] for NOWAIT.
    pub fn acquire_table(
        &self,
        (owner, pid): (u64, i32),
        table: Oid,
        mode: TableLockMode,
        wait: crate::LockWait,
        limits: &WaitLimits,
        graph: &WaitGraph,
    ) -> SqlResult<Acquired> {
        let mut t = guard(&self.tables);
        if t.holds(owner, table, mode) {
            return Ok(Acquired::Granted { waited: false });
        }
        let req = t.request(owner, pid, table, mode);
        let waited = if wait == crate::LockWait::Block {
            let r = wait_until_free(
                t,
                &self.table_released,
                graph,
                pid,
                WaitKind::Relation,
                limits,
                |t| t.wait_for(&req, graph),
                |_| self.table_released.notify_all(),
            );
            match r {
                Ok((g, waited)) => {
                    t = g;
                    waited
                }
                Err(e) => {
                    // Requests queued behind this one no longer wait for it.
                    let t = guard(&self.tables);
                    t.refresh_waiters(graph);
                    drop(t);
                    self.table_released.notify_all();
                    return Err(e);
                }
            }
        } else {
            let b = t.blockers(&req, graph);
            if !b.holders.is_empty() || b.queued {
                return Ok(Acquired::Busy);
            }
            false
        };
        t.grant((owner, pid), table, mode, graph);
        Ok(Acquired::Granted { waited })
    }

    /// Grants a relation lock at once, as for a relation the transaction created.
    pub fn grant_table(&self, (owner, pid): (u64, i32), table: Oid, mode: TableLockMode, graph: &WaitGraph) {
        guard(&self.tables).grant((owner, pid), table, mode, graph);
    }

    /// How many relation locks `owner` holds (a savepoint's mark).
    pub fn table_lock_count(&self, owner: u64) -> usize {
        guard(&self.tables).by_owner.get(&owner).map_or(0, Vec::len)
    }

    /// Whether `owner` holds a lock on `table`, in any mode.
    pub fn holds_table(&self, owner: u64, table: Oid) -> bool {
        guard(&self.tables).by_owner.get(&owner).is_some_and(|held| held.iter().any(|(t, _)| *t == table))
    }

    /// Releases the relation locks `owner` took after it held `keep` of them.
    pub fn release_tables_from(&self, owner: u64, keep: usize, graph: &WaitGraph) {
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
        t.refresh_waiters(graph);
        drop(t);
        self.table_released.notify_all();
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
            let mine = |h: &&RowHolder| h.owner == owner && h.mode == *mode;
            let Some(grant) = st.rows.get(&(*t, *id)).and_then(|hs| hs.iter().rfind(mine)).map(|h| h.grant) else { continue };
            st.drop_grant((*t, *id), grant);
            for row in st.copies.remove(&grant).map(|(_, rows)| rows).unwrap_or_default() {
                st.drop_grant(row, grant);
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
        st.note_next_versions(owner);
        st.rows.retain(|_, hs| {
            hs.retain(|h| h.owner != owner);
            !hs.is_empty()
        });
        st.keys.release_all(owner);
        st.deletes.retain(|_, ds| {
            ds.retain(|(o, _)| *o != owner);
            !ds.is_empty()
        });
        st.replaced.retain(|_, (o, _)| *o != owner);
        st.copies.retain(|_, (o, _)| *o != owner);
        st.excluded.retain(|_, es| {
            es.retain(|e| e.owner != owner);
            !es.is_empty()
        });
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
        t.refresh_waiters(graph);
        drop(t);
        self.table_released.notify_all();
    }
}

#[cfg(test)]
mod model;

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
            let req = RowRequest { owner, pid, row: (100, 1), mode: RowLockMode::Share, follows: false };
            t.acquire_row(&req, LockWait::Block, &limits, &graph, || true).expect("share");
        }
        let waiter = {
            let (t, graph) = (std::sync::Arc::clone(&t), std::sync::Arc::clone(&graph));
            std::thread::spawn(move || {
                let req = RowRequest { owner: 2, pid: 20, row: (100, 1), mode: RowLockMode::Update, follows: false };
                t.acquire_row(&req, LockWait::Block, &WaitLimits::default(), &graph, || true).expect("update")
            })
        };
        while graph.blockers_of(20).is_none_or(|b| b.len() != 2) {
            std::thread::yield_now();
        }
        t.release_rows(1, &[(100, 1, RowLockMode::Share)], &graph);
        assert_eq!(graph.blockers_of(20), Some(vec![30]), "pid 10 no longer blocks");
        t.release_all(3, 30, &graph);
        assert_eq!(waiter.join().expect("waiter"), RowAcquired::Granted { waited: true });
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
    fn catalog_keys_of_others_are_those_they_hold_now() {
        let t = LockTable::default();
        let key = |table, index: &str, name: &str| -> Arc<KeyId> { Arc::new((table, index.into(), vec![GroupKey::Text(name.into())])) };
        let others = |owner| {
            let mut names = t.catalog_keys_of_others(owner, "names");
            names.sort();
            names
        };
        for (owner, name) in [(1, "a"), (1, "b"), (2, "c")] {
            assert_eq!(t.try_claim_key(owner, 10, &key(0, "names", name)), Claimed::New);
        }
        assert_eq!(t.try_claim_key(2, 20, &key(0, "names", "a")), Claimed::Busy);
        // Another index, and the key of a row in a table.
        t.try_claim_key(1, 10, &key(0, "types", "d"));
        t.try_claim_key(1, 10, &key(7, "names", "e"));
        assert_eq!(
            (others(1), others(2), others(3)),
            (vec!["c".into()], vec!["a".into(), "b".into()], vec!["a".into(), "b".into(), "c".into()])
        );
        let graph = WaitGraph::default();
        t.release_claims(1, &[Claim::Key(key(0, "names", "a")), Claim::Key(key(0, "names", "c"))], &graph);
        assert_eq!((others(2), others(1)), (vec!["b".into()], vec!["c".into()]), "a key is released by its owner only");
        t.release_all(1, 10, &graph);
        assert!(others(2).is_empty());
        assert_eq!(others(1), ["c"]);
    }

    #[test]
    fn relation_locks_are_counted_once_and_released_from_a_mark() {
        let t = LockTable::default();
        let graph = WaitGraph::default();
        t.grant_table((1, 10), 100, 5, &graph);
        t.grant_table((1, 10), 100, 5, &graph);
        let mark = t.table_lock_count(1);
        assert_eq!(mark, 1);
        t.grant_table((1, 10), 100, 8, &graph);
        t.grant_table((1, 10), 101, 1, &graph);
        let nowait = |mode| t.acquire_table((2, 20), 100, mode, crate::LockWait::NoWait, &WaitLimits::default(), &graph).expect("nowait");
        assert_eq!(nowait(1), Acquired::Busy);
        t.release_tables_from(1, mark, &graph);
        assert_eq!(t.relation_locks(), vec![RelationLock { relation: 100, pid: 10, mode: 5 }]);
        assert_eq!(nowait(1), Acquired::Granted { waited: false });
        t.release_all(1, 10, &graph);
        t.release_all(2, 20, &graph);
        assert!(t.relation_locks().is_empty());
    }

    /// A conflicting relation request waits for the holder and, in queue order, a later
    /// request that conflicts with an earlier waiter waits behind it; a transaction that
    /// holds a lock conflicting with the waiter's request goes ahead.
    #[test]
    fn relation_requests_queue_behind_conflicting_waiters() {
        use crate::LockWait;
        let t = std::sync::Arc::new(LockTable::default());
        let graph = std::sync::Arc::new(WaitGraph::default());
        let limits = WaitLimits::default();
        let (tbl, access_share, row_excl, access_excl) = (100, 1, 3, 8);
        let ask = |t: &LockTable, who: (u64, i32), mode, wait| t.acquire_table(who, tbl, mode, wait, &limits, &graph).expect("ask");
        // 1 holds ACCESS SHARE; 2 asks for ACCESS EXCLUSIVE and queues behind it.
        ask(&t, (1, 10), access_share, LockWait::Block);
        let w2 = {
            let (t, graph) = (std::sync::Arc::clone(&t), std::sync::Arc::clone(&graph));
            std::thread::spawn(move || {
                t.acquire_table((2, 20), tbl, access_excl, LockWait::Block, &WaitLimits::default(), &graph).expect("waiter 2")
            })
        };
        while graph.blockers_of(20).is_none() {
            std::thread::yield_now();
        }
        // 3 asks for ACCESS SHARE: it conflicts with no holder, but with 2's queued request.
        assert_eq!(ask(&t, (3, 30), access_share, LockWait::NoWait), Acquired::Busy);
        // 1 asks for ROW EXCLUSIVE: it holds ACCESS SHARE, which conflicts with 2's request
        // (so 2 cannot be ahead of it), and nothing held conflicts with it.
        assert_eq!(ask(&t, (1, 10), row_excl, LockWait::NoWait), Acquired::Granted { waited: false });
        t.release_all(1, 10, &graph);
        assert_eq!(w2.join().expect("waiter 2"), Acquired::Granted { waited: true });
        assert_eq!(ask(&t, (3, 30), access_share, LockWait::NoWait), Acquired::Busy, "2 holds ACCESS EXCLUSIVE");
        t.release_all(2, 20, &graph);
        assert_eq!(ask(&t, (3, 30), access_share, LockWait::NoWait), Acquired::Granted { waited: false });
    }
}
