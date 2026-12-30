//! Waiting for a lock another session holds: row locks, in-flight unique keys and advisory
//! locks all wait here, so one wait-for graph covers them for deadlock detection.
//!
//! As in Postgres, a waiter checks for a deadlock once per wait, `deadlock_timeout` after the
//! wait started; the session that finds a cycle through itself fails with `40P01`, which
//! releases its locks and lets the others go on. `lock_timeout` bounds one lock acquisition:
//! waiting for another transaction is one for each transaction, so the limit starts again with a
//! new wait, while a relation or advisory lock, or a place in the line for a row
//! ([`WaitKind::Tuple`]), is one until it is granted, whoever holds it meanwhile.
//! `statement_timeout` bounds the statement.
//!
//! One check is enough because the session whose edge closes a cycle always has its check still
//! to come:
//!
//! - Waiting for transactions or advisory locks, a session waits for the holders it met. When
//!   they are all gone and others are in the way, that is a new wait, with a new check
//!   ([`Wait::round`]). One that got a lock meanwhile, beside those holders, is no edge until
//!   then. Postgres, too, waits for the transactions it found on the row and then looks again.
//! - In the line for a row, a session waits for the ones ahead of it. They only ever leave, and
//!   waiting for the row's holders after that is a new wait. So is waiting for the next version of
//!   the row, which takes a new [`Wait`].
//! - For relation locks the edges are exact: a request that is granted becomes the holder that
//!   the ones queued behind it wait for ([`WaitGraph::granted`]). A session that was just granted
//!   a lock does not wait, so this closes no cycle; its next wait may, and is checked.
//! - Moving a waiter up in the queue adds edges only from the ones it passes, which that same
//!   check covers.
//!
//! Relation lock requests wait in a queue, first come first served. The queue lives here,
//! with the wait-for edges, so a deadlock check can reorder it as Postgres does: a cycle that
//! runs through the queue order (a "soft" edge: waiting behind an earlier waiter, not for a
//! holder) is not a deadlock when moving the waiter ahead of that earlier waiter breaks it.
//! `pg_cancel_backend` and a cancel request end a wait with `57014`, and the end of the session
//! (`pg_terminate_backend`) with `57P01`: the graph also knows what was asked of each session
//! ([`WaitGraph::interrupted`]).
//!
//! A wait blocks the calling thread (the wire server runs statements under `block_in_place`).
//! On a current-thread runtime the holder could never run again, so a session that may not
//! block ([`WaitLimits::can_wait`]) fails at once instead of hanging.

use crate::locks::{TableLockMode, table_conflicts};
use pgmem_catalog::Oid;
use pgmem_types::{SqlError, SqlResult, code};
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

/// How long a statement may wait for a lock, taken from the session's settings when the
/// statement starts.
#[derive(Clone, Copy, Debug)]
pub struct WaitLimits {
    /// False on a current-thread runtime, where a wait could never end.
    pub can_wait: bool,
    /// `lock_timeout` (None: forever).
    pub lock_timeout: Option<Duration>,
    /// `deadlock_timeout`: how long to wait before checking for a deadlock.
    pub deadlock_timeout: Duration,
    /// When `statement_timeout` cancels the statement.
    pub statement_deadline: Option<Instant>,
    /// False for the work of a session that ends: like Postgres' `proc_exit`, it takes no request to cancel or end.
    pub interruptible: bool,
}

impl Default for WaitLimits {
    fn default() -> Self {
        WaitLimits {
            can_wait: true,
            lock_timeout: None,
            deadlock_timeout: Duration::from_secs(1),
            statement_deadline: None,
            interruptible: true,
        }
    }
}

/// What a session waits on: the end of another transaction (a row lock or an in-flight
/// unique key), its turn for a row, a relation lock, or an advisory lock, which can outlive the
/// holder's transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
    Transaction,
    /// Postgres' tuple lock: the sessions ahead in the line for a row, before the wait for the
    /// transactions that hold it.
    Tuple,
    /// A relation lock, held until the end of a transaction and granted in queue order.
    Relation,
    Advisory,
}

#[derive(Debug)]
struct Edge {
    kind: WaitKind,
    /// The holders it waits for: those the wait began with that still hold the lock, or for a
    /// relation lock all holders (the queue order adds the waiters ahead, see [`QueuedWait`]).
    blockers: Vec<i32>,
    /// The lock, as Postgres' deadlock report names it (`ShareLock on transaction 7`).
    what: String,
}

/// Why a session ends before its client leaves.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// `pg_terminate_backend`, or its database was dropped.
    Administrator,
    /// `idle_in_transaction_session_timeout`.
    IdleInTransaction,
}

impl Ending {
    /// What the client is told, with severity FATAL.
    pub fn error(self) -> SqlError {
        match self {
            Ending::Administrator => SqlError::new(code::ADMIN_SHUTDOWN, "terminating connection due to administrator command"),
            Ending::IdleInTransaction => {
                SqlError::new(code::IDLE_IN_TRANSACTION_SESSION_TIMEOUT, "terminating connection due to idle-in-transaction timeout")
            }
        }
    }
}

/// A session, and what others asked of it.
#[derive(Debug, Default)]
struct Backend {
    /// A statement runs, or the implicit transaction of a pipeline is open: the session ends itself.
    running: bool,
    /// It runs something that a cancel request is for. Not between two messages of a pipeline.
    cancellable: bool,
    /// The statement must end. This stays set until it has, or an `EXCEPTION` block caught the error:
    /// some errors of constants don't count for the planner, and this one must not get lost there.
    cancel: bool,
    /// The session must end. This stays set.
    ending: Option<Ending>,
    /// Its latest transaction.
    transaction: u64,
}

/// What [`WaitGraph::request_end`] found.
pub(crate) struct EndRequest {
    /// No statement runs, and none starts any more: the caller releases what the session holds.
    pub idle: bool,
    pub transaction: u64,
}

impl Edge {
    /// `holders` hold the lock now. The edge keeps those it waited for.
    fn update(&mut self, holders: &[i32]) {
        let counts = |h: &&i32| self.kind == WaitKind::Relation || self.blockers.contains(*h);
        self.blockers = holders.iter().filter(counts).copied().collect();
    }

    /// [`Edge::update`] by the waiter itself. True when none of the holders it waited for is
    /// left and others are in the way, or when it waits for something else now: a new wait.
    fn look_again(&mut self, kind: WaitKind, holders: Vec<i32>) -> bool {
        self.update(&holders);
        let new = kind != self.kind || (self.kind != WaitKind::Relation && self.blockers.is_empty() && !holders.is_empty());
        self.kind = kind;
        if new {
            self.blockers = holders;
        }
        new
    }
}

/// A relation lock request in the wait queue, oldest first.
#[derive(Clone, Debug)]
pub(crate) struct QueuedWait {
    pub pid: i32,
    pub owner: u64,
    pub relation: Oid,
    pub mode: TableLockMode,
    /// The modes `owner` already holds on `relation`.
    pub held: Vec<TableLockMode>,
}

impl QueuedWait {
    /// Whether this request waits behind `ahead`, an earlier request in the queue: their modes
    /// conflict, and this transaction holds nothing that conflicts with `ahead`'s mode (then
    /// Postgres would have put it in front, as the lock is a conversion).
    pub(crate) fn waits_behind(&self, ahead: &QueuedWait) -> bool {
        ahead.relation == self.relation
            && ahead.owner != self.owner
            && table_conflicts(ahead.mode, self.mode)
            && !self.held.iter().any(|h| table_conflicts(*h, ahead.mode))
    }
}

#[derive(Debug, Default)]
struct GraphState {
    edges: HashMap<i32, Edge>,
    queue: Vec<QueuedWait>,
    backends: HashMap<i32, Backend>,
}

/// One step of a wait cycle.
struct Step {
    waiter: i32,
    what: String,
    blocker: i32,
    /// The waiter is behind `blocker` in a queue; it does not wait for a lock `blocker` holds.
    soft: bool,
}

/// What a deadlock check found.
pub(crate) enum Check {
    Clear,
    /// A cycle through the queue order went away by moving waiters up: the relation waiters
    /// must re-check what they wait for.
    Reordered,
    /// A cycle that remains: (waiter, lock, blocker) per step. The checker left the graph.
    Deadlock(Vec<(i32, String, i32)>),
}

/// Wakes the relation lock waiters: set by the owner of the relation locks.
type Waker = Arc<dyn Fn() + Send + Sync>;

/// Who waits for whom, by backend pid.
#[derive(Default)]
pub struct WaitGraph {
    state: Mutex<GraphState>,
    /// How many backends have a cancel or end request to see. Read without the mutex, so asking
    /// between rows costs nothing while there is none.
    requests: AtomicUsize,
    table_waker: Mutex<Option<Waker>>,
}

impl std::fmt::Debug for WaitGraph {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("WaitGraph").finish_non_exhaustive()
    }
}

/// `ordered` of the queue under "`a` before `b`" constraints: the original order, except
/// where a constraint asks for more; None when the constraints contradict each other.
fn ordered(queue: &[QueuedWait], constraints: &[(i32, i32)]) -> Option<Vec<QueuedWait>> {
    let mut left = queue.to_vec();
    let mut out = Vec::with_capacity(left.len());
    while !left.is_empty() {
        let i = left
            .iter()
            .position(|e| !constraints.iter().any(|(before, after)| *after == e.pid && left.iter().any(|l| l.pid == *before)))?;
        out.push(left.remove(i));
    }
    Some(out)
}

impl GraphState {
    /// `x`'s outgoing edges with the queue in `order`: the holders it waits for, then the
    /// earlier requests it waits behind.
    fn steps_from(&self, x: i32, order: &[QueuedWait]) -> Vec<Step> {
        let Some(e) = self.edges.get(&x) else { return Vec::new() };
        let mut steps: Vec<Step> = e.blockers.iter().map(|b| Step { waiter: x, what: e.what.clone(), blocker: *b, soft: false }).collect();
        if let Some(i) = order.iter().position(|w| w.pid == x) {
            let me = &order[i];
            for ahead in order[..i].iter().filter(|a| me.waits_behind(a)) {
                if !steps.iter().any(|s| s.blocker == ahead.pid) {
                    steps.push(Step { waiter: x, what: e.what.clone(), blocker: ahead.pid, soft: true });
                }
            }
        }
        steps
    }

    /// A cycle of waits from `pid` back to it, with the queue in `order`.
    fn find_cycle(&self, pid: i32, order: &[QueuedWait]) -> Option<Vec<Step>> {
        fn walk(g: &GraphState, order: &[QueuedWait], from: i32, target: i32, path: &mut Vec<Step>, seen: &mut Vec<i32>) -> bool {
            for step in g.steps_from(from, order) {
                let b = step.blocker;
                path.push(step);
                if b == target {
                    return true;
                }
                if !seen.contains(&b) {
                    seen.push(b);
                    if walk(g, order, b, target, path, seen) {
                        return true;
                    }
                }
                path.pop();
            }
            false
        }
        let mut path = Vec::new();
        walk(self, order, pid, pid, &mut path, &mut vec![pid]).then_some(path)
    }

    /// A queue order, under the constraints so far, with no cycle through `pid` or through
    /// the waiters and blockers the constraints name: Postgres' `DeadLockCheckRecurse` and
    /// `TestConfiguration`. A cycle with soft edges is tried again with each of its soft
    /// waiters moved ahead of the one it waits behind; one without is a deadlock, whichever
    /// member of it asked for the reordering. `Err` carries the first cycle found at the top
    /// level, through `pid` (None: the constraints contradict each other).
    fn resolve(&self, pid: i32, constraints: &mut Vec<(i32, i32)>, budget: &mut u32) -> Result<Vec<QueuedWait>, Option<Vec<Step>>> {
        let Some(order) = ordered(&self.queue, constraints) else { return Err(None) };
        // The start process last: a soft cycle through it is dealt with after the others.
        let members: Vec<i32> = constraints.iter().flat_map(|(w, b)| [*w, *b]).chain([pid]).collect();
        let Some(path) = members.iter().find_map(|m| self.find_cycle(*m, &order)) else { return Ok(order) };
        let soft: Vec<(i32, i32)> = path.iter().filter(|s| s.soft).map(|s| (s.waiter, s.blocker)).collect();
        for (waiter, behind) in soft {
            if *budget == 0 {
                break;
            }
            *budget -= 1;
            constraints.push((waiter, behind));
            let r = self.resolve(pid, constraints, budget);
            constraints.pop();
            if let Ok(order) = r {
                return Ok(order);
            }
        }
        Err(Some(path))
    }
}

impl WaitGraph {
    fn lock(&self) -> MutexGuard<'_, GraphState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// `pid` stops waiting (it got the lock or gave up).
    fn clear(&self, pid: i32) {
        let mut st = self.lock();
        st.edges.remove(&pid);
        st.queue.retain(|w| w.pid != pid);
    }

    /// Records that `pid` waits for `holders`. Whether this is a new wait.
    fn set_edge(&self, pid: i32, kind: WaitKind, holders: Vec<i32>, what: String) -> bool {
        match self.lock().edges.entry(pid) {
            Entry::Occupied(mut e) => {
                let e = e.get_mut();
                e.what = what;
                e.look_again(kind, holders)
            }
            Entry::Vacant(v) => {
                v.insert(Edge { kind, blockers: holders, what });
                true
            }
        }
    }

    /// Changes what is asked of `pid`; None when it is no session.
    fn with_backend<R>(&self, pid: i32, f: impl FnOnce(&mut Backend) -> R) -> Option<R> {
        let mut st = self.lock();
        let r = st.backends.get_mut(&pid).map(f);
        self.count_requests(&st);
        r
    }

    fn count_requests(&self, st: &GraphState) {
        // One that has ended runs nothing that could ask, however long its owner keeps it.
        let asked = st.backends.values().filter(|b| b.cancel || (b.running && b.ending.is_some())).count();
        self.requests.store(asked, Ordering::Release);
    }

    pub(crate) fn session_started(&self, pid: i32) {
        self.lock().backends.insert(pid, Backend::default());
    }

    pub(crate) fn session_ended(&self, pid: i32) {
        let mut st = self.lock();
        st.backends.remove(&pid);
        self.count_requests(&st);
    }

    /// How many sessions there are, without those that only have to tell their client that they ended.
    pub(crate) fn live_sessions(&self) -> usize {
        self.lock().backends.values().filter(|b| b.running || b.ending.is_none()).count()
    }

    pub(crate) fn transaction_started(&self, pid: i32, transaction: u64) {
        self.with_backend(pid, |b| b.transaction = transaction);
    }

    /// `pid` runs a statement: until [`WaitGraph::statement_ended`] or
    /// [`WaitGraph::pipeline_waits`] a cancel request reaches it.
    pub(crate) fn statement_started(&self, pid: i32) {
        self.with_backend(pid, |b| (b.running, b.cancellable) = (true, true));
    }

    /// `pid` drops what it leaves behind, until [`WaitGraph::statement_ended`]. It isn't idle, so a request to end
    /// it must not release its locks. One that was asked to end already stays ended: `DROP DATABASE` doesn't count it.
    pub(crate) fn session_ends(&self, pid: i32) {
        self.with_backend(pid, |b| b.running |= b.ending.is_none());
    }

    /// `pid` waits for the next message of a pipeline, whose transaction stays open. Postgres ignores
    /// a cancel request while it reads a command.
    pub(crate) fn pipeline_waits(&self, pid: i32) {
        self.with_backend(pid, |b| (b.cancellable, b.cancel) = (false, false));
    }

    /// The error of `pid`'s cancel request has ended its statement, or was caught.
    pub(crate) fn cancel_seen(&self, pid: i32) {
        self.with_backend(pid, |b| b.cancel = false);
    }

    /// `pid` waits for its client. A cancel request its statement did not see is forgotten.
    pub(crate) fn statement_ended(&self, pid: i32) {
        self.with_backend(pid, |b| (b.running, b.cancellable, b.cancel) = (false, false, false));
    }

    /// Asks `pid`'s statement, if one runs, to end with `57014`. False when `pid` is no session.
    pub(crate) fn request_cancel(&self, pid: i32) -> bool {
        self.with_backend(pid, |b| b.cancel |= b.cancellable).is_some()
    }

    /// Asks `pid` to end. None when it is no session, or has ended already.
    pub(crate) fn request_end(&self, pid: i32, why: Ending) -> Option<EndRequest> {
        self.with_backend(pid, |b| {
            let ended = b.ending.is_some() && !b.running;
            b.ending.get_or_insert(why);
            (!ended).then_some(EndRequest { idle: !b.running, transaction: b.transaction })
        })
        .flatten()
    }

    pub(crate) fn ending(&self, pid: i32) -> Option<Ending> {
        self.lock().backends.get(&pid).and_then(|b| b.ending)
    }

    /// Fails when `pid` was asked to end or to cancel its statement (until
    /// [`WaitGraph::cancel_seen`]): Postgres' `CHECK_FOR_INTERRUPTS`.
    pub(crate) fn interrupted(&self, pid: i32) -> SqlResult<()> {
        if self.requests.load(Ordering::Acquire) == 0 {
            return Ok(());
        }
        let asked = |b: &mut Backend| match b.ending {
            Some(why) => Err(why.error()),
            None if b.cancel => Err(SqlError::new(code::QUERY_CANCELED, "canceling statement due to user request")),
            None => Ok(()),
        };
        self.with_backend(pid, asked).unwrap_or(Ok(()))
    }

    /// Registers the function that wakes the relation lock waiters (it takes their mutex, so
    /// a waiter that is about to sleep sees the change).
    pub(crate) fn set_table_waker(&self, waker: Waker) {
        *self.table_waker.lock().unwrap_or_else(PoisonError::into_inner) = Some(waker);
    }

    /// Wakes the relation lock waiters. Not for a caller that holds the relation lock mutex.
    pub(crate) fn wake_tables(&self) {
        let waker = self.table_waker.lock().unwrap_or_else(PoisonError::into_inner).clone();
        if let Some(w) = waker {
            w();
        }
    }

    /// Some locks were released, and `holders` still hold what the waiting `pid` wants. Other
    /// holders than the ones it waits for are left for its next round, which the caller's
    /// wake-up brings about: they start a new wait.
    pub(crate) fn set_blockers(&self, pid: i32, holders: &[i32]) {
        if let Some(e) = self.lock().edges.get_mut(&pid) {
            e.update(holders);
        }
    }

    /// `pid` (transaction `owner`) was granted `mode` on `relation`: the queued requests it
    /// conflicts with wait for it as a holder now.
    pub(crate) fn granted(&self, owner: u64, pid: i32, relation: Oid, mode: TableLockMode) {
        let st = &mut *self.lock();
        for w in st.queue.iter().filter(|w| w.relation == relation && w.owner != owner && table_conflicts(mode, w.mode)) {
            if let Some(e) = st.edges.get_mut(&w.pid).filter(|e| !e.blockers.contains(&pid)) {
                e.blockers.push(pid);
            }
        }
    }

    /// The backends waiting for a lock: (pid, advisory?, lock mode), by pid.
    pub fn waiting(&self) -> Vec<(i32, bool, String)> {
        let mut out: Vec<(i32, bool, String)> = self
            .lock()
            .edges
            .iter()
            .map(|(pid, e)| (*pid, e.kind == WaitKind::Advisory, e.what.split_once(" on ").map_or("ShareLock", |(m, _)| m).to_owned()))
            .collect();
        out.sort();
        out
    }

    /// The holders a waiting `pid` waits for (tests).
    #[cfg(test)]
    pub(crate) fn blockers_of(&self, pid: i32) -> Option<Vec<i32>> {
        self.lock().edges.get(&pid).map(|e| e.blockers.clone())
    }

    /// `pid`'s transaction ended: it no longer blocks anyone waiting for a transaction.
    pub(crate) fn transaction_ended(&self, pid: i32) {
        for e in self.lock().edges.values_mut().filter(|e| e.kind != WaitKind::Advisory) {
            e.blockers.retain(|b| *b != pid);
        }
    }

    /// The waiting backends that are in a cycle no check has broken (tests).
    #[cfg(test)]
    pub(crate) fn deadlocked(&self) -> Vec<i32> {
        let st = self.lock();
        st.edges.keys().copied().filter(|pid| st.find_cycle(*pid, &st.queue).is_some()).collect()
    }

    /// The relation lock requests in the wait queue, oldest first.
    pub(crate) fn queued(&self) -> Vec<QueuedWait> {
        self.lock().queue.clone()
    }

    /// Puts a blocked relation request in the queue (once).
    pub(crate) fn enqueue(&self, w: &QueuedWait) {
        let mut st = self.lock();
        if !st.queue.iter().any(|q| q.pid == w.pid) {
            st.queue.push(w.clone());
        }
    }

    /// Takes `pid`'s request out of the queue.
    pub(crate) fn dequeue(&self, pid: i32) {
        self.lock().queue.retain(|w| w.pid != pid);
    }

    /// The backends whose queued requests `req` waits behind: all of the queue when `req` is
    /// not in it yet.
    pub(crate) fn queue_blockers(&self, req: &QueuedWait) -> Vec<i32> {
        let st = self.lock();
        let end = st.queue.iter().position(|w| w.pid == req.pid).unwrap_or(st.queue.len());
        st.queue[..end].iter().filter(|a| req.waits_behind(a)).map(|a| a.pid).collect()
    }

    /// Checks for a deadlock through `pid`, as Postgres does once a wait has lasted
    /// `deadlock_timeout`. A cycle that runs through the queue order is first tried with the
    /// queue rearranged (the queue is reordered for good when that breaks it). On a deadlock
    /// `pid` leaves the graph in the same critical section, so a member that checks right
    /// after does not find the cycle too: one deadlock, one victim.
    pub(crate) fn check_deadlock(&self, pid: i32) -> Check {
        let mut st = self.lock();
        match st.resolve(pid, &mut Vec::new(), &mut 256) {
            Ok(order) => {
                let moved = order.iter().map(|w| w.pid).ne(st.queue.iter().map(|w| w.pid));
                st.queue = order;
                if moved { Check::Reordered } else { Check::Clear }
            }
            Err(path) => {
                // Contradictory constraints cannot happen at the top level: no constraint yet.
                let path = path.unwrap_or_default();
                st.edges.remove(&pid);
                st.queue.retain(|w| w.pid != pid);
                Check::Deadlock(path.into_iter().map(|s| (s.waiter, s.what, s.blocker)).collect())
            }
        }
    }
}

/// What a request waits for: the holders, and the earlier waiters it queues behind.
pub(crate) struct Blocked {
    /// Backends holding what the caller wants.
    pub holders: Vec<i32>,
    /// Waiting behind an earlier request in the relation lock queue.
    pub queued: bool,
    /// The holders are the sessions ahead in the line for a row ([`WaitKind::Tuple`]).
    pub in_line: bool,
    /// The lock, for a deadlock report.
    pub what: String,
}

impl Blocked {
    /// Nothing is in the way.
    pub(crate) fn nothing() -> Blocked {
        Blocked::holders(Vec::new(), String::new())
    }

    pub(crate) fn holders(holders: Vec<i32>, what: String) -> Blocked {
        Blocked { holders, queued: false, in_line: false, what }
    }

    fn is_free(&self) -> bool {
        self.holders.is_empty() && !self.queued
    }
}

/// The error of a session that may not block ([`WaitLimits::can_wait`]).
fn cannot_wait() -> SqlError {
    SqlError::new(code::FEATURE_NOT_SUPPORTED, "pgmem cannot wait for a lock held by another session on a current-thread tokio runtime")
        .with_hint("Run the pgmem server on a multi-thread runtime, or use NOWAIT or SKIP LOCKED.")
}

fn deadlock(cycle: &[(i32, String, i32)]) -> SqlError {
    let detail: Vec<String> = cycle.iter().map(|(w, what, b)| format!("Process {w} waits for {what}; blocked by process {b}.")).collect();
    SqlError::new(code::DEADLOCK_DETECTED, "deadlock detected")
        .with_detail(detail.join("\n"))
        .with_hint("See server log for query details.")
}

/// What a round of a wait found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Round {
    /// Nothing is in the way.
    Free,
    /// The deadlock check reordered the relation lock queue: wake its waiters and look again.
    Reordered,
    /// Look again when woken, or at this time.
    Sleep(Option<Instant>),
}

/// A session's wait for a lock, round by round. The caller finds out what is in the way and
/// sleeps; the time is an argument, so tests need neither threads nor sleeps.
pub(crate) struct Wait {
    pid: i32,
    kind: WaitKind,
    limits: WaitLimits,
    lock_deadline: Option<Instant>,
    /// When to check for a deadlock; None once this wait has been checked.
    check: Option<Instant>,
    waited: bool,
}

impl Wait {
    pub(crate) fn new(pid: i32, kind: WaitKind, limits: &WaitLimits, now: Instant) -> Wait {
        Wait { pid, kind, limits: *limits, lock_deadline: limits.lock_timeout.map(|d| now + d), check: None, waited: false }
    }

    /// One look at what is in the way. After [`Round::Free`] and an error the session is out of
    /// the graph.
    pub(crate) fn round(&mut self, graph: &WaitGraph, blocked: Blocked, now: Instant) -> SqlResult<Round> {
        if blocked.is_free() {
            if self.waited {
                graph.clear(self.pid);
            }
            return Ok(Round::Free);
        }
        if !self.limits.can_wait {
            return Err(cannot_wait());
        }
        let kind = if blocked.in_line { WaitKind::Tuple } else { self.kind };
        let new = graph.set_edge(self.pid, kind, blocked.holders, blocked.what);
        self.waited = true;
        if new {
            self.check = Some(now + self.limits.deadlock_timeout);
            // Postgres waits for the end of one transaction, then of the next, each with its own
            // `lock_timeout`; an advisory lock is one acquisition, whoever holds it meanwhile.
            // So is a tuple lock: being in line is one wait, however many go ahead.
            if matches!(kind, WaitKind::Transaction | WaitKind::Tuple) {
                self.lock_deadline = self.limits.lock_timeout.map(|d| now + d);
            }
        }
        if self.limits.interruptible
            && let Err(e) = graph.interrupted(self.pid)
        {
            graph.clear(self.pid);
            return Err(e);
        }
        let failed = if self.lock_deadline.is_some_and(|d| now >= d) {
            Some((code::LOCK_NOT_AVAILABLE, "canceling statement due to lock timeout"))
        } else if self.limits.statement_deadline.is_some_and(|d| now >= d) {
            Some((code::QUERY_CANCELED, "canceling statement due to statement timeout"))
        } else {
            None
        };
        if let Some((code, message)) = failed {
            graph.clear(self.pid);
            return Err(SqlError::new(code, message));
        }
        if self.check.is_some_and(|at| now >= at) {
            self.check = None;
            match graph.check_deadlock(self.pid) {
                Check::Deadlock(cycle) => return Err(deadlock(&cycle)),
                Check::Reordered => return Ok(Round::Reordered),
                Check::Clear => {}
            }
        }
        Ok(Round::Sleep([self.lock_deadline, self.limits.statement_deadline, self.check].into_iter().flatten().min()))
    }
}

/// Waits on `cv` (paired with `guard`'s mutex) until `blockers` finds nothing in the way, then
/// returns the guard and whether it waited. `blockers` says what holds the lock the caller
/// wants; `wake_queues` runs (with the guard) after a deadlock check reordered the relation
/// lock queue, to wake its waiters.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_until_free<'a, T>(
    mut guard: MutexGuard<'a, T>,
    cv: &Condvar,
    graph: &WaitGraph,
    pid: i32,
    kind: WaitKind,
    limits: &WaitLimits,
    mut blockers: impl FnMut(&mut T) -> Blocked,
    mut wake_queues: impl FnMut(&mut T),
) -> SqlResult<(MutexGuard<'a, T>, bool)> {
    let mut wait = Wait::new(pid, kind, limits, Instant::now());
    loop {
        let blocked = blockers(&mut guard);
        let now = Instant::now();
        guard = match wait.round(graph, blocked, now)? {
            Round::Free => return Ok((guard, wait.waited)),
            Round::Reordered => {
                wake_queues(&mut guard);
                guard
            }
            Round::Sleep(None) => cv.wait(guard).unwrap_or_else(PoisonError::into_inner),
            Round::Sleep(Some(at)) => cv.wait_timeout(guard, at.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner).0,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(blockers: &[i32]) -> Edge {
        Edge { kind: WaitKind::Transaction, blockers: blockers.to_vec(), what: "ShareLock on transaction 1".into() }
    }

    fn queued(pid: i32, relation: Oid, mode: TableLockMode) -> QueuedWait {
        QueuedWait { pid, owner: u64::try_from(pid).unwrap_or(0), relation, mode, held: Vec::new() }
    }

    fn found(c: Check) -> Option<Vec<(i32, i32)>> {
        match c {
            Check::Deadlock(path) => Some(path.iter().map(|(w, _, b)| (*w, *b)).collect()),
            _ => None,
        }
    }

    #[test]
    fn a_cycle_is_found_from_any_member_and_a_chain_is_not_a_cycle() {
        let g = WaitGraph::default();
        g.lock().edges.insert(1, edge(&[2]));
        g.lock().edges.insert(2, edge(&[3]));
        assert!(found(g.check_deadlock(1)).is_none());
        g.lock().edges.insert(3, edge(&[1]));
        let c = found(g.check_deadlock(2)).expect("cycle");
        assert_eq!(c, [(2, 3), (3, 1), (1, 2)]);
        assert!(found(g.check_deadlock(3)).is_none(), "the victim left: no second victim");
        g.lock().edges.insert(2, edge(&[3]));
        g.transaction_ended(1);
        assert!(found(g.check_deadlock(2)).is_none());
    }

    /// A reads t1 (10); C holds t2 (20) exclusively; B wants t1 exclusively, so it waits for
    /// A; C wants t1 for reading and queues behind B; A wants t2 and waits for C. The cycle
    /// A, C, B runs through C's place in the queue: Postgres moves C ahead of B, C reads at
    /// once, and nobody fails.
    #[test]
    fn a_cycle_through_the_queue_order_is_broken_by_reordering_the_queue() {
        let g = WaitGraph::default();
        let (t1, access_share, access_excl) = (10, 1, 8);
        g.lock().edges.insert(2, edge(&[1])); // B: holder A
        g.lock().edges.insert(3, edge(&[])); // C: only behind B
        g.lock().edges.insert(1, edge(&[3])); // A: holder C
        g.enqueue(&queued(2, t1, access_excl));
        g.enqueue(&queued(3, t1, access_share));
        assert!(matches!(g.check_deadlock(1), Check::Reordered));
        assert_eq!(g.queued().iter().map(|w| w.pid).collect::<Vec<_>>(), [3, 2], "C moved ahead of B");
        assert!(matches!(g.check_deadlock(1), Check::Clear));
    }

    /// The same shape, but C also waits for a lock A holds: the cycle A, C has no queue edge
    /// in it, and no order helps.
    #[test]
    fn a_cycle_of_holders_stays_a_deadlock_next_to_a_queue() {
        let g = WaitGraph::default();
        let (t1, access_share, access_excl) = (10, 1, 8);
        g.lock().edges.insert(2, edge(&[1]));
        g.lock().edges.insert(3, edge(&[1]));
        g.lock().edges.insert(1, edge(&[3]));
        g.enqueue(&queued(2, t1, access_excl));
        g.enqueue(&queued(3, t1, access_share));
        let c = found(g.check_deadlock(1)).expect("deadlock");
        assert_eq!(c, [(1, 3), (3, 1)]);
        assert!(g.queued().iter().all(|w| w.pid != 1));
    }

    /// The cycle through the queue order of Postgres' own check: A (3) waits for B (1), B for
    /// C (2), and C, queued behind A, for B again. Moving C ahead of A leaves C and B waiting
    /// for each other, and a reordering that leaves a hard cycle through the waiter it moved
    /// is a deadlock for the one that checks.
    #[test]
    fn a_reordering_that_leaves_a_hard_cycle_is_a_deadlock_for_the_checker() {
        let g = WaitGraph::default();
        let (t, access_excl) = (10, 8);
        g.lock().edges.insert(3, edge(&[1]));
        g.lock().edges.insert(1, edge(&[2]));
        g.lock().edges.insert(2, edge(&[1]));
        g.enqueue(&queued(3, t, access_excl));
        g.enqueue(&queued(2, t, access_excl));
        let c = found(g.check_deadlock(3)).expect("deadlock");
        assert_eq!(c, [(3, 1), (1, 2), (2, 3)], "reported as the checker's own cycle");
        assert!(g.queued().iter().all(|w| w.pid != 3));
    }

    fn code_of(r: SqlResult<()>) -> Option<&'static str> {
        r.err().map(|e| e.code)
    }

    #[test]
    fn a_cancel_request_reaches_only_the_statement_that_runs() {
        let g = WaitGraph::default();
        assert!(!g.request_cancel(1), "no session");
        g.session_started(1);
        assert!(g.request_cancel(1));
        g.statement_started(1);
        assert_eq!(g.interrupted(1), Ok(()), "it was idle when the request came");
        assert!(g.request_cancel(1));
        for _ in 0..2 {
            assert_eq!(code_of(g.interrupted(1)), Some(code::QUERY_CANCELED), "until the statement has ended");
        }
        g.cancel_seen(1);
        assert_eq!(g.interrupted(1), Ok(()), "one request, one error");
        assert!(g.request_cancel(1));
        g.statement_ended(1);
        g.statement_started(1);
        assert_eq!(g.interrupted(1), Ok(()), "the next statement starts clean");
    }

    #[test]
    fn between_the_messages_of_a_pipeline_a_session_can_be_ended_and_not_cancelled() {
        let g = WaitGraph::default();
        g.session_started(1);
        g.statement_started(1);
        g.request_cancel(1);
        g.pipeline_waits(1);
        g.request_cancel(1);
        g.statement_started(1);
        assert_eq!(g.interrupted(1), Ok(()));
        g.pipeline_waits(1);
        let r = g.request_end(1, Ending::Administrator).expect("a session");
        assert!(!r.idle, "its transaction is its own to end");
        assert_eq!(code_of(g.interrupted(1)), Some(code::ADMIN_SHUTDOWN));
    }

    #[test]
    fn a_cancel_request_ends_a_wait() {
        let g = WaitGraph::default();
        g.session_started(1);
        g.statement_started(1);
        let now = Instant::now();
        let mut wait = Wait::new(1, WaitKind::Transaction, &WaitLimits::default(), now);
        let mut look = || wait.round(&g, Blocked::holders(vec![2], String::new()), now).map_err(|e| e.code);
        assert!(look().is_ok());
        g.request_cancel(1);
        assert_eq!(look(), Err(code::QUERY_CANCELED));
        assert!(g.waiting().is_empty());
    }

    #[test]
    fn a_session_asked_to_end_never_runs_again() {
        let g = WaitGraph::default();
        assert!(g.request_end(1, Ending::Administrator).is_none(), "no session");
        g.session_started(1);
        g.transaction_started(1, 7);
        g.statement_started(1);
        let r = g.request_end(1, Ending::Administrator).expect("a session");
        assert!(!r.idle, "its statement has to see the request");
        assert_eq!(g.live_sessions(), 1);
        for _ in 0..2 {
            assert_eq!(code_of(g.interrupted(1)), Some(code::ADMIN_SHUTDOWN));
        }
        g.statement_ended(1);
        assert_eq!(g.live_sessions(), 0);
        assert_eq!(g.requests.load(Ordering::Relaxed), 0, "the others need not look");
        assert!(g.request_end(1, Ending::Administrator).is_none(), "it has ended");
        g.session_started(2);
        g.transaction_started(2, 8);
        let r = g.request_end(2, Ending::IdleInTransaction).expect("a session");
        assert_eq!((r.idle, r.transaction), (true, 8));
        g.statement_started(2);
        assert_eq!(code_of(g.interrupted(2)), Some(code::IDLE_IN_TRANSACTION_SESSION_TIMEOUT));
        g.session_ended(1);
        g.session_ended(2);
        assert_eq!(g.requests.load(Ordering::Relaxed), 0);
    }

    /// #731: a session that was told to end counted again while it dropped its temporary objects.
    #[test]
    fn a_session_that_was_asked_to_end_is_not_live_while_it_ends() {
        let g = WaitGraph::default();
        g.session_started(1);
        g.request_end(1, Ending::Administrator).expect("a session");
        g.session_ends(1);
        assert_eq!(g.live_sessions(), 0);
        assert!(g.request_end(1, Ending::Administrator).is_none(), "a second request releases no lock");
        // One that ends by itself is live until it is done, and a request doesn't take it for idle.
        g.session_started(2);
        g.session_ends(2);
        assert!(!g.request_end(2, Ending::Administrator).expect("a session").idle);
        assert_eq!(g.live_sessions(), 1);
        g.statement_ended(2);
        assert_eq!(g.live_sessions(), 0);
    }

    #[test]
    fn a_session_that_may_not_block_fails_at_once() {
        let m = Mutex::new(());
        let cv = Condvar::new();
        let limits = WaitLimits { can_wait: false, ..WaitLimits::default() };
        let r = wait_until_free(
            m.lock().expect("lock"),
            &cv,
            &WaitGraph::default(),
            1,
            WaitKind::Transaction,
            &limits,
            |_| Blocked::holders(vec![2], String::new()),
            |_| {},
        );
        assert_eq!(r.err().map(|e| e.code), Some(code::FEATURE_NOT_SUPPORTED));
    }

    /// Session 1 waits with a `lock_timeout` of 1 s, for session 2 and from 600 ms on for session 3
    /// (#478). When does it fail?
    #[test]
    fn lock_timeout_starts_again_only_for_another_transaction() {
        let start = Instant::now();
        let limits =
            WaitLimits { lock_timeout: Some(Duration::from_secs(1)), deadlock_timeout: Duration::from_secs(60), ..WaitLimits::default() };
        for (kind, limit) in [(WaitKind::Transaction, 1600), (WaitKind::Relation, 1000), (WaitKind::Advisory, 1000)] {
            let g = WaitGraph::default();
            let mut wait = Wait::new(1, kind, &limits, start);
            let mut look = |holder: i32, ms: u64| {
                wait.round(&g, Blocked::holders(vec![holder], String::new()), start + Duration::from_millis(ms)).map_err(|e| e.code)
            };
            let until = |ms: u64| Ok(Round::Sleep(Some(start + Duration::from_millis(ms))));
            assert_eq!(look(2, 0), until(1000), "{kind:?}");
            assert_eq!(look(3, 600), until(limit), "{kind:?}");
            assert_eq!(look(3, limit - 1), until(limit), "{kind:?}: the same holder is the same wait");
            assert_eq!(look(3, limit), Err(code::LOCK_NOT_AVAILABLE), "{kind:?}");
        }
    }

    #[test]
    fn lock_timeout_ends_the_wait() {
        let m = Mutex::new(());
        let cv = Condvar::new();
        let limits = WaitLimits { lock_timeout: Some(Duration::from_millis(1)), ..WaitLimits::default() };
        let r = wait_until_free(
            m.lock().expect("lock"),
            &cv,
            &WaitGraph::default(),
            1,
            WaitKind::Transaction,
            &limits,
            |_| Blocked::holders(vec![2], String::new()),
            |_| {},
        );
        assert_eq!(r.err().map(|e| e.code), Some(code::LOCK_NOT_AVAILABLE));
    }
}
