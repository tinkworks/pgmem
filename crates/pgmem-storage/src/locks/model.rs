//! Sessions that take, wait for and release row locks, unique keys, relation locks and advisory
//! locks in random order, on a fake clock and without threads: a session that was woken runs its
//! next round whenever the model picks it, so late wake-ups are covered too. It drives the lock
//! tables and [`Wait::round`], which the real waits run on.
//!
//! Checked: a `40P01` names a session that is in a cycle at that moment; when nothing moves any
//! more, no cycle is left; and once the sessions that don't wait end, every wait ends.
//!
//! A session may replace a row it locked. As the statements do at READ COMMITTED, the requests for
//! the old version go on to the new one when its transaction commits.

use super::*;
use crate::LockWait;
use crate::advisory::{AdvisoryKey, AdvisoryLocks};
use crate::wait::{Round, Wait};
use pgmem_types::code;
use std::collections::{BTreeMap, HashSet};
use std::time::{Duration, Instant};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A lock request.
#[derive(Clone, Debug)]
enum Ask {
    Row(RowId, RowLockMode),
    /// A row version reached from an earlier one ([`RowRequest::follows`]).
    Next(RowId, RowLockMode),
    Key(Arc<KeyId>),
    Table(Oid, TableLockMode),
    Advisory(AdvisoryKey, bool),
}

/// The condition variables.
#[derive(Clone, Copy, PartialEq)]
enum Wakes {
    Rows,
    Tables,
    Advisory,
}

impl Ask {
    fn woken_by(&self) -> Wakes {
        match self {
            Ask::Row(..) | Ask::Next(..) | Ask::Key(_) => Wakes::Rows,
            Ask::Table(..) => Wakes::Tables,
            Ask::Advisory(..) => Wakes::Advisory,
        }
    }
}

struct Waiting {
    ask: Ask,
    wait: Wait,
    woken: bool,
    /// When it looks again without being woken.
    at: Option<Instant>,
}

struct Session {
    pid: i32,
    owner: u64,
    limits: WaitLimits,
    waiting: Option<Waiting>,
    rows: Vec<(Oid, RowId, RowLockMode)>,
    /// The versions its transaction replaced (by the second) or deleted.
    replaced: Vec<(RowId, Option<RowId>)>,
}

impl Session {
    fn request(&self, ask: &Ask) -> RowRequest {
        let (id, mode, follows) = match ask {
            Ask::Row(id, mode) => (*id, *mode, false),
            Ask::Next(id, mode) => (*id, *mode, true),
            _ => unreachable!("not a row lock"),
        };
        RowRequest { owner: self.owner, pid: self.pid, row: (ROWS, id), mode, follows }
    }
}

const ROWS: Oid = 100;

struct Model {
    locks: LockTable,
    advisory: AdvisoryLocks,
    graph: WaitGraph,
    now: Instant,
    sessions: Vec<Session>,
    next_owner: u64,
    next_row: RowId,
    /// The versions that committed transactions replaced or deleted.
    outdated: HashSet<RowId>,
    /// The latest committed version of each row of a random run.
    current: [RowId; 2],
    deadlocks: usize,
    log: Vec<String>,
}

impl Model {
    fn new(deadlock_timeouts: &[u64]) -> Model {
        let sessions = (10..)
            .zip(deadlock_timeouts)
            .map(|(pid, t)| Session {
                pid,
                owner: u64::try_from(pid).unwrap_or(0),
                limits: WaitLimits { deadlock_timeout: ms(*t), ..WaitLimits::default() },
                waiting: None,
                rows: Vec::new(),
                replaced: Vec::new(),
            })
            .collect::<Vec<_>>();
        let graph = WaitGraph::default();
        sessions.iter().for_each(|s: &Session| graph.session_started(s.pid));
        Model {
            locks: LockTable::default(),
            advisory: AdvisoryLocks::default(),
            graph,
            now: Instant::now(),
            sessions,
            next_owner: 1000,
            next_row: 100,
            outdated: HashSet::new(),
            current: [0, 1],
            deadlocks: 0,
            log: Vec::new(),
        }
    }

    fn wake(&mut self, which: Wakes) {
        for w in self.sessions.iter_mut().filter_map(|s| s.waiting.as_mut()).filter(|w| w.ask.woken_by() == which) {
            w.woken = true;
        }
    }

    /// Session `i` asks for a lock: it has it, or waits.
    fn ask(&mut self, i: usize, ask: Ask) -> Option<SqlResult<()>> {
        self.log.push(format!("{i} asks for {ask:?}"));
        let s = &mut self.sessions[i];
        // Each request is a statement: a cancel request the last one did not see is forgotten.
        self.graph.statement_ended(s.pid);
        self.graph.statement_started(s.pid);
        let kind = match ask.woken_by() {
            Wakes::Rows => WaitKind::Transaction,
            Wakes::Tables => WaitKind::Relation,
            Wakes::Advisory => WaitKind::Advisory,
        };
        s.waiting = Some(Waiting { ask, wait: Wait::new(s.pid, kind, &s.limits, self.now), woken: true, at: None });
        self.round(i)
    }

    /// Who is in the way of session `s`, recording it as waiting.
    fn blocked(&self, s: &Session, ask: &Ask) -> Blocked {
        match ask {
            Ask::Table(table, mode) => {
                let t = guard(&self.locks.tables);
                t.wait_for(&t.request(s.owner, s.pid, *table, *mode), &self.graph)
            }
            Ask::Advisory(key, shared) => self.advisory.ask(*key, s.pid, *shared),
            _ => guard(&self.locks.rows).wait_for(s.pid, &want(s, ask)),
        }
    }

    /// Whom each waiting session waits for, from the locks as they are.
    fn truth(&self) -> BTreeMap<i32, Vec<i32>> {
        let blockers = |s: &Session, ask: &Ask| match ask {
            Ask::Row(id, _) | Ask::Next(id, _) if self.outdated.contains(id) => Vec::new(),
            Ask::Table(table, mode) => {
                let t = guard(&self.locks.tables);
                let req = t.request(s.owner, s.pid, *table, *mode);
                let mut b = t.holders(&req);
                b.extend(self.graph.queue_blockers(&req));
                b
            }
            Ask::Advisory(key, shared) => {
                self.advisory.held().iter().filter(|h| h.key == *key && h.pid != s.pid && !(*shared && h.shared)).map(|h| h.pid).collect()
            }
            _ => guard(&self.locks.rows).blockers(s.pid, &want(s, ask)).holders,
        };
        self.sessions.iter().filter_map(|s| s.waiting.as_ref().map(|w| (s.pid, blockers(s, &w.ask)))).collect()
    }

    /// Session `i` looks again. None while it still waits.
    fn round(&mut self, i: usize) -> Option<SqlResult<()>> {
        loop {
            let truth = self.truth();
            let ask = self.sessions[i].waiting.as_ref()?.ask.clone();
            let leaves = |id: &RowId| {
                let s = &self.sessions[i];
                let outdated = self.outdated.contains(id);
                outdated.then(|| guard(&self.locks.rows).leave_outdated(s.pid, &want(s, &ask), &self.graph)).flatten()
            };
            if let Ask::Row(id, mode) | Ask::Next(id, mode) = &ask
                && let Some(next) = leaves(id)
            {
                self.wake(Wakes::Rows);
                let s = &mut self.sessions[i];
                let was = s.waiting.as_mut()?.wait.round(&self.graph, Blocked::nothing(), self.now);
                assert_eq!(was, Ok(Round::Free));
                s.waiting = None;
                self.log.push(format!("{i} leaves version {id} for {next:?}"));
                return match next {
                    Some(next) => self.ask(i, Ask::Next(next, *mode)),
                    None => Some(Ok(())),
                };
            }
            let blocked = self.blocked(&self.sessions[i], &ask);
            let s = &mut self.sessions[i];
            let w = s.waiting.as_mut()?;
            let r = w.wait.round(&self.graph, blocked, self.now);
            match r {
                Ok(Round::Sleep(at)) => {
                    (w.woken, w.at) = (false, at);
                    return None;
                }
                Ok(Round::Reordered) => {
                    self.log.push(format!("{i} reorders the queue"));
                    self.wake(Wakes::Tables);
                }
                Ok(Round::Free) => {
                    self.log.push(format!("{i} goes on"));
                    s.waiting = None;
                    self.grant(i, &ask);
                    return Some(Ok(()));
                }
                Err(e) => {
                    self.log.push(format!("{i} fails: {}", e.message));
                    let pid = s.pid;
                    s.waiting = None;
                    if e.code == code::DEADLOCK_DETECTED {
                        self.deadlocks += 1;
                        assert!(reaches(&truth, pid, pid), "no cycle through {pid}: {truth:?}\n{}", self.log.join("\n"));
                    }
                    // As the real waits clean up.
                    self.leave_line(pid);
                    self.advisory.forget(pid);
                    guard(&self.locks.tables).refresh_waiters(&self.graph);
                    self.wake(Wakes::Tables);
                    return Some(Err(e));
                }
            }
        }
    }

    /// Session `pid` got the row or gave up: the ones behind it look again.
    fn leave_line(&mut self, pid: i32) {
        let mut st = guard(&self.locks.rows);
        st.waiting.remove(&pid);
        st.refresh_waiters(&self.graph);
        drop(st);
        self.wake(Wakes::Rows);
    }

    fn grant(&mut self, i: usize, ask: &Ask) {
        let s = &mut self.sessions[i];
        let got = match ask {
            Ask::Row(id, mode) | Ask::Next(id, mode) => {
                s.rows.push((ROWS, *id, *mode));
                let got = self.locks.acquire_row(&s.request(ask), LockWait::NoWait, &s.limits, &self.graph, || true);
                let pid = s.pid;
                self.leave_line(pid);
                got
            }
            Ask::Key(key) => {
                assert_ne!(self.locks.try_claim_key(s.owner, s.pid, key), Claimed::Busy);
                return;
            }
            Ask::Table(table, mode) => {
                self.locks.grant_table((s.owner, s.pid), *table, *mode, &self.graph);
                return;
            }
            Ask::Advisory(key, shared) => {
                assert!(self.advisory.try_lock(*key, s.pid, *shared, true));
                return;
            }
        };
        assert_eq!(got, Ok(RowAcquired::Granted { waited: false }), "{}", self.log.join("\n"));
    }

    /// Session `i` replaces row version `old`, which it has locked; returns the new version.
    fn replace(&mut self, i: usize, old: RowId) -> RowId {
        self.next_row += 1;
        let (s, new) = (&mut self.sessions[i], self.next_row);
        self.log.push(format!("{i} replaces version {old} by {new}"));
        self.locks.mark_delete(s.owner, s.pid, (ROWS, old));
        self.locks.carry_row_locks(s.owner, ROWS, old, new);
        s.replaced.push((old, Some(new)));
        new
    }

    /// Session `i` deletes row version `id`, which it has locked.
    fn delete(&mut self, i: usize, id: RowId) {
        let s = &mut self.sessions[i];
        self.locks.mark_delete(s.owner, s.pid, (ROWS, id));
        s.replaced.push((id, None));
    }

    /// Session `i` commits its transaction and begins another.
    fn end(&mut self, i: usize) {
        for (old, new) in std::mem::take(&mut self.sessions[i].replaced) {
            self.outdated.insert(old);
            if let (Some(at), Some(new)) = (self.current.iter_mut().find(|c| **c == old), new) {
                *at = new;
            }
        }
        self.roll_back(i);
    }

    /// Session `i` ends its transaction, without effect if [`Model::end`] didn't note any, and
    /// begins another.
    fn roll_back(&mut self, i: usize) {
        self.log.push(format!("{i} ends"));
        let s = &mut self.sessions[i];
        s.replaced.clear();
        s.rows.clear();
        self.locks.release_all(s.owner, s.pid, &self.graph);
        self.advisory.release(s.pid, true, &self.graph);
        self.next_owner += 1;
        s.owner = self.next_owner;
        [Wakes::Rows, Wakes::Tables, Wakes::Advisory].into_iter().for_each(|w| self.wake(w));
    }

    /// Session `i` rolls back to a savepoint: it keeps its first `rows` row locks and `tables`
    /// relation locks.
    fn rollback_to(&mut self, i: usize, rows: usize, tables: usize) {
        self.log.push(format!("{i} keeps {rows} row and {tables} relation locks"));
        let s = &mut self.sessions[i];
        let released = s.rows.split_off(rows.min(s.rows.len()));
        self.locks.release_rows(s.owner, &released, &self.graph);
        // What it did to a row whose lock is gone is undone too.
        let (kept, undone) = std::mem::take(&mut s.replaced).into_iter().partition(|(old, _)| s.rows.iter().any(|(_, id, _)| id == old));
        s.replaced = kept;
        let undone: Vec<Claim> = undone.iter().map(|(old, _): &(RowId, Option<RowId>)| Claim::Delete(ROWS, *old)).collect();
        self.locks.release_claims(s.owner, &undone, &self.graph);
        self.locks.release_tables_from(s.owner, tables, &self.graph);
        self.wake(Wakes::Rows);
        self.wake(Wakes::Tables);
    }

    /// The waiting sessions that would run now.
    fn due(&self) -> Vec<usize> {
        let due = |w: &Waiting| w.woken || w.at.is_some_and(|at| self.now >= at);
        (0..self.sessions.len()).filter(|i| self.sessions[*i].waiting.as_ref().is_some_and(due)).collect()
    }

    /// Lets every wait run, and the time pass, until nothing moves; `failed` handles errors.
    fn settle(&mut self, rng: &mut Rng, mut failed: impl FnMut(&mut Model, &mut Rng, usize)) {
        loop {
            while let Some(i) = rng.pick(&self.due()) {
                if let Some(Err(_)) = self.round(i) {
                    failed(self, rng, i);
                }
            }
            let Some(next) = self.sessions.iter().filter_map(|s| s.waiting.as_ref()?.at).min() else { break };
            self.now = self.now.max(next);
        }
        assert_eq!(self.graph.deadlocked(), [0; 0], "a cycle is left\n{}", self.log.join("\n"));
    }
}

fn want(s: &Session, ask: &Ask) -> Want {
    match ask {
        Ask::Row(..) | Ask::Next(..) => s.request(ask).want(),
        Ask::Key(key) => Want::Key { key: Arc::clone(key), owner: s.owner },
        _ => unreachable!("not a row lock"),
    }
}

fn reaches(edges: &BTreeMap<i32, Vec<i32>>, from: i32, to: i32) -> bool {
    let mut seen = vec![from];
    let mut next = vec![from];
    while let Some(at) = next.pop() {
        for b in edges.get(&at).into_iter().flatten() {
            if *b == to {
                return true;
            }
            if !seen.contains(b) {
                seen.push(*b);
                next.push(*b);
            }
        }
    }
    false
}

/// `SplitMix64`.
struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        usize::try_from((z ^ (z >> 31)) % n as u64).unwrap_or(0)
    }

    fn pick<T: Clone>(&mut self, of: &[T]) -> Option<T> {
        if of.is_empty() { None } else { Some(of[self.below(of.len())].clone()) }
    }

    fn ask(&mut self) -> Ask {
        use RowLockMode::{KeyShare, NoKeyUpdate, Share, Update};
        let n = self.below(2);
        match self.below(5) {
            0 | 1 => Ask::Row(n as u64, [KeyShare, KeyShare, Share, NoKeyUpdate, Update][self.below(5)]),
            2 => Ask::Key(key(n)),
            3 => Ask::Table(200 + n as u32, [1, 3, 5, 8][self.below(4)]),
            _ => Ask::Advisory((0, n as u32, 1), self.below(2) == 0),
        }
    }
}

fn key(n: usize) -> Arc<KeyId> {
    Arc::new((ROWS, "k".into(), vec![Value::Int4(n as i32).group_key()]))
}

/// A failed statement ends its transaction, or rolls back to a savepoint and goes on.
fn fail(m: &mut Model, rng: &mut Rng, i: usize) {
    if rng.below(2) == 0 {
        m.roll_back(i);
    } else {
        let (rows, tables) = (rng.below(3), rng.below(3));
        m.rollback_to(i, rows, tables);
    }
}

/// One random run; returns how many deadlocks it had, and how many rows were replaced.
fn run(seed: u64) -> (usize, usize) {
    let mut rng = Rng(seed);
    let timeouts: Vec<u64> = (0..3 + rng.below(3)).map(|_| [20, 50, 100][rng.below(3)]).collect();
    let mut m = Model::new(&timeouts);
    m.log.push(format!("seed {seed}, deadlock timeouts {timeouts:?}"));
    let mut replaced = 0;
    for _ in 0..60 {
        m.now += ms(rng.below(30) as u64);
        let i = rng.below(m.sessions.len());
        if m.sessions[i].waiting.is_some() {
            match rng.below(40) {
                0 => {
                    m.graph.request_cancel(m.sessions[i].pid);
                }
                _ if !m.due().contains(&i) => continue,
                _ => {}
            }
            if let Some(Err(_)) = m.round(i) {
                fail(&mut m, &mut rng, i);
            }
            continue;
        }
        m.sessions[i].limits.lock_timeout = (rng.below(8) == 0).then_some(ms(70));
        match rng.below(9) {
            0 => m.end(i),
            1 => fail(&mut m, &mut rng, i),
            2 => {
                let s = &m.sessions[i];
                let mine = |id: &RowId| {
                    s.rows.iter().any(|(_, r, mode)| r == id && *mode >= RowLockMode::NoKeyUpdate)
                        && s.replaced.iter().all(|(old, _)| old != id)
                };
                if let Some(id) = m.current.iter().copied().find(mine) {
                    m.replace(i, id);
                    replaced += 1;
                }
            }
            _ => {
                let mut ask = rng.ask();
                if let Ask::Row(row, _) = &mut ask {
                    *row = m.current[usize::try_from(*row).unwrap_or(0)];
                    // A row its own transaction replaced is skipped.
                    if m.sessions[i].replaced.iter().any(|(old, _)| old == row) {
                        continue;
                    }
                }
                if let Some(Err(_)) = m.ask(i, ask) {
                    fail(&mut m, &mut rng, i);
                }
            }
        }
    }
    m.settle(&mut rng, fail);
    // The sessions that don't wait end, one by one: each may let others go on, which end later.
    for _ in 0..1000 {
        let running: Vec<usize> = (0..m.sessions.len()).filter(|i| m.sessions[*i].waiting.is_none()).collect();
        let Some(i) = rng.pick(&running) else { panic!("every session waits\n{}", m.log.join("\n")) };
        m.end(i);
        m.settle(&mut rng, fail);
        if m.sessions.iter().all(|s| s.waiting.is_none()) {
            return (m.deadlocks, replaced);
        }
    }
    panic!("a session waits for ever\n{}", m.log.join("\n"));
}

#[test]
fn every_wait_ends_and_no_cycle_is_left() {
    let (deadlocks, replaced) = (0..4000).map(run).fold((0, 0), |(d, r), (more_d, more_r)| (d + more_d, r + more_r));
    assert!(deadlocks > 1000, "the runs hardly deadlock: {deadlocks}");
    assert!(replaced > 1000, "the runs hardly replace rows: {replaced}");
}

fn code_of(r: Option<SqlResult<()>>) -> Option<&'static str> {
    r.and_then(Result::err).map(|e| e.code)
}

/// #472 review: `w` waits for `x` and has had its check; `y` locks the row beside `x`, then waits
/// for `w`, and its check finds nothing, as `w` waits for `x`. When `x` ends, `w` waits for `y`:
/// a new wait with a check of its own, `deadlock_timeout` later.
#[test]
fn a_cycle_that_forms_when_a_holder_ends_is_found() {
    use RowLockMode::{KeyShare, NoKeyUpdate, Update};
    let mut m = Model::new(&[100, 100, 100]);
    let (w, x, y) = (0, 1, 2);
    assert_eq!(m.ask(w, Ask::Row(2, NoKeyUpdate)), Some(Ok(())));
    assert_eq!(m.ask(x, Ask::Row(1, NoKeyUpdate)), Some(Ok(())));
    assert_eq!(m.ask(w, Ask::Row(1, Update)), None);
    m.now += ms(400);
    assert_eq!(m.round(w), None, "checked: no cycle");
    assert_eq!(m.ask(y, Ask::Row(1, KeyShare)), Some(Ok(())));
    assert_eq!(m.ask(y, Ask::Row(2, NoKeyUpdate)), None);
    m.now += ms(400);
    assert_eq!(m.round(y), None, "checked: w waits for x");
    m.end(x);
    assert_eq!(m.round(w), None);
    m.now += ms(99);
    assert_eq!(m.round(w), None, "not yet");
    m.now += ms(1);
    assert_eq!(code_of(m.round(w)), Some(code::DEADLOCK_DETECTED));
    m.now += ms(400);
    assert_eq!(m.round(y), None, "one victim");
    m.end(w);
    assert_eq!(m.round(y), Some(Ok(())));
}

/// `b` queues behind `a`, not behind a holder, and has had its check. `a` is granted the lock
/// while `b` sleeps on, then waits for `b`: `a`'s check must see that `b` now waits for it.
#[test]
fn a_granted_request_is_a_holder_for_the_ones_behind_it() {
    let (row_exclusive, share) = (3, 5);
    let mut m = Model::new(&[100, 100, 100]);
    let (h, a, b) = (0, 1, 2);
    assert_eq!(m.ask(b, Ask::Key(key(1))), Some(Ok(())));
    assert_eq!(m.ask(h, Ask::Table(200, row_exclusive)), Some(Ok(())));
    assert_eq!(m.ask(a, Ask::Table(200, share)), None);
    assert_eq!(m.ask(b, Ask::Table(200, row_exclusive)), None, "behind a, not h");
    m.now += ms(400);
    assert_eq!((m.round(a), m.round(b)), (None, None), "checked: no cycle");
    m.end(h);
    assert_eq!(m.round(b), None, "woken first: still behind a");
    assert_eq!(m.round(a), Some(Ok(())));
    assert_eq!(m.ask(a, Ask::Key(key(1))), None);
    m.now += ms(100);
    assert_eq!(code_of(m.round(a)), Some(code::DEADLOCK_DETECTED));
}

/// Session 0 holds the row the others will want, and session 3 has a `lock_timeout` of 500 ms.
fn row_line() -> Model {
    let mut m = Model::new(&[60_000; 5]);
    m.sessions[3].limits.lock_timeout = Some(ms(500));
    assert_eq!(m.ask(0, Ask::Row(1, RowLockMode::Update)), Some(Ok(())));
    m
}

/// #478: behind others, `lock_timeout` is one limit however often the row changes hands.
#[test]
fn lock_timeout_does_not_start_again_for_a_later_waiter() {
    let mut m = row_line();
    for i in 1..4 {
        assert_eq!(m.ask(i, Ask::Row(1, RowLockMode::Update)), None);
    }
    m.now += ms(350);
    m.end(0);
    assert_eq!(m.round(1), Some(Ok(())));
    assert_eq!((m.round(3), m.round(2)), (None, None));
    m.now += ms(149);
    assert_eq!(m.round(3), None);
    m.now += ms(1);
    assert_eq!(code_of(m.round(3)), Some(code::LOCK_NOT_AVAILABLE));
    m.end(1);
    assert_eq!(m.round(2), Some(Ok(())));
}

/// #478: the first in line has a new limit for each transaction it waits for.
#[test]
fn lock_timeout_starts_again_for_the_first_in_line() {
    let mut m = row_line();
    for i in [1, 3] {
        assert_eq!(m.ask(i, Ask::Row(1, RowLockMode::Update)), None);
    }
    m.now += ms(350);
    m.end(0);
    assert_eq!(m.round(3), None, "woken first, but not first in line");
    assert_eq!(m.round(1), Some(Ok(())));
    assert_eq!(m.round(3), None, "first in line from here on");
    m.now += ms(499);
    assert_eq!(m.round(3), None);
    m.now += ms(1);
    assert_eq!(code_of(m.round(3)), Some(code::LOCK_NOT_AVAILABLE));
}

/// A waiter that gives up lets the one behind it move up, and a session that already shares the
/// row doesn't get in line: the first in line waits for it.
#[test]
fn the_line_for_a_row_moves_up_and_lets_a_sharer_pass() {
    use RowLockMode::{Share, Update};
    let mut m = Model::new(&[60_000; 4]);
    assert_eq!(m.ask(0, Ask::Row(1, Share)), Some(Ok(())));
    assert_eq!(m.ask(1, Ask::Row(1, Share)), Some(Ok(())));
    assert_eq!(m.ask(2, Ask::Row(1, Update)), None);
    assert_eq!(m.ask(3, Ask::Row(1, Update)), None);
    assert_eq!(m.graph.blockers_of(m.sessions[3].pid), Some(vec![m.sessions[2].pid]), "behind session 2, not the holders");
    assert_eq!(m.ask(0, Ask::Row(1, Update)), None);
    m.end(1);
    assert_eq!(m.round(0), Some(Ok(())), "not behind the ones that wait for it");
    m.graph.request_cancel(m.sessions[2].pid);
    assert_eq!(code_of(m.round(2)), Some(code::QUERY_CANCELED));
    assert_eq!(m.round(3), None);
    let mut blockers = m.graph.blockers_of(m.sessions[3].pid).expect("waits");
    blockers.dedup();
    assert_eq!(blockers, [m.sessions[0].pid], "first in line");
    m.end(0);
    assert_eq!(m.round(3), Some(Ok(())));
}

/// [`row_line`], where session 0 has replaced the row and the others wait for its old version.
fn replaced_row_line() -> (Model, RowId) {
    let mut m = row_line();
    let new = m.replace(0, 1);
    for i in 1..4 {
        assert_eq!(m.ask(i, Ask::Row(1, RowLockMode::Update)), None);
    }
    m.now += ms(350);
    (m, new)
}

/// #484 review: each holder replaces the row and keeps it for 350 ms. The others go on to the new
/// version each time, which is a new wait, so session 3 gets the row after 1,050 ms.
#[test]
fn lock_timeout_starts_again_for_every_waiter_when_the_row_is_replaced() {
    let (mut m, _) = replaced_row_line();
    m.end(0);
    for i in [1, 2] {
        assert_eq!(m.round(i), Some(Ok(())), "{i}");
        let locked = m.sessions[i].rows[0].1;
        m.replace(i, locked);
        assert_eq!(m.round(3), None);
        if i == 1 {
            assert_eq!(m.round(2), None);
        }
        m.now += ms(350);
        assert_eq!(m.round(3), None, "less than its limit since {i} got the row");
        m.end(i);
    }
    assert_eq!(m.round(3), Some(Ok(())));
}

/// #484 review: the same with six waiters, all with that limit: the last gets the row after 2,100 ms.
#[test]
fn lock_timeout_starts_again_for_every_replacement() {
    let mut m = Model::new(&[60_000; 7]);
    assert_eq!(m.ask(0, Ask::Row(1, RowLockMode::NoKeyUpdate)), Some(Ok(())));
    m.replace(0, 1);
    for i in 1..7 {
        m.sessions[i].limits.lock_timeout = Some(ms(500));
        assert_eq!(m.ask(i, Ask::Row(1, RowLockMode::NoKeyUpdate)), None);
    }
    for i in 1..7 {
        m.now += ms(350);
        m.end(i - 1);
        assert_eq!(m.round(i), Some(Ok(())), "{i}");
        let locked = m.sessions[i].rows[0].1;
        assert!(!m.outdated.contains(&locked));
        m.replace(i, locked);
        for later in i + 1..7 {
            assert_eq!(m.round(later), None, "{later} behind {i}");
        }
    }
}

/// Who waits for a transaction that replaces the new version isn't in line: when that one rolls
/// back, each of them starts a new wait, not only the first.
#[test]
fn waiters_that_follow_a_row_wait_for_its_next_updater_out_of_line() {
    let (mut m, new) = replaced_row_line();
    m.sessions[4].limits.lock_timeout = Some(ms(500));
    assert_eq!(m.ask(4, Ask::Row(1, RowLockMode::Update)), None);
    m.end(0);
    assert_eq!(m.round(1), Some(Ok(())));
    m.replace(1, new);
    assert_eq!((m.round(2), m.round(3), m.round(4)), (None, None, None));
    m.now += ms(350);
    m.roll_back(1);
    assert_eq!(m.round(2), Some(Ok(())));
    m.replace(2, new);
    assert_eq!((m.round(3), m.round(4)), (None, None));
    m.now += ms(499);
    assert_eq!((m.round(3), m.round(4)), (None, None));
    m.now += ms(1);
    assert_eq!(code_of(m.round(4)), Some(code::LOCK_NOT_AVAILABLE));
}

/// When the new version is only locked, the ones that follow stand in line for it, with one limit
/// for the time behind others.
#[test]
fn waiters_that_follow_a_row_stand_in_line_for_a_locked_version() {
    let (mut m, _) = replaced_row_line();
    m.end(0);
    assert_eq!(m.round(1), Some(Ok(())));
    assert_eq!((m.round(2), m.round(3)), (None, None));
    m.now += ms(350);
    m.end(1);
    assert_eq!(m.round(3), None, "woken first, but behind session 2");
    assert_eq!(m.round(2), Some(Ok(())));
    assert_eq!(m.round(3), None);
    m.now += ms(500);
    assert_eq!(code_of(m.round(3)), Some(code::LOCK_NOT_AVAILABLE));
}

/// A holder that rolls back its change leaves the version, and the line for it, as they were.
#[test]
fn a_rolled_back_change_keeps_the_line() {
    let (mut m, _) = replaced_row_line();
    m.roll_back(0);
    assert_eq!(m.round(1), Some(Ok(())));
    assert_eq!((m.round(2), m.round(3)), (None, None));
    assert_eq!(m.sessions[1].rows, [(ROWS, 1, RowLockMode::Update)]);
    m.now += ms(150);
    assert_eq!(code_of(m.round(3)), Some(code::LOCK_NOT_AVAILABLE));
}

/// Nobody waits for a deleted row: every waiter is done at once, in the order of the line.
#[test]
fn a_deleted_row_ends_every_wait() {
    let mut m = row_line();
    m.delete(0, 1);
    for i in 1..4 {
        assert_eq!(m.ask(i, Ask::Row(1, RowLockMode::Update)), None);
    }
    m.end(0);
    assert_eq!(m.round(3), None, "woken first");
    for i in 1..4 {
        assert_eq!(m.round(i), Some(Ok(())));
        assert_eq!(m.sessions[i].rows, []);
    }
}

/// A request that may not wait finds the version busy while a transaction replaces it, but not
/// because others stand in line for it.
#[test]
fn nowait_looks_at_the_holders_not_the_line() {
    let (mut m, new) = replaced_row_line();
    let ask = |m: &Model, id: RowId, follows: bool| {
        let req = RowRequest { owner: 999, pid: 999, row: (ROWS, id), mode: RowLockMode::KeyShare, follows };
        let current = || !m.outdated.contains(&id);
        m.locks.acquire_row(&req, LockWait::NoWait, &WaitLimits::default(), &m.graph, current)
    };
    assert_eq!(ask(&m, 1, false), Ok(RowAcquired::Busy));
    m.end(0);
    assert_eq!(ask(&m, 1, false), Ok(RowAcquired::Gone { next: None }), "three wait for it, but nobody can have it");
    assert_eq!(m.round(1), Some(Ok(())));
    m.replace(1, new);
    assert_eq!(ask(&m, new, true), Ok(RowAcquired::Busy));
}

/// Pin of a known difference (DESIGN.md): the wait behind another waiter counts as a wait for a
/// holder. Session 4 (KEY SHARE) stands behind 3 (UPDATE), which stands behind 2, which waits for
/// 1; and 1 waits for 4. Postgres lets 4 pass 3, and nobody fails, as 1 shares the row with 4.
#[test]
fn a_cycle_through_the_line_for_a_row_is_a_deadlock() {
    use RowLockMode::{KeyShare, NoKeyUpdate, Share, Update};
    let mut m = Model::new(&[60_000, 100, 60_000, 60_000, 60_000]);
    assert_eq!(m.ask(4, Ask::Key(key(1))), Some(Ok(())));
    assert_eq!(m.ask(0, Ask::Row(1, Update)), Some(Ok(())));
    for (i, mode) in [(2, NoKeyUpdate), (3, Update), (4, KeyShare)] {
        assert_eq!(m.ask(i, Ask::Row(1, mode)), None);
    }
    m.end(0);
    assert_eq!(m.ask(1, Ask::Row(1, Share)), Some(Ok(())), "a free row, before session 2 looks");
    assert_eq!((m.round(2), m.round(3), m.round(4)), (None, None, None));
    assert_eq!(m.ask(1, Ask::Key(key(1))), None);
    m.now += ms(100);
    assert_eq!(code_of(m.round(1)), Some(code::DEADLOCK_DETECTED));
}
