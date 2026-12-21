//! Postgres' `check_stack_depth`: a recursive function calls [`check`] and returns its error
//! (SQLSTATE 54001, `stack depth limit exceeded`) instead of overflowing the thread's stack,
//! which would abort the whole process.
//!
//! The depth is measured, not counted: [`check`] compares the address of a local with the
//! shallowest one seen on this thread, the way Postgres compares against the address it took
//! in `PostgresMain`. Frames differ by an order of magnitude between functions and between
//! debug and release builds, so a count per function would be either too strict for small
//! frames or too loose for large ones.
//!
//! How much stack a statement may use is a per-thread budget: [`DEFAULT_BUDGET`] on any thread,
//! which a 2 MiB thread (Rust's default for spawned threads) can afford, and more on the server's
//! own threads, which are started with [`SERVER_THREAD_STACK`] and call [`set_budget`]. A
//! thread's stack size can't be read without platform calls (and this workspace has no
//! `unsafe`), so a caller on a thread of unknown size that has a deep statement to run moves
//! it to a thread of known size ([`on_server_stack`]).

use std::cell::Cell;

/// The stack a statement may use on a thread that did not call [`set_budget`]. A 2 MiB thread
/// keeps the other half for what runs above the first check and for frames between checks.
pub const DEFAULT_BUDGET: usize = 1 << 20;

/// The stack of the server's threads. Frames of Rust code are much larger than Postgres' C
/// frames, so Postgres' 2 MB `max_stack_depth` takes many times that here. Only the pages a
/// statement touches are ever committed.
pub const SERVER_THREAD_STACK: usize = 64 << 20;

/// The budget for a thread of [`SERVER_THREAD_STACK`]: the rest is headroom for the code above
/// the first check and for recursion that does not check (dropping a tree).
pub const SERVER_BUDGET: usize = 48 << 20;

thread_local! {
    /// The highest stack address [`check`] has seen on this thread (stacks grow down).
    static BASE: Cell<usize> = const { Cell::new(0) };
    static BUDGET: Cell<usize> = const { Cell::new(DEFAULT_BUDGET) };
}

/// Sets how much stack a statement may use on this thread, for a thread whose stack size is
/// known (see [`SERVER_THREAD_STACK`]).
pub fn set_budget(bytes: usize) {
    BUDGET.with(|b| b.set(bytes));
}

/// This thread's budget.
pub fn budget() -> usize {
    BUDGET.with(Cell::get)
}

#[inline(always)]
fn here() -> usize {
    let marker = 0u8;
    std::ptr::from_ref(std::hint::black_box(&marker)) as usize
}

/// How much stack is in use below the shallowest check on this thread.
pub fn used() -> usize {
    let at = here();
    BASE.with(|b| {
        let base = b.get();
        if base == 0 || at > base {
            b.set(at);
            0
        } else {
            base - at
        }
    })
}

/// Errors with 54001 once this thread has used more than its budget.
#[inline]
pub fn check() -> crate::SqlResult<()> {
    if used() > budget() { Err(depth_error()) } else { Ok(()) }
}

/// Whether `check` would fail.
pub fn exceeded() -> bool {
    used() > budget()
}

/// Whether this thread already has the server's budget (see [`on_server_stack`]).
pub fn has_server_budget() -> bool {
    budget() >= SERVER_BUDGET
}

/// Runs `f` on a new thread of [`SERVER_THREAD_STACK`] with [`SERVER_BUDGET`] and waits for
/// it, for a statement too deep for the calling thread, whose stack size can't be read
/// without platform calls. A panic in `f` is resumed here. When no thread can be started, `f`
/// runs here, on this thread's budget.
pub fn on_server_stack<R: Send>(f: impl FnOnce() -> R + Send) -> R {
    let mut f = Some(f);
    let slot = &mut f;
    let ran = std::thread::scope(|s| {
        let spawned = std::thread::Builder::new().name("pgmem-deep".into()).stack_size(SERVER_THREAD_STACK).spawn_scoped(s, move || {
            set_budget(SERVER_BUDGET);
            slot.take().map(|f| f())
        });
        match spawned.map(std::thread::ScopedJoinHandle::join) {
            Ok(Ok(r)) => r,
            Ok(Err(panic)) => std::panic::resume_unwind(panic),
            Err(_) => None,
        }
    });
    match ran {
        Some(r) => r,
        None => f.take().map(|f| f()).unwrap_or_else(|| unreachable!("f runs once")),
    }
}

/// Postgres' error when `max_stack_depth` runs out.
pub fn depth_error() -> crate::SqlError {
    crate::SqlError::new(crate::code::STATEMENT_TOO_COMPLEX, "stack depth limit exceeded").with_hint(
        "Increase the configuration parameter \"max_stack_depth\" (currently 2048kB), after ensuring the platform's stack depth limit is adequate.",
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn recurse(n: usize) -> crate::SqlResult<usize> {
        check()?;
        let pad = std::hint::black_box([0u8; 512]);
        Ok(recurse(n + 1)? + usize::from(pad[n % 512]))
    }

    #[test]
    fn unbounded_recursion_is_a_stack_depth_error_on_a_small_thread() {
        let err = std::thread::Builder::new()
            .stack_size(2 << 20)
            .spawn(|| recurse(0).expect_err("no overflow"))
            .expect("spawn")
            .join()
            .expect("no stack overflow");
        assert_eq!((err.code, &*err.message), ("54001", "stack depth limit exceeded"));
    }

    #[test]
    fn a_larger_budget_allows_deeper_recursion() {
        let depth = |stack: usize, budget: usize| {
            std::thread::Builder::new()
                .stack_size(stack)
                .spawn(move || {
                    set_budget(budget);
                    let mut n = 0;
                    fn go(n: &mut usize) -> crate::SqlResult<()> {
                        check()?;
                        *n += 1;
                        let pad = std::hint::black_box([0u8; 512]);
                        go(n).map(|()| {
                            std::hint::black_box(pad);
                        })
                    }
                    go(&mut n).expect_err("bounded");
                    n
                })
                .expect("spawn")
                .join()
                .expect("no stack overflow")
        };
        assert!(depth(16 << 20, 8 << 20) > 4 * depth(2 << 20, DEFAULT_BUDGET));
    }
}
