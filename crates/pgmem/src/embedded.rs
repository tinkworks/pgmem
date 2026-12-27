//! The in-process API: a database and sessions on it, without the wire protocol or tokio.

use crate::to_pg_micros;
use pgmem_exec::{Clock, OutCol, QueryResult, ServerClock, Session};
use pgmem_storage::Database;
use pgmem_types::{ErrorFields, SqlError, Type, Value};
use std::sync::{Arc, mpsc};
use std::time::SystemTime;

/// The user and database name of embedded sessions (as in [`Server`](crate::Server)'s DSN).
const SESSION_USER: &str = "pgmem";

/// An in-process pgmem database. Cloning the handle shares the database; [`Embedded::fork`]
/// copies it.
///
/// Sessions ([`Embedded::session`]) behave like wire connections: each has its own settings,
/// transaction state and temporary objects, and they run concurrently (an
/// [`EmbeddedSession`] is `Send`, so each thread can own one).
#[derive(Clone, Debug)]
pub struct Embedded {
    db: Arc<Database>,
    clock: Arc<ServerClock>,
}

impl Default for Embedded {
    fn default() -> Self {
        Embedded::new()
    }
}

impl Embedded {
    /// A new, empty database (the state of a fresh `CREATE DATABASE`).
    pub fn new() -> Embedded {
        let db = Arc::new(Database::new());
        let _ = db.register_database("pgmem", Arc::clone(&db));
        Embedded::from_parts(db, Arc::new(ServerClock::default()))
    }

    pub(crate) fn from_parts(db: Arc<Database>, clock: Arc<ServerClock>) -> Embedded {
        Embedded { db, clock }
    }

    #[cfg_attr(not(feature = "server"), allow(dead_code))]
    pub(crate) fn parts(&self) -> (Arc<Database>, Arc<ServerClock>) {
        (Arc::clone(&self.db), Arc::clone(&self.clock))
    }

    /// An independent copy of the committed state: schemas, tables and their rows, views,
    /// types, functions, roles and grants, and sequences' current values. Cheap: the committed
    /// state is immutable and shared until either side writes (copy-on-write per table).
    /// Uncommitted work of open transactions is not copied, nor is session state. A pinned
    /// `now()` ([`Embedded::set_now`]) is copied. The database states and name registry are
    /// independent from the source.
    pub fn fork(&self) -> Embedded {
        let clock = ServerClock::default();
        clock.pin(self.clock.pinned());
        let fork = Arc::new(self.db.fork());
        let _ = fork.register_database("pgmem", Arc::clone(&fork));
        Embedded::from_parts(fork, Arc::new(clock))
    }

    /// A new session, like a new connection as user `pgmem` to database `pgmem`. It starts
    /// with the settings of `ALTER ROLE` / `ALTER DATABASE ... SET` (a stored setting that is
    /// no longer valid is skipped).
    pub fn session(&self) -> EmbeddedSession {
        let mut session = self.new_session();
        let _ = session.apply_startup(&[]);
        // A server sends the warnings about skipped settings to the client; here nobody reads them.
        drop(session.take_notices());
        EmbeddedSession::new(session)
    }

    /// A new session with startup packet parameters, as a client sends them: `options`
    /// (`-c name=value`, `--name=value`) and settings by name (`search_path`,
    /// `application_name`, ...). They override `ALTER ROLE` / `ALTER DATABASE ... SET` and are
    /// the session defaults RESET restores. An unknown parameter or invalid value is an
    /// error, as it fails a connection.
    pub fn session_with_params(&self, params: &[(&str, &str)]) -> Result<EmbeddedSession, DbError> {
        let mut session = self.new_session();
        let params: Vec<(String, String)> = params.iter().map(|(k, v)| ((*k).to_owned(), (*v).to_owned())).collect();
        session.apply_startup(&params)?;
        drop(session.take_notices());
        Ok(EmbeddedSession::new(session))
    }

    fn new_session(&self) -> Session {
        let pid = self.db.next_backend_pid();
        let clock = Arc::clone(&self.clock) as Arc<dyn Clock>;
        Session::new(Arc::clone(&self.db), clock, SESSION_USER, SESSION_USER, pid)
    }

    /// Pins the time `now()` / `CURRENT_TIMESTAMP` report (`None` restores the wall clock).
    /// Like Postgres, `now()` is the start time of the current transaction.
    pub fn set_now(&self, t: Option<SystemTime>) {
        self.clock.pin(t.map(to_pg_micros));
    }

    /// Appends rows to an existing table without going through SQL. Each row has one value
    /// per column, in column order.
    pub fn seed(&self, table: &str, rows: Vec<Vec<Value>>) -> Result<(), DbError> {
        Ok(self.db.seed(table, rows)?)
    }
}

/// One session on an [`Embedded`] database. Dropping it ends the session: an open
/// transaction is rolled back and temporary objects are dropped, as on disconnect.
///
/// Its statements run on a thread of its own, started at the first statement, with the stack
/// of the server's threads, so they nest as deep as on a server connection whatever stack the
/// caller has. The thread ends when the session is dropped.
pub struct EmbeddedSession {
    /// `None` only while a statement runs on the worker, or if the worker was lost (see
    /// [`EmbeddedSession::run`]).
    session: Option<Box<Session>>,
    worker: Option<Worker>,
}

impl std::fmt::Debug for EmbeddedSession {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EmbeddedSession").field("status", &self.transaction_status()).finish_non_exhaustive()
    }
}

/// What a batch of statements gives the caller.
type Batch = Vec<Result<QueryOutcome, DbError>>;

/// Work for the session's thread.
type Task = Box<dyn FnOnce(&mut Session) -> Batch + Send>;

enum Job {
    /// Runs the task on the session and sends both back.
    Run(Box<Session>, Task, mpsc::SyncSender<(Box<Session>, Batch)>),
    /// Ends the session: dropping it can walk deep trees (temporary tables' defaults, prepared
    /// statements) as far as they nest.
    End(Box<Session>),
}

/// The thread a session's statements run on. Dropping it ends the thread and waits for it.
struct Worker {
    jobs: Option<mpsc::Sender<Job>>,
    thread: Option<std::thread::JoinHandle<()>>,
    #[cfg(test)]
    alive: std::sync::Weak<()>,
}

impl Worker {
    fn start() -> std::io::Result<Worker> {
        let (jobs, inbox) = mpsc::channel::<Job>();
        let alive = Arc::new(());
        #[cfg(test)]
        let weak = Arc::downgrade(&alive);
        let thread = std::thread::Builder::new().name("pgmem-session".into()).stack_size(pgmem_types::stack::SERVER_THREAD_STACK).spawn(
            move || {
                let _alive = alive;
                pgmem_types::stack::set_budget(pgmem_types::stack::SERVER_BUDGET);
                for job in inbox {
                    match job {
                        Job::Run(mut session, task, reply) => {
                            let out = run_caught(&mut session, task);
                            let _ = reply.send((session, out));
                        }
                        Job::End(session) => {
                            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(move || drop(session)));
                        }
                    }
                }
            },
        )?;
        Ok(Worker {
            jobs: Some(jobs),
            thread: Some(thread),
            #[cfg(test)]
            alive: weak,
        })
    }
}

impl Drop for Worker {
    fn drop(&mut self) {
        drop(self.jobs.take());
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

/// Runs `task`; a panic in it is the batch's error (`XX000`), and the session goes on as after
/// an error.
fn run_caught(session: &mut Session, task: Task) -> Batch {
    use std::panic::{AssertUnwindSafe, catch_unwind};
    match catch_unwind(AssertUnwindSafe(|| task(session))) {
        Ok(out) => out,
        Err(panic) => {
            let what = panic.downcast_ref::<&str>().copied().or_else(|| panic.downcast_ref::<String>().map(String::as_str));
            let message = format!("internal error: {}", what.unwrap_or("a statement panicked"));
            let _ = catch_unwind(AssertUnwindSafe(|| session.recover_from_panic()));
            vec![Err(SqlError::new(pgmem_types::code::INTERNAL_ERROR, message).into())]
        }
    }
}

impl EmbeddedSession {
    fn new(session: Session) -> EmbeddedSession {
        EmbeddedSession { session: Some(Box::new(session)), worker: None }
    }

    /// Runs `task` on the session, on its thread ([`EmbeddedSession`]), or here when this
    /// thread already has the server's stack.
    fn run(&mut self, task: Task) -> Batch {
        let Some(mut session) = self.session.take() else { return vec![Err(lost())] };
        if pgmem_types::stack::has_server_budget() {
            let out = run_caught(&mut session, task);
            self.session = Some(session);
            return out;
        }
        if self.worker.is_none() {
            match Worker::start() {
                Ok(w) => self.worker = Some(w),
                Err(e) => {
                    self.session = Some(session);
                    // Postgres fails a connection it cannot fork a backend for.
                    let message = format!("could not start a thread for the session: {e}");
                    return vec![Err(SqlError::new(pgmem_types::code::INSUFFICIENT_RESOURCES, message).into())];
                }
            }
        }
        let (reply, answer) = mpsc::sync_channel(1);
        let sent = match self.worker.as_ref().and_then(|w| w.jobs.as_ref()) {
            Some(jobs) => jobs.send(Job::Run(session, task, reply)).map_err(|mpsc::SendError(job)| job),
            None => Err(Job::Run(session, task, reply)),
        };
        if let Err(Job::Run(session, ..) | Job::End(session)) = sent {
            // The thread is gone (it never ends while the session lives): start another next time.
            self.session = Some(session);
            self.worker = None;
            return vec![Err(lost())];
        }
        match answer.recv() {
            Ok((session, out)) => {
                self.session = Some(session);
                out
            }
            // Only if the thread died with the session, which `run_caught` prevents.
            Err(_) => {
                self.worker = None;
                vec![Err(lost())]
            }
        }
    }

    /// Runs a string of `;`-separated statements with the semantics of the wire protocol's
    /// simple Query message (what `psql -c` and `batch_execute` send):
    ///
    /// - outside an explicit transaction, several statements run in one implicit transaction
    ///   block, committed at the end, or rolled back if any statement fails;
    /// - execution stops at the first error, so the result has one entry per statement run,
    ///   the last one an `Err` when something failed;
    /// - `BEGIN` / `COMMIT` / `ROLLBACK` inside the string end or open blocks as in Postgres,
    ///   and a failed explicit transaction stays failed (`25P02`) until `ROLLBACK`.
    ///
    /// A syntax error rejects the whole string before anything runs (one `Err`). An error
    /// committing the implicit block is appended as a final `Err`. `COPY ... FROM STDIN` fails,
    /// as when a client sends CopyFail; `COPY ... TO STDOUT` returns its data in
    /// [`QueryOutcome::copy_data`].
    ///
    /// The statements, parsing included, run on the session's own thread, which has the
    /// server's stack: a statement answers, or fails with `54001`, as on a server connection
    /// whatever stack the caller has. A panic inside pgmem is the batch's last result, an
    /// `XX000` error, and the session goes on as after any other error.
    pub fn execute_batch(&mut self, sql: &str) -> Vec<Result<QueryOutcome, DbError>> {
        let sql = sql.to_owned();
        self.run(Box::new(move |session| match pgmem_parse::parse(&sql) {
            Ok(stmts) => run_batch(session, &sql, &stmts),
            Err(e) => vec![Err(e.into())],
        }))
    }

    /// Runs `sql` like [`execute_batch`](Self::execute_batch) and returns the last statement's
    /// outcome (its rows, for a query), or the first error.
    pub fn query(&mut self, sql: &str) -> Result<QueryOutcome, DbError> {
        let mut last = None;
        for r in self.execute_batch(sql) {
            last = Some(r?);
        }
        Ok(last.unwrap_or_default())
    }

    /// The transaction status the server would report in ReadyForQuery: `'I'` idle, `'T'` in
    /// a transaction block, `'E'` in a failed transaction block.
    pub fn transaction_status(&self) -> char {
        self.session.as_ref().map_or('E', |s| char::from(s.status().byte()))
    }

    /// The current value of a setting (`SHOW name`), if it is set.
    pub fn setting(&self, name: &str) -> Option<&str> {
        self.session.as_ref()?.settings.get(&name.to_ascii_lowercase()).map(String::as_str)
    }
}

impl Drop for EmbeddedSession {
    fn drop(&mut self) {
        let session = self.session.take();
        // The session ends on its thread, and the thread with it (`Worker`'s drop waits).
        if let (Some(session), Some(jobs)) = (session, self.worker.as_ref().and_then(|w| w.jobs.as_ref())) {
            let _ = jobs.send(Job::End(session));
        }
        drop(self.worker.take());
    }
}

/// The error of a session whose thread was lost with it (see [`EmbeddedSession::run`]).
fn lost() -> DbError {
    SqlError::new(pgmem_types::code::INTERNAL_ERROR, "the session's thread ended").into()
}

fn run_batch(session: &mut Session, sql: &str, stmts: &[pgmem_ir::Statement]) -> Batch {
    session.set_query_text(sql);
    session.begin_implicit_block(stmts.len());
    let mut results = Vec::with_capacity(stmts.len());
    let mut failed = false;
    for stmt in stmts {
        let outcome = match session.execute(stmt, &[], &[]) {
            Ok(r) => finish(session, r).map_err(DbError::from),
            Err(e) => Err(DbError::from(e).with_notices(take_notices(session))),
        };
        failed = outcome.is_err();
        results.push(outcome);
        if failed {
            break;
        }
    }
    let ended = session.end_implicit_block(failed);
    // Those of the deferred triggers the commit fired.
    let notices = take_notices(session);
    match ended {
        Ok(()) => {
            if let Some(Ok(last)) = results.last_mut() {
                last.notices.extend(notices);
            }
        }
        Err(e) => results.push(Err(DbError::from(e).with_notices(notices))),
    }
    results
}

fn take_notices(session: &mut Session) -> Vec<Notice> {
    let notices = session.take_notices().into_iter();
    notices.map(|n| Notice { severity: n.severity.to_owned(), code: n.code.to_owned(), message: n.message }).collect()
}

/// Turns an executed statement's result into its client-visible outcome.
fn finish(session: &mut Session, mut r: QueryResult) -> Result<QueryOutcome, SqlError> {
    if let Some(pending) = r.copy_in.take() {
        // No CopyData can follow: end the COPY the way a client's CopyFail does.
        let reason = "COPY FROM STDIN is not supported by the embedded API".to_owned();
        r = session.copy_from(&pending, Err(reason))?;
    }
    // Output depends on the session's TimeZone, DateStyle and user types.
    let _ctx = pgmem_types::context::enter(session.format_context());
    let columns = if r.returns_rows { r.columns.iter().map(Column::describe).collect() } else { Vec::new() };
    let mut rows = Vec::with_capacity(r.rows.len());
    for row in &r.rows {
        rows.push(text_row(&r.columns, row)?);
    }
    let notices =
        r.notices.iter().map(|n| Notice { severity: n.severity.to_owned(), code: n.code.to_owned(), message: n.message.clone() }).collect();
    let copy_data = r.copy_out.map(|c| c.data.concat());
    Ok(QueryOutcome { tag: r.tag, empty: r.empty, columns, rows, notices, copy_data })
}

/// One row in text format, as a DataRow would carry it.
fn text_row(cols: &[OutCol], row: &[Value]) -> Result<Vec<Option<String>>, SqlError> {
    row.iter()
        .enumerate()
        .map(|(i, v)| {
            if v.is_null() {
                return Ok(None);
            }
            let ty = cols.get(i).map_or_else(|| v.natural_type(), |c| c.ty.clone());
            pgmem_types::text::encode(v, &ty).map(Some)
        })
        .collect()
}

/// The client-visible outcome of one statement.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct QueryOutcome {
    /// The CommandComplete tag (`SELECT 2`, `INSERT 0 1`, `CREATE TABLE`...). Empty for an
    /// empty statement.
    pub tag: String,
    /// The statement was empty (EmptyQueryResponse).
    pub empty: bool,
    /// Result columns (RowDescription); empty for statements that return no rows.
    pub columns: Vec<Column>,
    /// Rows in Postgres text output format; `None` is SQL NULL.
    pub rows: Vec<Vec<Option<String>>>,
    /// Notices and warnings the statement raised, in order.
    pub notices: Vec<Notice>,
    /// The data `COPY ... TO STDOUT` produced.
    pub copy_data: Option<Vec<u8>>,
}

/// A result column, as RowDescription describes it.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Column {
    pub name: String,
    /// The type OID (`pg_type.oid`). A domain column is described by its base type.
    pub type_oid: u32,
    /// The type's name as `format_type(oid, NULL)` prints it (`integer`, `text[]`...).
    pub type_name: String,
    /// The type modifier (`-1` for none), e.g. `numeric(10,2)`'s.
    pub typmod: i32,
    /// The source table's OID and the column's attribute number, when the column is a plain
    /// table column (else 0).
    pub table_oid: u32,
    pub attnum: i16,
}

impl Column {
    /// Must run inside the session's format context (user types).
    fn describe(c: &OutCol) -> Column {
        // Like printtup, a domain column is described by its base type and typmod.
        let (ty, typmod) = match &c.ty {
            Type::Domain(oid) => {
                let (base, dmod) = pgmem_types::usertype::domain_base(*oid).unwrap_or((Type::Unknown, -1));
                (base, if c.typmod >= 0 { c.typmod } else { dmod })
            }
            other => (other.clone(), c.typmod),
        };
        Column { name: c.name.clone(), type_oid: ty.oid(), type_name: ty.name(), typmod, table_oid: c.table_oid, attnum: c.attnum }
    }
}

/// A NOTICE, WARNING or other non-error message (NoticeResponse).
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub struct Notice {
    pub severity: String,
    pub code: String,
    pub message: String,
}

/// An error as Postgres reports it (ErrorResponse): SQLSTATE, message and the optional fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DbError(Box<ErrorParts>);

#[derive(Clone, Debug, PartialEq, Eq)]
struct ErrorParts {
    code: String,
    message: String,
    fields: ErrorFields,
    notices: Vec<Notice>,
}

impl DbError {
    fn with_notices(mut self, notices: Vec<Notice>) -> DbError {
        self.0.notices = notices;
        self
    }

    /// Notices raised by the statement before it failed, in order.
    pub fn notices(&self) -> &[Notice] {
        &self.0.notices
    }

    /// The SQLSTATE, e.g. `23505`.
    pub fn code(&self) -> &str {
        &self.0.code
    }

    /// The primary message, as Postgres words it.
    pub fn message(&self) -> &str {
        &self.0.message
    }

    pub fn detail(&self) -> Option<&str> {
        self.0.fields.detail.as_deref()
    }

    pub fn hint(&self) -> Option<&str> {
        self.0.fields.hint.as_deref()
    }

    /// Where the error happened (`W` in ErrorResponse), e.g. a COPY row.
    pub fn context(&self) -> Option<&str> {
        self.0.fields.context.as_deref()
    }

    /// The schema of the object an integrity error is about.
    pub fn schema(&self) -> Option<&str> {
        self.0.fields.schema.as_deref()
    }

    /// The table an integrity error is about.
    pub fn table(&self) -> Option<&str> {
        self.0.fields.table.as_deref()
    }

    /// The column an integrity error is about.
    pub fn column(&self) -> Option<&str> {
        self.0.fields.column.as_deref()
    }

    /// The constraint an integrity error is about.
    pub fn constraint(&self) -> Option<&str> {
        self.0.fields.constraint.as_deref()
    }
}

impl std::fmt::Display for DbError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ERROR: {} (SQLSTATE {})", self.0.message, self.0.code)
    }
}

impl std::error::Error for DbError {}

impl From<SqlError> for DbError {
    fn from(e: SqlError) -> Self {
        let fields = e.fields().cloned().unwrap_or_default();
        DbError(Box::new(ErrorParts { code: e.code.to_owned(), message: e.message, fields, notices: Vec::new() }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn db_error_keeps_the_context_field() {
        let err: DbError = SqlError::new("22P02", "invalid input syntax").with_context("COPY t, line 1, column a: \"x\"").into();
        assert_eq!(err.context(), Some("COPY t, line 1, column a: \"x\""));
    }

    fn rows(s: &mut EmbeddedSession, sql: &str) -> Vec<Vec<Option<String>>> {
        s.query(sql).unwrap_or_else(|e| panic!("{sql}: {e}")).rows
    }

    fn panicking(f: impl FnOnce(&mut Session) + Send + 'static) -> Task {
        Box::new(move |session| {
            f(session);
            panic!("boom")
        })
    }

    #[test]
    fn a_panic_is_an_error_and_the_session_goes_on() {
        let mut s = Embedded::new().session();
        s.query("create temp table t (x int)").expect("create");
        // In an explicit block: the block fails, as after an error.
        s.query("begin; insert into t values (1)").expect("insert");
        let out = s.run(panicking(|_| ()));
        let err = out.last().and_then(|r| r.as_ref().err()).expect("an error");
        assert_eq!((err.code(), err.message()), ("XX000", "internal error: boom"));
        assert_eq!(s.transaction_status(), 'E');
        assert_eq!(s.query("select 1").map_err(|e| e.code().to_owned()), Err("25P02".to_owned()));
        s.query("rollback").expect("rollback");
        assert_eq!(rows(&mut s, "select count(*) from t"), vec![vec![Some("0".to_owned())]]);
        // In an implicit batch: what ran before the panic is rolled back.
        let out = s.run(panicking(|session| {
            let stmts = pgmem_parse::parse("insert into t values (2); insert into t values (3)").expect("parse");
            session.begin_implicit_block(stmts.len());
            session.execute(&stmts[0], &[], &[]).expect("insert");
        }));
        assert_eq!(out.len(), 1);
        assert_eq!(s.transaction_status(), 'I');
        assert_eq!(rows(&mut s, "select count(*) from t"), vec![vec![Some("0".to_owned())]]);
        // A statement's own transaction is rolled back too.
        s.run(panicking(|session| {
            let stmt = pgmem_parse::parse_one("insert into t values (4)").expect("parse");
            session.execute(&stmt, &[], &[]).expect("insert");
        }));
        assert_eq!(rows(&mut s, "select count(*) from t"), vec![vec![Some("1".to_owned())]]);
        assert_eq!(s.transaction_status(), 'I');
    }

    #[test]
    fn the_session_thread_starts_with_the_first_statement_and_ends_with_the_session() {
        let e = Embedded::new();
        let idle = e.session();
        assert!(idle.worker.is_none(), "no statement, no thread");
        drop(idle);
        let mut s = e.session();
        s.query("select 1").expect("select");
        let alive = s.worker.as_ref().map(|w| w.alive.clone()).expect("a thread");
        assert!(alive.upgrade().is_some());
        s.query("select 2").expect("the same thread serves the next statement");
        assert!(s.worker.as_ref().is_some_and(|w| w.alive.ptr_eq(&alive)));
        drop(s);
        assert!(alive.upgrade().is_none(), "the thread ended before drop returned");
    }

    #[test]
    fn a_session_stays_send() {
        fn check<T: Send>() {}
        check::<EmbeddedSession>();
    }
}
