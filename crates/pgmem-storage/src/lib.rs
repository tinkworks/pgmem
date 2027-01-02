//! In-memory storage with Postgres-like transaction semantics.
//!
//! The committed database is an immutable [`DbState`] (catalog + table contents) behind an
//! `Arc`; readers clone the `Arc` and never block writers. A [`Txn`] records its effects as a
//! row-level overlay — rows it inserted and row ids it deleted (an UPDATE is a delete plus an
//! insert under a fresh row id, so updated rows move to the end of a sequential scan, as in
//! Postgres) — plus a private copy of the catalog when it runs DDL. COMMIT replays the overlay
//! onto the latest committed state under a short commit lock.
//!
//! Visibility follows the isolation level: READ COMMITTED transactions see the latest
//! committed state at the start of each statement; REPEATABLE READ and SERIALIZABLE keep the
//! rows of the snapshot taken at their first statement, and read them by the newest catalog
//! ([`Txn::read_newest_catalog`]), as Postgres' catalog lookups do at every level. UPDATE, DELETE and `SELECT ... FOR UPDATE` lock
//! the rows they change, waiting for a concurrent holder's transaction to end ([`locks`],
//! [`wait`]). A READ COMMITTED statement that then finds its row version replaced is rerun
//! on a fresh snapshot ([`Txn::undo_statement`]); the stricter levels fail with `40001`.
//! Sequences are non-transactional, as in Postgres.

pub mod activity;
pub mod advisory;
mod idle;
mod lineage;
pub mod locks;
pub mod notify;
pub mod stats;
pub mod wait;

pub use locks::Claim;
pub use notify::{Notification, NotifyHub};
pub use wait::{Ending, WaitLimits};

use pgmem_catalog::{Catalog, FunctionRename, Oid, SchemaRename, SequenceDef, TableDef};
use pgmem_types::{GroupKey, SqlError, SqlResult, Value, code};
use std::borrow::Cow;
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock, PoisonError, RwLock};

pub type RowId = u64;
/// A stored tuple: one value per physical column slot (dropped columns included). Rows written
/// before an ADD COLUMN are shorter; readers pad them with the column's missing value.
pub type Row = Vec<Value>;

type DatabaseRegistry = Arc<RwLock<HashMap<String, (u32, Arc<Database>)>>>;
type ExprIndexKeys = HashMap<RowId, Option<Vec<GroupKey>>>;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DatabaseExists;

/// A table's committed rows, with the hash indexes built over them so far.
#[derive(Debug, Default)]
pub struct TableData {
    rows: BTreeMap<RowId, Row>,
    /// Built on first lookup and kept current by every change, so one lookup per statement
    /// costs O(1) however many rows the table holds.
    indexes: Mutex<KeyIndexes>,
    /// Moves with every change to the rows.
    version: u64,
    /// The version that last replaced all rows ([`Txn::rewrite`], [`Txn::truncate`]), except by equal
    /// ones ([`Txn::relabel`]).
    rewritten: u64,
}

impl Clone for TableData {
    fn clone(&self) -> TableData {
        // Indexes are derived data: rebuilt lazily on first lookup instead of deep-copied.
        TableData { rows: self.rows.clone(), indexes: Mutex::default(), version: self.version, rewritten: self.rewritten }
    }
}

impl TableData {
    fn insert_row(&mut self, id: RowId, row: Row) {
        self.indexes.get_mut().unwrap_or_else(PoisonError::into_inner).add(id, &row);
        self.rows.insert(id, row);
        self.version += 1;
    }

    fn remove_row(&mut self, id: RowId) -> Option<Row> {
        let row = self.rows.remove(&id)?;
        self.version += 1;
        self.indexes.get_mut().unwrap_or_else(PoisonError::into_inner).remove(id, &row);
        Some(row)
    }

    fn clear(&mut self) {
        self.rows.clear();
        self.version += 1;
        self.indexes.get_mut().unwrap_or_else(PoisonError::into_inner).0.clear();
    }

    /// Ids of the rows whose `spec` columns hold `key`.
    fn lookup(&self, spec: &IndexSpec, key: &[GroupKey]) -> Vec<RowId> {
        lock(&self.indexes).lookup(spec, key, &self.rows)
    }
}

/// The key of an index lookup: values compared by [`pgmem_types::row_key`].
type IndexKey = Vec<GroupKey>;

/// What a hash index covers: column slots, and the values rows written before a column was
/// added read back as (part of the identity, so an index is never shared between catalogs
/// that disagree about them).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct IndexSpec {
    cols: Vec<usize>,
    missing: Vec<GroupKey>,
    /// The places in `cols` of columns whose trailing spaces do not count (`character(n)`).
    padded: Vec<usize>,
}

impl IndexSpec {
    fn new(def: &TableDef, cols: &[usize]) -> IndexSpec {
        let missing = cols.iter().map(|c| def.columns.get(*c).map_or(GroupKey::Null, |col| col.missing.group_key())).collect();
        let is_padded = |c: &usize| def.columns.get(*c).is_some_and(|col| col.ty.is_padded());
        let padded = (0..cols.len()).filter(|i| is_padded(&cols[*i])).collect();
        IndexSpec { cols: cols.to_vec(), missing, padded }
    }

    fn key(&self, row: &Row) -> IndexKey {
        let mut key: IndexKey =
            self.cols.iter().zip(&self.missing).map(|(c, m)| row.get(*c).map_or_else(|| m.clone(), Value::group_key)).collect();
        for &i in &self.padded {
            key[i] = std::mem::replace(&mut key[i], GroupKey::Null).without_padding();
        }
        key
    }

    /// The key of rows that hold `values` in the columns.
    fn key_of(&self, values: &[Value]) -> IndexKey {
        pgmem_types::row_key(values, &self.padded)
    }
}

/// Hash indexes over one row set: spec → key → row ids.
#[derive(Clone, Debug, Default)]
struct KeyIndexes(HashMap<IndexSpec, HashMap<IndexKey, BTreeSet<RowId>>>);

impl KeyIndexes {
    fn add(&mut self, id: RowId, row: &Row) {
        for (spec, map) in &mut self.0 {
            map.entry(spec.key(row)).or_default().insert(id);
        }
    }

    fn remove(&mut self, id: RowId, row: &Row) {
        for (spec, map) in &mut self.0 {
            let key = spec.key(row);
            if let Some(ids) = map.get_mut(&key) {
                ids.remove(&id);
                if ids.is_empty() {
                    map.remove(&key);
                }
            }
        }
    }

    /// Ids of the rows of `rows` whose `spec` columns hold `key`, building the index first.
    fn lookup(&mut self, spec: &IndexSpec, key: &[GroupKey], rows: &BTreeMap<RowId, Row>) -> Vec<RowId> {
        let map = self.0.entry(spec.clone()).or_insert_with(|| {
            let mut map: HashMap<IndexKey, BTreeSet<RowId>> = HashMap::new();
            for (id, row) in rows {
                map.entry(spec.key(row)).or_default().insert(*id);
            }
            map
        });
        map.get(key).map(|ids| ids.iter().copied().collect()).unwrap_or_default()
    }
}

/// A committed database version.
#[derive(Clone, Debug, Default)]
pub struct DbState {
    pub catalog: Arc<Catalog>,
    pub tables: HashMap<Oid, Arc<TableData>>,
    /// Bumped on every committed catalog change; used to detect concurrent DDL.
    pub catalog_version: u64,
    /// The rows later commits replaced without changing their keys.
    later: lineage::Lineage,
    /// `pg_class.relfilenode` of the relations stored anew since they were created. Another one's is its OID.
    filenodes: HashMap<Oid, Oid>,
}

impl DbState {
    /// A number that moves when a commit changes the rows of `table`.
    pub fn version_of(&self, table: Oid) -> u64 {
        self.tables.get(&table).map_or(0, |d| d.version)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum Isolation {
    #[default]
    ReadCommitted,
    RepeatableRead,
    Serializable,
}

impl Isolation {
    pub fn name(self) -> &'static str {
        match self {
            Isolation::ReadCommitted => "read committed",
            Isolation::RepeatableRead => "repeatable read",
            Isolation::Serializable => "serializable",
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct SeqState {
    /// `last_value`: the last value handed out, or the next one when not `called`.
    value: i64,
    /// `is_called`.
    called: bool,
    /// `log_cnt`: how many more values the last WAL record of the sequence covers.
    log: i64,
}

/// How many values `nextval` logs ahead (`SEQ_LOG_VALS`).
const SEQ_LOG_VALS: i64 = 32;

impl SeqState {
    /// A sequence whose next value is `value`.
    fn starting_at(value: i64) -> SeqState {
        SeqState { value, called: false, log: 0 }
    }
}

/// `log_cnt` once `nextval` has moved `seq` from `before` to `value`. pgmem writes no WAL and has
/// no checkpoints, after which Postgres logs early.
fn log_count(seq: &SequenceDef, before: SeqState, value: i64) -> i64 {
    if before.called && before.log > 0 {
        return before.log - 1;
    }
    // The values left, up to the limit (a cycle is logged when it starts over).
    let limit = if seq.increment > 0 { seq.max } else { seq.min };
    let left = (i128::from(limit) - i128::from(value)) / i128::from(seq.increment);
    i64::try_from(left).unwrap_or(SEQ_LOG_VALS).min(SEQ_LOG_VALS)
}

/// The first backend pid handed out (Postgres pids are never small).
const FIRST_BACKEND_PID: i32 = 10_000;

/// The shared database. One per pgmem server.
#[derive(Debug)]
pub struct Database {
    databases: DatabaseRegistry,
    next_database_oid: Arc<AtomicU32>,
    /// See [`Database::refuse_file_access`]. Shared, like the registry, by the databases of one server.
    files_refused: Arc<AtomicBool>,
    dropped: AtomicBool,
    state: RwLock<Arc<DbState>>,
    commit_lock: Mutex<()>,
    expr_keys: Mutex<HashMap<(Oid, u64), ExprIndexKeys>>,
    next_row_id: AtomicU64,
    sequences: Mutex<HashMap<Oid, SeqState>>,
    notify: notify::NotifyHub,
    advisory: advisory::AdvisoryLocks,
    activity: activity::Activity,
    stats: stats::TableStats,
    /// See [`Database::superuser_logins`].
    superuser_logins: Mutex<Arc<BTreeSet<String>>>,
    locks: Arc<locks::LockTable>,
    /// Who waits for whom, for deadlock detection.
    waits: wait::WaitGraph,
    /// When sessions idle in a transaction end.
    idle: idle::IdleTimer,
    next_txn_id: AtomicU64,
    /// Bumped by every commit that wrote something.
    commit_seq: AtomicU64,
    /// Read / write sets of SERIALIZABLE transactions, for write-skew detection.
    ssi: Mutex<Ssi>,
    /// Backend process ids handed to sessions (wire connections and embedded sessions).
    next_backend_pid: AtomicI32,
    /// See [`Database::set_definition_check`].
    definition_check: OnceLock<DefinitionCheck>,
    /// See [`Database::set_schema_rename`].
    schema_rename: OnceLock<SchemaRename>,
    /// See [`Database::set_function_rename`].
    function_rename: OnceLock<FunctionRename>,
    /// See [`Database::set_type_names`].
    type_names: OnceLock<TypeNames>,
    /// See [`Database::set_function_pins`].
    function_pins: OnceLock<FunctionPins>,
    /// See [`Database::set_row_reshape`].
    row_reshape: OnceLock<RowReshape>,
}

/// Whether what `side` defined since `base` is as valid in `merged`: `(base, side, merged)`.
pub type DefinitionCheck = fn(&Catalog, &Catalog, &Catalog) -> bool;

/// `(base, ours, theirs)`, each with the names the other side gave to enum labels, attributes and columns of row
/// types, or None if there are none to give.
pub type TypeNames = fn(&Catalog, &Catalog, &Catalog) -> Option<[Catalog; 3]>;

/// `(base, side, other)`: `side` with its stored calls noted as calls of the functions they have there, where one
/// that `other` added since `base` could take them over, or None if there are none to note.
pub type FunctionPins = fn(&Catalog, &Catalog, &Catalog) -> Option<Catalog>;

/// How rows of a table stored under the first catalog become ones of the second, if a composite or row
/// type in one of its columns has other fields there.
pub type RowReshape = fn(&Catalog, &Catalog, &TableDef) -> Option<ReshapeRow>;

/// Changes one row ([`RowReshape`]).
pub type ReshapeRow = Box<dyn Fn(&mut Row)>;

/// Serializable transactions in flight (by id: the commit sequence their snapshot saw) and
/// the ones that committed since the oldest of them started.
#[derive(Debug, Default)]
struct Ssi {
    active: HashMap<u64, u64>,
    committed: Vec<SsiRecord>,
}

#[derive(Debug)]
struct SsiRecord {
    seq: u64,
    reads: BTreeSet<Oid>,
    writes: BTreeSet<Oid>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Default for Database {
    fn default() -> Self {
        Database::new()
    }
}

impl Database {
    pub fn new() -> Database {
        Self::new_with_registry(Arc::new(RwLock::new(HashMap::new())), Arc::new(AtomicU32::new(6)), Arc::default())
    }

    fn new_with_registry(databases: DatabaseRegistry, next_database_oid: Arc<AtomicU32>, files_refused: Arc<AtomicBool>) -> Database {
        let locks = Arc::new(locks::LockTable::default());
        let waits = wait::WaitGraph::default();
        // A deadlock check that reorders the relation lock queue wakes its waiters.
        let table_locks = Arc::clone(&locks);
        waits.set_table_waker(Arc::new(move || table_locks.wake_tables()));
        Database {
            databases,
            next_database_oid,
            files_refused,
            dropped: AtomicBool::new(false),
            state: RwLock::new(Arc::new(DbState { catalog: Arc::new(Catalog::new()), ..Default::default() })),
            commit_lock: Mutex::new(()),
            expr_keys: Mutex::new(HashMap::new()),
            next_row_id: AtomicU64::new(1),
            sequences: Mutex::new(HashMap::new()),
            notify: notify::NotifyHub::default(),
            advisory: advisory::AdvisoryLocks::default(),
            activity: activity::Activity::default(),
            stats: stats::TableStats::default(),
            superuser_logins: Mutex::default(),
            locks,
            waits,
            idle: idle::IdleTimer::default(),
            next_txn_id: AtomicU64::new(1),
            commit_seq: AtomicU64::new(0),
            ssi: Mutex::new(Ssi::default()),
            next_backend_pid: AtomicI32::new(FIRST_BACKEND_PID),
            definition_check: OnceLock::new(),
            schema_rename: OnceLock::new(),
            function_rename: OnceLock::new(),
            type_names: OnceLock::new(),
            function_pins: OnceLock::new(),
            row_reshape: OnceLock::new(),
        }
    }

    /// How to tell whether stored expressions survive a merge with another transaction's DDL, which
    /// storage cannot bind itself. The first one set stays.
    pub fn set_definition_check(&self, check: DefinitionCheck) {
        let _ = self.definition_check.set(check);
    }

    /// Sets how a schema is renamed in the catalog of a transaction that goes on next to the rename.
    pub fn set_schema_rename(&self, rename: SchemaRename) {
        let _ = self.schema_rename.set(rename);
    }

    /// Sets how functions are renamed in the catalog of a transaction that goes on next to the rename.
    pub fn set_function_rename(&self, rename: FunctionRename) {
        let _ = self.function_rename.set(rename);
    }

    /// Sets how what a transaction defined follows the labels, attributes and columns another one renamed.
    pub fn set_type_names(&self, names: TypeNames) {
        let _ = self.type_names.set(names);
    }

    /// Sets how stored calls keep their functions when a merge adds overloads.
    pub fn set_function_pins(&self, pins: FunctionPins) {
        let _ = self.function_pins.set(pins);
    }

    /// `ours` and `theirs`, both changed since `base`, each with the pins the other's functions call for.
    fn pin_functions<'a>(&self, base: &Catalog, ours: &'a Catalog, theirs: &'a Catalog) -> [Cow<'a, Catalog>; 2] {
        let pinned = |side: &'a Catalog, other: &Catalog| {
            let pins = self.function_pins.get().and_then(|pins| pins(base, side, other));
            pins.map_or(Cow::Borrowed(side), Cow::Owned)
        };
        [pinned(ours, theirs), pinned(theirs, ours)]
    }

    /// Sets how the rows of an older snapshot are read by the newest catalog.
    pub fn set_row_reshape(&self, reshape: RowReshape) {
        let _ = self.row_reshape.set(reshape);
    }

    /// The names the bootstrap superuser logged in with ([`Txn::set_superuser_login`]), on this database or
    /// the one it was copied from. It has no role in the catalog, so sessions of other roles know its name
    /// only from here.
    pub fn superuser_logins(&self) -> Arc<BTreeSet<String>> {
        Arc::clone(&lock(&self.superuser_logins))
    }

    /// From now on no SQL reads or writes a file of the host, whatever its role, in any database of this
    /// server and in later forks. There is no way back: nothing here or in SQL allows it again.
    pub fn refuse_file_access(&self) {
        self.files_refused.store(true, Ordering::Release);
    }

    /// Whether [`Database::refuse_file_access`] was called.
    pub fn file_access_refused(&self) -> bool {
        self.files_refused.load(Ordering::Acquire)
    }

    /// Registers a database name, allocating a stable server-local OID.
    pub fn register_database(&self, name: impl Into<String>, db: Arc<Database>) -> Result<u32, DatabaseExists> {
        let name = name.into();
        let mut databases = self.databases.write().unwrap_or_else(PoisonError::into_inner);
        if databases.contains_key(&name) {
            return Err(DatabaseExists);
        }
        let oid = if name == "pgmem" { 5 } else { self.next_database_oid.fetch_add(1, Ordering::Relaxed) };
        databases.insert(name, (oid, db));
        Ok(oid)
    }

    pub fn database_by_name(&self, name: &str) -> Option<(u32, Arc<Database>)> {
        self.databases.read().unwrap_or_else(PoisonError::into_inner).get(name).map(|(oid, db)| (*oid, Arc::clone(db)))
    }

    pub fn new_database(&self) -> Arc<Database> {
        Arc::new(Database::new_with_registry(
            Arc::clone(&self.databases),
            Arc::clone(&self.next_database_oid),
            Arc::clone(&self.files_refused),
        ))
    }

    pub fn database_names(&self) -> Vec<(u32, String, bool)> {
        let mut names: Vec<_> = self
            .databases
            .read()
            .unwrap_or_else(PoisonError::into_inner)
            .iter()
            .map(|(name, (oid, _))| (*oid, name.clone(), name.starts_with("template")))
            .collect();
        names.sort_by_key(|(oid, _, _)| *oid);
        names
    }

    pub fn drop_database(&self, name: &str) -> Option<Arc<Database>> {
        let (_, db) = self.databases.write().unwrap_or_else(PoisonError::into_inner).remove(name)?;
        db.dropped.store(true, Ordering::Release);
        for session in db.activity.snapshot() {
            db.end_session(session.pid, Ending::Administrator);
        }
        Some(db)
    }

    pub fn is_dropped(&self) -> bool {
        self.dropped.load(Ordering::Acquire)
    }
    pub fn live_sessions(&self) -> usize {
        self.waits.live_sessions()
    }
    pub fn session_started(&self, pid: i32) {
        self.waits.session_started(pid);
    }
    pub fn session_ended(&self, pid: i32) {
        self.stop_idle_timer(pid);
        self.waits.session_ended(pid);
    }

    /// An independent copy of the committed state: catalog (schemas, tables, views, types,
    /// functions, roles, grants...), table contents and sequence values. Cheap: the committed
    /// state is immutable and shared until either copy writes to it (copy-on-write per
    /// table). Work in transactions that have not committed is not included, nor are session
    /// state, LISTEN registrations, advisory or row locks. The resulting database states and
    /// name registries are independent.
    pub fn fork(&self) -> Database {
        let files_refused = Arc::new(AtomicBool::new(self.file_access_refused()));
        self.fork_with_registry(Arc::new(RwLock::new(HashMap::new())), Arc::new(AtomicU32::new(6)), files_refused)
    }

    /// Forks committed state while retaining this server's database registry.
    pub fn fork_registered(&self) -> Arc<Database> {
        Arc::new(self.fork_with_registry(Arc::clone(&self.databases), Arc::clone(&self.next_database_oid), Arc::clone(&self.files_refused)))
    }

    fn fork_with_registry(
        &self,
        databases: DatabaseRegistry,
        next_database_oid: Arc<AtomicU32>,
        files_refused: Arc<AtomicBool>,
    ) -> Database {
        // Under the commit lock, so the state and the sequences come from the same moment.
        let _guard = lock(&self.commit_lock);
        let fork = Database::new_with_registry(databases, next_database_oid, files_refused);
        // The fork hands out OIDs of its own: the two catalogs diverge from here on.
        let mut state = (*self.current()).clone();
        state.catalog = Arc::new(state.catalog.with_own_oid_counter());
        // And so do their rows.
        state.later = lineage::Lineage::default();
        *fork.state.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(state);
        *lock(&fork.sequences) = lock(&self.sequences).clone();
        *lock(&fork.superuser_logins) = self.superuser_logins();
        // Row ids only need to be unique within a database: continue after the source's.
        fork.next_row_id.store(self.next_row_id.load(Ordering::Relaxed), Ordering::Relaxed);
        fork.commit_seq.store(self.commit_seq.load(Ordering::SeqCst), Ordering::SeqCst);
        fork
    }

    /// `pg_cancel_backend` and a cancel request: ends the statement session `pid` runs with
    /// `57014`, where it waits, sleeps or asks ([`Txn::check_interrupts`]). Returns whether `pid` is a
    /// session of this database.
    pub fn cancel_backend(&self, pid: i32) -> bool {
        let found = self.waits.request_cancel(pid);
        if found {
            self.locks.wake_all();
            self.advisory.wake_all();
        }
        found
    }

    /// `pg_terminate_backend`, `DROP DATABASE ... (FORCE)` and
    /// `idle_in_transaction_session_timeout`: ends session `pid`. False when this database has none.
    ///
    /// An idle session holds no lock any more when this returns, and `pg_stat_activity` doesn't list
    /// it: no statement of it can start, so its transaction is as good as rolled back before the
    /// client hears of it. A running statement ends where a cancel request would end it, and the
    /// session after it.
    pub fn end_session(&self, pid: i32, why: Ending) -> bool {
        let Some(found) = self.waits.request_end(pid, why) else { return false };
        if found.idle {
            self.activity.remove(pid);
            self.locks.release_all(found.transaction, pid, &self.waits);
            self.advisory_release(pid, true);
            self.advisory_release(pid, false);
        } else {
            self.locks.wake_all();
            self.advisory.wake_all();
        }
        self.notify.wake(pid);
        true
    }

    /// Why session `pid` must end, if it must.
    pub fn ending(&self, pid: i32) -> Option<Ending> {
        self.waits.ending(pid)
    }

    /// The database of this server that session `pid` is connected to: this one, or another.
    pub fn database_of(self: &Arc<Self>, pid: i32) -> Option<Arc<Database>> {
        if self.activity.contains(pid) {
            return Some(Arc::clone(self));
        }
        let databases = self.databases.read().unwrap_or_else(PoisonError::into_inner);
        databases.values().map(|(_, db)| db).find(|db| db.activity.contains(pid)).map(Arc::clone)
    }

    /// Session `pid` runs a statement from here on, until [`Database::statement_ended`].
    pub fn statement_started(&self, pid: i32) {
        self.waits.statement_started(pid);
    }

    /// Session `pid` ends, and drops its temporary objects until [`Database::statement_ended`].
    pub fn session_ends(&self, pid: i32) {
        self.waits.session_ends(pid);
    }

    /// Session `pid` waits for the next message of a pipeline: a cancel request is not for it.
    pub fn pipeline_waits(&self, pid: i32) {
        self.waits.pipeline_waits(pid);
    }

    /// Session `pid` waits for its client.
    pub fn statement_ended(&self, pid: i32) {
        self.waits.statement_ended(pid);
    }

    /// Fails when session `pid` was asked to end, or to cancel its statement.
    pub fn check_interrupts(&self, pid: i32) -> SqlResult<()> {
        self.waits.interrupted(pid)
    }

    /// Ends session `pid` after `timeout` ([`Ending::IdleInTransaction`]) unless
    /// [`Database::stop_idle_timer`] comes first.
    pub fn start_idle_timer(self: &Arc<Self>, pid: i32, timeout: std::time::Duration) {
        self.idle.start(Arc::downgrade(self), pid, timeout);
    }

    pub fn stop_idle_timer(&self, pid: i32) {
        self.idle.stop(pid);
    }

    /// A fresh backend process id for a new session (`pg_backend_pid()`, temp schema names).
    pub fn next_backend_pid(&self) -> i32 {
        self.next_backend_pid.fetch_add(1, Ordering::Relaxed)
    }

    /// The sessions of this database, as `pg_stat_activity` lists them.
    pub fn activity(&self) -> &activity::Activity {
        &self.activity
    }

    /// How many committed rows `table` has.
    pub fn committed_rows(&self, table: Oid) -> usize {
        self.state.read().unwrap_or_else(PoisonError::into_inner).tables.get(&table).map_or(0, |d| d.rows.len())
    }

    /// What the database's ended transactions did to its tables.
    pub fn stats(&self) -> &stats::TableStats {
        &self.stats
    }

    /// The advisory lock table shared by every session.
    pub fn advisory(&self) -> &advisory::AdvisoryLocks {
        &self.advisory
    }

    /// `pg_advisory_*lock*`: takes an advisory lock for backend `pid`, waiting within
    /// `limits` (deadlock detection includes row locks).
    pub fn advisory_lock(&self, key: advisory::AdvisoryKey, pid: i32, shared: bool, xact: bool, limits: &WaitLimits) -> SqlResult<()> {
        self.advisory.lock(key, pid, shared, xact, limits, &self.waits)
    }

    /// `pg_advisory_unlock[_shared]` for backend `pid`; false if it held no such lock.
    pub fn advisory_unlock(&self, key: advisory::AdvisoryKey, pid: i32, shared: bool) -> bool {
        self.advisory.unlock(key, pid, shared, &self.waits)
    }

    /// Releases backend `pid`'s transaction-level (`xact`) or session-level advisory locks.
    pub fn advisory_release(&self, pid: i32, xact: bool) {
        self.advisory.release(pid, xact, &self.waits);
    }

    /// The structured row/key and advisory lock requests currently blocked.
    pub fn lock_waits(&self) -> (Vec<locks::LockWant>, Vec<advisory::WantedLock>) {
        (self.locks.waiting(&self.waits), self.advisory.waiting())
    }

    /// Every granted relation lock (`pg_locks` rows of locktype `relation`).
    pub fn relation_locks(&self) -> Vec<locks::RelationLock> {
        self.locks.relation_locks()
    }

    /// The LISTEN / NOTIFY queue shared by every session.
    pub fn notifications(&self) -> &notify::NotifyHub {
        &self.notify
    }

    /// The latest committed state.
    pub fn current(&self) -> Arc<DbState> {
        Arc::clone(&self.state.read().unwrap_or_else(PoisonError::into_inner))
    }

    /// Return cached keys for one bound unique-index rule.
    pub fn expr_keys(&self, table: Oid, rule_hash: u64) -> ExprIndexKeys {
        lock(&self.expr_keys).get(&(table, rule_hash)).cloned().unwrap_or_default()
    }

    /// Store keys computed for committed rows under one bound unique-index rule.
    pub fn store_expr_keys(&self, table: Oid, rule_hash: u64, entries: ExprIndexKeys) {
        lock(&self.expr_keys).entry((table, rule_hash)).or_default().extend(entries);
    }

    fn clear_expr_keys(&self, table: Oid) {
        lock(&self.expr_keys).retain(|(cached_table, _), _| *cached_table != table);
    }

    fn alloc_row_id(&self) -> RowId {
        self.next_row_id.fetch_add(1, Ordering::Relaxed)
    }

    /// The id the next inserted row (or row version) gets: every row stored from now on has
    /// an id at least this large.
    pub fn next_row_id(&self) -> RowId {
        self.next_row_id.load(Ordering::Relaxed)
    }

    /// Starts a transaction. Nothing is snapshotted until the first statement.
    pub fn begin(self: &Arc<Self>, isolation: Isolation) -> Txn {
        let base = self.current();
        Txn {
            id: self.next_txn_id.fetch_add(1, Ordering::Relaxed),
            pid: 0,
            held_rows: std::cell::RefCell::new(Vec::new()),
            claims: std::cell::RefCell::new(Vec::new()),
            wait: WaitLimits::default(),
            stmt_undo: None,
            stmt_dirty: Dirty::No,
            stmt_claims: 0,
            undone: Arc::default(),
            lock_restart: Arc::default(),
            snapshot_seq: 0,
            reads: std::cell::RefCell::new(BTreeSet::new()),
            writes: BTreeSet::new(),
            db: Arc::clone(self),
            isolation,
            base,
            snapshot_catalog: None,
            own_catalog_rows: std::cell::OnceCell::new(),
            started: false,
            catalog: None,
            catalog_base_version: 0,
            catalog_base: None,
            changes: HashMap::new(),
            unchecked: std::cell::Cell::new(false),
            frozen: None,
            cursor_read: None,
            savepoints: Vec::new(),
            seq_undo: SeqUndo { db: Arc::clone(self), entries: Vec::new() },
            side: std::cell::RefCell::new(None),
            forked: false,
            outer_savepoints: 0,
            side_savepoints: std::cell::RefCell::new(Vec::new()),
            uncommitted_enum_types: HashSet::new(),
            uncommitted_enum_values: HashSet::new(),
            cache_resets: Vec::new(),
            superuser_login: None,
            files: Files::default(),
            stats: Arc::default(),
            committed: false,
        }
    }

    /// `nextval`: non-transactional, so a rolled-back transaction leaves a gap.
    pub fn nextval(&self, seq: &SequenceDef) -> SqlResult<i64> {
        let mut seqs = lock(&self.sequences);
        let st = seqs.entry(seq.oid).or_insert(SeqState::starting_at(seq.start));
        let next = if st.called { st.value.checked_add(seq.increment) } else { Some(st.value) };
        let next = match next {
            Some(n) if (seq.min..=seq.max).contains(&n) => n,
            // CYCLE wraps to the other end.
            _ if seq.cycle => {
                if seq.increment > 0 {
                    seq.min
                } else {
                    seq.max
                }
            }
            _ => return Err(reached_limit(seq)),
        };
        *st = SeqState { value: next, called: true, log: log_count(seq, *st, next) };
        Ok(next)
    }

    /// `setval(seq, value, is_called)`.
    pub fn setval(&self, seq: &SequenceDef, value: i64, is_called: bool) -> SqlResult<i64> {
        if value > seq.max || value < seq.min {
            return Err(SqlError::new(
                code::NUMERIC_VALUE_OUT_OF_RANGE,
                format!("setval: value {value} is out of bounds for sequence \"{}\" ({}..{})", seq.name, seq.min, seq.max),
            ));
        }
        lock(&self.sequences).insert(seq.oid, SeqState { value, called: is_called, log: 0 });
        Ok(value)
    }

    /// The sequence's last value (`pg_sequences.last_value`), if it was ever used.
    pub fn sequence_last_value(&self, seq: &SequenceDef) -> Option<i64> {
        lock(&self.sequences).get(&seq.oid).filter(|s| s.called).map(|s| s.value)
    }

    /// `SELECT last_value, is_called FROM seq`.
    pub fn sequence_state(&self, seq: &SequenceDef) -> (i64, bool) {
        lock(&self.sequences).get(&seq.oid).map_or((seq.start, false), |s| (s.value, s.called))
    }

    /// `SELECT log_cnt FROM seq`.
    pub fn sequence_log_count(&self, seq: &SequenceDef) -> i64 {
        lock(&self.sequences).get(&seq.oid).map_or(0, |s| s.log)
    }

    /// Keeps the state of a sequence whose definition is about to change from `seq`, with
    /// `log_cnt` 0 when `relog`. Returns its previous state.
    fn keep_sequence(&self, seq: &SequenceDef, relog: bool) -> Option<SeqState> {
        let mut seqs = lock(&self.sequences);
        let prev = seqs.get(&seq.oid).copied();
        let state = prev.unwrap_or(SeqState::starting_at(seq.start));
        seqs.insert(seq.oid, SeqState { log: if relog { 0 } else { state.log }, ..state });
        prev
    }

    /// Restarts a sequence at `at` (its start when None): the next nextval returns it.
    /// Returns its previous state.
    fn restart_sequence(&self, seq: &SequenceDef, at: Option<i64>) -> Option<SeqState> {
        let mut seqs = lock(&self.sequences);
        match at {
            Some(value) => seqs.insert(seq.oid, SeqState::starting_at(value)),
            None => seqs.remove(&seq.oid),
        }
    }

    fn restore_sequence(&self, oid: Oid, state: Option<SeqState>) {
        let mut seqs = lock(&self.sequences);
        match state {
            Some(st) => {
                seqs.insert(oid, st);
            }
            None => {
                seqs.remove(&oid);
            }
        }
    }

    /// Appends rows to a table outside any transaction (the `Server::seed` test helper).
    pub fn seed(&self, table: &str, rows: Vec<Row>) -> SqlResult<()> {
        let _guard = lock(&self.commit_lock);
        let cur = self.current();
        // `schema.table`, or a table in public.
        let (schema, name) = table.split_once('.').unwrap_or((pgmem_catalog::PUBLIC_SCHEMA, table));
        let def = cur.catalog.table(schema, name).ok_or_else(|| SqlError::undefined_table(table))?;
        let mut next = (*cur).clone();
        let data = Arc::make_mut(next.tables.entry(def.oid).or_default());
        for row in rows {
            data.insert_row(self.alloc_row_id(), row);
        }
        *self.state.write().unwrap_or_else(PoisonError::into_inner) = Arc::new(next);
        Ok(())
    }
}

fn reached_limit(seq: &SequenceDef) -> SqlError {
    let bound = if seq.increment > 0 {
        format!("maximum value of sequence \"{}\" ({})", seq.name, seq.max)
    } else {
        format!("minimum value of sequence \"{}\" ({})", seq.name, seq.min)
    };
    SqlError::new("2200H", format!("nextval: reached {bound}"))
}

fn concurrent_schema_change() -> SqlError {
    SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent schema change")
}

/// What a statement reads: see [`Txn::snapshot`].
#[derive(Clone)]
pub struct Snapshot {
    base: Arc<DbState>,
    changes: HashMap<Oid, TableChanges>,
}

impl std::fmt::Debug for Snapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Snapshot").finish_non_exhaustive()
    }
}

/// The state [`Txn::enter_snapshot`] installs and what [`Txn::leave_snapshot`] restores.
struct CursorRead {
    base: Arc<DbState>,
    changes: HashMap<Oid, TableChanges>,
    saved_base: Arc<DbState>,
    saved_frozen: Option<HashMap<Oid, TableChanges>>,
    saved_cursor: Option<Box<CursorRead>>,
    /// The statement was undone to rerun: the next start takes a fresh committed base.
    rerun: bool,
}

impl std::fmt::Debug for CursorRead {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CursorRead").field("rerun", &self.rerun).finish_non_exhaustive()
    }
}

/// One table's pending changes inside a transaction.
#[derive(Clone, Debug, Default)]
struct TableChanges {
    inserted: BTreeMap<RowId, Row>,
    deleted: BTreeSet<RowId>,
    /// TRUNCATE (or creation in this transaction): committed rows are invisible.
    truncated: bool,
    /// Truncated by [`Txn::rewrite`]: `inserted` holds this version of the committed rows
    /// (`TableData::version`).
    rewrote: Option<u64>,
    /// Truncated by [`Txn::relabel`] only: the committed rows kept their values.
    relabeled: bool,
    /// Hash indexes over `inserted`, kept current by every change to it.
    index: RefCell<KeyIndexes>,
}

impl TableChanges {
    fn insert(&mut self, id: RowId, row: Row) {
        self.index.get_mut().add(id, &row);
        self.inserted.insert(id, row);
    }

    fn remove_inserted(&mut self, id: RowId) -> bool {
        match self.inserted.remove(&id) {
            Some(row) => {
                self.index.get_mut().remove(id, &row);
                true
            }
            None => false,
        }
    }

    fn clear_inserted(&mut self) {
        self.inserted.clear();
        self.index.get_mut().0.clear();
    }
}

#[derive(Clone, Debug)]
struct Savepoint {
    name: String,
    /// `held_rows` length when the savepoint was set.
    row_locks: usize,
    /// `claims` length when the savepoint was set.
    claims: usize,
    /// How many relation locks the transaction held when the savepoint was set.
    table_locks: usize,
    catalog: Option<Catalog>,
    /// What `catalog` was copied from or last replayed onto.
    catalog_base_version: u64,
    catalog_base: Option<Arc<Catalog>>,
    changes: HashMap<Oid, TableChanges>,
    unchecked: bool,
    /// `seq_undo` length when the savepoint was set.
    seq_undo: usize,
    superuser_login: Option<String>,
    files: Files,
}

/// Sequence states to restore if the transaction rolls back: a transactional sequence reset
/// (`TRUNCATE ... RESTART IDENTITY`) gives the sequence a new relfilenode in Postgres, so on
/// rollback it returns to its state before the reset, discarding later `nextval` calls too.
#[derive(Debug)]
struct SeqUndo {
    db: Arc<Database>,
    entries: Vec<(Oid, Option<SeqState>)>,
}

impl SeqUndo {
    fn undo_to(&mut self, len: usize) {
        while self.entries.len() > len {
            if let Some((oid, last)) = self.entries.pop() {
                self.db.restore_sequence(oid, last);
            }
        }
    }
}

impl Drop for SeqUndo {
    fn drop(&mut self) {
        self.undo_to(0);
    }
}

/// What undone attempts of a statement claimed ([`Claim`]). They stay claimed
/// while it runs again, as Postgres does not undo what a statement did before it waited; those
/// the last attempt does not repeat are released when it ends.
#[derive(Debug, Default)]
struct Undone {
    claims: HashSet<Claim>,
    /// Claimed again by the attempt that runs now.
    repeated: HashSet<Claim>,
}

/// What [`Txn::begin_nested`] set aside of the calling statement.
#[derive(Debug)]
pub struct OuterStatement {
    undo: Option<Vec<Undo>>,
    dirty: Dirty,
    claims: usize,
    repeated: HashSet<Claim>,
    stats: stats::StatementStats,
}

/// A transaction. Dropping it without committing rolls it back.
#[derive(Debug)]
pub struct Txn {
    /// Owner of the transaction's row and table locks.
    id: u64,
    /// The backend that runs the transaction (`pg_locks.pid`).
    pid: i32,
    /// Row locks taken, in order (ROLLBACK TO releases the later ones).
    held_rows: std::cell::RefCell<Vec<(Oid, RowId, locks::RowLockMode)>>,
    /// Uncommitted effects other transactions' constraint checks wait for, in order.
    claims: std::cell::RefCell<Vec<Claim>>,
    /// How long the current statement may wait for a lock.
    wait: WaitLimits,
    /// READ COMMITTED: the current statement's row changes, to undo them when it restarts
    /// ([`Txn::undo_statement`]).
    stmt_undo: Option<Vec<Undo>>,
    /// Whether the current statement made a change the undo log cannot reverse.
    stmt_dirty: Dirty,
    /// `claims` length when the current statement started.
    stmt_claims: usize,
    /// What undone attempts of the current statement claimed.
    undone: Arc<Mutex<Undone>>,
    /// Set when a statement restarted because it waited for a relation lock.
    lock_restart: Arc<std::sync::atomic::AtomicBool>,
    /// The commit sequence the snapshot saw (SERIALIZABLE write-skew detection).
    snapshot_seq: u64,
    /// Tables this transaction's queries read and tables it wrote.
    reads: std::cell::RefCell<BTreeSet<Oid>>,
    writes: BTreeSet<Oid>,
    db: Arc<Database>,
    isolation: Isolation,
    /// The committed state this transaction currently reads from. At the stricter levels the rows of
    /// the snapshot with the newest catalog.
    base: Arc<DbState>,
    /// The catalog of the snapshot, once `base` has a newer one.
    snapshot_catalog: Option<Arc<Catalog>>,
    /// What [`Txn::catalog_rows`] shows once this transaction ran DDL.
    own_catalog_rows: std::cell::OnceCell<Box<Catalog>>,
    started: bool,
    /// Private catalog copy, present once this transaction has run DDL.
    catalog: Option<Catalog>,
    catalog_base_version: u64,
    /// The committed catalog `catalog` was copied from or last replayed onto
    /// ([`Txn::refresh_catalog`]).
    catalog_base: Option<Arc<Catalog>>,
    changes: HashMap<Oid, TableChanges>,
    /// A constraint was checked against rows others have changed since ([`Txn::scan_to_check`]): COMMIT
    /// fails.
    unchecked: std::cell::Cell<bool>,
    /// The changes reads see while a statement with data-modifying WITH queries runs: all its
    /// parts read the snapshot from the statement's start ([`Txn::freeze_reads`]).
    frozen: Option<HashMap<Oid, TableChanges>>,
    /// A deferred cursor's query is running on the snapshot its DECLARE took
    /// ([`Txn::enter_snapshot`]).
    cursor_read: Option<Box<CursorRead>>,
    savepoints: Vec<Savepoint>,
    seq_undo: SeqUndo,
    /// Writes made by volatile functions a statement called while it read this transaction
    /// ([`Txn::with_side`]): applied on this transaction's next change, so the calling
    /// statement keeps its snapshot.
    side: std::cell::RefCell<Option<Box<Txn>>>,
    /// A [`Txn::with_side`] copy: dropping it releases nothing (the transaction owns its locks).
    forked: bool,
    /// Savepoints open in the transaction a [`Txn::with_side`] copy was made from.
    outer_savepoints: usize,
    /// PL/pgSQL exception blocks opened on this transaction before a [`Txn::with_side`]
    /// copy existed (see [`Txn::side_savepoint`]), each with the number of relation locks held
    /// then; they count as subtransaction nesting.
    side_savepoints: std::cell::RefCell<Vec<usize>>,
    /// Enum types this transaction created outside any savepoint (`uncommitted_enum_types`):
    /// labels added to them outside a savepoint are usable at once.
    uncommitted_enum_types: HashSet<Oid>,
    /// Enum labels added by this transaction that may not be used until it commits
    /// (`uncommitted_enum_values`). Like Postgres' list it is only cleared at the end of the
    /// transaction; a label a ROLLBACK TO removed is simply no longer found.
    uncommitted_enum_values: HashSet<Oid>,
    /// Expression-key caches to invalidate after this transaction publishes its changes.
    cache_resets: Vec<Oid>,
    /// See [`Txn::set_superuser_login`].
    superuser_login: Option<String>,
    files: Files,
    /// What the transaction counted, shared with its [`Txn::with_side`] copy.
    stats: Arc<Mutex<stats::XactStats>>,
    committed: bool,
}

/// The relations a transaction created or stored anew.
#[derive(Clone, Debug, Default)]
struct Files {
    /// Their new `relfilenode`.
    nodes: HashMap<Oid, Oid>,
    /// How many savepoints were open: `TRUNCATE` keeps a file made at the same level
    /// (`rd_createSubid`, `rd_newRelfilelocatorSubid`).
    made: HashMap<Oid, usize>,
}

impl Txn {
    /// Runs `f` on a writable copy of this transaction while a statement reads it: a volatile
    /// function called from a query may modify data. Later calls during the same statement
    /// see the copy's changes; the statement itself does not (its snapshot is fixed). The
    /// copy replaces this transaction's state on its next change ([`Txn::settle`]), which
    /// is sound because a transaction cannot change while it is borrowed for reading.
    pub fn with_side<R>(&self, f: impl FnOnce(&mut Txn) -> SqlResult<R>) -> SqlResult<R> {
        self.on_side(false, f)
    }

    /// [`Txn::with_side`] for the statement's own row changes: a copy made here records them, so
    /// the statement can still be undone and rerun ([`Txn::undo_statement`]).
    pub fn with_statement_side<R>(&self, f: impl FnOnce(&mut Txn) -> SqlResult<R>) -> SqlResult<R> {
        self.on_side(true, f)
    }

    fn on_side<R>(&self, undoable: bool, f: impl FnOnce(&mut Txn) -> SqlResult<R>) -> SqlResult<R> {
        let mut side = self.side.try_borrow_mut().map_err(|_| SqlError::internal("nested write in a function call"))?;
        let fork = side.get_or_insert_with(|| {
            Box::new(Txn {
                id: self.id,
                // Locks taken in the fork belong to the parent (same id and pid); only the
                // parent's Drop releases them.
                pid: self.pid,
                held_rows: std::cell::RefCell::new(Vec::new()),
                claims: std::cell::RefCell::new(Vec::new()),
                wait: self.wait,
                stmt_undo: (undoable && self.stmt_undo.is_some()).then(Vec::new),
                stmt_dirty: Dirty::No,
                stmt_claims: 0,
                undone: Arc::clone(&self.undone),
                lock_restart: Arc::clone(&self.lock_restart),
                snapshot_seq: self.snapshot_seq,
                reads: std::cell::RefCell::new(BTreeSet::new()),
                writes: self.writes.clone(),
                db: Arc::clone(&self.db),
                isolation: self.isolation,
                base: Arc::clone(&self.base),
                snapshot_catalog: self.snapshot_catalog.clone(),
                own_catalog_rows: std::cell::OnceCell::new(),
                started: self.started,
                catalog: self.catalog.clone(),
                catalog_base_version: self.catalog_base_version,
                catalog_base: self.catalog_base.clone(),
                changes: self.changes.clone(),
                unchecked: self.unchecked.clone(),
                frozen: None,
                cursor_read: None,
                savepoints: Vec::new(),
                seq_undo: SeqUndo { db: Arc::clone(&self.db), entries: Vec::new() },
                side: std::cell::RefCell::new(None),
                forked: true,
                outer_savepoints: self.outer_savepoints + self.savepoints.len() + self.side_savepoints.borrow().len(),
                side_savepoints: std::cell::RefCell::new(Vec::new()),
                uncommitted_enum_types: self.uncommitted_enum_types.clone(),
                uncommitted_enum_values: self.uncommitted_enum_values.clone(),
                cache_resets: Vec::new(),
                superuser_login: None,
                files: self.files.clone(),
                stats: Arc::clone(&self.stats),
                committed: false,
            })
        });
        f(fork)
    }

    /// Whether functions have written through [`Txn::with_side`] since this transaction's
    /// last change.
    pub fn has_side(&self) -> bool {
        self.side.try_borrow().map_or(true, |s| s.is_some())
    }

    /// Whether a row has been self-modified in the side transaction used by function writes.
    pub fn side_self_modified(&self, table: Oid, id: RowId) -> bool {
        self.side.try_borrow().ok().and_then(|side| side.as_ref().map(|fork| fork.self_modified(table, id))).unwrap_or(false)
    }

    /// Starts a PL/pgSQL exception block that runs while a statement reads this transaction:
    /// writes functions make in it go to the [`Txn::with_side`] copy, which gets savepoint
    /// `name` if it exists. Returns whether it did; pass that to [`Txn::side_end`]. A block
    /// begun before the copy exists is counted as nesting on this transaction, so the copy
    /// it later creates knows it is in a subtransaction (Postgres' transaction nest level).
    pub fn side_savepoint(&self, name: &str) -> SqlResult<bool> {
        let mut side = self.side.try_borrow_mut().map_err(|_| SqlError::internal("nested write in a function call"))?;
        Ok(match side.as_mut() {
            Some(fork) => {
                fork.savepoint(name);
                true
            }
            None => {
                self.side_savepoints.borrow_mut().push(self.db.locks.table_lock_count(self.id));
                false
            }
        })
    }

    /// Ends a [`Txn::side_savepoint`] block: keeps its writes, or undoes them (`rollback`)
    /// like the subtransaction Postgres runs the block in.
    pub fn side_end(&self, name: &str, existed: bool, rollback: bool) -> SqlResult<()> {
        let mut side = self.side.try_borrow_mut().map_err(|_| SqlError::internal("nested write in a function call"))?;
        if existed {
            if let Some(fork) = side.as_mut() {
                if rollback {
                    fork.rollback_to(name)?;
                }
                fork.release(name)?;
            }
            return Ok(());
        }
        let table_locks = self.side_savepoints.borrow_mut().pop();
        self.end_stats_level(self.subtransaction_depth(), rollback);
        if rollback {
            // The copy, if any, was made inside the block: all of it is the block's.
            if let Some(mut fork) = side.take() {
                fork.settle();
                self.db.locks.release_rows(self.id, fork.held_rows.get_mut(), &self.db.waits);
                self.give_up(fork.claims.get_mut());
            }
            if let Some(held) = table_locks {
                self.db.locks.release_tables_from(self.id, held, &self.db.waits);
            }
            return Ok(());
        }
        if let Some(fork) = side.as_mut() {
            fork.settle();
            fork.outer_savepoints = fork.outer_savepoints.saturating_sub(1);
            fork.release_files();
        }
        Ok(())
    }

    /// Takes over the changes made through [`Txn::with_side`] and [`Txn::with_statement_side`].
    pub fn settle(&mut self) {
        let Some(mut fork) = self.side.get_mut().take() else { return };
        fork.settle();
        match (&mut self.stmt_undo, fork.stmt_undo.take()) {
            (Some(log), Some(mut more)) if fork.stmt_dirty.is_clean() => log.append(&mut more),
            // Functions' writes replace the changes wholesale: the statement can no longer be
            // undone row by row.
            _ => self.stmt_dirty = Dirty::Yes,
        }
        self.changes = std::mem::take(&mut fork.changes);
        // A check that ran next to the copy noted it only here.
        self.unchecked.set(self.unchecked.get() || fork.unchecked.get());
        self.catalog = fork.catalog.take();
        self.catalog_base_version = fork.catalog_base_version;
        self.catalog_base = fork.catalog_base.take();
        self.writes = std::mem::take(&mut fork.writes);
        self.base = match &self.cursor_read {
            Some(c) => Arc::clone(&c.base),
            None => Arc::clone(&fork.base),
        };
        self.snapshot_catalog = fork.snapshot_catalog.take();
        self.own_catalog_rows.take();
        self.started = fork.started;
        self.snapshot_seq = fork.snapshot_seq;
        self.held_rows.get_mut().append(fork.held_rows.get_mut());
        self.claims.get_mut().append(fork.claims.get_mut());
        self.reads.get_mut().append(fork.reads.get_mut());
        self.seq_undo.entries.append(&mut fork.seq_undo.entries);
        self.uncommitted_enum_types = std::mem::take(&mut fork.uncommitted_enum_types);
        self.uncommitted_enum_values = std::mem::take(&mut fork.uncommitted_enum_values);
        self.cache_resets.append(&mut fork.cache_resets);
        self.superuser_login = fork.superuser_login.take().or(self.superuser_login.take());
        self.files = std::mem::take(&mut fork.files);
    }

    /// Adds `name` to [`Database::superuser_logins`] when this transaction commits.
    pub fn set_superuser_login(&mut self, name: &str) {
        self.settle();
        self.superuser_login = Some(name.to_owned());
    }

    /// Until [`Txn::thaw_reads`], reads see this transaction's changes as of now; writes and
    /// the `*_latest` reads (constraint checks) see everything.
    pub fn freeze_reads(&mut self) {
        self.settle();
        self.frozen = Some(match &self.cursor_read {
            Some(c) => c.changes.clone(),
            None => self.changes.clone(),
        });
    }

    pub fn thaw_reads(&mut self) {
        self.settle();
        self.frozen = self.cursor_read.as_ref().map(|c| c.changes.clone());
    }

    fn read_changes(&self) -> &HashMap<Oid, TableChanges> {
        self.frozen.as_ref().unwrap_or(&self.changes)
    }

    /// True between [`Txn::freeze_reads`] and [`Txn::thaw_reads`].
    pub fn reads_frozen(&self) -> bool {
        self.frozen.is_some()
    }

    /// [`Txn::scan`] ignoring [`Txn::freeze_reads`]: every change made so far.
    pub fn scan_latest(&self, table: Oid) -> Vec<(RowId, Row)> {
        scan_with(&self.base, &self.changes, table)
    }

    /// The visible rows of `def` whose columns `cols` hold `key` (compared by
    /// [`Value::group_key`]; rows shorter than a column read its missing value), in row-id
    /// order, through hash indexes: O(1) in the table's size once an index is built.
    pub fn lookup(&self, def: &TableDef, cols: &[usize], key: &[Value]) -> Vec<(RowId, Row)> {
        lookup_with(&self.base, self.read_changes(), def, cols, key)
    }

    /// [`Txn::lookup`] ignoring [`Txn::freeze_reads`]: every change made so far.
    pub fn lookup_latest(&self, def: &TableDef, cols: &[usize], key: &[Value]) -> Vec<(RowId, Row)> {
        lookup_with(&self.base, &self.changes, def, cols, key)
    }

    /// Resets a sequence to its start, undone if the transaction (or the enclosing savepoint)
    /// rolls back.
    /// Resets a sequence to its start (`TRUNCATE ... RESTART IDENTITY`, `ALTER SEQUENCE ...
    /// RESTART`), undone if the transaction rolls back.
    pub fn reset_sequence(&mut self, seq: &SequenceDef) {
        self.restart_sequence(seq, None);
    }

    /// `ALTER SEQUENCE ... RESTART [WITH at]`.
    pub fn restart_sequence(&mut self, seq: &SequenceDef, at: Option<i64>) {
        self.new_filenode(seq.oid);
        let prev = self.db.restart_sequence(seq, at);
        self.seq_undo.entries.push((seq.oid, prev));
    }

    /// `ALTER SEQUENCE` without `RESTART`, before the definition changes from `seq`: the
    /// sequence goes on from where it is, even a never-used one given another start. A rollback
    /// takes back the values drawn since. `relog`: an option that sets `log_cnt` to 0 was given.
    pub fn alter_sequence(&mut self, seq: &SequenceDef, relog: bool) {
        self.new_filenode(seq.oid);
        let prev = self.db.keep_sequence(seq, relog);
        self.seq_undo.entries.push((seq.oid, prev));
    }

    pub fn isolation(&self) -> Isolation {
        self.isolation
    }

    /// Whether the first snapshot has been taken (Postgres' `FirstSnapshotSet`).
    pub fn has_snapshot(&self) -> bool {
        self.started
    }

    /// How many subtransactions below the top-level transaction this is (Postgres'
    /// `GetCurrentTransactionNestLevel() - 1`).
    fn subtransaction_depth(&self) -> usize {
        self.outer_savepoints + self.savepoints.len() + self.side_savepoints.borrow().len()
    }

    /// Whether a savepoint (subtransaction) is currently open.
    pub fn in_subtransaction(&self) -> bool {
        self.subtransaction_depth() > 0
    }

    /// Allowed only before the first statement (`SET TRANSACTION ISOLATION LEVEL`).
    pub fn set_isolation(&mut self, isolation: Isolation) -> SqlResult<()> {
        if self.started {
            return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "SET TRANSACTION ISOLATION LEVEL must be called before any query"));
        }
        self.isolation = isolation;
        Ok(())
    }

    /// Call at the start of every statement: READ COMMITTED refreshes its snapshot, the
    /// stricter levels take theirs on the first statement only, and later only the newest catalog. Fails with `40001` when the DDL
    /// this transaction ran conflicts with DDL committed since.
    pub fn begin_statement(&mut self) -> SqlResult<()> {
        self.settle();
        if let Some(c) = self.cursor_read.as_mut() {
            // A rerun reads the newest committed state, still with the changes this
            // transaction had made at DECLARE.
            if std::mem::take(&mut c.rerun) {
                c.base = self.db.current();
            }
            self.base = Arc::clone(&c.base);
            self.frozen = Some(c.changes.clone());
        } else if !self.started || self.isolation == Isolation::ReadCommitted {
            self.base = self.db.current();
        } else {
            self.read_newest_catalog();
        }
        if !self.started {
            self.snapshot_seq = self.db.commit_seq.load(Ordering::SeqCst);
            if self.isolation == Isolation::Serializable {
                lock(&self.db.ssi).active.insert(self.id, self.snapshot_seq);
            }
        }
        self.started = true;
        if self.cursor_read.is_none() {
            let base = Arc::clone(&self.base);
            self.refresh_catalog(&base)?;
        }
        Ok(())
    }

    /// REPEATABLE READ and SERIALIZABLE: puts the newest committed catalog over the rows of the
    /// snapshot. As in Postgres, a table created or rewritten since (`TRUNCATE`, a changed column type) is
    /// empty: none of its stored rows is one the snapshot sees. A materialized view filled since is not
    /// (`REFRESH` stores its rows frozen).
    fn read_newest_catalog(&mut self) {
        let cur = self.db.current();
        let other_catalog = cur.catalog_version != self.base.catalog_version;
        let read = |t: &Oid| self.base.tables.get(t).map_or(0, |d| d.version);
        let rewritten: Vec<(Oid, Arc<TableData>)> =
            cur.tables.iter().filter(|(t, d)| d.rewritten > read(t)).map(|(t, d)| (*t, Arc::clone(d))).collect();
        if !other_catalog && rewritten.is_empty() {
            return;
        }
        let mut tables = self.base.tables.clone();
        for (oid, data) in rewritten {
            let frozen = cur.catalog.table_by_oid(oid).is_some_and(|t| t.matview.is_some());
            let empty = || Arc::new(TableData { version: data.version, rewritten: data.rewritten, ..TableData::default() });
            tables.insert(oid, if frozen { data } else { empty() });
        }
        if let Some(reshape) = self.db.row_reshape.get().filter(|_| other_catalog) {
            for (oid, data) in tables.iter_mut().filter(|(_, d)| !d.rows.is_empty()) {
                let Some(convert) = cur.catalog.table_by_oid(*oid).and_then(|t| reshape(&self.base.catalog, &cur.catalog, t)) else {
                    continue;
                };
                // The indexes are built again: a value may be another key now.
                let mut reshaped = TableData::clone(data);
                reshaped.rows.values_mut().for_each(convert);
                *data = Arc::new(reshaped);
            }
        }
        if other_catalog {
            self.snapshot_catalog.get_or_insert_with(|| Arc::clone(&self.base.catalog));
            self.own_catalog_rows.take();
        }
        self.base = Arc::new(DbState {
            catalog: Arc::clone(&cur.catalog),
            tables,
            catalog_version: cur.catalog_version,
            later: self.base.later.clone(),
            filenodes: self.base.filenodes.clone(),
        });
    }

    /// The catalog that queries of `pg_class` and the like show: at the stricter levels the snapshot's,
    /// with this transaction's own changes. Everything else looks names up in [`Txn::catalog`].
    pub fn catalog_rows(&self) -> &Catalog {
        let Some(snapshot) = &self.snapshot_catalog else { return self.catalog() };
        let (Some(ours), Some(base)) = (&self.catalog, &self.catalog_base) else { return snapshot };
        // Changes the older catalog cannot take (of an object it does not have): the newest one is closest.
        self.own_catalog_rows.get_or_init(|| {
            let [pinned, snapshot] = self.db.pin_functions(base, ours, snapshot);
            Box::new(pinned.rebase(base, &snapshot, &|_| false).unwrap_or_else(|| ours.clone()))
        })
    }

    /// This transaction's own catalog, if it has one, replayed onto `cur`'s when that is newer:
    /// a statement sees what other transactions committed, as Postgres' catalog reads do.
    fn refreshed_catalog(&self, cur: &DbState) -> SqlResult<Option<Catalog>> {
        let (Some(ours), Some(base)) = (&self.catalog, &self.catalog_base) else { return Ok(None) };
        if cur.catalog_version == self.catalog_base_version {
            return Ok(None);
        }
        let db = &self.db;
        // Stored calls stay calls of the functions they were made with. First, while each side has its own names.
        let [ours, theirs] = db.pin_functions(base, ours, &cur.catalog);
        let (ours, theirs): (&Catalog, &Catalog) = (&ours, &theirs);
        // Each side goes on in the schemas the other renamed.
        let followed = db.schema_rename.get().and_then(|rename| ours.follow_schemas(base, theirs, *rename));
        let (base, ours, theirs): (&Catalog, &Catalog, &Catalog) = match &followed {
            None => (base, ours, theirs),
            Some(Some([base, ours, theirs])) => (base, ours, theirs),
            Some(None) => return Err(concurrent_schema_change()),
        };
        // And calling the functions the other renamed.
        let renamed = db.function_rename.get().and_then(|rename| ours.follow_functions(base, theirs, *rename));
        let (base, ours, theirs): (&Catalog, &Catalog, &Catalog) = match &renamed {
            None => (base, ours, theirs),
            Some(Some([base, ours, theirs])) => (base, ours, theirs),
            Some(None) => return Err(concurrent_schema_change()),
        };
        // And using the labels, attributes and columns the other renamed.
        let named = db.type_names.get().and_then(|names| names(base, ours, theirs));
        let (base, ours, theirs): (&Catalog, &Catalog, &Catalog) = match &named {
            None => (base, ours, theirs),
            Some([base, ours, theirs]) => (base, ours, theirs),
        };
        let is_current = |name: &str| db.database_by_name(name).is_some_and(|(_, d)| Arc::ptr_eq(&d, db));
        // A backstop: the writers' relation locks keep others from changing these.
        let stale_rows = || self.changes.keys().any(|t| theirs.row_rules_changed(base, *t));
        // Rows in new columns whose type the other side changed. Those in ours are checked against their
        // definition; theirs may get more until COMMIT, so ours must not have changed it at all.
        let has_rows =
            |t: &Oid| self.changes.get(t).is_some_and(|c| !c.inserted.is_empty()) || cur.tables.get(t).is_some_and(|d| !d.rows.is_empty());
        let other_types = || {
            theirs.new_columns_of_changed_types(base, ours).iter().any(has_rows)
                || !ours.new_columns_of_changed_types(base, theirs).is_empty()
        };
        let merged = if stale_rows() || other_types() { None } else { ours.rebase(base, theirs, &is_current) };
        // What one side defined is bound again when the other redefined types.
        let valid = |merged: &Catalog| {
            let Some(check) = db.definition_check.get() else { return true };
            [(ours, theirs), (theirs, ours)].into_iter().all(|(side, other)| !other.redefines_types(base) || check(base, side, merged))
        };
        merged.filter(valid).map(Some).ok_or_else(concurrent_schema_change)
    }

    fn refresh_catalog(&mut self, cur: &DbState) -> SqlResult<()> {
        if let Some(merged) = self.refreshed_catalog(cur)? {
            self.catalog = Some(merged);
            self.catalog_base_version = cur.catalog_version;
            self.catalog_base = Some(Arc::clone(&cur.catalog));
            self.own_catalog_rows.take();
        }
        Ok(())
    }

    /// The snapshot a statement starting now would read: the committed state and this
    /// transaction's changes so far (a `DECLARE ... FOR UPDATE` cursor's, run at FETCH).
    pub fn snapshot(&mut self) -> SqlResult<Snapshot> {
        self.begin_statement()?;
        Ok(Snapshot { base: Arc::clone(&self.base), changes: self.read_changes().clone() })
    }

    /// Snapshot used by deferred constraint checks: latest committed state plus our writes.
    pub fn latest_snapshot(&self) -> Snapshot {
        Snapshot { base: self.db.current(), changes: self.changes.clone() }
    }

    /// Until [`Txn::leave_snapshot`], statements read `snap` (a deferred cursor's DECLARE
    /// snapshot) instead of a fresh one; writes, locks and the `*_latest` reads still see the
    /// latest state. Starting a statement, freezing or thawing reads, or undoing a statement
    /// keeps it; a rerun ([`Txn::undo_statement`]) reads the newest committed state with the
    /// DECLARE-time changes.
    pub fn enter_snapshot(&mut self, snap: Snapshot) {
        self.settle();
        let saved_base = std::mem::replace(&mut self.base, Arc::clone(&snap.base));
        let saved_frozen = self.frozen.replace(snap.changes.clone());
        let saved_cursor = self.cursor_read.take();
        self.cursor_read =
            Some(Box::new(CursorRead { base: snap.base, changes: snap.changes, saved_base, saved_frozen, saved_cursor, rerun: false }));
    }

    /// Whether a snapshot is currently entered with [`Txn::enter_snapshot`]: reads see that
    /// entered snapshot until the matching [`Txn::leave_snapshot`].
    pub fn in_entered_snapshot(&self) -> bool {
        self.cursor_read.is_some()
    }

    /// Ends [`Txn::enter_snapshot`]: reads see what they saw before it. Call on every exit.
    pub fn leave_snapshot(&mut self) {
        self.settle();
        if let Some(c) = self.cursor_read.take() {
            self.base = c.saved_base;
            self.frozen = c.saved_frozen;
            self.cursor_read = c.saved_cursor;
        }
    }

    /// Records that a query read `table` (SERIALIZABLE read set; Postgres' relation-level
    /// predicate lock of a sequential scan).
    pub fn note_read(&self, table: Oid) {
        if self.isolation == Isolation::Serializable {
            self.reads.borrow_mut().insert(table);
        }
    }

    pub fn database(&self) -> &Arc<Database> {
        &self.db
    }

    pub fn catalog(&self) -> &Catalog {
        match &self.catalog {
            Some(c) => c,
            None => &self.base.catalog,
        }
    }

    /// The committed catalog the next statement will read ([`Txn::begin_statement`]): the newest one,
    /// except in a cursor's query. `None` once the transaction has a catalog of its own.
    pub fn next_shared_catalog(&self) -> Option<Arc<Catalog>> {
        if self.catalog.is_some() {
            return None;
        }
        Some(if self.cursor_read.is_none() { Arc::clone(&self.db.current().catalog) } else { Arc::clone(&self.base.catalog) })
    }

    /// The catalog the next statement will read when the transaction has one of its own
    /// ([`Txn::next_shared_catalog`]). One that conflicts with a commit is given as it is: the
    /// statement reports it.
    pub fn next_own_catalog(&self) -> Arc<Catalog> {
        let refreshed = if self.cursor_read.is_none() { self.refreshed_catalog(&self.db.current()).ok().flatten() } else { None };
        Arc::new(refreshed.unwrap_or_else(|| self.catalog().clone()))
    }

    /// The committed catalog this transaction's own one is based on; `None` before any DDL.
    pub fn catalog_base(&self) -> Option<&Arc<Catalog>> {
        self.catalog_base.as_ref().filter(|_| self.catalog.is_some())
    }

    /// A mutable catalog for DDL. The first call copies the visible catalog.
    pub fn catalog_mut(&mut self) -> &mut Catalog {
        self.settle();
        if self.stmt_dirty.is_clean() {
            let (catalog, version, base) = (self.catalog.clone(), self.catalog_base_version, self.catalog_base.clone());
            self.stmt_dirty = Dirty::Catalog(Box::new(CatalogBefore { catalog, version, base }));
        }
        self.own_catalog_rows.take();
        if self.catalog.is_none() {
            self.catalog_base_version = self.base.catalog_version;
            self.catalog_base = Some(Arc::clone(&self.base.catalog));
            self.catalog = Some((*self.base.catalog).clone());
        }
        self.catalog.get_or_insert_with(Catalog::new)
    }

    /// True if this transaction has written anything (rows or DDL).
    pub fn has_writes(&self) -> bool {
        self.catalog.is_some()
            || !self.files.nodes.is_empty()
            || self.changes.values().any(|c| c.truncated || !c.inserted.is_empty() || !c.deleted.is_empty())
    }

    /// The rows of a table visible to this transaction, in row-id (heap) order.
    pub fn scan(&self, table: Oid) -> Vec<(RowId, Row)> {
        scan_with(&self.base, self.read_changes(), table)
    }

    /// Fetches one visible row.
    pub fn get(&self, table: Oid, id: RowId) -> Option<Row> {
        get_with(&self.base, self.read_changes(), table, id)
    }

    /// The committed state that [`Txn::scan_latest`] reads from.
    pub fn snapshot_state(&self) -> Arc<DbState> {
        Arc::clone(&self.base)
    }

    /// The rows of `table` in the committed state `state` with every change this transaction made so far.
    pub fn scan_in(&self, state: &DbState, table: Oid) -> Vec<(RowId, Row)> {
        scan_with(state, &self.changes, table)
    }

    /// The row version `id` if [`Txn::scan_in`] has it.
    pub fn get_in(&self, state: &DbState, table: Oid, id: RowId) -> Option<Row> {
        get_with(state, &self.changes, table, id)
    }

    /// The id of a row that [`Txn::insert_as`] or [`Txn::update_as`] stores later, for a statement
    /// that shows the row (its `ctid`) before it stores it.
    pub fn reserve_row_id(&self) -> RowId {
        self.db.alloc_row_id()
    }

    pub fn insert(&mut self, table: Oid, row: Row) -> RowId {
        let id = self.db.alloc_row_id();
        self.insert_as(table, id, row);
        id
    }

    /// [`Txn::insert`] with an id from [`Txn::reserve_row_id`].
    pub fn insert_as(&mut self, table: Oid, id: RowId, row: Row) {
        self.count_rows(table, stats::RowCounts { inserted: 1, ..Default::default() });
        self.store(table, id, row);
    }

    fn store(&mut self, table: Oid, id: RowId, row: Row) {
        self.settle();
        self.writes.insert(table);
        self.changes.entry(table).or_default().insert(id, row);
        if let Some(log) = &mut self.stmt_undo {
            log.push(Undo::Inserted(table, id));
        }
    }

    pub fn delete(&mut self, table: Oid, id: RowId) {
        if self.remove(table, id) {
            self.count_rows(table, stats::RowCounts { deleted: 1, ..Default::default() });
        }
    }

    /// Whether the row was there.
    fn remove(&mut self, table: Oid, id: RowId) -> bool {
        self.settle();
        self.writes.insert(table);
        let ch = self.changes.entry(table).or_default();
        let mine = if self.stmt_undo.is_some() { ch.inserted.get(&id).cloned() } else { None };
        let undo = if ch.remove_inserted(id) {
            Undo::Deleted(table, id, mine)
        } else if ch.deleted.insert(id) {
            self.claim_delete(table, id);
            Undo::Deleted(table, id, None)
        } else {
            return false;
        };
        if let Some(log) = &mut self.stmt_undo {
            log.push(undo);
        }
        true
    }

    /// Replaces a row; the new version gets a fresh row id (moves to the end of the heap).
    pub fn update(&mut self, table: Oid, id: RowId, row: Row) -> RowId {
        let new = self.db.alloc_row_id();
        self.update_as(table, id, new, row);
        new
    }

    /// [`Txn::update`] whose new version gets id `new`, from [`Txn::reserve_row_id`].
    pub fn update_as(&mut self, table: Oid, id: RowId, new: RowId, row: Row) {
        self.count_rows(table, stats::RowCounts { updated: 1, ..Default::default() });
        self.remove(table, id);
        self.store(table, new, row);
        self.db.locks.carry_row_locks(self.id, table, id, new);
    }

    /// Rewrites every visible row of a table in place, keeping row ids (used by ALTER TABLE
    /// operations that change the physical row shape inside this transaction). COMMIT fails with
    /// `40001` when another transaction changed rows of the table that this did not see: relation
    /// locks prevent that, but not every write takes one.
    pub fn rewrite(&mut self, table: Oid, f: impl FnMut(&mut Row)) {
        self.replace_rows(table, false, f);
    }

    /// The rows [`Txn::rewrite`] stores again: at every level the newest ones, as in Postgres, where they
    /// are all this transaction's from then on. The caller's lock keeps writers out.
    pub fn scan_to_rewrite(&self, table: Oid) -> Vec<(RowId, Row)> {
        if self.isolation == Isolation::ReadCommitted { self.scan(table) } else { self.scan_current(table) }
    }

    /// [`Txn::rewrite`] where PostgreSQL keeps the rows as they are (another attribute of a composite
    /// type), so transactions with an older snapshot go on reading and updating them.
    pub fn relabel(&mut self, table: Oid, f: impl FnMut(&mut Row)) {
        self.replace_rows(table, true, f);
    }

    /// Records the changes to `table`, before the statement replaces them as a whole.
    fn log_table(&mut self, table: Oid) {
        if let Some(log) = &mut self.stmt_undo {
            log.push(Undo::Table(table, self.changes.get(&table).cloned().map(Box::new)));
        }
    }

    fn replace_rows(&mut self, table: Oid, equal: bool, mut f: impl FnMut(&mut Row)) {
        self.settle();
        self.log_table(table);
        let newest = !equal && self.isolation != Isolation::ReadCommitted;
        let rows = if equal { self.scan(table) } else { self.scan_to_rewrite(table) };
        let read = if newest { self.committed_version(table) } else { self.base.tables.get(&table).map_or(0, |d| d.version) };
        let ch = self.changes.entry(table).or_default();
        if !ch.truncated {
            ch.rewrote = Some(read);
        }
        ch.relabeled = equal && (ch.relabeled || !ch.truncated);
        ch.truncated = true;
        ch.deleted.clear();
        ch.clear_inserted();
        for (id, mut row) in rows {
            f(&mut row);
            ch.insert(id, row);
        }
        self.cache_resets.push(table);
    }

    pub fn truncate(&mut self, table: Oid) {
        self.settle();
        lock(&self.stats).truncated(table, self.subtransaction_depth());
        self.stmt_dirty = Dirty::Yes;
        let ch = self.changes.entry(table).or_default();
        ch.truncated = true;
        ch.relabeled = false;
        ch.rewrote = None;
        ch.clear_inserted();
        ch.deleted.clear();
        self.cache_resets.push(table);
    }

    /// Records `CREATE TYPE ... AS ENUM` (`EnumValuesCreate`): outside a savepoint, labels
    /// later added to the type at top level are safe to use before commit.
    pub fn created_enum_type(&mut self, type_oid: Oid) {
        self.settle();
        if self.subtransaction_depth() == 0 {
            self.uncommitted_enum_types.insert(type_oid);
        }
    }

    /// Records `ALTER TYPE ... ADD VALUE` (`AddEnumLabel`): the label is unsafe to use until
    /// commit unless the type is one [`Txn::created_enum_type`] registered and no savepoint
    /// is open.
    pub fn added_enum_value(&mut self, type_oid: Oid, label_oid: Oid) {
        self.settle();
        if self.subtransaction_depth() == 0 && self.uncommitted_enum_types.contains(&type_oid) {
            return;
        }
        self.uncommitted_enum_values.insert(label_oid);
    }

    /// The enum labels [`Txn::added_enum_value`] marked unsafe.
    pub fn uncommitted_enum_values(&self) -> &HashSet<Oid> {
        &self.uncommitted_enum_values
    }

    /// Marks a table created by this transaction (no committed rows can be visible).
    pub fn created_table(&mut self, table: Oid) {
        self.settle();
        self.log_table(table);
        self.changes.entry(table).or_default().truncated = true;
        self.log_file(table);
        self.files.made.insert(table, self.subtransaction_depth());
    }

    /// Records the file of `relation`, before the statement gives it another.
    fn log_file(&mut self, relation: Oid) {
        if let Some(log) = &mut self.stmt_undo {
            log.push(Undo::File(relation, self.files.nodes.get(&relation).copied(), self.files.made.get(&relation).copied()));
        }
    }

    /// Gives a table, index or sequence that PostgreSQL stores anew another `relfilenode`.
    pub fn new_filenode(&mut self, relation: Oid) {
        self.settle();
        self.log_file(relation);
        let node = self.catalog().alloc_oid();
        self.files.nodes.insert(relation, node);
        self.files.made.insert(relation, self.subtransaction_depth());
    }

    /// Whether `TRUNCATE` empties the file of `relation` instead of making another: it was made since the
    /// latest savepoint, so no rollback needs the rows.
    pub fn truncates_in_place(&self, relation: Oid) -> bool {
        self.files.made.get(&relation) == Some(&self.subtransaction_depth())
    }

    /// `pg_class.relfilenode` of a relation that has a file.
    pub fn filenode(&self, relation: Oid) -> Oid {
        self.files.nodes.get(&relation).or_else(|| self.base.filenodes.get(&relation)).copied().unwrap_or(relation)
    }

    fn count_rows(&self, table: Oid, rows: stats::RowCounts) {
        lock(&self.stats).wrote(table, self.subtransaction_depth(), rows);
    }

    /// Counts a sequential scan of `table` that read `rows` rows.
    pub fn count_seq_scan(&self, table: Oid, rows: usize) {
        let read = i64::try_from(rows).unwrap_or(i64::MAX);
        lock(&self.stats).scanned(table, stats::ScanCounts { scans: 1, read, fetched: 0 });
    }

    /// Counts a sequential scan of `table` by a statement that need not look at the rows here.
    pub fn count_full_scan(&self, table: Oid) {
        self.count_seq_scan(table, self.row_count(table));
    }

    /// Counts `scans` scans through `index` that fetched `rows` rows of `table`.
    pub fn count_index_scans(&self, table: Oid, index: Oid, scans: usize, rows: usize) {
        let count = |n: usize| i64::try_from(n).unwrap_or(i64::MAX);
        let mut stats = lock(&self.stats);
        stats.scanned(index, stats::ScanCounts { scans: count(scans), ..Default::default() });
        stats.scanned(table, stats::ScanCounts { fetched: count(rows), ..Default::default() });
    }

    /// How many rows of `table` this transaction sees.
    fn row_count(&self, table: Oid) -> usize {
        let committed = self.base.tables.get(&table).map_or(0, |d| d.rows.len());
        match self.read_changes().get(&table) {
            Some(c) if c.truncated => c.inserted.len(),
            Some(c) => committed.saturating_sub(c.deleted.len()) + c.inserted.len(),
            None => committed,
        }
    }

    /// What this transaction counted for a table or index so far.
    pub fn xact_stats(&self, relation: Oid) -> (stats::ScanCounts, stats::RowCounts) {
        lock(&self.stats).get(relation)
    }

    /// Tells the transaction the time, for the statistics it leaves (`last_seq_scan`).
    pub fn set_now(&self, now: i64) {
        lock(&self.stats).now = now;
    }

    /// The savepoints beyond the first `depth` ended.
    fn end_stats_level(&self, depth: usize, rollback: bool) {
        let mut stats = lock(&self.stats);
        if rollback { stats.roll_back(depth) } else { stats.release(depth) }
    }

    pub fn savepoint(&mut self, name: &str) {
        self.settle();
        self.stmt_dirty = Dirty::Yes;
        self.savepoints.push(Savepoint {
            name: name.to_owned(),
            row_locks: self.held_rows.borrow().len(),
            claims: self.claims.borrow().len(),
            table_locks: self.db.locks.table_lock_count(self.id),
            catalog: self.catalog.clone(),
            catalog_base_version: self.catalog_base_version,
            catalog_base: self.catalog_base.clone(),
            changes: self.changes.clone(),
            unchecked: self.unchecked.get(),
            seq_undo: self.seq_undo.entries.len(),
            superuser_login: self.superuser_login.clone(),
            files: self.files.clone(),
        });
    }

    fn find_savepoint(&self, name: &str) -> SqlResult<usize> {
        self.savepoints
            .iter()
            .rposition(|s| s.name == name)
            .ok_or_else(|| SqlError::new(code::INVALID_SAVEPOINT_SPECIFICATION, format!("savepoint \"{name}\" does not exist")))
    }

    /// ROLLBACK TO: restores the state at the savepoint, which stays defined.
    pub fn rollback_to(&mut self, name: &str) -> SqlResult<()> {
        self.settle();
        let idx = self.find_savepoint(name)?;
        let sp = self.savepoints[idx].clone();
        self.catalog = sp.catalog;
        self.own_catalog_rows.take();
        self.catalog_base_version = sp.catalog_base_version;
        self.catalog_base = sp.catalog_base;
        self.changes = sp.changes;
        self.unchecked.set(sp.unchecked);
        self.superuser_login = sp.superuser_login;
        self.files = sp.files;
        self.end_stats_level(self.outer_savepoints + idx, true);
        self.seq_undo.undo_to(sp.seq_undo);
        self.savepoints.truncate(idx + 1);
        self.stmt_dirty = Dirty::Yes;
        let released: Vec<_> = self.held_rows.borrow_mut().drain(sp.row_locks..).collect();
        self.db.locks.release_rows(self.id, &released, &self.db.waits);
        let claims: Vec<_> = self.claims.borrow_mut().drain(sp.claims..).collect();
        self.give_up(&claims);
        self.db.locks.release_tables_from(self.id, sp.table_locks, &self.db.waits);
        Ok(())
    }

    /// RELEASE: forgets the savepoint and every later one; effects are kept.
    pub fn release(&mut self, name: &str) -> SqlResult<()> {
        self.settle();
        let idx = self.find_savepoint(name)?;
        self.savepoints.truncate(idx);
        self.release_files();
        self.end_stats_level(self.subtransaction_depth(), false);
        Ok(())
    }

    /// The files made in a savepoint that was released are the enclosing level's.
    fn release_files(&mut self) {
        let depth = self.subtransaction_depth();
        self.files.made.values_mut().for_each(|made| *made = depth.min(*made));
    }

    /// Applies this transaction's effects to the latest committed state.
    pub fn commit(self) -> SqlResult<()> {
        self.commit_checked(|_, _| Ok(()))
    }

    /// [`Txn::commit`], calling `check` under the commit lock for every table this
    /// transaction inserted into, before anything changes: the unique indexes storage cannot
    /// evaluate itself (on expressions, or partial) are re-checked there against the latest
    /// committed rows. An error aborts the commit.
    pub fn commit_checked(mut self, check: impl FnMut(&Txn, &CommitTable) -> SqlResult<()>) -> SqlResult<()> {
        self.settle();
        let undo = std::mem::take(&mut self.seq_undo.entries);
        let result = self.commit_changes(check);
        self.committed = result.is_ok();
        if result.is_err() {
            self.seq_undo.entries = undo;
        }
        result
    }

    fn commit_changes(&mut self, mut check: impl FnMut(&Txn, &CommitTable) -> SqlResult<()>) -> SqlResult<()> {
        if !self.has_writes() {
            return Ok(());
        }
        let db = Arc::clone(&self.db);
        let _guard = lock(&db.commit_lock);
        if self.isolation == Isolation::Serializable {
            self.check_write_skew()?;
        }
        // Validate against the latest committed state before changing anything: only
        // committers (holding the commit lock) replace it.
        {
            let cur = db.current();
            // Another transaction may have committed DDL since the last statement.
            self.refresh_catalog(&cur)?;
            if self.unchecked.get() {
                return Err(concurrent_schema_change());
            }
            let catalog = self.catalog.as_ref().unwrap_or(&cur.catalog);
            for (oid, ch) in &self.changes {
                let Some(def) = catalog.table_by_oid(*oid) else {
                    continue; // dropped in this transaction
                };
                if ch.rewrote.is_some_and(|read| read != cur.tables.get(oid).map_or(0, |d| d.version)) {
                    return Err(SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"));
                }
                let data = cur.tables.get(oid).filter(|_| !ch.truncated);
                // Rewritten rows keep their ids: one deleted or updated here may be another by now.
                let read = self.base.tables.get(oid).map_or(0, |d| d.version);
                let rewritten = self.isolation != Isolation::ReadCommitted && data.is_some_and(|d| d.rewritten > read);
                if ch.deleted.iter().any(|id| rewritten || !data.is_some_and(|d| d.rows.contains_key(id))) {
                    return Err(SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update"));
                }
                if !ch.inserted.is_empty() {
                    recheck_unique(def, data.map(Arc::as_ref), ch)?;
                    check(self, &CommitTable { def, committed: data.map(Arc::as_ref), changes: ch })?;
                }
            }
        }
        // Before the state is locked: a session that holds the row locks reads the state.
        let mut replaced = lineage::Replaced::new();
        for (oid, ch) in self.changes.iter().filter(|(_, ch)| !ch.truncated && !ch.inserted.is_empty()) {
            let kept = db.locks.kept_keys(self.id, *oid, ch.deleted.iter().copied(), |id| ch.inserted.contains_key(&id));
            replaced.extend(kept.into_iter().map(|(old, new)| ((*oid, old), new)));
        }
        // Apply in place when no snapshot shares the committed state (the usual case), so a
        // commit costs O(its changes), not O(the database).
        self.base = empty_state();
        let mut state = db.state.write().unwrap_or_else(PoisonError::into_inner);
        let next = Arc::make_mut(&mut state);
        next.later.advance(replaced);
        if let Some(catalog) = self.catalog.take() {
            // Only tables of the committed catalog have rows here.
            let mut lost: HashSet<Oid> = catalog.lost_relations(&next.catalog).into_iter().collect();
            for oid in &lost {
                next.tables.remove(oid);
            }
            if !lost.is_empty() {
                let indexes: Vec<Oid> =
                    lost.iter().filter_map(|t| next.catalog.table_by_oid(*t)).flat_map(|t| t.indexes.iter().map(|i| i.oid)).collect();
                lost.extend(indexes);
                next.filenodes.retain(|oid, _| !lost.contains(oid));
                db.stats.forget(&lost);
            }
            next.catalog = Arc::new(catalog);
            next.catalog_version += 1;
        }
        next.filenodes.extend(self.files.nodes.drain());
        for (oid, ch) in std::mem::take(&mut self.changes) {
            if next.catalog.table_by_oid(oid).is_none() {
                continue;
            }
            let data = Arc::make_mut(next.tables.entry(oid).or_default());
            if ch.truncated {
                data.clear();
                if !ch.relabeled {
                    data.rewritten = data.version;
                }
            }
            for id in &ch.deleted {
                data.remove_row(*id);
            }
            for (id, row) in ch.inserted {
                data.insert_row(id, row);
            }
        }
        drop(state);
        // A rollback-to-savepoint may leave a harmless pending reset; only successful commits drain it.
        for table in self.cache_resets.drain(..) {
            db.clear_expr_keys(table);
        }
        if let Some(name) = self.superuser_login.take() {
            Arc::make_mut(&mut lock(&db.superuser_logins)).insert(name);
        }
        let seq = db.commit_seq.fetch_add(1, Ordering::SeqCst) + 1;
        if self.isolation == Isolation::Serializable {
            let reads = self.reads.borrow().clone();
            lock(&db.ssi).committed.push(SsiRecord { seq, reads, writes: self.writes.clone() });
        }
        Ok(())
    }

    /// SERIALIZABLE: a concurrent serializable transaction that committed after this one's
    /// snapshot wrote what this one read and read what this one writes (a write skew).
    fn check_write_skew(&self) -> SqlResult<()> {
        let reads = self.reads.borrow();
        let ssi = lock(&self.db.ssi);
        let skew = ssi.committed.iter().any(|other| {
            other.seq > self.snapshot_seq
                && other.writes.iter().any(|t| reads.contains(t))
                && self.writes.iter().any(|t| other.reads.contains(t))
        });
        if skew {
            return Err(SqlError::new(
                code::SERIALIZATION_FAILURE,
                "could not serialize access due to read/write dependencies among transactions",
            )
            .with_detail("Reason code: Canceled on identification as a pivot, during commit attempt.")
            .with_hint("The transaction might succeed if retried."));
        }
        Ok(())
    }

    /// Discards this transaction's effects.
    pub fn rollback(self) {}

    /// Locks a row of `table` (named `table_name` in errors) for this transaction, waiting
    /// for a conflicting holder's transaction to end unless `wait` says otherwise. Returns
    /// false when the row is to be skipped: SKIP LOCKED found it locked, or this transaction
    /// already replaced or deleted the version the statement read. When the row version this transaction sees is no
    /// longer the latest (a concurrent transaction updated or deleted it and committed), READ
    /// COMMITTED restarts the statement ([`code::STATEMENT_RESTART`]), after it locked the
    /// version it waited on to, and the stricter levels fail with `40001`.
    pub fn lock_row(&self, table: Oid, table_name: &str, id: RowId, mode: locks::RowLockMode, wait: LockWait) -> SqlResult<bool> {
        // This transaction itself replaced or deleted the version the statement read (a
        // data-modifying WITH, a function): Postgres' TM_SelfModified, not a concurrent
        // change. The row is skipped, as Postgres skips it, without locking it.
        if self.self_modified(table, id) {
            return Ok(false);
        }
        match self.lock_version(table, id, mode, wait, true)? {
            Locked::Busy if wait == LockWait::SkipLocked => Ok(false),
            Locked::Busy => {
                Err(SqlError::new(code::LOCK_NOT_AVAILABLE, format!("could not obtain lock on row in relation \"{table_name}\"")))
            }
            Locked::Outdated => Err(self.concurrent_change()),
            Locked::Yes => Ok(true),
        }
    }

    /// [`Txn::lock_row`] for the row an `ON CONFLICT DO UPDATE` conflicts with. When it was
    /// replaced, Postgres looks for a conflicting row again instead of following it.
    pub fn lock_conflicting_row(&self, table: Oid, id: RowId, mode: locks::RowLockMode) -> SqlResult<bool> {
        if self.self_modified(table, id) {
            return Ok(false);
        }
        match self.lock_version(table, id, mode, LockWait::Block, false)? {
            Locked::Yes => Ok(true),
            Locked::Outdated | Locked::Busy => Err(self.concurrent_change()),
        }
    }

    /// Locks row version `id`. When a transaction that committed has replaced it, `follow` at READ
    /// COMMITTED goes on to the new version, and from there to the next, until it locks one, as
    /// Postgres' `heapam_tuple_lock` does: each is a wait of its own.
    ///
    /// FOR KEY SHARE only keeps the row's key, so updates that didn't change it are not in its
    /// way, also when they are committed: version `id` is locked, by a lock on the latest one
    /// (Postgres' `heap_lock_updated_tuple` locks them all). That waits only for a conflicting lock,
    /// so such a request doesn't count as one that follows the row. It waits with NOWAIT and SKIP
    /// LOCKED too: Postgres applies those only to the version the statement read.
    fn lock_version(&self, table: Oid, id: RowId, mode: locks::RowLockMode, wait: LockWait, follow: bool) -> SqlResult<Locked> {
        let mut at = id;
        // `at` is the same row with the same key.
        let mut kept = true;
        loop {
            let req = locks::RowRequest { owner: self.id, pid: self.pid, row: (table, at), mode, follows: !kept };
            let wait = if kept && at != id { LockWait::Block } else { wait };
            // Not self_modified(): it takes a version newer than the snapshot for this transaction's own.
            let is_current = || self.row_is_current(table, at);
            match self.db.locks.acquire_row(&req, wait, &self.wait, &self.db.waits, is_current)? {
                locks::RowAcquired::Busy => return Ok(Locked::Busy),
                locks::RowAcquired::Granted { .. } => {
                    self.held_rows.borrow_mut().push((table, at, mode));
                    return Ok(if kept { Locked::Yes } else { Locked::Outdated });
                }
                locks::RowAcquired::Gone { .. }
                    if mode == locks::RowLockMode::KeyShare && kept && self.base.later.latest(table, id) != at =>
                {
                    self.start_over()?;
                    at = self.base.later.latest(table, id);
                }
                locks::RowAcquired::Gone { next: Some(next) } if follow && self.isolation == Isolation::ReadCommitted => {
                    self.start_over()?;
                    kept = false;
                    at = next;
                }
                locks::RowAcquired::Gone { .. } => return Ok(Locked::Outdated),
            }
        }
    }

    /// Whether row version `id` is gone because this transaction removed it: a committed
    /// one it deleted, or one it inserted itself (not in the committed snapshot) and no
    /// longer has. Only for a version this statement read: a newer one another transaction
    /// committed looks like the latter.
    pub fn self_modified(&self, table: Oid, id: RowId) -> bool {
        let changes = self.changes.get(&table);
        if changes.is_some_and(|c| c.deleted.contains(&id)) {
            return true;
        }
        let committed = self.base.tables.get(&table).is_some_and(|d| d.rows.contains_key(&id));
        !committed && !changes.is_some_and(|c| c.inserted.contains_key(&id))
    }

    /// What a statement that met a concurrent change does: READ COMMITTED reruns it, the
    /// stricter levels fail.
    fn concurrent_change(&self) -> SqlError {
        if self.isolation == Isolation::ReadCommitted {
            SqlError::new(code::STATEMENT_RESTART, "statement restart after a concurrent update")
        } else {
            SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
        }
    }

    /// Claims unique keys of rows this statement inserts into `table` (index name, key),
    /// waiting for a concurrent transaction that inserted one of them to end. Returns whether
    /// it waited: the other transaction may have committed the key, which a READ COMMITTED
    /// statement's snapshot does not show yet (the caller restarts it).
    pub fn claim_keys(&self, table: Oid, keys: Vec<(String, Vec<GroupKey>)>) -> SqlResult<bool> {
        let mut waited = false;
        for (index, key) in keys {
            waited |= self.claim_key(&Arc::new((table, index.into(), key)))? == locks::Claimed::Busy;
        }
        Ok(waited)
    }

    /// [`Txn::claim_keys`] of catalog rows a statement is about to change; a
    /// statement that waited is restarted, holding the keys, as [`Locker::lock`] does.
    pub fn claim_keys_or_restart(&self, keys: Vec<(String, Vec<GroupKey>)>) -> SqlResult<()> {
        if self.claim_keys(0, keys)? { self.restart_after_wait() } else { Ok(()) }
    }

    /// Restarts a statement that waited, while it can still be undone: its catalog is from before the wait.
    pub fn restart_after_wait(&self) -> SqlResult<()> {
        if self.can_restart() { Err(self.lock_wait_restart()) } else { Ok(()) }
    }

    fn lock_wait_restart(&self) -> SqlError {
        self.lock_restart.store(true, Ordering::SeqCst);
        SqlError::new(code::STATEMENT_RESTART, "statement restart after a lock wait")
    }

    /// The text keys of the index `index` of a system catalog (claimed with table 0) that other
    /// open transactions have claimed.
    pub fn catalog_keys_of_others(&self, index: &str) -> Vec<String> {
        self.db.locks.catalog_keys_of_others(self.id, index)
    }

    /// Claims one unique key as [`Txn::claim_keys`] does; `Busy` when it had to wait.
    pub fn claim_key(&self, id: &Arc<locks::KeyId>) -> SqlResult<locks::Claimed> {
        let claimed = self.try_claim_key(id);
        if claimed == locks::Claimed::Busy {
            self.db.locks.claim_key(self.id, self.pid, id, &self.wait, &self.db.waits)?;
            self.claims.borrow_mut().push(Claim::Key(Arc::clone(id)));
        }
        Ok(claimed)
    }

    /// Claims a unique key unless another transaction holds it. One that only an undone
    /// attempt of this statement claimed counts as `New`.
    pub fn try_claim_key(&self, id: &Arc<locks::KeyId>) -> locks::Claimed {
        let claimed = self.db.locks.try_claim_key(self.id, self.pid, id);
        match claimed {
            locks::Claimed::New => self.claims.borrow_mut().push(Claim::Key(Arc::clone(id))),
            locks::Claimed::Held if self.repeat(Claim::Key(Arc::clone(id))) => return locks::Claimed::New,
            _ => {}
        }
        claimed
    }

    /// Waits until no other transaction holds a unique key, without claiming it.
    pub fn await_key(&self, id: &Arc<locks::KeyId>) -> SqlResult<()> {
        self.db.locks.await_key(self.id, self.pid, id, &self.wait, &self.db.waits)
    }

    /// Records that this statement is deleting or replacing row version `id`, before it is
    /// applied: a statement that waits at a later row has already changed the ones before it.
    pub fn claim_delete(&self, table: Oid, id: RowId) {
        // Nobody else can see a row this transaction inserted.
        if self.changes.get(&table).is_some_and(|c| c.inserted.contains_key(&id)) {
            return;
        }
        if self.db.locks.mark_delete(self.id, self.pid, (table, id)) {
            self.claims.borrow_mut().push(Claim::Delete(table, id));
        } else {
            self.repeat(Claim::Delete(table, id));
        }
    }

    /// The running attempt of the statement needs `claim`, which the transaction already has.
    /// Whether it is an undone attempt's, claimed again for the first time.
    fn repeat(&self, claim: Claim) -> bool {
        let mut undone = lock(&self.undone);
        undone.claims.contains(&claim) && undone.repeated.insert(claim)
    }

    /// Releases the claims a rollback undoes. Those of an undone attempt are no longer its
    /// ([`Undone`]): claimed again, they are kept when the statement ends.
    fn give_up(&self, claims: &[Claim]) {
        {
            let mut undone = lock(&self.undone);
            for c in claims {
                undone.claims.remove(c);
                undone.repeated.remove(c);
            }
        }
        self.db.locks.release_claims(self.id, claims, &self.db.waits);
    }

    /// Gives up a claim this statement made for a row that does not go in after all.
    pub fn unclaim(&self, claim: &Claim) {
        // One of an undone attempt that a function's writes repeated is released when the
        // statement ends.
        lock(&self.undone).repeated.remove(claim);
        let mut claims = self.claims.borrow_mut();
        if let Some(i) = claims.iter().rposition(|c| c == claim) {
            claims.remove(i);
            self.db.locks.release_claims(self.id, std::slice::from_ref(claim), &self.db.waits);
            lock(&self.undone).claims.remove(claim);
        }
    }

    /// Whether row version `id`, which a constraint check met, is there to conflict with:
    /// waits for another transaction that deleted or replaced it without committing, as
    /// Postgres' checks do, then says whether the version is still current. It may not be
    /// although this transaction's snapshot shows it, at any isolation level.
    pub fn row_stays(&self, table: Oid, id: RowId) -> SqlResult<bool> {
        self.db.locks.await_delete(self.id, self.pid, (table, id), &self.wait, &self.db.waits)?;
        Ok(self.row_is_current(table, id))
    }

    /// Records the key of a row this transaction writes under exclusion constraint `con`, for
    /// other transactions to wait for. Returns the entry's id: entries are numbered in order.
    /// A row that an undone attempt of this statement claimed keeps its entry.
    pub fn claim_excluded(&self, con: &locks::ConstraintId, key: Vec<Value>) -> u64 {
        if let Some(id) = self.kept_excluded(con, &key) {
            self.repeat(Claim::Excluded(con.clone(), id));
            return id;
        }
        let id = self.db.locks.add_excluded(self.id, self.pid, con, key);
        self.claims.borrow_mut().push(Claim::Excluded(con.clone(), id));
        id
    }

    /// The entry of an undone attempt of this statement for a row with this key, if it has not
    /// been claimed again.
    pub fn kept_excluded(&self, con: &locks::ConstraintId, key: &[Value]) -> Option<u64> {
        if lock(&self.undone).claims.is_empty() {
            return None;
        }
        let entries = self.db.locks.excluded_by(self.id, con);
        let undone = lock(&self.undone);
        let kept = |e: &locks::Excluded| {
            let claim = Claim::Excluded(con.clone(), e.id);
            undone.claims.contains(&claim) && !undone.repeated.contains(&claim)
        };
        let same = |e: &locks::Excluded| e.key.iter().map(Value::group_key).eq(key.iter().map(Value::group_key));
        entries.iter().find(|e| same(e) && kept(e)).map(|e| e.id)
    }

    /// The uncommitted rows other transactions wrote under exclusion constraint `con`.
    pub fn excluded_by_others(&self, con: &locks::ConstraintId) -> Vec<locks::Excluded> {
        self.db.locks.excluded_by_others(self.id, con)
    }

    /// Waits for the transaction that wrote an [`Txn::excluded_by_others`] row to end (or to
    /// undo it).
    pub fn await_excluded(&self, con: &locks::ConstraintId, id: u64) -> SqlResult<()> {
        self.db.locks.await_excluded(self.id, self.pid, con, id, &self.wait, &self.db.waits)
    }

    /// Locks a row a foreign key check or action found, waiting for a conflicting holder, and
    /// says whether the version is still current ([`Txn::lock_row`] without the restart).
    pub fn lock_found(&self, table: Oid, id: RowId, mode: locks::RowLockMode) -> SqlResult<bool> {
        if !self.db.locks.holds_row(self.id, (table, id), mode)
            && !matches!(self.lock_version(table, id, mode, LockWait::Block, true)?, Locked::Yes)
        {
            return Ok(false);
        }
        Ok(self.row_is_current(table, id))
    }

    /// Call before a check, or the whole statement, starts over because of what another
    /// transaction did: `statement_timeout` and a cancel request end it then also when it
    /// never waits.
    pub fn start_over(&self) -> SqlResult<()> {
        self.check_interrupts()?;
        if self.wait.statement_deadline.is_some_and(|d| std::time::Instant::now() >= d) {
            return Err(SqlError::new(code::QUERY_CANCELED, "canceling statement due to statement timeout"));
        }
        Ok(())
    }

    /// Blocks the session for `want`, or until it is asked to end or to cancel its statement.
    pub fn sleep(&self, want: std::time::Duration) -> SqlResult<()> {
        /// How long a request may go unseen.
        const STEP: std::time::Duration = std::time::Duration::from_millis(10);
        let started = std::time::Instant::now();
        loop {
            self.check_interrupts()?;
            let left = want.saturating_sub(started.elapsed());
            if left.is_zero() {
                return Ok(());
            }
            std::thread::sleep(left.min(STEP));
        }
    }

    /// A number that moves when a commit changes the rows of `table`, but not when it only
    /// changes other tables.
    pub fn committed_version(&self, table: Oid) -> u64 {
        self.db.current().version_of(table)
    }

    /// The rows of `table` in the latest committed state with this transaction's changes,
    /// whatever its isolation level.
    pub fn scan_current(&self, table: Oid) -> Vec<(RowId, Row)> {
        scan_with(&self.db.current(), &self.changes, table)
    }

    /// Whether [`Txn::scan_current`] has row version `id`: false once this transaction replaced or
    /// deleted it. Unlike [`Txn::self_modified`], it also takes versions newer than the snapshot.
    pub fn has_current(&self, table: Oid, id: RowId) -> bool {
        self.row_is_current(table, id) && !self.changes.get(&table).is_some_and(|c| c.deleted.contains(&id))
    }

    /// The rows DDL checks against a new constraint, index or partition bound: the newest committed ones
    /// at every isolation level, as in PostgreSQL, since the snapshot of a stricter level may lack rows
    /// that would break it. The caller's relation lock keeps writers out until this transaction ends.
    /// Rows laid out by a definition this transaction's catalog does not have are left to its COMMIT,
    /// which fails with `40001`; until then it gets those of its snapshot. A check that reads several
    /// `tables` gets all of them from the same state: half of each may break a rule that neither breaks.
    pub fn scan_to_check(&self, tables: &[Oid]) -> Vec<Vec<(RowId, Row)>> {
        let cur = self.db.current();
        let stricter = self.isolation != Isolation::ReadCommitted;
        let other_layout = stricter && tables.iter().any(|t| cur.catalog.row_layout_changed(&self.base.catalog, *t));
        let changed = |t: &Oid| cur.tables.get(t).map(Arc::as_ptr) != self.base.tables.get(t).map(Arc::as_ptr);
        // `tables` cannot name a partition others added since, but its rows had to be checked too.
        let arrived = |t: &Oid| {
            let had = self.base.catalog.partition_descendants(*t);
            let new = cur.catalog.partition_descendants(*t).into_iter().filter(|p| !had.iter().any(|h| h.oid == p.oid));
            new.map(|p| p.oid).any(|p| cur.tables.get(&p).is_some_and(|d| !d.rows.is_empty()))
        };
        if other_layout && tables.iter().any(|t| changed(t) || arrived(t)) {
            self.unchecked.set(true);
        }
        let scan = |t: &Oid| if stricter && !other_layout { scan_with(&cur, self.read_changes(), *t) } else { self.scan(*t) };
        tables.iter().map(scan).collect()
    }

    /// [`Txn::scan_current`], keeping the rows whose columns `cols` hold `key`.
    pub fn lookup_current(&self, def: &TableDef, cols: &[usize], key: &[Value]) -> Vec<(RowId, Row)> {
        lookup_with(&self.db.current(), &self.changes, def, cols, key)
    }

    /// Whether the committed state this transaction reads from has row version `id`, or it
    /// wrote that version itself.
    pub fn in_snapshot(&self, table: Oid, id: RowId) -> bool {
        self.changes.get(&table).is_some_and(|c| c.inserted.contains_key(&id))
            || self.base.tables.get(&table).is_some_and(|d| d.rows.contains_key(&id))
    }

    /// Whether this transaction wrote row version `id`, by an INSERT or UPDATE that is not undone. Not
    /// a committed one that its ALTER TABLE only stored again ([`Txn::rewrite`]).
    pub fn wrote_version(&self, table: Oid, id: RowId) -> bool {
        self.changes.get(&table).is_some_and(|c| c.inserted.contains_key(&id))
            && !self.base.tables.get(&table).is_some_and(|d| d.rows.contains_key(&id))
    }

    /// The rows of `table` this transaction wrote.
    pub fn inserted(&self, table: Oid) -> Vec<(RowId, Row)> {
        self.changes.get(&table).map(|c| c.inserted.iter().map(|(id, r)| (*id, r.clone())).collect()).unwrap_or_default()
    }

    /// [`Txn::inserted`], only the rows whose id is at least `from`.
    pub fn inserted_from(&self, table: Oid, from: RowId) -> Vec<(RowId, Row)> {
        self.changes.get(&table).map(|c| c.inserted.range(from..).map(|(id, r)| (*id, r.clone())).collect()).unwrap_or_default()
    }

    /// The highest id among the rows of [`Txn::inserted`].
    pub fn last_inserted(&self, table: Oid) -> Option<RowId> {
        self.changes.get(&table)?.inserted.keys().next_back().copied()
    }

    /// The latest committed catalog, which this transaction's snapshot may not show yet.
    pub fn committed_catalog(&self) -> Arc<Catalog> {
        Arc::clone(&self.db.current().catalog)
    }

    /// The statement restart (or `40001`) for a unique key a transaction committed after
    /// this statement's snapshot ([`Txn::committed_since_snapshot`]).
    pub fn concurrent_key(&self) -> SqlError {
        self.concurrent_change()
    }

    /// Latest committed rows of `table` this transaction's snapshot does not show and that
    /// it did not delete, keeping those whose columns `cols` hold `key` (all rows when
    /// `key` is None). Empty when nothing was committed to the table since the snapshot.
    pub fn committed_since_snapshot(&self, def: &TableDef, cols: &[usize], key: Option<&[Value]>) -> Vec<(RowId, Row)> {
        let cur = self.db.current();
        let Some(data) = cur.tables.get(&def.oid) else { return Vec::new() };
        let base = self.base.tables.get(&def.oid);
        if base.is_some_and(|b| Arc::ptr_eq(b, data)) {
            return Vec::new();
        }
        let changes = self.changes.get(&def.oid);
        let new = |id: &RowId| !base.is_some_and(|b| b.rows.contains_key(id)) && !changes.is_some_and(|c| c.deleted.contains(id));
        match key {
            Some(key) => {
                let spec = IndexSpec::new(def, cols);
                data.lookup(&spec, &spec.key_of(key))
                    .into_iter()
                    .filter(new)
                    .filter_map(|id| data.rows.get(&id).map(|r| (id, r.clone())))
                    .collect()
            }
            None => data.rows.iter().filter(|(id, _)| new(id)).map(|(id, r)| (*id, r.clone())).collect(),
        }
    }

    /// Sets how long statements may wait for locks (the session's settings, per statement).
    pub fn set_wait_limits(&mut self, limits: WaitLimits) {
        self.wait = limits;
    }

    /// How long the current statement may wait for a lock.
    pub fn wait_limits(&self) -> &WaitLimits {
        &self.wait
    }

    /// Starts recording the statement's row changes so [`Txn::undo_statement`] can undo
    /// them: at READ COMMITTED after any concurrent change, at the stricter levels only after it waited
    /// for a lock, to run by the catalog as it is then.
    pub fn begin_restartable(&mut self) {
        self.stmt_undo = Some(Vec::new());
        self.stmt_dirty = Dirty::No;
        self.stmt_claims = self.claims.get_mut().len();
        lock(&self.undone).repeated.clear();
        lock(&self.stats).record(Some(HashMap::new()));
    }

    /// Stops recording ([`Txn::begin_restartable`]).
    pub fn end_restartable(&mut self) {
        self.stmt_undo = None;
        lock(&self.stats).record(None);
        let Undone { claims, repeated } = std::mem::take(&mut *lock(&self.undone));
        let left: HashSet<Claim> = claims.difference(&repeated).cloned().collect();
        if !left.is_empty() {
            self.claims.get_mut().retain(|c| !left.contains(c));
            if let Some(fork) = self.side.get_mut() {
                fork.claims.get_mut().retain(|c| !left.contains(c));
            }
            self.db.locks.release_claims(self.id, &left.into_iter().collect::<Vec<_>>(), &self.db.waits);
        }
    }

    /// Starts a statement of a function inside the current statement: it is undone and rerun on its
    /// own ([`Txn::undo_nested`]), as Postgres gives it a snapshot of its own once it has its locks (at the
    /// stricter levels only the newest catalog, as [`Txn::begin_restartable`]). End it with [`Txn::end_nested`].
    pub fn begin_nested(&mut self) -> OuterStatement {
        let restartable = self.cursor_read.is_none();
        OuterStatement {
            undo: std::mem::replace(&mut self.stmt_undo, restartable.then(Vec::new)),
            dirty: std::mem::take(&mut self.stmt_dirty),
            claims: std::mem::replace(&mut self.stmt_claims, self.claims.borrow().len()),
            repeated: lock(&self.undone).repeated.clone(),
            stats: lock(&self.stats).record(restartable.then(HashMap::new)),
        }
    }

    /// Undoes the function statement begun with [`Txn::begin_nested`], keeping its locks, and
    /// starts it again. False when it cannot be undone ([`Txn::undo_statement`]).
    pub fn undo_nested(&mut self, outer: &OuterStatement) -> bool {
        // The calling statement's reads stay frozen.
        let frozen = self.frozen.take();
        let undone = self.undo_statement();
        self.frozen = frozen;
        if undone {
            self.stmt_undo = Some(Vec::new());
            self.stmt_claims = self.claims.get_mut().len();
            lock(&self.undone).repeated.clone_from(&outer.repeated);
        }
        undone
    }

    /// Ends a function's statement, whether it failed or not: its changes are now part of the
    /// calling statement's, which can be undone if both can.
    pub fn end_nested(&mut self, outer: OuterStatement) {
        let inner = self.stmt_undo.take();
        let clean = self.stmt_dirty.is_clean() && inner.is_some();
        self.stmt_dirty = if clean { outer.dirty } else { Dirty::Yes };
        self.stmt_undo = outer.undo;
        self.stmt_claims = outer.claims;
        lock(&self.stats).end_nested(outer.stats);
        if let (Some(log), Some(mut more)) = (&mut self.stmt_undo, inner) {
            log.append(&mut more);
        }
    }

    /// Whether a statement that meets a concurrent change now can be undone and rerun.
    pub fn can_restart(&self) -> bool {
        self.stmt_undo.is_some() && self.stmt_dirty.is_clean()
    }

    /// [`Txn::restart_after_wait`] for a statement that has changed definitions: it restarts if it changed nothing
    /// else, with the catalog from before it.
    pub fn restart_definitions(&self) -> SqlResult<()> {
        if self.stmt_undo.is_none() || matches!(self.stmt_dirty, Dirty::Yes) { Ok(()) } else { Err(self.lock_wait_restart()) }
    }

    /// Undoes the current statement's row changes so it can rerun after a concurrent change,
    /// keeping its locks (as Postgres keeps the locks its EvalPlanQual re-check took). False
    /// when it cannot: the statement truncated, set a savepoint or let functions write
    /// ([`Txn::with_side`]), or changed the catalog and does not restart by [`Txn::restart_definitions`].
    pub fn undo_statement(&mut self) -> bool {
        // Unsettled function writes belong to this statement: dropping them undoes them.
        if let Some(mut fork) = self.side.get_mut().take() {
            fork.settle();
            self.held_rows.get_mut().append(fork.held_rows.get_mut());
            self.claims.get_mut().append(fork.claims.get_mut());
        }
        let Some(log) = self.stmt_undo.take() else { return false };
        match std::mem::take(&mut self.stmt_dirty) {
            Dirty::No => {}
            Dirty::Catalog(before) if self.lock_restart.load(Ordering::SeqCst) => {
                (self.catalog, self.catalog_base_version, self.catalog_base) = (before.catalog, before.version, before.base);
                self.own_catalog_rows.take();
            }
            dirty => {
                self.stmt_dirty = dirty;
                return false;
            }
        }
        // What it claimed stays claimed ([`Undone`]).
        let claims = self.claims.get_mut();
        let mark = self.stmt_claims.min(claims.len());
        lock(&self.undone).claims.extend(claims[mark..].iter().cloned());
        lock(&self.stats).undo();
        for u in log.into_iter().rev() {
            match u {
                Undo::File(relation, node, made) => {
                    match node {
                        Some(node) => self.files.nodes.insert(relation, node),
                        None => self.files.nodes.remove(&relation),
                    };
                    match made {
                        Some(level) => self.files.made.insert(relation, level),
                        None => self.files.made.remove(&relation),
                    };
                }
                Undo::Inserted(t, id) => {
                    if let Some(ch) = self.changes.get_mut(&t) {
                        ch.remove_inserted(id);
                    }
                }
                Undo::Table(t, Some(before)) => drop(self.changes.insert(t, *before)),
                Undo::Table(t, None) => drop(self.changes.remove(&t)),
                Undo::Deleted(t, id, Some(row)) => self.changes.entry(t).or_default().insert(id, row),
                Undo::Deleted(t, id, None) => {
                    if let Some(ch) = self.changes.get_mut(&t) {
                        ch.deleted.remove(&id);
                    }
                }
            }
        }
        // A deferred cursor's query keeps its DECLARE-time changes; its rerun takes a
        // fresh committed base ([`Txn::enter_snapshot`]).
        self.frozen = match self.cursor_read.as_mut() {
            Some(c) => {
                c.rerun = true;
                Some(c.changes.clone())
            }
            None => None,
        };
        true
    }

    /// An error aborted the transaction block (or, under a savepoint, the work since it):
    /// as Postgres' abort does, releases the locks and unique keys taken since the latest
    /// savepoint (all of them without one), so waiters need not wait for the ROLLBACK.
    pub fn release_locks_on_error(&mut self) {
        let Some(sp) = self.savepoints.last() else {
            self.held_rows.get_mut().clear();
            self.claims.get_mut().clear();
            self.db.locks.release_all(self.id, self.pid, &self.db.waits);
            // Transaction-level advisory locks go with the aborted transaction too.
            self.db.advisory_release(self.pid, true);
            return;
        };
        let (rows, claims, tables) = (sp.row_locks, sp.claims, sp.table_locks);
        let released: Vec<_> = self.held_rows.get_mut().drain(rows..).collect();
        self.db.locks.release_rows(self.id, &released, &self.db.waits);
        let released: Vec<_> = self.claims.get_mut().drain(claims..).collect();
        self.db.locks.release_claims(self.id, &released, &self.db.waits);
        self.db.locks.release_tables_from(self.id, tables, &self.db.waits);
    }

    /// `LOCK TABLE ... IN mode MODE [NOWAIT]`: waits for conflicting locks (within the
    /// statement's wait limits) unless `nowait`, which fails with `55P03`.
    pub fn lock_table(&self, table: Oid, table_name: &str, mode: locks::TableLockMode, nowait: bool) -> SqlResult<()> {
        let wait = if nowait { LockWait::NoWait } else { LockWait::Block };
        match self.db.locks.acquire_table((self.id, self.pid), table, mode, wait, &self.wait, &self.db.waits)? {
            locks::Acquired::Busy => {
                Err(SqlError::new(code::LOCK_NOT_AVAILABLE, format!("could not obtain lock on relation \"{table_name}\"")))
            }
            locks::Acquired::Granted { .. } => Ok(()),
        }
    }

    /// Whether this transaction holds a lock on `table`, in any mode.
    pub fn has_lock_on(&self, table: Oid) -> bool {
        self.db.locks.holds_table(self.id, table)
    }

    /// Takes the relation lock a statement implicitly takes at run time (`nextval`'s ROW
    /// EXCLUSIVE on a sequence), held to the end of the transaction. Waits for a conflicting
    /// lock; returns whether it waited.
    pub fn lock_relation(&self, table: Oid, mode: locks::TableLockMode) -> SqlResult<bool> {
        match self.db.locks.acquire_table((self.id, self.pid), table, mode, LockWait::Block, &self.wait, &self.db.waits)? {
            locks::Acquired::Granted { waited } => Ok(waited),
            locks::Acquired::Busy => Ok(false),
        }
    }

    /// A handle that takes this transaction's relation locks while a statement is analyzed.
    pub fn locker(&self) -> Locker {
        Locker {
            db: Arc::clone(&self.db),
            owner: self.id,
            pid: self.pid,
            wait: self.wait,
            restartable: self.can_restart(),
            base: self.cursor_read.is_none().then(|| Arc::clone(&self.base)),
            newest_rows: self.isolation == Isolation::ReadCommitted,
            restarted: Arc::clone(&self.lock_restart),
        }
    }

    /// [`Txn::locker`] for a query of a volatile function that reads this transaction: it is told to
    /// restart although the calling statement cannot, to run on a new snapshot instead.
    pub fn query_locker(&self) -> Locker {
        let restartable = self.cursor_read.is_none();
        Locker { restartable: restartable || self.can_restart(), ..self.locker() }
    }

    /// Whether the statement just restarted did so because it waited for a relation lock
    /// ([`Locker::lock`]); clears the mark. Such a restart makes progress (the lock is held
    /// now), so it does not count against the restart cap.
    pub fn take_lock_restart(&self) -> bool {
        self.lock_restart.swap(false, std::sync::atomic::Ordering::SeqCst)
    }

    /// Sets the backend that runs this transaction (`pg_locks.pid` of its locks).
    pub fn set_backend_pid(&mut self, pid: i32) {
        self.pid = pid;
        self.db.waits.transaction_started(pid, self.id);
    }

    /// Fails when the session was asked to end, or to cancel its statement. For loops that can run
    /// for long; it costs an atomic load while nobody asks anything.
    pub fn check_interrupts(&self) -> SqlResult<()> {
        if self.wait.interruptible { self.db.waits.interrupted(self.pid) } else { Ok(()) }
    }

    /// The error of a cancel request was caught, or ended the statement: the session goes on.
    pub fn cancel_seen(&self) {
        self.db.waits.cancel_seen(self.pid);
    }

    /// Whether the row version this transaction sees is still the latest committed one (or
    /// one this transaction wrote).
    fn row_is_current(&self, table: Oid, id: RowId) -> bool {
        if self.changes.get(&table).is_some_and(|c| c.inserted.contains_key(&id)) {
            return true;
        }
        self.db.current().tables.get(&table).is_some_and(|d| d.rows.contains_key(&id))
    }
}

/// Takes relation locks on behalf of a transaction ([`Txn::locker`]).
#[derive(Clone, Debug)]
pub struct Locker {
    db: Arc<Database>,
    owner: u64,
    pid: i32,
    wait: WaitLimits,
    /// The statement can be undone and rerun ([`Txn::undo_statement`]).
    restartable: bool,
    /// The committed state the statement reads; `None` while it reads the older snapshot of a
    /// cursor's DECLARE, which a restart would lose.
    base: Option<Arc<DbState>>,
    /// A rerun reads other rows too (READ COMMITTED), not only by another catalog.
    newest_rows: bool,
    restarted: Arc<std::sync::atomic::AtomicBool>,
}

impl Locker {
    /// Locks a relation, waiting for a conflicting lock. A statement that waited analyzed
    /// the catalog and took its snapshot before the holder ended, as Postgres does not: it is
    /// restarted ([`code::STATEMENT_RESTART`]) holding the lock, so its rerun starts from what the
    /// holder committed (at the stricter levels only from its catalog). So is one that did not wait because a
    /// change of the relation was committed just before, after the statement started, or one of its
    /// rows if the lock keeps writers out: the statement may check them all.
    pub fn lock(&self, table: Oid, mode: locks::TableLockMode) -> SqlResult<()> {
        match self.db.locks.acquire_table((self.owner, self.pid), table, mode, LockWait::Block, &self.wait, &self.db.waits)? {
            locks::Acquired::Granted { waited } if self.restartable && (waited || self.changed(table, mode)) => {
                self.restarted.store(true, std::sync::atomic::Ordering::SeqCst);
                Err(SqlError::new(code::STATEMENT_RESTART, "statement restart after a lock wait"))
            }
            _ => Ok(()),
        }
    }

    /// Whether another transaction changed the relation since the statement started, or its rows if
    /// `mode` conflicts with the lock of their writers.
    fn changed(&self, table: Oid, mode: locks::TableLockMode) -> bool {
        const ROW_EXCLUSIVE: locks::TableLockMode = 3;
        let Some(base) = &self.base else { return false };
        let cur = self.db.current();
        let version = |s: &DbState| s.tables.get(&table).map_or(0, |d| d.version);
        (self.newest_rows && locks::table_conflicts(mode, ROW_EXCLUSIVE) && version(&cur) != version(base))
            || (!Arc::ptr_eq(&base.catalog, &cur.catalog) && cur.catalog.relation_changed(&base.catalog, table))
    }
}

/// A row change of the current statement, as [`Txn::undo_statement`] reverses it.
#[derive(Debug)]
enum Undo {
    /// The changes to a table before the statement replaced them ([`Txn::log_table`]).
    Table(Oid, Option<Box<TableChanges>>),
    Inserted(Oid, RowId),
    /// The `relfilenode` of a relation and its level ([`Files`]) before the statement gave it another.
    File(Oid, Option<Oid>, Option<usize>),
    /// A deleted row id, with the row when the transaction had inserted it itself.
    Deleted(Oid, RowId, Option<Row>),
}

/// What the current statement changed that its undo log cannot reverse.
#[derive(Debug, Default)]
enum Dirty {
    #[default]
    No,
    /// Only the transaction's catalog, which was this.
    Catalog(Box<CatalogBefore>),
    Yes,
}

impl Dirty {
    fn is_clean(&self) -> bool {
        matches!(self, Dirty::No)
    }
}

/// The catalog of a [`Txn`] when a statement first changed it.
#[derive(Debug)]
struct CatalogBefore {
    catalog: Option<Catalog>,
    version: u64,
    base: Option<Arc<Catalog>>,
}

/// The outcome of [`Txn::lock_version`].
enum Locked {
    Yes,
    /// The version is no longer the latest. The one found by following it is locked.
    Outdated,
    /// Another transaction has it (NOWAIT and SKIP LOCKED).
    Busy,
}

/// What a lock request does when another transaction holds a conflicting lock.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LockWait {
    /// Wait for the holder's transaction to end.
    Block,
    NoWait,
    SkipLocked,
}

impl Txn {
    /// Adds what the transaction counted to the database's statistics.
    fn end_stats(&self) {
        let mut ended = lock(&self.stats);
        if ended.is_empty() {
            return;
        }
        // Not a snapshot: a commit copies a state that is shared.
        let state = self.db.state.read().unwrap_or_else(PoisonError::into_inner);
        let exists = |oid| state.catalog.table_by_oid(oid).is_some() || state.catalog.index_by_oid(oid).is_some();
        self.db.stats.add(&mut ended, self.committed, exists);
    }
}

impl Drop for Txn {
    fn drop(&mut self) {
        // An unsettled copy's sequence undo runs first: it holds the later states.
        drop(self.side.get_mut().take());
        if self.forked {
            return;
        }
        self.end_stats();
        self.db.locks.release_all(self.id, self.pid, &self.db.waits);
        if self.isolation == Isolation::Serializable {
            let mut ssi = lock(&self.db.ssi);
            ssi.active.remove(&self.id);
            // Records no in-flight serializable transaction can conflict with are done.
            match ssi.active.values().min().copied() {
                Some(oldest) => ssi.committed.retain(|r| r.seq > oldest),
                None => ssi.committed.clear(),
            }
        }
    }
}

fn scan_with(base: &DbState, changes: &HashMap<Oid, TableChanges>, table: Oid) -> Vec<(RowId, Row)> {
    let changes = changes.get(&table);
    let mut out = Vec::new();
    let truncated = changes.is_some_and(|c| c.truncated);
    if !truncated && let Some(data) = base.tables.get(&table) {
        for (id, row) in &data.rows {
            if changes.is_some_and(|c| c.deleted.contains(id)) {
                continue;
            }
            out.push((*id, row.clone()));
        }
    }
    if let Some(c) = changes {
        out.extend(c.inserted.iter().map(|(id, r)| (*id, r.clone())));
        if !truncated && !c.inserted.is_empty() {
            out.sort_by_key(|(id, _)| *id);
        }
    }
    out
}

fn get_with(base: &DbState, changes: &HashMap<Oid, TableChanges>, table: Oid, id: RowId) -> Option<Row> {
    let changes = changes.get(&table);
    if let Some(r) = changes.and_then(|c| c.inserted.get(&id)) {
        return Some(r.clone());
    }
    if changes.is_some_and(|c| c.truncated || c.deleted.contains(&id)) {
        return None;
    }
    base.tables.get(&table).and_then(|d| d.rows.get(&id).cloned())
}

fn lookup_with(base: &DbState, changes: &HashMap<Oid, TableChanges>, def: &TableDef, cols: &[usize], key: &[Value]) -> Vec<(RowId, Row)> {
    let spec = IndexSpec::new(def, cols);
    let key = spec.key_of(key);
    let changes = changes.get(&def.oid);
    let mut out = Vec::new();
    if !changes.is_some_and(|c| c.truncated)
        && let Some(data) = base.tables.get(&def.oid)
    {
        for id in data.lookup(&spec, &key) {
            if !changes.is_some_and(|c| c.deleted.contains(&id))
                && let Some(row) = data.rows.get(&id)
            {
                out.push((id, row.clone()));
            }
        }
    }
    if let Some(c) = changes {
        let ids = c.index.borrow_mut().lookup(&spec, &key, &c.inserted);
        out.extend(ids.into_iter().filter_map(|id| c.inserted.get(&id).map(|r| (id, r.clone()))));
    }
    out.sort_by_key(|(id, _)| *id);
    out
}

/// A state holding nothing, for a committing transaction to drop its snapshot.
fn empty_state() -> Arc<DbState> {
    static EMPTY: OnceLock<Arc<DbState>> = OnceLock::new();
    Arc::clone(EMPTY.get_or_init(|| Arc::new(DbState { catalog: Arc::new(Catalog::new()), ..Default::default() })))
}

/// A table a transaction inserted into, as its commit would leave it ([`Txn::commit_checked`]).
pub struct CommitTable<'a> {
    def: &'a TableDef,
    /// The latest committed rows (None when the transaction truncated or created the table).
    committed: Option<&'a TableData>,
    changes: &'a TableChanges,
}

impl CommitTable<'_> {
    /// The table's definition, as the committing transaction sees it.
    pub fn def(&self) -> &TableDef {
        self.def
    }

    /// The rows this transaction inserted (an UPDATE's new versions included), in id order.
    pub fn inserted(&self) -> impl Iterator<Item = (RowId, &Row)> {
        self.changes.inserted.iter().map(|(id, r)| (*id, r))
    }

    /// The latest committed rows this transaction keeps (it did not delete them), in id order.
    pub fn committed(&self) -> impl Iterator<Item = (RowId, &Row)> {
        self.committed.into_iter().flat_map(|d| d.rows.iter()).filter(|(id, _)| !self.changes.deleted.contains(id)).map(|(id, r)| (*id, r))
    }

    /// The rows of [`CommitTable::committed`] whose columns `cols` hold `key` (compared by
    /// [`Value::group_key`]), through the committed state's hash index.
    pub fn committed_with_key(&self, cols: &[usize], key: &[Value]) -> Vec<(RowId, &Row)> {
        let Some(data) = self.committed else { return Vec::new() };
        let spec = IndexSpec::new(self.def, cols);
        data.lookup(&spec, &spec.key_of(key))
            .into_iter()
            .filter(|id| !self.changes.deleted.contains(id))
            .filter_map(|id| data.rows.get_key_value(&id).map(|(id, r)| (*id, r)))
            .collect()
    }
}

/// Re-validates plain-column unique indexes for rows inserted by a committing transaction
/// against everything committed concurrently (Postgres would have blocked on the conflicting
/// insert and then raised the same error). `committed` is the latest committed data the
/// transaction's changes apply to (None when it truncated or created the table). Expression
/// and partial unique indexes are re-checked by the caller of [`Txn::commit_checked`].
fn recheck_unique(def: &TableDef, committed: Option<&TableData>, ch: &TableChanges) -> SqlResult<()> {
    for idx in def.indexes.iter().filter(|i| i.unique && i.ready && i.exprs.is_empty() && i.predicate.is_none()) {
        let spec = IndexSpec::new(def, &idx.columns);
        let mut inserted: HashMap<IndexKey, RowId> = HashMap::new();
        for (id, row) in &ch.inserted {
            let key = spec.key(row);
            if !idx.nulls_not_distinct && key.contains(&GroupKey::Null) {
                continue;
            }
            let dup = committed.is_some_and(|d| d.lookup(&spec, &key).iter().any(|other| other != id && !ch.deleted.contains(other)))
                || inserted.insert(key, *id).is_some();
            if dup {
                let labels = idx.columns.iter().map(|&c| def.columns[c].name.as_str()).collect::<Vec<_>>().join(", ");
                let values = idx
                    .columns
                    .iter()
                    .map(|&c| {
                        let value = row.get(c).unwrap_or(&Value::Null);
                        if value.is_null() {
                            "null".to_owned()
                        } else {
                            pgmem_types::text::encode(value, &value.natural_type()).unwrap_or_default()
                        }
                    })
                    .collect::<Vec<_>>()
                    .join(", ");
                return Err(SqlError::new(
                    code::UNIQUE_VIOLATION,
                    format!("duplicate key value violates unique constraint \"{}\"", idx.name),
                )
                .with_detail(format!("Key ({labels})=({values}) already exists."))
                .with_constraint(&idx.name)
                .with_table(&def.name));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
