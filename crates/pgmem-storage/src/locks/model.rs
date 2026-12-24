//! Sessions that take, wait for and release row locks, unique keys, relation locks and advisory
//! locks in random order, on a fake clock and without threads: a session that was woken runs its
//! next round whenever the model picks it, so late wake-ups are covered too. It drives the lock
//! tables and [`Wait::round`], which the real waits run on.
//!
//! Checked: a `40P01` names a session that is in a cycle at that moment; when nothing moves any
//! more, no cycle is left; and once the sessions that don't wait end, every wait ends.

use super::*;
use crate::LockWait;
use crate::advisory::{AdvisoryKey, AdvisoryLocks};
use crate::wait::{Round, Wait};
use pgmem_types::code;
use std::collections::BTreeMap;
use std::time::{Duration, Instant};

const fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

/// A lock request.
#[derive(Clone, Debug)]
enum Ask {
    Row(RowId, RowLockMode),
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
            Ask::Row(..) | Ask::Key(_) => Wakes::Rows,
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
}

const ROWS: Oid = 100;

struct Model {
    locks: LockTable,
    advisory: AdvisoryLocks,
    graph: WaitGraph,
    now: Instant,
    sessions: Vec<Session>,
    next_owner: u64,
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
            })
            .collect();
        Model {
            locks: LockTable::default(),
            advisory: AdvisoryLocks::default(),
            graph: WaitGraph::default(),
            now: Instant::now(),
            sessions,
            next_owner: 1000,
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
            Ask::Row(id, mode) => {
                s.rows.push((ROWS, *id, *mode));
                let got = self.locks.acquire_row(s.owner, s.pid, (ROWS, *id), *mode, LockWait::NoWait, &s.limits, &self.graph);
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
        assert_eq!(got, Ok(Acquired::Granted { waited: false }), "{}", self.log.join("\n"));
    }

    /// Session `i` ends its transaction and begins another.
    fn end(&mut self, i: usize) {
        self.log.push(format!("{i} ends"));
        let s = &mut self.sessions[i];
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
        Ask::Row(id, mode) => Want::Row { table: ROWS, id: *id, mode: *mode, owner: s.owner },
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
        m.end(i);
    } else {
        let (rows, tables) = (rng.below(3), rng.below(3));
        m.rollback_to(i, rows, tables);
    }
}

/// One random run; returns how many deadlocks it had.
fn run(seed: u64) -> usize {
    let mut rng = Rng(seed);
    let timeouts: Vec<u64> = (0..3 + rng.below(3)).map(|_| [20, 50, 100][rng.below(3)]).collect();
    let mut m = Model::new(&timeouts);
    m.log.push(format!("seed {seed}, deadlock timeouts {timeouts:?}"));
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
        match rng.below(8) {
            0 => m.end(i),
            1 => fail(&mut m, &mut rng, i),
            _ => {
                let ask = rng.ask();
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
            return m.deadlocks;
        }
    }
    panic!("a session waits for ever\n{}", m.log.join("\n"));
}

#[test]
fn every_wait_ends_and_no_cycle_is_left() {
    let deadlocks: usize = (0..4000).map(run).sum();
    assert!(deadlocks > 1000, "the runs hardly deadlock: {deadlocks}");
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
    let mut m = Model::new(&[60_000; 4]);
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
    assert_eq!(m.ask(0, Ask::Row(1, Update)), None);
    m.end(1);
    assert_eq!(m.round(0), Some(Ok(())), "not behind the ones that wait for it");
    m.graph.request_cancel(m.sessions[2].pid);
    assert_eq!(code_of(m.round(2)), Some(code::QUERY_CANCELED));
    assert_eq!(m.round(3), None);
    let blockers = m.graph.blockers_of(m.sessions[3].pid).expect("waits");
    assert!(blockers.iter().all(|b| *b == m.sessions[0].pid), "{blockers:?}");
    m.end(0);
    assert_eq!(m.round(3), Some(Ok(())));
}
