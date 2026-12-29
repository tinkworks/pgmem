//! `pg_cancel_backend` and `pg_terminate_backend`.

use crate::Notice;
use crate::eval::EvalCtx;
use pgmem_storage::{Database, Ending};
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// What a function asks of a session, for the errors of a role that may not.
struct Request {
    denied: &'static str,
    of_superuser: &'static str,
    of_other: &'static str,
}

const CANCEL: Request = Request {
    denied: "permission denied to cancel query",
    of_superuser: "Only roles with the SUPERUSER attribute may cancel queries of roles with the SUPERUSER attribute.",
    of_other: "Only roles with privileges of the role whose query is being canceled or with privileges of the \"pg_signal_backend\" role may cancel this query.",
};

const TERMINATE: Request = Request {
    denied: "permission denied to terminate process",
    of_superuser: "Only roles with the SUPERUSER attribute may terminate processes of roles with the SUPERUSER attribute.",
    of_other: "Only roles with privileges of the role whose process is being terminated or with privileges of the \"pg_signal_backend\" role may terminate this process.",
};

/// The database session `pid` is connected to, if the current role may ask `what` of it. None, with a
/// warning, when there is no such session.
fn target(pid: i32, what: &Request, ctx: &EvalCtx) -> SqlResult<Option<Arc<Database>>> {
    let db = ctx.txn.database().database_of(pid);
    let Some((db, user)) = db.and_then(|db| db.activity().user_of(pid).map(|user| (db, user))) else {
        warn(format!("PID {pid} is not a PostgreSQL backend process"), ctx);
        return Ok(None);
    };
    let catalog = ctx.txn.catalog();
    let me = crate::roles::current_role(ctx.env);
    if crate::roles::is_superuser(catalog, ctx.env, &me) {
        return Ok(Some(db));
    }
    // Each database has its own roles. A login name without a role row is the bootstrap superuser.
    let theirs = (!Arc::ptr_eq(&db, ctx.txn.database())).then(|| db.current());
    let detail = if theirs.as_ref().map_or(catalog, |d| &*d.catalog).role(&user).is_none_or(|r| r.superuser) {
        what.of_superuser
    } else if !catalog.roles_of(&me).iter().any(|r| *r == user || r == "pg_signal_backend") {
        what.of_other
    } else {
        return Ok(Some(db));
    };
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, what.denied).with_detail(detail))
}

fn warn(message: String, ctx: &EvalCtx) {
    ctx.state.notices.borrow_mut().push(Notice { severity: "WARNING", code: code::WARNING, message });
}

fn pid_arg(v: &Value) -> i32 {
    v.as_i64().and_then(|p| i32::try_from(p).ok()).unwrap_or(0)
}

/// `pg_cancel_backend(pid)`. The calling session's own statement ends right here.
pub(super) fn cancel(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let pid = pid_arg(&a[0]);
    let Some(db) = target(pid, &CANCEL, ctx)? else { return Ok(Value::Bool(false)) };
    let found = db.cancel_backend(pid);
    ctx.txn.check_interrupts()?;
    Ok(Value::Bool(found))
}

/// `pg_terminate_backend(pid, timeout)`. With a timeout it waits for the session to be gone.
pub(super) fn terminate(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    /// How often to look.
    const STEP: Duration = Duration::from_millis(5);
    let pid = pid_arg(&a[0]);
    let timeout = a.get(1).and_then(Value::as_i64).unwrap_or(0);
    let Ok(ms) = u64::try_from(timeout) else {
        return Err(SqlError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "\"timeout\" must not be negative"));
    };
    let Some(db) = target(pid, &TERMINATE, ctx)? else { return Ok(Value::Bool(false)) };
    let found = db.end_session(pid, Ending::Administrator);
    ctx.txn.check_interrupts()?;
    let start = Instant::now();
    while ms > 0 && db.activity().contains(pid) {
        let left = Duration::from_millis(ms).saturating_sub(start.elapsed());
        if left.is_zero() {
            let unit = if ms == 1 { "millisecond" } else { "milliseconds" };
            warn(format!("backend with PID {pid} did not terminate within {ms} {unit}"), ctx);
            return Ok(Value::Bool(false));
        }
        ctx.txn.sleep(left.min(STEP))?;
    }
    Ok(Value::Bool(found))
}
