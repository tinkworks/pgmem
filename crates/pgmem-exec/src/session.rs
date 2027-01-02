//! A client session: transaction state machine, settings, and statement execution.

use crate::bind::{self, Binder, Ctx, Level, Scope};
use crate::eval::StatementState;
use crate::plan::{OutCol, Row};
use crate::triggers::Deferred;
use pgmem_catalog::{Catalog, ConstraintKind, Oid, Relation, SchemaDef, SequenceDef};
use pgmem_ir::{self as ir, Statement, TransactionStmt};
use pgmem_storage::activity::{BackendActivity, BackendState};
use pgmem_storage::locks::TableLockMode;
use pgmem_storage::{Database, Ending, Isolation, Txn, WaitLimits};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

mod copy;
mod objects;
pub(crate) mod startup;
pub use startup::parse_options;

pub use copy::{CopyIn, CopyOut};
pub use objects::SessionObjects;

/// The version pgmem reports (`server_version`, `version()`): the Postgres release it targets.
pub const SERVER_VERSION: &str = "18.0";
pub const SERVER_VERSION_NUM: &str = "180000";
pub const VERSION_STRING: &str = "PostgreSQL 18.0 (pgmem) on x86_64-pc-linux-gnu, compiled by rustc, 64-bit";

/// Source of "now". Tests pin it with `Server::set_now`.
pub trait Clock: Send + Sync + std::fmt::Debug {
    /// Microseconds since the Postgres epoch (2000-01-01 UTC).
    fn now_micros(&self) -> i64;
}

/// The wall clock, optionally pinned to a fixed instant.
#[derive(Debug, Default)]
pub struct ServerClock {
    pinned: RwLock<Option<i64>>,
}

impl ServerClock {
    pub fn pin(&self, micros: Option<i64>) {
        *self.pinned.write().unwrap_or_else(std::sync::PoisonError::into_inner) = micros;
    }

    /// The pinned instant (microseconds since the Postgres epoch), if any.
    pub fn pinned(&self) -> Option<i64> {
        *self.pinned.read().unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

impl Clock for ServerClock {
    fn now_micros(&self) -> i64 {
        if let Some(p) = *self.pinned.read().unwrap_or_else(std::sync::PoisonError::into_inner) {
            return p;
        }
        let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
        let unix_micros = i64::try_from(d.as_micros()).unwrap_or(i64::MAX);
        unix_micros - pgmem_types::datetime::PG_EPOCH_UNIX_SECS * 1_000_000
    }
}

/// Read-only session information available to builtins during a statement.
#[derive(Debug, Clone)]
pub struct SessionEnv {
    pub txn_start: i64,
    pub stmt_start: i64,
    pub clock: Arc<dyn Clock>,
    pub user: String,
    /// The names the bootstrap superuser logged in with ([`Database::superuser_logins`]).
    pub superuser_logins: Arc<BTreeSet<String>>,
    pub database: String,
    pub settings: BTreeMap<String, String>,
    /// What RESET restores, where it differs from the built-in default: see
    /// [`Session::session_defaults`].
    pub session_defaults: Arc<SessionDefaults>,
    pub backend_pid: i32,
    pub txid: i64,
    pub currval: HashMap<Oid, i64>,
    pub lastval: Option<i64>,
    /// Prepared statements, cursors and LISTEN channels (catalog views read them).
    pub objects: Arc<SessionObjects>,
    /// SET CONSTRAINTS state of the current transaction.
    pub constraint_modes: Arc<ConstraintModes>,
    /// The tables the transaction's deferred triggers have yet to fire for.
    pub pending_tables: Arc<HashSet<Oid>>,
    /// While a SECURITY DEFINER function runs: its owner, the current user for the call
    /// (session_user and the `role` setting are unchanged).
    pub security_definer: Option<String>,
    /// The connection's local (server) and remote (client) socket addresses
    /// (`inet_server_addr()`, `inet_client_addr()`, ...); `None` without a TCP socket.
    pub server_addr: Option<std::net::SocketAddr>,
    pub client_addr: Option<std::net::SocketAddr>,
}

/// `SET CONSTRAINTS` within a transaction: ALL, then per-constraint overrides.
#[derive(Clone, Debug, Default)]
pub struct ConstraintModes {
    pub all: Option<bool>,
    pub by_oid: HashMap<Oid, bool>,
}

impl ConstraintModes {
    /// Whether the constraint is checked at commit rather than immediately.
    pub fn deferred(&self, c: &pgmem_catalog::Constraint) -> bool {
        c.deferrable && self.by_oid.get(&c.oid).copied().or(self.all).unwrap_or(c.initially_deferred)
    }

    /// Whether constraint trigger `t` fires at commit rather than at the end of the statement.
    pub fn defers_trigger(&self, t: &pgmem_catalog::TriggerDef) -> bool {
        t.deferrable && self.by_oid.get(&t.constraint).copied().or(self.all).unwrap_or(t.initially_deferred)
    }
}

impl SessionEnv {
    pub fn setting(&self, name: &str) -> Option<String> {
        self.settings.get(&name.to_ascii_lowercase()).cloned()
    }

    /// An environment for internal evaluation outside a session (FK SET DEFAULT actions).
    pub fn detached() -> SessionEnv {
        let clock: Arc<dyn Clock> = Arc::new(ServerClock::default());
        let now = clock.now_micros();
        SessionEnv {
            txn_start: now,
            stmt_start: now,
            clock,
            user: "pgmem".into(),
            superuser_logins: Arc::default(),
            database: "pgmem".into(),
            settings: default_settings(),
            session_defaults: Arc::default(),
            backend_pid: 0,
            txid: 0,
            currval: HashMap::new(),
            lastval: None,
            objects: Arc::default(),
            constraint_modes: Arc::default(),
            pending_tables: Arc::default(),
            security_definer: None,
            server_addr: None,
            client_addr: None,
        }
    }
}

/// Session defaults of settings by (lower-case) name: the stored value and its
/// `pg_settings.source` (`client`, `database user`, `user`, `database`, `global`).
pub type SessionDefaults = BTreeMap<String, (String, &'static str)>;

impl SessionEnv {
    /// The value RESET restores: the session default, else the built-in one.
    pub fn reset_value(&self, name: &str) -> Option<String> {
        reset_value(&self.session_defaults, name)
    }
}

fn reset_value(session: &SessionDefaults, name: &str) -> Option<String> {
    session
        .get(name)
        .map(|(v, _)| v.clone())
        .or_else(|| default_settings().get(name).cloned())
        .or_else(|| crate::settings::lookup(name).and_then(|d| d.boot).map(str::to_owned))
}

/// Settings and their defaults (the subset clients read or set).
pub fn default_settings() -> BTreeMap<String, String> {
    [
        ("application_name", ""),
        ("bytea_output", "hex"),
        ("client_encoding", "UTF8"),
        ("client_min_messages", "notice"),
        ("datestyle", "ISO, MDY"),
        // What initdb writes for an English locale, as in the postgres Docker image.
        ("default_text_search_config", "pg_catalog.english"),
        ("default_transaction_deferrable", "off"),
        ("default_transaction_isolation", "read committed"),
        ("default_transaction_read_only", "off"),
        ("extra_float_digits", "1"),
        ("in_hot_standby", "off"),
        ("integer_datetimes", "on"),
        ("intervalstyle", "postgres"),
        ("is_superuser", "on"),
        ("lc_collate", "C"),
        ("lc_ctype", "C"),
        ("max_identifier_length", "63"),
        ("search_path", "\"$user\", public"),
        ("server_encoding", "UTF8"),
        ("server_version", SERVER_VERSION),
        ("server_version_num", SERVER_VERSION_NUM),
        ("standard_conforming_strings", "on"),
        ("statement_timeout", "0"),
        ("lock_timeout", "0"),
        ("idle_in_transaction_session_timeout", "0"),
        ("timezone", "UTC"),
        ("transaction_deferrable", "off"),
        ("transaction_isolation", "read committed"),
        ("transaction_read_only", "off"),
        ("row_security", "on"),
        ("synchronous_commit", "on"),
        ("work_mem", "4096"),
        ("max_connections", "100"),
        ("role", "none"),
        ("session_authorization", "pgmem"),
    ]
    .into_iter()
    .map(|(k, v)| (k.to_owned(), v.to_owned()))
    .collect()
}

/// Canonical display names of settings (as reported in ParameterStatus and SHOW headers).
pub fn setting_display_name(name: &str) -> &str {
    match name {
        "datestyle" => "DateStyle",
        "timezone" => "TimeZone",
        "intervalstyle" => "IntervalStyle",
        other => other,
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TxStatus {
    Idle,
    InBlock,
    Failed,
}

impl TxStatus {
    /// The ReadyForQuery status byte.
    pub fn byte(self) -> u8 {
        match self {
            TxStatus::Idle => b'I',
            TxStatus::InBlock => b'T',
            TxStatus::Failed => b'E',
        }
    }
}

/// A notice or warning to deliver alongside a result.
#[derive(Clone, Debug)]
pub struct Notice {
    pub severity: &'static str,
    pub code: &'static str,
    pub message: String,
}

/// The outcome of executing one statement.
#[derive(Clone, Debug, Default)]
pub struct QueryResult {
    /// Result columns; empty for statements that return no rows.
    pub columns: Vec<OutCol>,
    pub returns_rows: bool,
    pub rows: Vec<Row>,
    pub tag: String,
    /// The statement was empty (EmptyQueryResponse).
    pub empty: bool,
    pub notices: Vec<Notice>,
    /// Settings changed by this statement (ParameterStatus to report).
    pub changed_settings: Vec<(String, String)>,
    /// Rows are sent in binary (a FETCH from a BINARY cursor).
    pub binary: bool,
    /// COPY FROM STDIN: the client sends the data next (CopyInResponse).
    pub copy_in: Option<Box<CopyIn>>,
    /// COPY TO STDOUT: the data to send (CopyOutResponse, CopyData..., CopyDone).
    pub copy_out: Option<Box<CopyOut>>,
}

/// What a statement will return, known before execution (Describe).
#[derive(Clone, Debug)]
pub struct Description {
    pub param_types: Vec<Type>,
    /// None = NoData.
    pub columns: Option<Vec<OutCol>>,
}

pub struct Session {
    db: Arc<Database>,
    clock: Arc<dyn Clock>,
    pub user: String,
    pub database: String,
    pub settings: BTreeMap<String, String>,
    /// Settings' session defaults from the startup packet and `pg_db_role_setting`
    /// ([`Session::apply_startup`]): what RESET and `SET ... TO DEFAULT` restore.
    session_defaults: Arc<SessionDefaults>,
    /// Settings changed inside the transaction block (undone at ROLLBACK; SET LOCAL ones at
    /// any transaction end), with savepoint marks into it.
    setting_undo: Vec<SettingUndo>,
    setting_marks: Vec<Mark>,
    txn: Option<Txn>,
    status: TxStatus,
    txn_start: i64,
    /// Running an implicit multi-statement block from a simple Query message.
    implicit_block: bool,
    /// Running a simple Query message of several statements: those outside an explicit block
    /// share an implicit one.
    batch: bool,
    currval: HashMap<Oid, i64>,
    lastval: Option<i64>,
    pub backend_pid: i32,
    /// Whether a statement may block waiting for another session's lock: false on a
    /// current-thread runtime, where the holder could never run (the wait fails instead).
    pub can_wait: bool,
    /// The text of the statement the client sent last, for `pg_stat_activity.query`.
    query_text: String,
    /// `idle_in_transaction_session_timeout` counts.
    idle_timer: bool,
    /// The connection's local and remote TCP addresses (`None` for in-process sessions).
    pub server_addr: Option<std::net::SocketAddr>,
    pub client_addr: Option<std::net::SocketAddr>,
    txid_counter: i64,
    default_isolation: Isolation,
    /// The session's temporary schema (`pg_temp_<pid>`), created with its first temporary
    /// object and dropped with the session.
    pub temp_schema: Option<String>,
    /// Prepared statements by name (SQL PREPARE and protocol Parse; `""` is the unnamed one).
    prepared: BTreeMap<String, Arc<crate::portal::PreparedStatement>>,
    /// The statement about to run plans a generic plan (`choose_plan`): it locks every
    /// partition its parameters could reach.
    generic_plan: bool,
    /// Set while EXPLAIN ANALYZE runs its statement.
    analyzing: Option<objects::Analyzing>,
    cursors: BTreeMap<String, crate::portal::Cursor>,
    /// Open extended-protocol portals (listed in `pg_cursors` like SQL cursors).
    protocol_portals: BTreeMap<String, crate::portal::CursorInfo>,
    /// Channels this session listens on (as of its last commit).
    listening: objects::Channels,
    /// LISTEN / UNLISTEN and notifications queued by the open transaction.
    pending_listen: Vec<objects::ListenOp>,
    pending_notify: Vec<(String, String)>,
    /// Running an extended-protocol implicit transaction, which ends at Sync.
    pipeline: bool,
    /// Whether that transaction has run a statement (`XACT_FLAGS_PIPELINING`).
    pipeline_ran: bool,
    /// The statement that just failed left work that must be committed (see
    /// `StatementState::keep_on_error`).
    keep_on_error: bool,
    /// The current transaction is READ ONLY.
    txn_read_only: bool,
    /// SET CONSTRAINTS of the current transaction.
    constraint_modes: ConstraintModes,
    /// Deferred constraint checks and constraint triggers owed at commit, in the order they
    /// were queued.
    pending: Vec<Deferred>,
    /// Temporary tables created `ON COMMIT DELETE ROWS` / `ON COMMIT DROP`.
    on_commit: Vec<(Oid, ir::OnCommit)>,
    /// The data of a COPY FROM STDIN being finished (`copy_from`), or the client's CopyFail
    /// message.
    copy_data: Option<Result<Vec<u8>, String>>,
    /// The input of the COPY FROM whose INSERT is running, for its errors' context.
    copy_rows: Option<crate::copy_rows::CopyRows>,
    /// Notices raised by a statement that then failed, for the protocol to send before the
    /// error (Postgres sends NoticeResponse as they happen).
    pending_notices: Vec<Notice>,
}

/// A savepoint's marks into the transaction's undo and queues.
struct Mark {
    name: String,
    settings: usize,
    listens: usize,
    notifies: usize,
    read_only: bool,
    /// What was owed at commit, and the SET CONSTRAINTS in effect.
    pending: Vec<Deferred>,
    constraint_modes: ConstraintModes,
}

/// How long the end of a session waits for the locks on what it drops. An embedded session can end on the thread
/// that has the other transaction open, so it must not wait for ever.
const END_LOCK_WAIT: Duration = Duration::from_secs(5);

/// How many times a READ COMMITTED statement is rerun after concurrent changes before it
/// fails with 40001 (each rerun means another transaction committed a change it needed).
/// The custom setting `pgmem.max_statement_restarts` overrides it (a no-op placeholder on
/// Postgres).
const MAX_RESTARTS: u32 = 1000;

/// The restart cap under the setting's value.
pub(crate) fn max_restarts(setting: Option<&str>) -> u32 {
    setting.and_then(|v| v.trim().parse().ok()).unwrap_or(MAX_RESTARTS)
}

/// The error of a statement that met a concurrent change and does not run again, after `reruns` of them
/// (None: it could not be undone).
pub(crate) fn gave_up(reruns: Option<u32>) -> SqlError {
    let err = SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update");
    match reruns {
        Some(n) => err.with_detail(format!("pgmem reran the statement {n} times after concurrent changes and gave up.")),
        None => err,
    }
}

/// Records in `db`'s catalog who owns the database `name`: nobody (None) once it is dropped. A
/// role `db` does not have, such as the bootstrap superuser, is not recorded.
fn record_database_owner(db: &Arc<Database>, name: &str, owner: Option<&str>) -> SqlResult<()> {
    loop {
        let state = db.current();
        let owner = owner.filter(|o| state.catalog.role(o).is_some());
        if state.catalog.database_owner(name) == owner {
            return Ok(());
        }
        let mut txn = db.begin(Isolation::ReadCommitted);
        txn.catalog_mut().set_database_owner(name, owner);
        match txn.commit() {
            // Another session committed DDL since `begin`; the statement does not depend on it.
            Err(e) if e.code == code::SERIALIZATION_FAILURE => {}
            done => return done,
        }
    }
}

impl Session {
    pub fn new(db: Arc<Database>, clock: Arc<dyn Clock>, user: &str, database: &str, backend_pid: i32) -> Session {
        db.session_started(backend_pid);
        db.set_definition_check(crate::rebind::still_valid);
        db.set_schema_rename(crate::ddl::rename_schema);
        db.set_function_rename(crate::body_moves::rename_functions);
        db.set_type_names(crate::follow_names::follow_type_names);
        db.set_function_pins(crate::function_pins::pin_against);
        db.set_row_reshape(crate::rowtype_deps::reshape);
        let mut settings = default_settings();
        settings.insert("session_authorization".into(), user.to_owned());
        let now = clock.now_micros();
        db.activity().register(BackendActivity {
            pid: backend_pid,
            user: user.to_owned(),
            database: database.to_owned(),
            application_name: String::new(),
            client_addr: None,
            backend_start: now,
            xact_start: None,
            query_start: None,
            state_change: now,
            state: BackendState::Idle,
            query: String::new(),
        });
        let session = Session {
            db,
            clock,
            user: user.to_owned(),
            database: database.to_owned(),
            settings,
            session_defaults: Arc::default(),
            setting_undo: Vec::new(),
            setting_marks: Vec::new(),
            txn: None,
            status: TxStatus::Idle,
            txn_start: 0,
            implicit_block: false,
            batch: false,
            currval: HashMap::new(),
            lastval: None,
            backend_pid,
            server_addr: None,
            client_addr: None,
            txid_counter: 1000,
            default_isolation: Isolation::ReadCommitted,
            temp_schema: Some(format!("pg_temp_{backend_pid}")),
            prepared: BTreeMap::new(),
            generic_plan: false,
            analyzing: None,
            cursors: BTreeMap::new(),
            protocol_portals: BTreeMap::new(),
            listening: objects::Channels::new(),
            pending_listen: Vec::new(),
            pending_notify: Vec::new(),
            pipeline: false,
            pipeline_ran: false,
            keep_on_error: false,
            txn_read_only: false,
            constraint_modes: ConstraintModes::default(),
            pending: Vec::new(),
            on_commit: Vec::new(),
            copy_data: None,
            copy_rows: None,
            pending_notices: Vec::new(),
            can_wait: true,
            query_text: String::new(),
            idle_timer: false,
        };
        session.publish_activity(BackendState::Idle, None);
        session
    }

    /// Records the text of the statement the client sent, which `pg_stat_activity` shows as
    /// the session's query (Postgres keeps the first 1023 bytes).
    pub fn set_query_text(&mut self, text: &str) {
        let mut end = text.len().min(1023);
        while !text.is_char_boundary(end) {
            end -= 1;
        }
        self.query_text = text[..end].to_owned();
    }

    /// Publishes this session's row of `pg_stat_activity`: its state, and the time a query
    /// started when one does.
    fn publish_activity(&self, state: BackendState, query_started: Option<i64>) {
        let now = self.clock.now_micros();
        let xact_start = match (&self.txn, query_started) {
            (Some(_), _) => Some(self.txn_start),
            (None, Some(started)) => Some(started),
            (None, None) => None,
        };
        let application_name = self.settings.get("application_name").cloned().unwrap_or_default();
        self.db.activity().update(self.backend_pid, |a| {
            if a.state != state {
                a.state_change = now;
            }
            a.state = state;
            a.xact_start = xact_start;
            a.application_name = application_name;
            a.client_addr = self.client_addr;
            if let Some(started) = query_started {
                a.query_start = Some(started);
                a.query.clone_from(&self.query_text);
            }
        });
    }

    /// Publishes that the session waits for the client: idle, in a transaction, or in a
    /// failed one, as the status it reports in ReadyForQuery says.
    pub fn publish_idle(&self) {
        self.db.statement_ended(self.backend_pid);
        self.publish_activity(
            match self.status {
                TxStatus::Idle => BackendState::Idle,
                TxStatus::InBlock => BackendState::IdleInTransaction,
                TxStatus::Failed => BackendState::IdleInTransactionAborted,
            },
            None,
        );
    }

    pub fn status(&self) -> TxStatus {
        self.status
    }

    /// Why this session must end, if it must: the caller tells the client and drops the session.
    /// No statement runs any more.
    pub fn ending(&self) -> Option<Ending> {
        self.db.ending(self.backend_pid).or_else(|| self.db.is_dropped().then_some(Ending::Administrator))
    }

    /// The session waits for its client's next message: `idle_in_transaction_session_timeout`
    /// counts from here until [`Session::client_sent`], in a failed transaction too.
    pub fn wait_for_client(&mut self) {
        if self.status == TxStatus::Idle {
            return;
        }
        if let Some(timeout) = self.timeout("idle_in_transaction_session_timeout") {
            self.db.start_idle_timer(self.backend_pid, timeout);
            self.idle_timer = true;
        }
    }

    /// The client sent a message.
    pub fn client_sent(&mut self) {
        if std::mem::take(&mut self.idle_timer) {
            self.db.stop_idle_timer(self.backend_pid);
        }
    }

    /// Ends the session as a disconnect does: rolls back, releases its locks and drops its temporary
    /// objects.
    pub fn end(&mut self) {
        self.txn = None;
        self.status = TxStatus::Idle;
        self.unregister_listener();
        self.drop_temp_objects();
        self.db.activity().remove(self.backend_pid);
    }

    /// Notices raised by the statement that just failed, in order. The wire protocol and the
    /// embedded API send them before the error, as Postgres does.
    pub fn take_notices(&mut self) -> Vec<Notice> {
        std::mem::take(&mut self.pending_notices)
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    fn env(&self) -> SessionEnv {
        SessionEnv {
            txn_start: self.txn_start,
            stmt_start: self.clock.now_micros(),
            clock: Arc::clone(&self.clock),
            user: self.user.clone(),
            superuser_logins: self.db.superuser_logins(),
            database: self.database.clone(),
            settings: self.settings.clone(),
            session_defaults: Arc::clone(&self.session_defaults),
            backend_pid: self.backend_pid,
            txid: self.txid_counter,
            currval: self.currval.clone(),
            lastval: self.lastval,
            objects: self.objects(),
            constraint_modes: Arc::new(self.constraint_modes.clone()),
            pending_tables: Arc::new(self.pending_tables()),
            security_definer: None,
            server_addr: self.server_addr,
            client_addr: self.client_addr,
        }
    }

    /// Starts a simple-query batch: multiple statements share one implicit transaction.
    pub fn begin_implicit_block(&mut self, statements: usize) {
        self.batch = statements > 1;
        self.implicit_block = self.batch && self.txn.is_none();
        if self.implicit_block {
            self.start_transaction_settings();
        }
    }

    /// Ends a simple-query batch: commits (or discards, after an error) the implicit block.
    pub fn end_implicit_block(&mut self, failed: bool) -> SqlResult<()> {
        self.batch = false;
        if !self.implicit_block {
            return Ok(());
        }
        self.limit_commit_waits();
        let owed = if failed { Ok(()) } else { self.run_owed().map(drop) };
        self.implicit_block = false;
        let commit = !failed && owed.is_ok();
        // The batch's SETs are part of its implicit transaction, even when nothing else
        // started one.
        self.end_transaction_settings(commit);
        let result = match self.txn.take() {
            Some(txn) => {
                self.status = TxStatus::Idle;
                self.finish_txn(txn, commit)
            }
            None => Ok(()),
        };
        let result = owed.and(result);
        self.publish_idle();
        result
    }

    /// After a statement panicked part way, leaves the session as an error would have: an
    /// explicit transaction block fails (`25P02` until `ROLLBACK`), and an implicit batch or a
    /// statement's own transaction is rolled back, so the session can go on.
    pub fn recover_from_panic(&mut self) {
        self.abort_explicit_block();
        if self.implicit_block {
            let _ = self.end_implicit_block(true);
        } else if self.status == TxStatus::Idle
            && let Some(txn) = self.txn.take()
        {
            self.end_transaction_settings(false);
            let _ = self.finish_txn(txn, false);
        }
        self.publish_idle();
    }

    /// An extended-protocol Execute: without an open transaction, the statements up to the
    /// next Sync share one implicit transaction.
    pub fn begin_pipeline(&mut self) {
        if self.txn.is_none() && !self.pipeline {
            self.pipeline = true;
            self.pipeline_ran = false;
            self.start_transaction_settings();
        }
    }

    /// Sync: commits (or, after an error, rolls back) the implicit transaction.
    pub fn end_pipeline(&mut self, failed: bool) -> SqlResult<()> {
        let keep = std::mem::take(&mut self.keep_on_error);
        if !std::mem::take(&mut self.pipeline) {
            return Ok(());
        }
        // The commit may run deferred triggers, which a cancel request ends.
        self.db.statement_started(self.backend_pid);
        self.limit_commit_waits();
        let commit = !failed || keep;
        let owed = if commit { self.run_owed().map(drop) } else { Ok(()) };
        let commit = commit && owed.is_ok();
        let result = match self.txn.take() {
            Some(txn) => {
                self.status = TxStatus::Idle;
                self.end_transaction_settings(!failed && commit);
                self.finish_txn(txn, commit)
            }
            None => Ok(()),
        };
        let result = owed.and(result);
        self.publish_idle();
        result
    }

    fn catalog_snapshot(&self) -> Arc<pgmem_catalog::Catalog> {
        match &self.txn {
            Some(t) => Arc::new(t.catalog().clone()),
            None => Arc::clone(&self.db.current().catalog),
        }
    }

    /// The input/output context of this session's settings (`TimeZone`, `DateStyle` order).
    pub fn format_context(&self) -> pgmem_types::context::Context {
        use pgmem_types::context::{Context, DateOrder};
        let zone = self
            .settings
            .get("timezone")
            .and_then(|z| pgmem_types::zone::Zone::from_setting(z))
            .unwrap_or_else(pgmem_types::zone::Zone::utc);
        use pgmem_types::context::{DateStyle, IntervalStyle};
        let style = self.settings.get("datestyle").map(|s| s.to_ascii_uppercase()).unwrap_or_default();
        let date_order = if style.contains("DMY") || style.contains("EURO") {
            DateOrder::Dmy
        } else if style.contains("YMD") {
            DateOrder::Ymd
        } else {
            DateOrder::Mdy
        };
        let date_style = if style.starts_with("SQL") {
            DateStyle::Sql
        } else if style.starts_with("POSTGRES") {
            DateStyle::Postgres
        } else if style.starts_with("GERMAN") {
            DateStyle::German
        } else {
            DateStyle::Iso
        };
        let interval_style = match self.settings.get("intervalstyle").map(String::as_str) {
            Some("postgres_verbose") => IntervalStyle::PostgresVerbose,
            Some("sql_standard") => IntervalStyle::SqlStandard,
            Some("iso_8601") => IntervalStyle::Iso8601,
            _ => IntervalStyle::Postgres,
        };
        let extra_float_digits = self.settings.get("extra_float_digits").and_then(|v| v.parse().ok()).unwrap_or(1);
        let bytea_escape = self.settings.get("bytea_output").is_some_and(|v| v.eq_ignore_ascii_case("escape"));
        let search_path = self.search_path_context();
        let catalog = match &self.txn {
            Some(t) => t.next_shared_catalog().unwrap_or_else(|| t.next_own_catalog()),
            None => Arc::clone(&self.db.current().catalog),
        };
        let types = match &self.txn {
            Some(t) => crate::usertypes::registry(&catalog, t.uncommitted_enum_values()),
            None => crate::usertypes::registry(&catalog, &std::collections::HashSet::new()),
        };
        Context {
            pins: None,
            stand_ins: None,
            zone,
            date_order,
            date_style,
            interval_style,
            extra_float_digits,
            now: self.clock.now_micros(),
            types,
            bytea_escape,
            search_path,
            database: self.database.clone(),
            reg_names: Some(crate::reg::names(catalog, self.user.clone())),
        }
    }

    /// The search path names resolve with (`recomputeNamespacePath`): `$user` is the current
    /// role, and a role that is not a superuser skips schemas it has no USAGE on.
    fn search_path_context(&self) -> pgmem_types::context::SearchPath {
        let mut entries = pgmem_types::context::SearchPath::parse(self.settings.get("search_path").map_or("", String::as_str));
        let role = match self.settings.get("role") {
            Some(r) if !r.is_empty() && r != "none" => r.clone(),
            _ => self.user.clone(),
        };
        let mut no_usage = Vec::new();
        let current;
        let catalog = match &self.txn {
            Some(t) => t.catalog(),
            None => {
                current = self.db.current();
                &current.catalog
            }
        };
        let env = SessionEnv { user: self.user.clone(), superuser_logins: self.db.superuser_logins(), ..SessionEnv::detached() };
        if !crate::roles::is_superuser(catalog, &env, &role) {
            no_usage = crate::roles::schemas_without_usage(catalog, &env, &role);
            entries.retain(|e| {
                let schema = if e == "$user" { role.as_str() } else { e.as_str() };
                !no_usage.iter().any(|s| s == schema)
            });
        }
        pgmem_types::context::SearchPath { entries, user: role, temp_schema: self.temp_schema.clone(), no_usage }
    }

    /// Analyzes a statement without running it: parameter types and result columns.
    pub fn describe(&self, stmt: &Statement, declared: &[Type]) -> SqlResult<Description> {
        self.describe_in(&self.next_catalog().0, stmt, declared)
    }

    fn describe_in(&self, catalog: &pgmem_catalog::Catalog, stmt: &Statement, declared: &[Type]) -> SqlResult<Description> {
        let d = self.describe_lenient(catalog, stmt, declared)?;
        if let Some(i) = d.param_types.iter().position(|t| *t == Type::Unknown) {
            return Err(SqlError::new(code::INDETERMINATE_DATATYPE, format!("could not determine data type of parameter ${}", i + 1)));
        }
        Ok(d)
    }

    /// [`Session::describe`], leaving parameters of undetermined type `unknown`.
    fn describe_lenient(&self, catalog: &pgmem_catalog::Catalog, stmt: &Statement, declared: &[Type]) -> SqlResult<Description> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let binder = Binder::new(catalog, declared);
        let top = Level::new(Scope::default());
        let ctx = Ctx::new(&top);
        let columns = match stmt {
            _ if crate::statement::leading_with(stmt).is_some() => crate::statement::describe_with(stmt, &binder, &ctx)?,
            Statement::Query(q) => Some(binder.bind_query(q, &ctx)?.columns),
            Statement::Insert(i) => returning(bind::bind_insert(&binder, i, &ctx)?.returning_cols),
            Statement::Update(u) => returning(bind::bind_update(&binder, u, &ctx)?.returning_cols),
            Statement::Delete(d) => returning(bind::bind_delete(&binder, d, &ctx)?.returning_cols),
            Statement::Merge(m) => returning(bind::merge::bind_merge(&binder, m, &ctx)?.returning_cols),
            Statement::Show { name } => Some(vec![OutCol::new(setting_display_name(&show_key(name)), Type::Text)]),
            Statement::Execute { name, .. } => self.prepared.get(name).and_then(|p| p.columns.clone()),
            Statement::Fetch { name, is_move: false, .. } => Some(self.cursor_columns(name)?),
            Statement::Call { name, args } => crate::functions::call_columns(name, args, &binder)?,
            Statement::Explain(e) => {
                // The parameters are those of the statement it explains.
                *binder.params.borrow_mut() = self.describe_lenient(catalog, &e.statement, declared)?.param_types;
                Some(vec![OutCol::new("QUERY PLAN", if e.format == ir::ExplainFormat::Json { Type::Json } else { Type::Text })])
            }
            _ => None,
        };
        binder.check_untyped_args()?;
        let params = binder.params.borrow().clone();
        Ok(Description { param_types: params, columns })
    }

    fn ensure_txn(&mut self) -> bool {
        if self.txn.is_some() {
            return false;
        }
        self.txn_start = self.clock.now_micros();
        self.txid_counter += 1;
        // An implicit block or pipeline began with its first statement, which may have been a SET.
        if !self.implicit_block && !self.pipeline {
            self.start_transaction_settings();
        }
        let mut txn = self.db.begin(isolation_of(self.settings.get("transaction_isolation").map_or("", String::as_str)));
        txn.set_backend_pid(self.backend_pid);
        self.txn = Some(txn);
        self.txn_read_only = self.settings.get("transaction_read_only").is_some_and(|v| v == "on");
        true
    }

    /// Gives the transaction that starts now the session's default characteristics (Postgres'
    /// `StartTransaction`).
    fn start_transaction_settings(&mut self) {
        for (name, default) in TRANSACTION_SETTINGS {
            let value = self.setting_value(default).unwrap_or_default();
            self.settings.insert(name.into(), value);
        }
    }

    /// Ends the transaction's setting changes: a commit keeps plain SETs and undoes SET LOCAL;
    /// a rollback undoes everything (a custom placeholder stays defined, as empty).
    fn end_transaction_settings(&mut self, committed: bool) {
        let undo = std::mem::take(&mut self.setting_undo);
        self.setting_marks.clear();
        // A later plain SET of the same name makes a commit keep its value.
        for (i, u) in undo.iter().enumerate().rev() {
            if committed && (!u.local || undo[i + 1..].iter().any(|x| x.name == u.name && !x.local)) {
                continue;
            }
            self.restore_setting(&u.name, u.old.clone());
        }
        self.txn_read_only = false;
        self.start_transaction_settings();
    }

    /// Marks an explicit transaction block failed when a statement returned an error before
    /// `run_in_txn`; releases locks as the regular error arm does. Implicit simple-query
    /// batches and pipelines are rolled back by their caller, so they are left alone.
    pub(crate) fn abort_explicit_block(&mut self) {
        if self.implicit_block || self.pipeline || self.txn.is_none() || self.status != TxStatus::InBlock {
            return;
        }
        self.status = TxStatus::Failed;
        if let Some(txn) = self.txn.as_mut() {
            txn.release_locks_on_error();
        }
    }

    /// Executes one statement with bound parameter values.
    pub fn execute(&mut self, stmt: &Statement, param_types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        self.db.statement_started(self.backend_pid);
        self.publish_activity(BackendState::Active, Some(self.clock.now_micros()));
        let result = self.execute_statement(stmt, param_types, params);
        self.generic_plan = false;
        if self.pipeline && result.is_ok() {
            // COMMIT and ROLLBACK end the transaction of a pipeline even where no block is open.
            let ended = matches!(stmt, Statement::Transaction(TransactionStmt::Commit { .. } | TransactionStmt::Rollback { .. }));
            self.pipeline_ran = !ended && (self.pipeline_ran || !leaves_pipeline_unused(stmt));
        }
        // A batch or pipeline stays active until its implicit transaction ends, and a COPY FROM
        // STDIN until its data is there.
        let copies = result.as_ref().is_ok_and(|r| r.copy_in.is_some());
        if !self.implicit_block && !copies {
            if self.pipeline {
                self.db.pipeline_waits(self.backend_pid);
            } else {
                self.publish_idle();
            }
        }
        result
    }

    fn execute_statement(&mut self, stmt: &Statement, param_types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        if self.db.is_dropped() {
            return Err(Ending::Administrator.error());
        }
        // A request that came during an earlier statement of the batch, or while a COPY read its data.
        if let Err(e) = self.db.check_interrupts(self.backend_pid) {
            self.abort_explicit_block();
            return Err(e);
        }
        if let Statement::Transaction(t) = stmt {
            let result = self.transaction(t);
            if result.is_err() {
                self.abort_explicit_block();
            }
            return result;
        }
        if self.status == TxStatus::Failed && !matches!(stmt, Statement::Empty) {
            return Err(SqlError::new(
                code::IN_FAILED_SQL_TRANSACTION,
                "current transaction is aborted, commands ignored until end of transaction block",
            ));
        }
        let early = match stmt {
            Statement::CreateDatabase { name, template } => Some(if self.in_block() {
                Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "CREATE DATABASE cannot run inside a transaction block"))
            } else {
                self.create_database(name, template.as_deref())
            }),
            Statement::DropDatabase { names, if_exists, force } => Some(if self.in_block() {
                Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "DROP DATABASE cannot run inside a transaction block"))
            } else {
                self.drop_database(names, *if_exists, *force)
            }),
            Statement::Empty => Some(Ok(QueryResult { empty: true, ..Default::default() })),
            Statement::NoOp { tag } => Some(Ok(QueryResult { tag: tag.clone(), ..Default::default() })),
            Statement::Set { name, value, local } => Some(self.set(name, value, *local)),
            Statement::Reset { name } => Some(self.reset(name.as_deref())),
            Statement::Show { name } => Some(self.show(name)),
            Statement::Prepare(p) => Some(self.prepare_sql(p)),
            Statement::Deallocate { name } => Some(self.deallocate(name.as_deref())),
            Statement::Fetch { name, direction, is_move } => Some(self.fetch(name, *direction, *is_move)),
            Statement::CloseCursor { name } => Some(self.close_cursor(name.as_deref())),
            Statement::Listen { channel } => Some(Ok(self.listen(Some((channel.clone(), true))))),
            Statement::Unlisten { channel } => Some(Ok(self.listen(channel.clone().map(|c| (c, false))))),
            Statement::Notify { channel, payload } => Some(self.notify(channel, payload.as_deref())),
            Statement::Maintenance { tag, tables, in_block_ok, full, analyze, skip_locked } => {
                Some(self.maintenance(tag, tables, *in_block_ok, (*full, *analyze, *skip_locked)))
            }
            _ if self.in_block()
                && let Some(command) = refused_in_block(stmt) =>
            {
                Some(Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, format!("{command} cannot run inside a transaction block"))))
            }
            Statement::Cluster { table, index } if self.in_block() && self.cluster_refused_in_block(table, index.as_deref()) => {
                Some(Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "CLUSTER cannot run inside a transaction block")))
            }
            Statement::Lock { tables, mode, nowait } => Some(self.lock_tables(tables, *mode, *nowait)),
            Statement::SetConstraints { names, deferred } => Some(self.set_constraints(names, *deferred)),
            Statement::Discard(k) if *k != ir::DiscardKind::Temp && *k != ir::DiscardKind::All => Some(self.discard(*k)),
            _ => None,
        };
        if let Some(result) = early {
            if result.is_err() {
                self.abort_explicit_block();
            }
            return result;
        }
        let implicit = self.ensure_txn();
        let result = self.run_in_txn(stmt, param_types, params);
        match result {
            Ok(mut r) => {
                if implicit && !self.implicit_block && !self.pipeline {
                    self.limit_commit_waits();
                    let owed = self.run_owed();
                    if let Some(txn) = self.txn.take() {
                        self.status = TxStatus::Idle;
                        let ended = self.finish_txn(txn, owed.is_ok());
                        r.notices.append(&mut self.pending_notices);
                        match owed.and_then(|settings| ended.map(|()| settings)) {
                            Ok(settings) => r.changed_settings.extend(settings),
                            Err(e) => {
                                self.pending_notices = r.notices;
                                return Err(e);
                            }
                        }
                    }
                } else if self.status == TxStatus::Idle && !self.pipeline {
                    self.status = TxStatus::InBlock;
                }
                Ok(r)
            }
            Err(e) => {
                if let Some(txn) = self.txn.as_ref().filter(|_| e.code == code::QUERY_CANCELED) {
                    txn.cancel_seen();
                }
                let keep = std::mem::take(&mut self.keep_on_error);
                if (implicit && !self.implicit_block && !self.pipeline) || self.txn.is_none() {
                    if let Some(txn) = self.txn.take() {
                        let _ = self.finish_txn(txn, keep);
                    }
                    self.status = TxStatus::Idle;
                } else if self.implicit_block || self.pipeline {
                    // The simple-query batch is abandoned; end_implicit_block rolls it back
                    // (end_pipeline commits it when the failed statement asked to be kept).
                    self.keep_on_error = keep && self.pipeline;
                } else {
                    self.status = TxStatus::Failed;
                    if let Some(txn) = self.txn.as_mut() {
                        txn.release_locks_on_error();
                    }
                }
                Err(e)
            }
        }
    }

    fn create_database(&self, name: &str, template: Option<&str>) -> SqlResult<QueryResult> {
        let registry = &self.db;
        if registry.database_by_name(name).is_some() {
            return Err(SqlError::new("42P04", format!("database \"{name}\" already exists")));
        }
        let db = match template {
            Some(template) => registry
                .database_by_name(template)
                .map(|(_, db)| db.fork_registered())
                .ok_or_else(|| SqlError::new(code::INVALID_CATALOG_NAME, format!("database \"{template}\" does not exist")))?,
            None => registry.new_database(),
        };
        // The creator owns it. Each database has its own roles: one copied from a template may
        // have the creator's.
        let creator = crate::roles::current_role(&self.env());
        record_database_owner(&db, name, Some(&creator))?;
        registry
            .register_database(name.to_owned(), db)
            .map_err(|_| SqlError::new("42P04", format!("database \"{name}\" already exists")))?;
        // This also replaces the owner of an earlier database of that name, dropped from a
        // session of another database.
        record_database_owner(registry, name, Some(&creator))?;
        Ok(QueryResult { tag: "CREATE DATABASE".into(), ..Default::default() })
    }

    fn drop_database(&self, names: &[String], if_exists: bool, force: bool) -> SqlResult<QueryResult> {
        let mut result = QueryResult { tag: "DROP DATABASE".into(), ..Default::default() };
        for name in names {
            let Some((_, db)) = self.db.database_by_name(name) else {
                if if_exists {
                    result.notices.push(Notice {
                        severity: "NOTICE",
                        code: "00000",
                        message: format!("database \"{name}\" does not exist, skipping"),
                    });
                    continue;
                }
                return Err(SqlError::new(code::INVALID_CATALOG_NAME, format!("database \"{name}\" does not exist")));
            };
            if Arc::ptr_eq(&db, &self.db) {
                return Err(SqlError::new("55006", "cannot drop the currently open database"));
            }
            if db.live_sessions() > 0 && !force {
                return Err(SqlError::new("55006", format!("database \"{name}\" is being accessed by other users")));
            }
            record_database_owner(&self.db, name, None)?;
            self.db.drop_database(name);
        }
        Ok(result)
    }

    /// How long the statement starting now may wait for locks: `lock_timeout`,
    /// `deadlock_timeout` and `statement_timeout` (counted from now).
    fn wait_limits(&self) -> WaitLimits {
        WaitLimits {
            can_wait: self.can_wait,
            lock_timeout: self.timeout("lock_timeout"),
            deadlock_timeout: self.timeout("deadlock_timeout").unwrap_or(Duration::from_secs(1)),
            statement_deadline: self.timeout("statement_timeout").map(|t| Instant::now() + t),
            interruptible: true,
        }
    }

    /// The setting `name`, in milliseconds; None when it is 0 (off).
    fn timeout(&self, name: &str) -> Option<Duration> {
        let ms = self.settings.get(name)?.trim().parse().ok().filter(|ms| *ms > 0)?;
        Some(Duration::from_millis(ms))
    }

    /// Sets how long the checks at the commit may wait: `lock_timeout` as it is in the ending
    /// transaction (call this before its `SET LOCAL`s are undone), and no `statement_timeout`,
    /// which Postgres switches off before it commits (`finish_xact_command`).
    fn limit_commit_waits(&mut self) {
        let limits = WaitLimits { statement_deadline: None, ..self.wait_limits() };
        if let Some(txn) = self.txn.as_mut() {
            txn.set_wait_limits(limits);
        }
    }

    /// Runs a statement in the open transaction. One that waited for a lock starts over by the catalog the
    /// holder left. At READ COMMITTED, a statement that meets a
    /// row (or unique key) a concurrent transaction changed is also undone and rerun on a fresh
    /// snapshot, keeping its locks: pgmem's stand-in for Postgres' EvalPlanQual re-check
    /// (DESIGN.md, "Storage and transactions").
    fn run_in_txn(&mut self, stmt: &Statement, param_types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        let limits = self.wait_limits();
        let max_restarts = max_restarts(self.settings.get("pgmem.max_statement_restarts").map(String::as_str));
        let mut restarts = 0;
        // The types of the catalog a rerun reads: the statement may have waited for an ALTER TYPE.
        let mut types: Option<pgmem_types::context::Guard> = None;
        loop {
            if let Some(txn) = self.txn.as_mut() {
                txn.set_wait_limits(limits);
            }
            let pending_before = self.pending_notices.len();
            let result = self.run_in_txn_once(stmt, param_types, params);
            let Some(txn) = self.txn.as_mut() else { return result };
            match result {
                Err(e) if e.code == code::STATEMENT_RESTART => {
                    self.pending_notices.truncate(pending_before);
                    let undone = txn.undo_statement();
                    // Waiting for a relation lock makes progress: the lock is held now.
                    if !txn.take_lock_restart() {
                        restarts += 1;
                    }
                    if !undone || restarts > max_restarts {
                        txn.end_restartable();
                        return Err(gave_up(undone.then_some(max_restarts)));
                    }
                    if let Err(e) = txn.start_over().and_then(|()| txn.begin_statement()) {
                        txn.end_restartable();
                        return Err(e);
                    }
                    drop(types.take());
                    types = Some(pgmem_types::context::enter(pgmem_types::context::Context {
                        types: crate::usertypes::registry(txn.catalog(), txn.uncommitted_enum_values()),
                        ..pgmem_types::context::current()
                    }));
                }
                result => {
                    txn.end_restartable();
                    return result;
                }
            }
        }
    }

    fn run_in_txn_once(&mut self, stmt: &Statement, param_types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        if self.txn_read_only
            && let Some(what) = self.read_only_violation(stmt)
        {
            return Err(SqlError::new(code::READ_ONLY_SQL_TRANSACTION, format!("cannot execute {what} in a read-only transaction")));
        }
        match stmt {
            Statement::Execute { name, args } => return self.execute_prepared(name, args),
            Statement::DeclareCursor(d) => return self.declare_cursor(d),
            Statement::Explain(e) => return self.explain(e, param_types, params),
            Statement::Discard(k) => return self.discard(*k),
            Statement::Copy(c) => return self.copy(c),
            Statement::Update(u) if objects::is_pg_settings(&u.table) => return self.update_pg_settings(u),
            _ => {}
        }
        // Every path below shares this statement state; if it fails (including the early
        // returns inside the inner function, e.g. CREATE SCHEMA elements), its notices are
        // delivered before the error.
        let state = StatementState::default();
        state.copy_rows.borrow_mut().clone_from(&self.copy_rows);
        let result = self.run_in_txn_once_state(stmt, param_types, params, &state);
        if result.is_err() {
            self.pending_notices.extend(state.notices.take());
        }
        result
    }

    fn run_in_txn_once_state(
        &mut self,
        stmt: &Statement,
        param_types: &[Type],
        params: &[Value],
        state: &StatementState,
    ) -> SqlResult<QueryResult> {
        let env = self.env();
        let user = self.user.clone();
        let txn = self.txn.as_mut().ok_or_else(|| SqlError::internal("no transaction"))?;
        txn.set_now(self.clock.now_micros());
        txn.begin_statement()?;
        txn.begin_restartable();
        // Temporary objects live in the session's pg_temp_N schema, created on first use.
        let stmt = &*crate::temp_schema::place(stmt, txn, &user)?;
        match stmt {
            Statement::CreateSchema(cs) => {
                crate::ownership::check_ddl(stmt, txn.catalog(), &env)?;
                let before = txn.catalog().clone();
                let result = create_schema(cs, txn, &env, state)?;
                crate::object_locks::after(&before, txn)?;
                crate::ddl_claims::claim_changes(&before, txn)?;
                return Ok(result);
            }
            Statement::AlterSchema { name, rename_to } => {
                crate::ownership::check_ddl(stmt, txn.catalog(), &env)?;
                let before = txn.catalog().clone();
                crate::ddl_claims::lock_objects(stmt, &before, txn)?;
                let Some(new) = rename_to else { return Ok(QueryResult { tag: "ALTER SCHEMA".into(), ..Default::default() }) };
                let result = crate::ddl::alter_schema(name, new, txn)?;
                crate::object_locks::after(&before, txn)?;
                crate::ddl_claims::claim_changes(&before, txn)?;
                return Ok(result);
            }
            _ => {}
        }
        let mut catalog = txn.catalog().clone();
        catalog.set_names_in_flight(crate::ddl_claims::relations_in_flight(txn, &catalog));
        let catalog = Arc::new(catalog);
        // A plain view's query is only analyzed, not planned: lock_levels locks what it reads.
        // A custom plan prunes partitions with the bound values before it locks them; a
        // generic plan locks every partition it may scan (PostgreSQL 18 `AcquireExecutorLocks`).
        let generic = self.generic_plan || env.setting("plan_cache_mode").is_some_and(|m| m.eq_ignore_ascii_case("force_generic_plan"));
        let bound = if generic { &[][..] } else { params };
        let mut binder = match stmt {
            Statement::CreateView(cv) if !cv.materialized => Binder::new(&catalog, param_types),
            _ => Binder::new(&catalog, param_types)
                .with_locker(txn.locker())
                .with_bound_params(bound)
                .with_pruning(env.setting("enable_partition_pruning").is_none_or(|v| v != "off")),
        };
        binder.checks_constants = matches!(stmt, Statement::CreateView(_));
        binder.set_rls(crate::rls::RlsUser::from_env(&catalog, &env));
        let top = Level::new(Scope::default());
        let ctx = Ctx::new(&top);
        crate::roles::check_statement(stmt, &catalog, &env, param_types)?;
        // Waiting for a lock a concurrent DDL holds restarts the statement on what it committed.
        crate::ddl_claims::lock_before(stmt, &catalog, txn, &env)?;
        if let Some(analyzing) = &mut self.analyzing {
            analyzing.plan(&catalog, (txn, &env), stmt, param_types, params);
        }
        let result = crate::detail_privileges::as_viewer(&catalog, &env, stmt, || {
            crate::statement::exec_statement(stmt, &binder, &ctx, txn, params, &env, state)
        });
        self.keep_on_error = result.is_err() && state.keep_on_error.get();
        let result = result?;
        crate::ddl_claims::lock_created(stmt, &catalog, txn)?;
        // New objects: their owner and default privileges.
        crate::roles::record_new_relation(stmt, &catalog, txn, &env);
        record_new_owner(stmt, &catalog, txn, &env);
        crate::ddl_claims::claim_changes(&catalog, txn)?;
        if let Statement::CreateTable(ct) = stmt
            && ct.options.on_commit != ir::OnCommit::PreserveRows
            && let Ok(Some(Relation::Table(t))) = txn.catalog().lookup_relation(&ct.name)
        {
            self.on_commit.push((t.oid, ct.options.on_commit));
        }
        if !env.pending_tables.is_empty()
            && let Some(txn) = self.txn.as_ref()
        {
            crate::triggers::check_pending_kept(&env.pending_tables, &catalog, txn.catalog())?;
        }
        let mut result = result;
        result.notices.extend(state.notices.take());
        let reported = self.absorb(state);
        result.changed_settings.extend(reported);
        Ok(result)
    }

    /// Takes over what a statement, or a deferred trigger, left for the session: sequence
    /// values, notifications, deferred work and settings. The reported settings it changed.
    fn absorb(&mut self, state: &StatementState) -> Vec<(String, String)> {
        // Sequence values produced by this statement become visible to currval/lastval.
        let produced = state.currval.borrow();
        for (oid, v) in produced.iter() {
            self.currval.insert(*oid, *v);
            self.lastval = Some(*v);
        }
        drop(produced);
        for (channel, payload) in state.notifies.take() {
            self.queue_notification(channel, payload);
        }
        for d in state.deferred.take() {
            // One check covers all the rows of its table; each event is its own.
            match d {
                Deferred::Check { table, constraint, stored } => {
                    crate::triggers::queue_check(&mut self.pending, table, constraint, stored);
                }
                event => self.pending.push(event),
            }
        }
        let pending = state.settings.take();
        if pending.is_empty() {
            return Vec::new();
        }
        let autocommit = self.status == TxStatus::Idle && !self.implicit_block;
        self.apply_pending_settings(pending, autocommit)
    }

    /// The tables of the queued trigger events.
    fn pending_tables(&self) -> HashSet<Oid> {
        self.pending
            .iter()
            .filter_map(|d| match d {
                Deferred::Trigger(e) => Some(e.table),
                Deferred::Check { .. } | Deferred::Referenced(_) => None,
            })
            .collect()
    }

    /// The command a READ ONLY transaction may not run (writes to temporary tables are allowed).
    fn read_only_violation(&self, stmt: &Statement) -> Option<&'static str> {
        read_only_violation(stmt, &self.catalog_snapshot(), self.temp_schema.as_deref())
    }

    /// Drops the session's temporary objects (at disconnect), and what permanent objects have of them. For those it
    /// waits until the transactions that have them locked end, as Postgres does, but only for [`END_LOCK_WAIT`].
    pub fn drop_temp_objects(&mut self) {
        let Some(temp) = self.temp_schema.clone() else { return };
        if self.db.current().catalog.schema(&temp).is_none() {
            return;
        }
        self.txn = None;
        let _ctx = pgmem_types::context::enter(self.format_context());
        let env = self.env();
        let limits = WaitLimits {
            can_wait: self.can_wait,
            statement_deadline: Some(Instant::now() + END_LOCK_WAIT),
            interruptible: false,
            ..WaitLimits::default()
        };
        // It isn't idle: a request to end it must not release the locks it takes now.
        self.db.session_ends(self.backend_pid);
        // The commit fails if another session changes a permanent object that goes along at the same time.
        // If the locks don't come, it goes on without them.
        const ATTEMPTS: usize = 5;
        let dropped =
            [true, false].into_iter().any(|locked| (0..ATTEMPTS).any(|_| self.drop_temp_schema(&temp, &env, limits, locked).is_ok()));
        if !dropped {
            self.drop_only_temp_schema(&temp);
        }
        self.db.statement_ended(self.backend_pid);
    }

    /// Drops the temporary schema `temp` and what uses it, in a transaction of its own; `locked`: with the locks
    /// of `DROP SCHEMA ... CASCADE`.
    fn drop_temp_schema(&self, temp: &str, env: &SessionEnv, limits: WaitLimits, locked: bool) -> SqlResult<()> {
        let mut txn = self.db.begin(Isolation::ReadCommitted);
        txn.set_backend_pid(self.backend_pid);
        txn.set_wait_limits(limits);
        txn.begin_statement()?;
        if locked {
            txn.begin_restartable();
            while let Err(e) = crate::temp_schema::lock_with_users(temp, &txn, env) {
                if e.code != code::STATEMENT_RESTART || !txn.undo_statement() {
                    return Err(e);
                }
                // It has the lock now, and looks again at what there is to drop.
                txn.take_lock_restart();
                txn.begin_statement()?;
                txn.begin_restartable();
            }
        }
        crate::temp_schema::drop_with_users(temp, &mut txn, env, &StatementState::default())?;
        txn.commit()
    }

    /// At least the temporary objects go.
    fn drop_only_temp_schema(&self, temp: &str) {
        let mut txn = self.db.begin(Isolation::ReadCommitted);
        if txn.begin_statement().is_err() {
            return;
        }
        crate::ddl::drop_schema_contents(&mut txn, temp);
        txn.catalog_mut().drop_schema(temp);
        let _ = txn.commit();
    }

    fn transaction(&mut self, t: &TransactionStmt) -> SqlResult<QueryResult> {
        let tag = |s: &str| QueryResult { tag: s.to_owned(), ..Default::default() };
        let warning = |msg: &str, c: &'static str| Notice { severity: "WARNING", code: c, message: msg.to_owned() };
        match t {
            TransactionStmt::Begin(modes) => {
                if self.txn.is_some() && !self.implicit_block && !self.pipeline {
                    let mut r = tag("BEGIN");
                    r.notices.push(warning("there is already a transaction in progress", code::ACTIVE_SQL_TRANSACTION));
                    return Ok(r);
                }
                self.ensure_txn();
                if let Some(ro) = modes.read_only {
                    self.set_read_only(ro);
                }
                if let Some(level) = modes.isolation {
                    self.set_isolation(level)?;
                }
                if let Some(deferrable) = modes.deferrable {
                    self.set_deferrable(deferrable)?;
                }
                // Only now: a refused mode fails the implicit transaction, which its batch or Sync rolls back.
                self.implicit_block = false;
                self.pipeline = false;
                self.status = TxStatus::InBlock;
                Ok(tag("BEGIN"))
            }
            TransactionStmt::Commit { chain } => self.end_block(true, *chain),
            TransactionStmt::Rollback { chain } => self.end_block(false, *chain),
            TransactionStmt::Savepoint(name) => {
                if self.status == TxStatus::Failed {
                    return Err(SqlError::new(
                        code::IN_FAILED_SQL_TRANSACTION,
                        "current transaction is aborted, commands ignored until end of transaction block",
                    ));
                }
                let txn =
                    self.txn.as_mut().filter(|_| self.status == TxStatus::InBlock).ok_or_else(|| {
                        SqlError::new(code::NO_ACTIVE_SQL_TRANSACTION, "SAVEPOINT can only be used in transaction blocks")
                    })?;
                txn.savepoint(name);
                self.setting_marks.push(Mark {
                    name: name.clone(),
                    settings: self.setting_undo.len(),
                    listens: self.pending_listen.len(),
                    notifies: self.pending_notify.len(),
                    read_only: self.txn_read_only,
                    pending: self.pending.clone(),
                    constraint_modes: self.constraint_modes.clone(),
                });
                Ok(tag("SAVEPOINT"))
            }
            TransactionStmt::Release(name) => {
                if self.status == TxStatus::Failed {
                    return Err(SqlError::new(
                        code::IN_FAILED_SQL_TRANSACTION,
                        "current transaction is aborted, commands ignored until end of transaction block",
                    ));
                }
                let txn = self.txn.as_mut().filter(|_| self.status != TxStatus::Idle).ok_or_else(|| {
                    SqlError::new(code::NO_ACTIVE_SQL_TRANSACTION, "RELEASE SAVEPOINT can only be used in transaction blocks")
                })?;
                txn.release(name)?;
                if let Some(i) = self.setting_marks.iter().rposition(|m| m.name == *name) {
                    let read_only = self.setting_marks[i].read_only;
                    self.setting_marks.truncate(i);
                    self.set_read_only(read_only);
                }
                Ok(tag("RELEASE"))
            }
            TransactionStmt::RollbackTo(name) => {
                let txn = self.txn.as_mut().filter(|_| self.status != TxStatus::Idle).ok_or_else(|| {
                    SqlError::new(code::NO_ACTIVE_SQL_TRANSACTION, "ROLLBACK TO SAVEPOINT can only be used in transaction blocks")
                })?;
                txn.rollback_to(name)?;
                self.status = TxStatus::InBlock;
                if let Some(i) = self.setting_marks.iter().rposition(|m| m.name == *name) {
                    let (mark, listens, notifies, read_only) = (
                        self.setting_marks[i].settings,
                        self.setting_marks[i].listens,
                        self.setting_marks[i].notifies,
                        self.setting_marks[i].read_only,
                    );
                    self.rollback_objects_to(i, listens, notifies);
                    // What SET CONSTRAINTS ran since the savepoint is owed again.
                    self.pending.clone_from(&self.setting_marks[i].pending);
                    self.constraint_modes.clone_from(&self.setting_marks[i].constraint_modes);
                    self.setting_marks.truncate(i + 1);
                    while self.setting_undo.len() > mark {
                        if let Some(u) = self.setting_undo.pop() {
                            self.restore_setting(&u.name, u.old);
                        }
                    }
                    self.set_read_only(read_only);
                }
                Ok(tag("ROLLBACK"))
            }
            TransactionStmt::SetTransaction(_) | TransactionStmt::SetSessionCharacteristics(_) if self.status == TxStatus::Failed => {
                Err(SqlError::new(
                    code::IN_FAILED_SQL_TRANSACTION,
                    "current transaction is aborted, commands ignored until end of transaction block",
                ))
            }
            TransactionStmt::SetSessionCharacteristics(modes) => {
                let on_off = |on: bool| if on { "on" } else { "off" };
                let values = [
                    ("default_transaction_isolation", modes.isolation.map(ir::IsolationLevel::name)),
                    ("default_transaction_read_only", modes.read_only.map(on_off)),
                    ("default_transaction_deferrable", modes.deferrable.map(on_off)),
                ];
                let mut r = tag("SET");
                for (name, value) in values {
                    if let Some(value) = value {
                        r.changed_settings.extend(self.set(name, &[value.to_owned()], false)?.changed_settings);
                    }
                }
                Ok(r)
            }
            TransactionStmt::SetTransaction(modes) => {
                if self.txn.is_none() && !self.implicit_block {
                    let mut r = tag("SET");
                    r.notices.push(warning("SET TRANSACTION can only be used in transaction blocks", code::NO_ACTIVE_SQL_TRANSACTION));
                    return Ok(r);
                }
                if let Some(level) = modes.isolation {
                    self.set_isolation(level)?;
                }
                if let Some(ro) = modes.read_only {
                    self.check_transaction_read_only(ro)?;
                    self.set_read_only(ro);
                }
                if let Some(deferrable) = modes.deferrable {
                    self.set_deferrable(deferrable)?;
                }
                Ok(tag("SET"))
            }
        }
    }

    /// COMMIT / ROLLBACK [AND [NO] CHAIN]. A chained transaction keeps the characteristics of
    /// the one that ended.
    fn end_block(&mut self, commit: bool, chain: bool) -> SqlResult<QueryResult> {
        let name = if commit { "COMMIT" } else { "ROLLBACK" };
        self.limit_commit_waits();
        let Some(txn) = self.txn.take() else {
            if self.implicit_block && !chain {
                // The next statement of the batch starts another implicit block.
                self.start_transaction_settings();
            }
            if chain {
                return Err(SqlError::new(
                    code::NO_ACTIVE_SQL_TRANSACTION,
                    format!("{name} AND CHAIN can only be used in transaction blocks"),
                ));
            }
            return Ok(QueryResult {
                tag: name.into(),
                notices: vec![Notice {
                    severity: "WARNING",
                    code: code::NO_ACTIVE_SQL_TRANSACTION,
                    message: "there is no transaction in progress".into(),
                }],
                ..Default::default()
            });
        };
        let failed = self.status == TxStatus::Failed;
        let isolation = self.settings.get("transaction_isolation").cloned().unwrap_or_default();
        let read_only = self.txn_read_only;
        let deferrable = self.settings.get("transaction_deferrable").is_some_and(|v| v == "on");
        // What the transaction set with SET LOCAL still holds for the deferred triggers.
        self.txn = Some(txn);
        let owed = if commit && !failed { self.run_owed() } else { Ok(Vec::new()) };
        let Some(txn) = self.txn.take() else { return Err(SqlError::internal("no transaction")) };
        self.status = TxStatus::Idle;
        self.pipeline = false;
        let committed = commit && !failed && owed.is_ok();
        self.end_transaction_settings(committed);
        self.finish_txn(txn, committed)?;
        let changed_settings = owed?;
        let notices = std::mem::take(&mut self.pending_notices);
        // What follows an explicit block in the same simple query is an implicit one.
        self.implicit_block |= self.batch && !chain;
        if chain {
            self.ensure_txn();
            self.status = TxStatus::InBlock;
            // COMMIT AND CHAIN of an aborted transaction starts a default one; ROLLBACK AND
            // CHAIN keeps the characteristics.
            if !(commit && failed) {
                let level = match isolation.as_str() {
                    "repeatable read" => ir::IsolationLevel::RepeatableRead,
                    "serializable" => ir::IsolationLevel::Serializable,
                    "read uncommitted" => ir::IsolationLevel::ReadUncommitted,
                    _ => ir::IsolationLevel::ReadCommitted,
                };
                self.set_isolation(level)?;
                self.set_read_only(read_only);
                self.set_deferrable(deferrable)?;
            }
        }
        Ok(QueryResult { tag: if commit && failed { "ROLLBACK" } else { name }.into(), notices, changed_settings, ..Default::default() })
    }

    /// READ ONLY / READ WRITE for the current transaction.
    fn set_read_only(&mut self, read_only: bool) {
        self.txn_read_only = read_only;
        self.settings.insert("transaction_read_only".into(), if read_only { "on" } else { "off" }.into());
    }

    /// \[NOT\] DEFERRABLE for the current transaction. Only shown: a read-only SERIALIZABLE
    /// transaction never fails here, so there is no safe snapshot to wait for.
    fn set_deferrable(&mut self, deferrable: bool) -> SqlResult<()> {
        if let Some(txn) = self.txn.as_ref() {
            check_deferrable(txn)?;
        }
        self.settings.insert("transaction_deferrable".into(), if deferrable { "on" } else { "off" }.into());
        Ok(())
    }

    /// Postgres' `check_transaction_read_only` for the current transaction.
    fn check_transaction_read_only(&self, read_only: bool) -> SqlResult<()> {
        match self.txn.as_ref() {
            Some(txn) => check_read_only_transition(self.txn_read_only, read_only, txn),
            None => Ok(()),
        }
    }

    fn set_isolation(&mut self, level: ir::IsolationLevel) -> SqlResult<()> {
        let iso = match level {
            ir::IsolationLevel::ReadUncommitted | ir::IsolationLevel::ReadCommitted => Isolation::ReadCommitted,
            ir::IsolationLevel::RepeatableRead => Isolation::RepeatableRead,
            ir::IsolationLevel::Serializable => Isolation::Serializable,
        };
        if let Some(t) = self.txn.as_mut() {
            t.set_isolation(iso)?;
        }
        self.settings.insert("transaction_isolation".into(), level.name().into());
        Ok(())
    }

    /// The stored value of a setting: set in the session, else its default.
    pub fn setting_value(&self, name: &str) -> Option<String> {
        let mut key = name.to_ascii_lowercase();
        // Outside a transaction, the characteristics are those the next one starts with.
        if self.txn.is_none()
            && !self.implicit_block
            && !self.pipeline
            && let Some((_, default)) = TRANSACTION_SETTINGS.iter().find(|(name, _)| *name == key)
        {
            key = (*default).to_owned();
        }
        self.settings.get(&key).cloned().or_else(|| crate::settings::lookup(&key).and_then(|d| d.boot).map(str::to_owned))
    }

    /// Inside a transaction block (explicit, or a multi-statement simple query).
    fn in_block(&self) -> bool {
        self.implicit_block || (self.txn.is_some() && self.status != TxStatus::Idle)
    }

    fn restore_setting(&mut self, name: &str, old: Option<String>) {
        match old {
            Some(v) => {
                self.settings.insert(name.to_owned(), v);
            }
            // A custom placeholder outlives the transaction that created it, as empty.
            None if crate::settings::is_custom(name) => {
                self.settings.insert(name.to_owned(), String::new());
            }
            None => {
                self.settings.remove(name);
            }
        }
        if name == "default_transaction_isolation" {
            self.default_isolation = isolation_of(self.settings.get(name).map_or("read committed", String::as_str));
        }
    }

    /// Records a change for transaction / savepoint undo, then applies it.
    fn store_setting(&mut self, name: &str, value: String, local: bool) {
        if self.in_block() {
            let old = self.settings.get(name).cloned();
            self.setting_undo.push(SettingUndo { name: name.to_owned(), old, local });
        }
        self.settings.insert(name.to_owned(), value);
    }

    /// Validates `value` for setting `name` (lower case): the stored form.
    pub fn validate_setting(&self, name: &str, raw: &str) -> SqlResult<String> {
        validate_setting(name, raw, self.setting_value(name).as_deref())
    }

    /// Applies `set_config` calls made by a statement.
    fn apply_pending_settings(&mut self, pending: Vec<(String, String, bool)>, autocommit: bool) -> Vec<(String, String)> {
        let mut reported = Vec::new();
        for (name, value, local) in pending {
            if local && autocommit {
                // SET LOCAL semantics: gone with the statement's own transaction.
                if crate::settings::is_custom(&name) && !self.settings.contains_key(&name) {
                    self.settings.insert(name, String::new());
                }
                continue;
            }
            if name == "default_transaction_isolation" {
                self.default_isolation = isolation_of(&value);
            }
            if name == "transaction_read_only" && self.txn.is_some() {
                self.txn_read_only = value == "on";
            }
            self.store_setting(&name, value, local);
            if is_reported(&name) {
                reported.push((setting_display_name(&name).to_owned(), self.show_value(&name)));
            }
        }
        reported
    }
}

/// Validates `raw` for setting `name` (lower case) given its current value: the stored form.
pub fn validate_setting(name: &str, raw: &str, current: Option<&str>) -> SqlResult<String> {
    if crate::settings::is_custom(name) && crate::settings::lookup(name).is_none() {
        return Ok(raw.to_owned());
    }
    let def = crate::settings::lookup(name).ok_or_else(|| crate::settings::unrecognized(name))?;
    crate::settings::check_settable(def)?;
    match name {
        "timezone" => timezone_setting(raw),
        "client_encoding" => crate::settings::client_encoding(raw),
        "search_path" if !crate::settings::is_identifier_list(raw) => {
            Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"search_path\": \"{raw}\""))
                .with_detail("List syntax is invalid."))
        }
        "application_name" => Ok(raw.chars().filter(|c| (' '..='~').contains(c)).take(63).collect()),
        _ => crate::settings::normalize(def, raw, current),
    }
}

impl Session {
    fn set(&mut self, name: &str, value: &[String], local: bool) -> SqlResult<QueryResult> {
        let name = name.to_ascii_lowercase();
        let name = match name.as_str() {
            "names" => "client_encoding".to_owned(),
            "time zone" => "timezone".to_owned(),
            "session characteristics as transaction isolation level" => "default_transaction_isolation".to_owned(),
            _ => name,
        };
        let flat = crate::settings::flatten_values(&name, value)?;
        if name == "role" || name == "session_authorization" {
            let target = flat;
            let catalog = self.catalog_snapshot();
            let env = self.env();
            if name == "role" {
                // SET role TO DEFAULT is RESET ROLE.
                let role = if target == "default" { self.default_role() } else { target };
                crate::roles::check_set_role(&catalog, &env, &role)?;
                self.store_setting("role", role, local);
            } else {
                if !target.eq_ignore_ascii_case("default") && !crate::roles::role_exists(&catalog, &env, &target) {
                    return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("role \"{target}\" does not exist")));
                }
                // The session user's own authorization brings back the role the session started with.
                let role = if target.eq_ignore_ascii_case("default") { self.default_role() } else { "none".to_owned() };
                self.store_setting("role", role, local);
            }
            return Ok(QueryResult { tag: "SET".into(), ..Default::default() });
        }
        self.check_set_privilege(&name)?;
        let is_default = value.len() == 1 && value[0].eq_ignore_ascii_case("default");
        if is_default {
            match crate::settings::lookup(&name) {
                Some(def) => {
                    crate::settings::check_settable(def)?;
                    crate::settings::check_resettable(def)?;
                }
                None if crate::settings::is_custom(&name) => {}
                None => return Err(crate::settings::unrecognized(&name)),
            }
        }
        if name == "transaction_isolation" {
            let level = match flat.to_ascii_lowercase().as_str() {
                "repeatable read" => ir::IsolationLevel::RepeatableRead,
                "serializable" => ir::IsolationLevel::Serializable,
                "read uncommitted" => ir::IsolationLevel::ReadUncommitted,
                "read committed" => ir::IsolationLevel::ReadCommitted,
                other => {
                    return Err(SqlError::new(
                        code::INVALID_PARAMETER_VALUE,
                        format!("invalid value for parameter \"transaction_isolation\": \"{other}\""),
                    ));
                }
            };
            self.set_isolation(level)?;
            return Ok(QueryResult { tag: "SET".into(), ..Default::default() });
        }
        if local && !self.in_block() {
            // Validated anyway, then ignored outside a transaction block.
            if !is_default {
                self.validate_setting(&name, &flat)?;
            }
            return Ok(QueryResult {
                tag: "SET".into(),
                notices: vec![Notice {
                    severity: "WARNING",
                    code: code::NO_ACTIVE_SQL_TRANSACTION,
                    message: "SET LOCAL can only be used in transaction blocks".into(),
                }],
                ..Default::default()
            });
        }
        let stored =
            if is_default { reset_value(&self.session_defaults, &name).unwrap_or_default() } else { self.validate_setting(&name, &flat)? };
        if name == "default_transaction_isolation" {
            self.default_isolation = isolation_of(&stored);
        }
        if name == "transaction_read_only" {
            let read_only = stored == "on";
            self.check_transaction_read_only(read_only)?;
            if self.txn.is_some() {
                self.txn_read_only = read_only;
            }
        }
        if name == "transaction_deferrable"
            && let Some(txn) = self.txn.as_ref()
        {
            check_deferrable(txn)?;
        }
        self.store_setting(&name, stored.clone(), local);
        let reported =
            if is_reported(&name) { vec![(setting_display_name(&name).to_owned(), self.show_value(&name))] } else { Default::default() };
        Ok(QueryResult { tag: "SET".into(), changed_settings: reported, ..Default::default() })
    }

    /// The role RESET ROLE restores: the one stored for the user or database, or given at
    /// startup, else none.
    fn default_role(&self) -> String {
        reset_value(&self.session_defaults, "role").unwrap_or_default()
    }

    /// Refuses a superuser-only parameter to a role that may not set it.
    fn check_set_privilege(&self, name: &str) -> SqlResult<()> {
        match crate::settings::lookup(name) {
            Some(def) if def.context == "superuser" => crate::roles::check_set_parameter(&self.catalog_snapshot(), &self.env(), def),
            _ => Ok(()),
        }
    }

    /// A setting as SHOW prints it.
    pub fn show_value(&self, name: &str) -> String {
        crate::settings::show(crate::settings::lookup(name), &self.setting_value(name).unwrap_or_default())
    }

    fn reset(&mut self, name: Option<&str>) -> SqlResult<QueryResult> {
        let mut defaults = default_settings();
        defaults.extend(self.session_defaults.iter().map(|(k, (v, _))| (k.clone(), v.clone())));
        match name {
            None => {
                let keys: Vec<String> = self.settings.keys().cloned().collect();
                for k in keys {
                    let resettable = crate::settings::lookup(&k)
                        .is_none_or(|d| crate::settings::check_settable(d).is_ok() && !crate::settings::no_reset(d));
                    if matches!(k.as_str(), "role" | "session_authorization") || !resettable {
                        continue;
                    }
                    let v = defaults.get(&k).cloned();
                    match v {
                        Some(v) => self.store_setting(&k, v, false),
                        None if crate::settings::is_custom(&k) => self.store_setting(&k, String::new(), false),
                        None => {
                            if self.in_block() {
                                let old = self.settings.get(&k).cloned();
                                self.setting_undo.push(SettingUndo { name: k.clone(), old, local: false });
                            }
                            self.settings.remove(&k);
                        }
                    }
                }
                self.default_isolation =
                    isolation_of(defaults.get("default_transaction_isolation").map_or("read committed", String::as_str));
            }
            Some(n) => {
                let n = n.to_ascii_lowercase();
                let n = if n == "time zone" { "timezone".to_owned() } else { n };
                if n == "role" || n == "session_authorization" {
                    // Not in pg_settings; SET ROLE / SESSION AUTHORIZATION state.
                    if n == "session_authorization" {
                        self.settings.insert(n, self.user.clone());
                    }
                    let role = self.default_role();
                    self.store_setting("role", role, false);
                    return Ok(QueryResult { tag: "RESET".into(), ..Default::default() });
                }
                self.check_set_privilege(&n)?;
                match crate::settings::lookup(&n) {
                    Some(def) => {
                        crate::settings::check_settable(def)?;
                        crate::settings::check_resettable(def)?;
                    }
                    None if crate::settings::is_custom(&n) => {}
                    None => return Err(crate::settings::unrecognized(&n)),
                }
                match defaults.get(&n) {
                    Some(v) => self.store_setting(&n, v.clone(), false),
                    None if crate::settings::is_custom(&n) => self.store_setting(&n, String::new(), false),
                    None => {
                        if self.in_block() {
                            let old = self.settings.get(&n).cloned();
                            self.setting_undo.push(SettingUndo { name: n.clone(), old, local: false });
                        }
                        self.settings.remove(&n);
                    }
                }
                if n == "default_transaction_isolation" {
                    self.default_isolation = isolation_of(defaults.get(&n).map_or("read committed", String::as_str));
                }
            }
        }
        Ok(QueryResult { tag: "RESET".into(), ..Default::default() })
    }

    fn show(&self, name: &str) -> SqlResult<QueryResult> {
        let key = show_key(name);
        if key == "all" {
            let mut rows = Vec::new();
            for d in crate::settings::defs() {
                let k = d.name.to_ascii_lowercase();
                rows.push(vec![
                    Value::Text(d.name.to_owned()),
                    Value::Text(self.show_value(&k)),
                    d.short_desc.map_or(Value::Null, |s| Value::Text(s.to_owned())),
                ]);
            }
            return Ok(QueryResult {
                columns: vec![OutCol::new("name", Type::Text), OutCol::new("setting", Type::Text), OutCol::new("description", Type::Text)],
                returns_rows: true,
                rows,
                tag: "SHOW".into(),
                ..Default::default()
            });
        }
        let known = crate::settings::lookup(&key).is_some() || self.settings.contains_key(&key);
        if !known {
            return Err(crate::settings::unrecognized(&key));
        }
        let header = crate::settings::lookup(&key).map_or_else(|| key.clone(), |d| d.name.to_owned());
        Ok(QueryResult {
            columns: vec![OutCol::new(&header, Type::Text)],
            returns_rows: true,
            rows: vec![vec![Value::Text(self.show_value(&key))]],
            tag: "SHOW".into(),
            ..Default::default()
        })
    }

    /// Rows of a table, for the `seed` test helper's validation.
    pub fn table_exists(&self, name: &str) -> bool {
        let (schema, table) = name.split_once('.').unwrap_or((pgmem_catalog::PUBLIC_SCHEMA, name));
        matches!(self.db.current().catalog.relation(schema, table), Some(Relation::Table(_)))
    }
}

/// The value `TimeZone` takes from `SET TIME ZONE ...`: an IANA name (canonical spelling), a
/// POSIX-style spec, a number of hours east, an `INTERVAL '...'`, or LOCAL / DEFAULT.
fn timezone_setting(value: &str) -> SqlResult<String> {
    use pgmem_types::zone::Zone;
    let invalid = || SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid value for parameter \"TimeZone\": \"{value}\""));
    let v = value.trim();
    if v.eq_ignore_ascii_case("local") || v.eq_ignore_ascii_case("default") {
        return Ok("UTC".to_owned());
    }
    if let Some((_, rest)) = v.split_at_checked(8).filter(|(word, _)| word.eq_ignore_ascii_case("interval")) {
        // The parser has applied the unit: nothing follows the string.
        let literal = rest.trim_start().strip_prefix('\'').and_then(|r| r.split_once('\'')).filter(|(_, after)| after.is_empty());
        let iv = pgmem_types::datetime::parse_interval(literal.ok_or_else(invalid)?.0)?;
        if iv.months != 0 {
            return Err(invalid().with_detail("Cannot specify months in time zone interval."));
        }
        if iv.days != 0 {
            return Err(invalid().with_detail("Cannot specify days in time zone interval."));
        }
        // PostgreSQL's zones are less than a week from UTC.
        let secs = i32::try_from(iv.micros / 1_000_000).ok().filter(|s| s.abs() < 7 * 24 * 3600);
        let secs = secs.ok_or_else(|| invalid().with_detail("UTC timezone offset is out of range."))?;
        return Ok(Zone::fixed(secs).name);
    }
    if let Ok(hours) = v.parse::<f64>() {
        #[allow(clippy::cast_possible_truncation)]
        let secs = (hours * 3600.0).round() as i32;
        return Ok(Zone::fixed(secs).name);
    }
    Zone::from_setting(v).map(|z| z.name).ok_or_else(invalid)
}

/// The setting a `SHOW` name refers to (`SHOW TIME ZONE` is `timezone`).
fn show_key(name: &str) -> String {
    let key = name.to_ascii_lowercase();
    match key.as_str() {
        "time zone" => "timezone".to_owned(),
        "transaction isolation level" => "transaction_isolation".to_owned(),
        "session authorization" => "session_authorization".to_owned(),
        _ => key,
    }
}

/// The settings that hold the current transaction's characteristics, each with the one it
/// starts from.
const TRANSACTION_SETTINGS: [(&str, &str); 3] = [
    ("transaction_deferrable", "default_transaction_deferrable"),
    ("transaction_isolation", "default_transaction_isolation"),
    ("transaction_read_only", "default_transaction_read_only"),
];

/// One setting change inside a transaction block, for undo.
struct SettingUndo {
    name: String,
    old: Option<String>,
    local: bool,
}

fn isolation_of(v: &str) -> Isolation {
    match v.to_ascii_lowercase().as_str() {
        "repeatable read" => Isolation::RepeatableRead,
        "serializable" => Isolation::Serializable,
        _ => Isolation::ReadCommitted,
    }
}

/// Settings that Postgres reports to clients with ParameterStatus when they change.
pub fn is_reported(name: &str) -> bool {
    matches!(
        name,
        "application_name"
            | "client_encoding"
            | "datestyle"
            | "default_transaction_read_only"
            | "in_hot_standby"
            | "integer_datetimes"
            | "intervalstyle"
            | "is_superuser"
            | "search_path"
            | "server_encoding"
            | "server_version"
            | "session_authorization"
            | "standard_conforming_strings"
            | "timezone"
            | "scram_iterations"
    )
}

fn returning(cols: Vec<OutCol>) -> Option<Vec<OutCol>> {
    if cols.is_empty() { None } else { Some(cols) }
}

#[allow(dead_code)]
fn unused(_: ConstraintKind) {}

/// Whether a pipeline that ran only `stmt` still takes a `VACUUM`: an empty query runs nothing, and after the
/// others PostgreSQL commits at once (`XACT_FLAGS_NEEDIMMEDIATECOMMIT`).
fn leaves_pipeline_unused(stmt: &Statement) -> bool {
    matches!(
        stmt,
        Statement::Empty | Statement::CreateDatabase { .. } | Statement::DropDatabase { .. } | Statement::Discard(ir::DiscardKind::All)
    )
}

/// The command a transaction block refuses (Postgres' `PreventInTransactionBlock`): the
/// `CONCURRENTLY` forms, which commit as they go, and REINDEX of a schema or database.
fn refused_in_block(stmt: &Statement) -> Option<&'static str> {
    use ir::ReindexKind as K;
    match stmt {
        Statement::CreateIndex(ci) if ci.concurrently => Some("CREATE INDEX CONCURRENTLY"),
        Statement::Drop(d) if d.concurrently => Some("DROP INDEX CONCURRENTLY"),
        Statement::Reindex(r) if r.concurrently => Some("REINDEX CONCURRENTLY"),
        Statement::Reindex(r) => match r.kind {
            K::Schema => Some("REINDEX SCHEMA"),
            K::Database => Some("REINDEX DATABASE"),
            K::System => Some("REINDEX SYSTEM"),
            K::Index | K::Table => None,
        },
        _ => None,
    }
}

/// Postgres' `check_transaction_read_only`: only changing a read-only transaction to read-write
/// is refused, inside a subtransaction or at top level after the first snapshot.
pub(crate) fn check_read_only_transition(current: bool, new: bool, txn: &Txn) -> SqlResult<()> {
    if !current || new {
        return Ok(());
    }
    if txn.in_subtransaction() {
        return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "cannot set transaction read-write mode inside a read-only transaction"));
    }
    if txn.has_snapshot() {
        return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "transaction read-write mode must be set before any query"));
    }
    Ok(())
}

/// Postgres' `check_transaction_deferrable`: refused inside a subtransaction and after the first
/// snapshot, also when nothing changes.
pub(crate) fn check_deferrable(txn: &Txn) -> SqlResult<()> {
    let when = if txn.in_subtransaction() {
        "cannot be called within a subtransaction"
    } else if txn.has_snapshot() {
        "must be called before any query"
    } else {
        return Ok(());
    };
    Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, format!("SET TRANSACTION [NOT] DEFERRABLE {when}")))
}

/// The command a READ ONLY transaction may not run: writes to the session's temporary
/// tables (in `temp`) are allowed. Shared by top-level statements and the statements of
/// functions, procedures, DO blocks and triggers.
pub(crate) fn read_only_violation(stmt: &Statement, catalog: &pgmem_catalog::Catalog, temp: Option<&str>) -> Option<&'static str> {
    let is_temp = |name: &ir::ObjectName| {
        temp.is_some() && matches!(catalog.find_relation(name), Ok(Some(Relation::Table(t))) if Some(t.schema.as_str()) == temp)
    };
    let with_writes =
        |with: Option<&ir::With>| with.is_some_and(|w| w.ctes.iter().any(|cte| query_writes_non_temp(&cte.query, catalog, temp)));
    match stmt {
        Statement::Query(q) => write_command_name(stmt)
            .or_else(|| (with_writes(q.with.as_ref()) || set_expr_writes_non_temp(&q.body, catalog, temp)).then_some("SELECT")),
        Statement::Insert(i) if is_temp(&i.table) => with_writes(i.with.as_ref()).then_some("INSERT"),
        Statement::Update(u) if is_temp(&u.table) => with_writes(u.with.as_ref()).then_some("UPDATE"),
        Statement::Delete(d) if is_temp(&d.table) => with_writes(d.with.as_ref()).then_some("DELETE"),
        Statement::Merge(m) if is_temp(&m.table) => with_writes(m.with.as_ref()).then_some("MERGE"),
        Statement::Copy(c) if c.table.as_ref().is_some_and(is_temp) => None,
        _ => write_command_name(stmt),
    }
}

/// Whether `q` writes a non-temporary table through a data-modifying WITH query or a nested set
/// expression.
fn query_writes_non_temp(q: &ir::Query, catalog: &pgmem_catalog::Catalog, temp: Option<&str>) -> bool {
    q.with.as_ref().is_some_and(|w| w.ctes.iter().any(|cte| query_writes_non_temp(&cte.query, catalog, temp)))
        || set_expr_writes_non_temp(&q.body, catalog, temp)
}

fn set_expr_writes_non_temp(expr: &ir::SetExpr, catalog: &pgmem_catalog::Catalog, temp: Option<&str>) -> bool {
    match expr {
        ir::SetExpr::Dml(stmt) => read_only_violation(stmt, catalog, temp).is_some(),
        ir::SetExpr::SetOp { left, right, .. } => {
            set_expr_writes_non_temp(left, catalog, temp) || set_expr_writes_non_temp(right, catalog, temp)
        }
        ir::SetExpr::Query(q) => query_writes_non_temp(q, catalog, temp),
        ir::SetExpr::Select(_) | ir::SetExpr::Values(_) => false,
    }
}

/// The name of a command a non-volatile function may not run (Postgres' `CreateCommandName`
/// of anything but a plain query), if pgmem knows it.
pub(crate) fn command_name(stmt: &Statement) -> Option<&'static str> {
    Some(match stmt {
        Statement::Query(_) => write_command_name(stmt).unwrap_or("SELECT"),
        Statement::Copy(_) => write_command_name(stmt).unwrap_or("COPY"),
        Statement::Set { .. } => "SET",
        Statement::Reset { .. } => "RESET",
        Statement::Show { .. } => "SHOW",
        Statement::Explain(_) => "EXPLAIN",
        Statement::Lock { .. } => "LOCK TABLE",
        Statement::Notify { .. } => "NOTIFY",
        Statement::Listen { .. } => "LISTEN",
        Statement::Unlisten { .. } => "UNLISTEN",
        Statement::Call { .. } => "CALL",
        Statement::Do { .. } => "DO",
        Statement::SetConstraints { .. } => "SET CONSTRAINTS",
        Statement::CreateExtension { .. } => "CREATE EXTENSION",
        Statement::CreateRole { .. } => "CREATE ROLE",
        Statement::AlterRole { .. } | Statement::AlterRoleConfig { is_database: false, .. } => "ALTER ROLE",
        Statement::AlterRoleConfig { is_database: true, .. } => "ALTER DATABASE",
        Statement::DropRole { .. } => "DROP ROLE",
        _ => return write_command_name(stmt),
    })
}

/// The name of a command that modifies data or the catalog (refused in a READ ONLY
/// transaction).
fn write_command_name(stmt: &Statement) -> Option<&'static str> {
    Some(match stmt {
        Statement::Insert(_) => "INSERT",
        Statement::Copy(c) if c.from => "COPY FROM",
        Statement::Update(_) => "UPDATE",
        Statement::Delete(_) => "DELETE",
        Statement::Merge(_) => "MERGE",
        Statement::CreateTable(_) => "CREATE TABLE",
        Statement::CreateView(cv) if cv.materialized => "CREATE MATERIALIZED VIEW",
        Statement::CreateView(_) => "CREATE VIEW",
        Statement::RefreshMatview { .. } => "REFRESH MATERIALIZED VIEW",
        Statement::RenameView { .. } => "ALTER VIEW",
        Statement::RenameIndex { .. } | Statement::AttachIndexPartition { .. } => "ALTER INDEX",
        Statement::AlterRelOptions { object, .. } => crate::reloptions::alter_tag(*object),
        Statement::AlterSequence { .. } => "ALTER SEQUENCE",
        Statement::CreateFunction(cf) if cf.procedure => "CREATE PROCEDURE",
        Statement::CreateFunction(_) => "CREATE FUNCTION",
        Statement::CreateAggregate(_) => "CREATE AGGREGATE",
        Statement::AlterFunction { kind: pgmem_ir::RoutineKind::Aggregate, .. } => "ALTER AGGREGATE",
        Statement::AlterFunction { .. } => "ALTER FUNCTION",
        Statement::DropFunction { kind: pgmem_ir::RoutineKind::Aggregate, .. } => "DROP AGGREGATE",
        Statement::DropFunction { .. } => "DROP FUNCTION",
        Statement::CreateTrigger(_) => "CREATE TRIGGER",
        Statement::DropTrigger { .. } => "DROP TRIGGER",
        Statement::CreatePolicy(_) => "CREATE POLICY",
        Statement::AlterPolicy(_) => "ALTER POLICY",
        Statement::DropPolicy { .. } => "DROP POLICY",
        Statement::RenameTrigger { .. } => "ALTER TRIGGER",
        Statement::AlterExtension { .. } => "ALTER EXTENSION",
        Statement::AlterStatistics { .. } => "ALTER STATISTICS",
        Statement::CreateCast(_) => "CREATE CAST",
        Statement::CreateStatistics(_) => "CREATE STATISTICS",
        Statement::DropCast { .. } => "DROP CAST",
        Statement::DropStatistics { .. } => "DROP STATISTICS",
        Statement::CreateCollation(_) => "CREATE COLLATION",
        Statement::AlterCollation { .. } => "ALTER COLLATION",
        Statement::DropCollation { .. } => "DROP COLLATION",
        Statement::CreateRule(_) => "CREATE RULE",
        Statement::RenameRule { .. } => "ALTER RULE",
        Statement::DropRule { .. } => "DROP RULE",
        Statement::CreateEventTrigger(_) => "CREATE EVENT TRIGGER",
        Statement::AlterEventTrigger { .. } => "ALTER EVENT TRIGGER",
        Statement::DropEventTrigger { .. } => "DROP EVENT TRIGGER",
        Statement::CreateIndex(_) => "CREATE INDEX",
        Statement::CreateSequence(_) => "CREATE SEQUENCE",
        Statement::AlterTable(at) => crate::reloptions::alter_tag(at.object),
        Statement::CreateType(_) => "CREATE TYPE",
        Statement::CreateDomain(_) => "CREATE DOMAIN",
        Statement::AlterType(_) => "ALTER TYPE",
        Statement::AlterDomain(_) => "ALTER DOMAIN",
        Statement::Drop(d) => match d.object_type {
            ir::ObjectType::Table => "DROP TABLE",
            ir::ObjectType::View => "DROP VIEW",
            ir::ObjectType::MaterializedView => "DROP MATERIALIZED VIEW",
            ir::ObjectType::Index => "DROP INDEX",
            ir::ObjectType::Sequence => "DROP SEQUENCE",
            ir::ObjectType::Schema => "DROP SCHEMA",
            ir::ObjectType::Type => "DROP TYPE",
            ir::ObjectType::Domain => "DROP DOMAIN",
            ir::ObjectType::Extension => "DROP EXTENSION",
            ir::ObjectType::Function => "DROP FUNCTION",
        },
        Statement::Truncate(_) => "TRUNCATE TABLE",
        Statement::CreateSchema(_) => "CREATE SCHEMA",
        Statement::AlterSchema { .. } => "ALTER SCHEMA",
        Statement::SetSchema { .. } => "ALTER TABLE",
        Statement::Comment { .. } => "COMMENT",
        Statement::Query(q) => match q.locking.first().map(|l| l.strength) {
            Some(ir::LockStrength::Update) => "SELECT FOR UPDATE",
            Some(ir::LockStrength::NoKeyUpdate) => "SELECT FOR NO KEY UPDATE",
            Some(ir::LockStrength::Share) => "SELECT FOR SHARE",
            Some(ir::LockStrength::KeyShare) => "SELECT FOR KEY SHARE",
            None => return None,
        },
        _ => return None,
    })
}

/// A new type, domain or extension is owned by the role that creates it; types get its default
/// privileges.
pub(crate) fn record_new_owner(stmt: &Statement, before: &pgmem_catalog::Catalog, txn: &mut Txn, env: &SessionEnv) {
    let name = match stmt {
        Statement::CreateType(ct) => &ct.name,
        Statement::CreateDomain(cd) => &cd.name,
        Statement::CreateExtension { .. } => {
            // With CASCADE also those it requires.
            let new = |e: &&pgmem_catalog::ExtensionDef| before.extension(&e.name).is_none_or(|b| b.oid != e.oid);
            let new: Vec<_> = txn.catalog().extensions().filter(new).map(|e| e.oid).collect();
            new.into_iter().for_each(|oid| crate::roles::own_new(txn, env, oid));
            return;
        }
        _ => return,
    };
    if let Ok(Some(t)) = txn.catalog().lookup_type(name)
        && before.types().all(|b| b.oid != t.oid)
    {
        crate::roles::own_new(txn, env, t.oid);
        crate::roles::apply_defaults(txn, env, &pgmem_catalog::GrantObject::Type(t.oid), Some(&t.schema), 'T');
    }
}

/// The elements of a `CREATE SCHEMA` in the order they run, whatever order they are written in, each named in
/// the new `schema` (`transformCreateSchemaStmtElements`). A `GRANT` finds its objects by the search path.
fn schema_elements(cs: &ir::CreateSchema, schema: &str) -> SqlResult<Vec<Statement>> {
    let mut elements = cs.elements.clone();
    for element in &mut elements {
        let name = match element {
            Statement::CreateSequence(cs) => &mut cs.name,
            Statement::CreateTable(ct) => &mut ct.name,
            Statement::CreateView(cv) => &mut cv.name,
            Statement::CreateIndex(ci) => &mut ci.table,
            Statement::CreateTrigger(ct) => &mut ct.table,
            _ => continue,
        };
        if let Some(other) = name.schema().filter(|s| *s != schema) {
            return Err(SqlError::new(
                code::INVALID_SCHEMA_DEFINITION,
                format!("CREATE specifies a schema ({other}) different from the one being created ({schema})"),
            ));
        }
        *name = ir::ObjectName(vec![schema.to_owned(), name.base().to_owned()]);
    }
    elements.sort_by_key(|element| match element {
        Statement::CreateSequence(_) => 0,
        Statement::CreateTable(_) => 1,
        Statement::CreateView(_) => 2,
        Statement::CreateIndex(_) => 3,
        Statement::CreateTrigger(_) => 4,
        Statement::Grant(_) => 5,
        // Not an element in PostgreSQL: a table can use it.
        _ => 0,
    });
    Ok(elements)
}

/// What the elements of a `CREATE SCHEMA` run with: the new `schema`, which `catalog` has, first in the
/// search path, and its owner as the user.
fn schema_element_env(catalog: &Catalog, schema: &str, env: &SessionEnv) -> (pgmem_types::context::Context, SessionEnv) {
    let mut ctx = pgmem_types::context::current();
    let mut env = env.clone();
    if let Some(owner) = catalog.schema(schema).map(|s| s.owner.clone()) {
        env.security_definer = Some(owner.clone());
        ctx.search_path.no_usage = crate::roles::schemas_without_usage(catalog, &env, &owner);
        ctx.search_path.user = owner;
    }
    ctx.search_path.entries.insert(0, schema.to_owned());
    (ctx, env)
}

/// The locks the elements of a `CREATE SCHEMA` take on relations that exist before it runs. A name
/// an earlier element creates hides one of another schema, so it is looked up with a stand-in for it.
fn schema_element_locks(
    elements: &[Statement],
    catalog: &Catalog,
    (schema, owner): (&str, &str),
    env: &SessionEnv,
) -> Vec<(Oid, TableLockMode)> {
    let mut catalog = catalog.clone();
    if elements.is_empty() || catalog.create_schema(SchemaDef { oid: 0, name: schema.to_owned(), owner: owner.to_owned() }).is_err() {
        return Vec::new();
    }
    let (ctx, _) = schema_element_env(&catalog, schema, env);
    let _g = pgmem_types::context::enter(ctx);
    let mut locks = Vec::new();
    for element in elements {
        if matches!(element, Statement::Grant(_)) {
            locks.extend(crate::object_locks::before(element, &catalog));
        }
        locks.extend(crate::lock_levels::ddl_locks(element, &catalog));
        if let Some((schema, name, _)) = crate::lock_levels::created_name(element, &catalog) {
            // A name that is taken fails when the element runs.
            let _ = catalog.create_sequence(SequenceDef::new(schema, name, Type::Int8));
        }
    }
    locks.retain(|(oid, _)| *oid != 0);
    locks
}

/// Runs `CREATE SCHEMA`, as a statement of its own or in a function body. Without `AUTHORIZATION`, the
/// new schema is owned by the current role (`SET ROLE`'s, or the owner of a `SECURITY DEFINER` function),
/// not the session user.
pub(crate) fn create_schema(cs: &ir::CreateSchema, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let owner = match &cs.authorization {
        Some(role) => crate::roles::resolve_role(txn.catalog(), env, role)?,
        None => crate::roles::current_role(env),
    };
    // A schema without a name has its owner's.
    let schema = cs.name.clone().unwrap_or_else(|| owner.clone());
    let elements = schema_elements(cs, &schema);
    // Before the schema exists: from then on a statement that waited cannot start over.
    let locker = txn.locker();
    for (oid, mode) in schema_element_locks(elements.as_deref().unwrap_or_default(), txn.catalog(), (&schema, &owner), env) {
        locker.lock(oid, mode)?;
    }
    create_schema_with_elements(cs.if_not_exists, elements, txn, (schema, owner), env, state)
}

/// `CREATE SCHEMA s CREATE TABLE ... CREATE VIEW ...`: the elements are created by the schema's
/// owner, with the new schema first in the search path, as Postgres does.
fn create_schema_with_elements(
    if_not_exists: bool,
    elements: SqlResult<Vec<Statement>>,
    txn: &mut Txn,
    (schema, owner): (String, String),
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let mut result = crate::ddl::create_schema(schema.clone(), owner, if_not_exists, txn)?;
    if !result.notices.is_empty() {
        return Ok(result);
    }
    crate::roles::apply_defaults(txn, env, &pgmem_catalog::GrantObject::Schema(schema.clone()), None, 'n');
    let (ctx, env) = schema_element_env(txn.catalog(), &schema, env);
    let env = &env;
    let _g = pgmem_types::context::enter(ctx);
    // An element of another schema is reported after what is wrong with the schema itself.
    for element in &elements? {
        if matches!(element, Statement::CreateTable(ct) if ct.temporary) {
            return Err(crate::temp_schema::table_in_permanent_schema());
        }
        let catalog = Arc::new(txn.catalog().clone());
        let mut binder = Binder::new(&catalog, &[]);
        binder.checks_constants = true;
        crate::roles::check_statement(element, &catalog, env, &[])?;
        result.notices.extend(crate::ddl::execute_ddl(element, txn, &binder, env, state)?.notices);
        crate::roles::record_new_relation(element, &catalog, txn, env);
    }
    Ok(result)
}

impl Drop for Session {
    fn drop(&mut self) {
        self.end();
        self.db.session_ended(self.backend_pid);
    }
}
