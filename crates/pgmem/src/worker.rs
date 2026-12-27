//! The threads embedded sessions run their statements on. A thread has the stack of the server's
//! ([`stack::SERVER_THREAD_STACK`]), so a statement nests as deep as on a server connection
//! whatever stack the caller has.
//!
//! The process shares them: a call takes an idle thread, or starts one when there is none, and
//! gives it back when it has its answer. So there are as many as calls that run at the same time,
//! however many sessions are open, and a call that waits for another session's lock never keeps
//! that session from running. A thread that stays idle for [`IDLE`] ends.

use pgmem_types::stack;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError, mpsc};
use std::time::Duration;

/// How long a thread waits for its next call before it ends, and with it the stack its deepest
/// statement touched.
const IDLE: Duration = Duration::from_secs(1);

type Job = Box<dyn FnOnce() + Send>;

/// A thread that waits for a job: idle, or held by the call that is about to give it one.
pub(crate) struct Worker {
    id: u64,
    jobs: mpsc::Sender<Job>,
}

/// The idle threads, the last used one last.
static WAITING: Mutex<Vec<Worker>> = Mutex::new(Vec::new());

fn waiting() -> MutexGuard<'static, Vec<Worker>> {
    WAITING.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The last used idle thread, whose stack is the likeliest to be in the cache, or a new one.
pub(crate) fn take() -> std::io::Result<Worker> {
    let idle = waiting().pop();
    idle.map_or_else(start, Ok)
}

fn start() -> std::io::Result<Worker> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let id = NEXT.fetch_add(1, Ordering::Relaxed);
    let (jobs, inbox) = mpsc::channel::<Job>();
    std::thread::Builder::new().name("pgmem-session".into()).stack_size(stack::SERVER_THREAD_STACK).spawn(move || {
        stack::set_budget(stack::SERVER_BUDGET);
        serve(id, &inbox);
    })?;
    Ok(Worker { id, jobs })
}

fn serve(id: u64, inbox: &mpsc::Receiver<Job>) {
    loop {
        match inbox.recv_timeout(IDLE) {
            Ok(job) => job(),
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                let mut waiting = waiting();
                // Not there: a call has just taken this thread, and its job is on the way.
                if let Some(at) = waiting.iter().position(|w| w.id == id) {
                    waiting.remove(at);
                    return;
                }
            }
        }
    }
}

impl Worker {
    /// Runs `f` on this thread, waits for what it returns and leaves the thread to the next call.
    /// `None` if `f` panicked, which ends the thread.
    pub(crate) fn run<T: Send + 'static>(self, f: impl FnOnce() -> T + Send + 'static) -> Option<T> {
        let (reply, answer) = mpsc::sync_channel(1);
        let job = move || {
            let _ = reply.send(f());
        };
        self.jobs.send(Box::new(job)).ok()?;
        let out = answer.recv().ok()?;
        waiting().push(self);
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;
    use std::sync::{Arc, Weak};
    use std::time::Instant;

    thread_local! {
        static ALIVE: RefCell<Arc<()>> = RefCell::new(Arc::new(()));
    }

    /// Runs `f` on a thread, and returns what tells whether that thread is still there.
    fn on_thread(f: impl FnOnce() + Send + 'static) -> Option<Weak<()>> {
        take().expect("a thread").run(move || {
            let alive = ALIVE.with_borrow(Arc::downgrade);
            f();
            alive
        })
    }

    #[test]
    fn calls_at_the_same_time_have_a_thread_each_and_idle_ones_end() {
        // Each call waits for the other: they would never return on one thread.
        let (here, there) = (Arc::new(std::sync::Barrier::new(2)), Arc::new(std::sync::Barrier::new(2)));
        let (a, b) = (Arc::clone(&here), Arc::clone(&there));
        let other = std::thread::spawn(move || {
            on_thread(move || {
                a.wait();
                b.wait();
            })
        });
        let mine = on_thread(move || {
            here.wait();
            there.wait();
        });
        let threads = [mine, other.join().expect("join")].map(|t| t.expect("no panic"));
        assert!(!threads[0].ptr_eq(&threads[1]));
        let start = Instant::now();
        while threads.iter().any(|t| t.upgrade().is_some()) {
            assert!(start.elapsed() < Duration::from_secs(60), "an idle thread ends");
            std::thread::sleep(Duration::from_millis(20));
        }
        // The next call has a thread again, with the server's budget.
        assert_eq!(take().expect("a thread").run(stack::has_server_budget), Some(true));
    }

    #[test]
    fn a_panic_ends_the_thread_and_not_the_next_call() {
        assert!(on_thread(|| panic!("boom")).is_none());
        assert_eq!(take().expect("a thread").run(|| 1), Some(1));
    }
}
