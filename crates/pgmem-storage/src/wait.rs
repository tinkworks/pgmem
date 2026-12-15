//! Waiting for a lock another session holds: row locks, in-flight unique keys and advisory
//! locks all wait here, so one wait-for graph covers them for deadlock detection.
//!
//! As in Postgres, a waiter checks for a deadlock once, `deadlock_timeout` after it started
//! waiting; the session that finds a cycle through itself fails with `40P01`, which releases
//! its locks and lets the others go on. `lock_timeout` and `statement_timeout` bound a wait.
//!
//! A wait blocks the calling thread (the wire server runs statements under `block_in_place`).
//! On a current-thread runtime the holder could never run again, so a session that may not
//! block ([`WaitLimits::can_wait`]) fails at once instead of hanging.

use pgmem_types::{SqlError, SqlResult, code};
use std::collections::HashMap;
use std::sync::{Condvar, Mutex, MutexGuard, PoisonError};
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
}

impl Default for WaitLimits {
    fn default() -> Self {
        WaitLimits { can_wait: true, lock_timeout: None, deadlock_timeout: Duration::from_secs(1), statement_deadline: None }
    }
}

/// What a session waits on: the end of another transaction (a row lock or an in-flight
/// unique key) or an advisory lock, which can outlive the holder's transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WaitKind {
    Transaction,
    Advisory,
}

#[derive(Debug)]
struct Edge {
    kind: WaitKind,
    blockers: Vec<i32>,
    /// The lock, as Postgres' deadlock report names it (`ShareLock on transaction 7`).
    what: String,
}

/// Who waits for whom, by backend pid.
#[derive(Debug, Default)]
pub struct WaitGraph {
    edges: Mutex<HashMap<i32, Edge>>,
}

impl WaitGraph {
    fn lock(&self) -> MutexGuard<'_, HashMap<i32, Edge>> {
        self.edges.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn clear(&self, pid: i32) {
        self.lock().remove(&pid);
    }

    /// Replaces the blockers of a waiting `pid` (its holders released some locks).
    pub(crate) fn set_blockers(&self, pid: i32, blockers: Vec<i32>) {
        if let Some(e) = self.lock().get_mut(&pid) {
            e.blockers = blockers;
        }
    }

    /// The backends waiting for a lock: (pid, advisory?, lock mode), by pid.
    pub fn waiting(&self) -> Vec<(i32, bool, String)> {
        let mut out: Vec<(i32, bool, String)> = self
            .lock()
            .iter()
            .map(|(pid, e)| (*pid, e.kind == WaitKind::Advisory, e.what.split_once(" on ").map_or("ShareLock", |(m, _)| m).to_owned()))
            .collect();
        out.sort();
        out
    }

    /// The blockers of a waiting `pid` (tests).
    #[cfg(test)]
    pub(crate) fn blockers_of(&self, pid: i32) -> Option<Vec<i32>> {
        self.lock().get(&pid).map(|e| e.blockers.clone())
    }

    /// `pid`'s transaction ended: it no longer blocks anyone waiting for a transaction.
    pub(crate) fn transaction_ended(&self, pid: i32) {
        for e in self.lock().values_mut().filter(|e| e.kind == WaitKind::Transaction) {
            e.blockers.retain(|b| *b != pid);
        }
    }

    /// A cycle of waits from `pid` back to it: (waiter, lock, blocker) per step. When there
    /// is one, `pid` leaves the graph in the same critical section, so a member that checks
    /// right after does not find the cycle too: one deadlock, one victim.
    fn leave_if_cycle(&self, pid: i32) -> Option<Vec<(i32, String, i32)>> {
        let mut edges = self.lock();
        let mut path: Vec<(i32, String, i32)> = Vec::new();
        let mut seen = vec![pid];
        fn walk(edges: &HashMap<i32, Edge>, from: i32, target: i32, path: &mut Vec<(i32, String, i32)>, seen: &mut Vec<i32>) -> bool {
            let Some(e) = edges.get(&from) else { return false };
            for b in &e.blockers {
                path.push((from, e.what.clone(), *b));
                if *b == target {
                    return true;
                }
                if !seen.contains(b) {
                    seen.push(*b);
                    if walk(edges, *b, target, path, seen) {
                        return true;
                    }
                }
                path.pop();
            }
            false
        }
        if !walk(&edges, pid, pid, &mut path, &mut seen) {
            return None;
        }
        edges.remove(&pid);
        Some(path)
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

/// Waits on `cv` (paired with `guard`'s mutex) until `blockers` returns no pid, then
/// returns the guard and whether it waited. `blockers` lists the backends holding what the
/// caller wants; `what` names the lock for a deadlock report.
#[allow(clippy::too_many_arguments)]
pub(crate) fn wait_until_free<'a, T>(
    mut guard: MutexGuard<'a, T>,
    cv: &Condvar,
    graph: &WaitGraph,
    pid: i32,
    kind: WaitKind,
    limits: &WaitLimits,
    mut blockers: impl FnMut(&mut T) -> (Vec<i32>, String),
) -> SqlResult<(MutexGuard<'a, T>, bool)> {
    let start = Instant::now();
    let lock_deadline = limits.lock_timeout.map(|d| start + d);
    let deadlock_check = start + limits.deadlock_timeout;
    let mut checked = false;
    let mut waited = false;
    loop {
        let (blocked_by, what) = blockers(&mut guard);
        if blocked_by.is_empty() {
            if waited {
                graph.clear(pid);
            }
            return Ok((guard, waited));
        }
        if !limits.can_wait {
            return Err(cannot_wait());
        }
        graph.lock().insert(pid, Edge { kind, blockers: blocked_by, what });
        waited = true;
        let now = Instant::now();
        let fail = |e: SqlError| {
            graph.clear(pid);
            Err(e)
        };
        if lock_deadline.is_some_and(|d| now >= d) {
            return fail(SqlError::new(code::LOCK_NOT_AVAILABLE, "canceling statement due to lock timeout"));
        }
        if limits.statement_deadline.is_some_and(|d| now >= d) {
            return fail(SqlError::new(code::QUERY_CANCELED, "canceling statement due to statement timeout"));
        }
        if !checked && now >= deadlock_check {
            checked = true;
            if let Some(cycle) = graph.leave_if_cycle(pid) {
                return Err(deadlock(&cycle));
            }
        }
        let wake = [lock_deadline, limits.statement_deadline, (!checked).then_some(deadlock_check)].into_iter().flatten().min();
        guard = match wake {
            None => cv.wait(guard).unwrap_or_else(PoisonError::into_inner),
            Some(w) => cv.wait_timeout(guard, w.saturating_duration_since(now)).unwrap_or_else(PoisonError::into_inner).0,
        };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn edge(blockers: &[i32]) -> Edge {
        Edge { kind: WaitKind::Transaction, blockers: blockers.to_vec(), what: "ShareLock on transaction 1".into() }
    }

    #[test]
    fn a_cycle_is_found_from_any_member_and_a_chain_is_not_a_cycle() {
        let g = WaitGraph::default();
        g.lock().insert(1, edge(&[2]));
        g.lock().insert(2, edge(&[3]));
        assert!(g.leave_if_cycle(1).is_none());
        g.lock().insert(3, edge(&[1]));
        let c = g.leave_if_cycle(2).expect("cycle");
        assert_eq!(c.iter().map(|(w, _, b)| (*w, *b)).collect::<Vec<_>>(), [(2, 3), (3, 1), (1, 2)]);
        assert!(g.leave_if_cycle(3).is_none(), "the victim left: no second victim");
        g.lock().insert(2, edge(&[3]));
        g.transaction_ended(1);
        assert!(g.leave_if_cycle(2).is_none());
    }

    #[test]
    fn a_session_that_may_not_block_fails_at_once() {
        let m = Mutex::new(());
        let cv = Condvar::new();
        let limits = WaitLimits { can_wait: false, ..WaitLimits::default() };
        let r = wait_until_free(m.lock().expect("lock"), &cv, &WaitGraph::default(), 1, WaitKind::Transaction, &limits, |_| {
            (vec![2], String::new())
        });
        assert_eq!(r.err().map(|e| e.code), Some(code::FEATURE_NOT_SUPPORTED));
    }

    #[test]
    fn lock_timeout_ends_the_wait() {
        let m = Mutex::new(());
        let cv = Condvar::new();
        let limits = WaitLimits { lock_timeout: Some(Duration::from_millis(1)), ..WaitLimits::default() };
        let r = wait_until_free(m.lock().expect("lock"), &cv, &WaitGraph::default(), 1, WaitKind::Transaction, &limits, |_| {
            (vec![2], String::new())
        });
        assert_eq!(r.err().map(|e| e.code), Some(code::LOCK_NOT_AVAILABLE));
    }
}
