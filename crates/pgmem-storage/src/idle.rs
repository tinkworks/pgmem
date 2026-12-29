//! `idle_in_transaction_session_timeout`: ends the sessions whose client leaves a transaction open.
//!
//! A thread per database waits for the earliest deadline. It starts with the first one and ends
//! when there is none left, so a database whose sessions don't set the timeout has no thread. As
//! it doesn't need the session's own thread, an embedded session ends in time too.

use crate::Database;
use crate::wait::Ending;
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError, Weak};
use std::time::{Duration, Instant};

#[derive(Debug, Default)]
struct State {
    /// When each idle session (by backend pid) ends.
    deadlines: HashMap<i32, Instant>,
    /// The thread runs.
    watched: bool,
    /// The database is gone.
    closed: bool,
}

#[derive(Debug, Default)]
struct Shared {
    state: Mutex<State>,
    changed: Condvar,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Calls `end` for each session whose deadline has passed, until there is no deadline left.
    fn watch(&self, end: impl Fn(i32)) {
        let mut st = self.lock();
        while !st.closed {
            let now = Instant::now();
            let due: Vec<i32> = st.deadlines.iter().filter(|(_, at)| **at <= now).map(|(pid, _)| *pid).collect();
            if !due.is_empty() {
                st.deadlines.retain(|pid, _| !due.contains(pid));
                drop(st);
                due.into_iter().for_each(&end);
                st = self.lock();
                continue;
            }
            let Some(next) = st.deadlines.values().min().copied() else { break };
            st = self.changed.wait_timeout(st, next - now).unwrap_or_else(PoisonError::into_inner).0;
        }
        st.watched = false;
    }
}

/// The deadlines of one database's idle sessions.
#[derive(Debug, Default)]
pub(crate) struct IdleTimer(Arc<Shared>);

impl IdleTimer {
    /// Ends session `pid` of `db` after `timeout`, unless [`IdleTimer::stop`] comes first.
    pub(crate) fn start(&self, db: Weak<Database>, pid: i32, timeout: Duration) {
        let mut st = self.0.lock();
        st.deadlines.insert(pid, Instant::now() + timeout);
        if st.watched {
            self.0.changed.notify_one();
            return;
        }
        let shared = Arc::clone(&self.0);
        let end = move |pid| {
            if let Some(db) = db.upgrade() {
                db.end_session(pid, Ending::IdleInTransaction);
            }
        };
        // Without a thread the session just stays open.
        st.watched = std::thread::Builder::new().name("pgmem-idle".into()).spawn(move || shared.watch(end)).is_ok();
    }

    /// The client sent something, or left.
    pub(crate) fn stop(&self, pid: i32) {
        self.0.lock().deadlines.remove(&pid);
    }
}

impl Drop for IdleTimer {
    fn drop(&mut self) {
        self.0.lock().closed = true;
        self.0.changed.notify_one();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CAP: Duration = Duration::from_secs(30);

    fn until(what: &str, done: impl Fn() -> bool) {
        let start = Instant::now();
        while !done() {
            assert!(start.elapsed() < CAP, "{what}");
            std::thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn a_session_ends_at_its_deadline_and_the_thread_with_the_last_one() {
        let db = Arc::new(Database::new());
        for pid in [1, 2, 3] {
            db.session_started(pid);
        }
        db.start_idle_timer(1, Duration::from_secs(3600));
        // An earlier deadline than the one the thread waits for.
        db.start_idle_timer(2, Duration::from_millis(1));
        db.start_idle_timer(3, Duration::from_millis(1));
        db.stop_idle_timer(3);
        until("session 2 ends", || db.ending(2) == Some(Ending::IdleInTransaction));
        assert_eq!((db.ending(1), db.ending(3)), (None, None));
        db.stop_idle_timer(1);
        db.start_idle_timer(3, Duration::from_millis(1));
        until("the thread ends", || !db.idle.0.lock().watched);
        assert_eq!(db.ending(3), Some(Ending::IdleInTransaction));
        // The next deadline starts another one.
        db.start_idle_timer(1, Duration::from_millis(1));
        until("session 1 ends", || db.ending(1).is_some());
    }

    #[test]
    fn the_thread_ends_with_the_database() {
        let db = Arc::new(Database::new());
        db.session_started(1);
        db.start_idle_timer(1, Duration::from_secs(3600));
        let shared = Arc::clone(&db.idle.0);
        drop(db);
        until("the thread ends", || !shared.lock().watched);
    }
}
