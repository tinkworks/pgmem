//! What each session of a database is doing, as `pg_stat_activity` lists it. Sessions
//! publish their state as it changes; what a session waits for is not stored here but read
//! from the lock tables when the view is queried (see `Database::lock_waits`).

use std::collections::BTreeMap;
use std::sync::{Mutex, PoisonError};

/// `pg_stat_activity.state` of a client backend.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BackendState {
    Active,
    Idle,
    IdleInTransaction,
    IdleInTransactionAborted,
}

impl BackendState {
    pub fn name(self) -> &'static str {
        match self {
            BackendState::Active => "active",
            BackendState::Idle => "idle",
            BackendState::IdleInTransaction => "idle in transaction",
            BackendState::IdleInTransactionAborted => "idle in transaction (aborted)",
        }
    }
}

/// One session's row of `pg_stat_activity`. Times are microseconds since 2000-01-01, from
/// the server clock.
#[derive(Clone, Debug)]
pub struct BackendActivity {
    pub pid: i32,
    pub user: String,
    pub database: String,
    pub application_name: String,
    pub client_addr: Option<std::net::SocketAddr>,
    pub backend_start: i64,
    /// When the open transaction (or the running statement outside one) started.
    pub xact_start: Option<i64>,
    pub query_start: Option<i64>,
    pub state_change: i64,
    pub state: BackendState,
    /// The latest statement text: the running one, or the last one while idle.
    pub query: String,
}

/// The sessions of one database, by backend pid.
#[derive(Debug, Default)]
pub struct Activity {
    backends: Mutex<BTreeMap<i32, BackendActivity>>,
}

impl Activity {
    fn backends(&self) -> std::sync::MutexGuard<'_, BTreeMap<i32, BackendActivity>> {
        self.backends.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn register(&self, a: BackendActivity) {
        self.backends().insert(a.pid, a);
    }

    pub fn update(&self, pid: i32, f: impl FnOnce(&mut BackendActivity)) {
        if let Some(a) = self.backends().get_mut(&pid) {
            f(a);
        }
    }

    pub fn remove(&self, pid: i32) {
        self.backends().remove(&pid);
    }

    /// Whether `pid` is a session of this database.
    pub fn contains(&self, pid: i32) -> bool {
        self.backends().contains_key(&pid)
    }

    /// The user session `pid` logged in as.
    pub fn user_of(&self, pid: i32) -> Option<String> {
        self.backends().get(&pid).map(|a| a.user.clone())
    }

    /// Every session, by pid.
    pub fn snapshot(&self) -> Vec<BackendActivity> {
        self.backends().values().cloned().collect()
    }
}
