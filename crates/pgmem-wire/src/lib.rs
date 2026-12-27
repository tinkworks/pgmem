//! The Postgres frontend/backend protocol (version 3.0) for pgmem: startup with trust
//! authentication, the simple and extended query protocols, and Postgres-shaped errors and
//! notices. One task per connection.

mod codec;
mod conn;

use pgmem_exec::{Clock, ServerClock};
use pgmem_storage::Database;
use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use tokio::net::TcpListener;
use tokio::sync::watch;

/// State shared by every connection to one server.
#[derive(Debug)]
pub struct Shared {
    pub db: Arc<Database>,
    pub clock: Arc<ServerClock>,
    /// The open connections by backend pid: (cancel key, database), for cancel requests.
    backends: Mutex<HashMap<i32, (i32, Arc<Database>)>>,
}

impl Shared {
    pub fn new(db: Arc<Database>, clock: Arc<ServerClock>) -> Shared {
        if db.database_by_name("pgmem").is_none() {
            let _ = db.register_database("pgmem", Arc::clone(&db));
        }
        if db.database_by_name("postgres").is_none() {
            let postgres = db.new_database();
            let _ = db.register_database("postgres", postgres);
        }
        Shared { db, clock, backends: Mutex::new(HashMap::new()) }
    }

    fn backends(&self) -> std::sync::MutexGuard<'_, HashMap<i32, (i32, Arc<Database>)>> {
        self.backends.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// A cancel request: ends the lock wait of the backend `pid` if `key` is its secret.
    /// Like Postgres, it never says whether it found one.
    fn cancel(&self, pid: i32, key: i32) {
        let db = self.backends().get(&pid).filter(|(k, _)| *k == key).map(|(_, db)| Arc::clone(db));
        if let Some(db) = db {
            db.cancel_backend(pid);
        }
    }

    fn next_pid(&self) -> i32 {
        self.db.next_backend_pid()
    }

    fn clock(&self) -> Arc<dyn Clock> {
        Arc::clone(&self.clock) as Arc<dyn Clock>
    }
}

/// Gives a runtime's threads the stack statements need to nest as deep as on `pgmem::Server`, and
/// tells pgmem so. It sets the builder's `thread_stack_size` and `on_thread_start`.
///
/// The size is address space, 96 MiB a thread in a release build and 448 MiB in a debug build:
/// only what a statement touches is committed. A runtime has a thread for each worker and for each
/// statement that runs, not for each connection.
pub fn statement_threads(runtime: &mut tokio::runtime::Builder) -> &mut tokio::runtime::Builder {
    use pgmem_types::stack;
    runtime.thread_stack_size(stack::SERVER_THREAD_STACK).on_thread_start(|| stack::set_budget(stack::SERVER_BUDGET))
}

/// Accepts connections until `shutdown` turns true.
///
/// A connection's statements run on the threads of the runtime this is called on. pgmem can't
/// read their stack size, so unless the runtime was built with [`statement_threads`] it takes them
/// for 2 MiB ones, and a statement that needs more than 1 MiB fails with `54001`. A current-thread
/// runtime runs them on the thread that blocks on it, which [`statement_threads`] doesn't change.
pub async fn serve(listener: TcpListener, shared: Arc<Shared>, mut shutdown: watch::Receiver<bool>) {
    let mut tasks = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            changed = shutdown.changed() => {
                if changed.is_err() || *shutdown.borrow() {
                    break;
                }
            }
            accepted = listener.accept() => {
                let Ok((stream, _)) = accepted else { continue };
                let shared = Arc::clone(&shared);
                tasks.spawn(async move {
                    // Connection errors (client went away, malformed frames) end that
                    // connection only.
                    let _ = conn::handle(stream, shared).await;
                });
            }
        }
    }
    tasks.abort_all();
    while tasks.join_next().await.is_some() {}
}
