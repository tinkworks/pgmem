//! INSERT / UPDATE / DELETE execution with constraint enforcement.
//!
//! Each statement first computes all of its effects against the snapshot it reads (so it
//! never sees its own changes, as in Postgres), then validates them against the table's
//! final state and applies them to the transaction.

use crate::after_triggers::{self, Origin};
use crate::bind::dml::{RowRules, UniqueCheck};
use crate::bind::expr::coerce_assignment;
use crate::bind::{Binder, DeletePlan, InsertPlan, InsertRows, SYSTEM_COLUMNS, UpdatePlan};
use crate::copy_rows::{Progress, Stage};
use crate::eval::{EvalCtx, StatementState, eval, eval_pred};
use crate::fk_compare::{ComparedKey, KeyTypes};
use crate::plan::{Expr, Row};
use crate::run::{each_row, run};
use crate::session::SessionEnv;
use pgmem_catalog::{ConstraintKind, FkAction, Oid, TableDef};
use pgmem_storage::locks::RowLockMode;
use pgmem_storage::{Isolation, LockWait, RowId, Txn};
use pgmem_types::{GroupKey, SqlError, SqlResult, Value, code, row_key, text};
use std::collections::{BTreeMap, HashSet, VecDeque};
use std::rc::Rc;
use std::sync::Arc;

mod arbiters;
pub(crate) mod commit_unique;
pub(crate) mod defaults;
mod exclusion;
mod indexed;
mod kept_keys;
mod unique;

use arbiters::{Arbiters, Conflict};
use kept_keys::{KeptKeys, KeyOf, RowsByKey};
use unique::Inserter;

use crate::functions::Exec;
use crate::scan_counts::count_lookups;
use crate::triggers::{self, Event, TriggerList};
use pgmem_catalog::TriggerTiming;

/// A statement's triggers on its target table, loaded once.
struct Triggers {
    before_row: TriggerList,
    after_row: Rc<TriggerList>,
    before_stmt: TriggerList,
    after_stmt: TriggerList,
    /// The statement is part of one on the table's partitioned table (or inheritance parent).
    routed: bool,
}

impl Triggers {
    fn load(txn: &Txn, table: &TableDef, event: Event, updated: Option<&[String]>, env: &SessionEnv, state: &StatementState) -> Triggers {
        // A leaf partition's statement triggers do not fire for statements on its partitioned
        // table (that table's own do).
        let routed = state.routed_leaf.take() == Some(table.oid);
        let stmt = |when| if routed { Vec::new() } else { triggers::load(txn, table, event, when, false, updated, env) };
        Triggers {
            before_row: triggers::load(txn, table, event, TriggerTiming::Before, true, updated, env),
            after_row: Rc::new(triggers::load(txn, table, event, TriggerTiming::After, true, updated, env)),
            before_stmt: stmt(TriggerTiming::Before),
            after_stmt: stmt(TriggerTiming::After),
            routed,
        }
    }

    fn statement(
        &self,
        when: TriggerTiming,
        table: &TableDef,
        event: Event,
        txn: &mut Txn,
        env: &SessionEnv,
        state: &StatementState,
    ) -> SqlResult<()> {
        if self.routed {
            return Ok(());
        }
        let list = if when == TriggerTiming::Before { &self.before_stmt } else { &self.after_stmt };
        triggers::statement(list.clone(), table, event, when, &Origin::default(), txn, env, state)
    }

    /// Queues the AFTER ROW triggers for changed rows (new, old) of `table`, and collects the rows
    /// for the transition tables of the statement's AFTER triggers.
    fn changed<'r>(
        &self,
        table: &Arc<TableDef>,
        event: Event,
        rows: impl Iterator<Item = (Option<&'r Row>, Option<&'r Row>)> + Clone,
        txn: &Txn,
        state: &StatementState,
    ) {
        after_triggers::queue_rows(state, &self.after_row, table, event, rows.clone(), &Origin::default());
        let root = if self.routed { after_triggers::statement_root(state) } else { None };
        // An UPDATE that moves a row to another partition stores it with an INSERT.
        let moves = event == Event::Insert && state.moved_rows.borrow().as_ref().is_some_and(|m| m.storing);
        let event = if moves { Event::Update } else { event };
        after_triggers::collect(txn, state, root.as_deref().unwrap_or(table), table, event, rows);
    }
}

/// Whether this transaction, or a function the statement called, changed or deleted row `id`.
fn self_modified(table: &TableDef, id: RowId, ctx: &EvalCtx) -> bool {
    ctx.txn.self_modified(table.oid, id) || ctx.txn.side_self_modified(table.oid, id)
}
mod merge;

pub(crate) use exclusion::validate as validate_exclusion;

/// Checks the rows this transaction wrote against deferred unique or exclusion constraint
/// `name` (COMMIT, SET CONSTRAINTS IMMEDIATE), waiting for other transactions as the immediate
/// checks do. `stored` is what the statements noted of the rows ([`triggers::Deferred::Check`]).
pub(crate) fn check_deferred(rules: &RowRules, name: &str, stored: &[triggers::Stored], ctx: &EvalCtx) -> SqlResult<()> {
    let mut rows = ctx.txn.inserted(rules.table.oid);
    rows.iter_mut().for_each(|(_, r)| pad(r, &rules.table));
    check_written(rules, name, &rows.iter().map(|(id, new)| Written { id: *id, old: None, new }).collect::<Vec<_>>(), stored, ctx)
}

/// A current row version that this transaction stored, and the one it replaced if its keys were
/// checked: a key that it keeps is not checked again.
#[derive(Clone, Copy)]
struct Written<'a> {
    id: RowId,
    old: Option<&'a Row>,
    new: &'a Row,
}

/// Checks `rows` against unique or exclusion constraint `name`, as [`check_deferred`] does.
fn check_written(rules: &RowRules, name: &str, rows: &[Written], stored: &[triggers::Stored], ctx: &EvalCtx) -> SqlResult<()> {
    unique::check_written(rules, name, rows, ctx)?;
    exclusion::check_written(rules, name, rows, stored, ctx)
}

pub use merge::exec_merge;

/// Output of a DML statement: affected-row count and RETURNING rows.
pub struct DmlResult {
    pub count: u64,
    pub rows: Vec<Row>,
}

/// The system column values (`bind::SYSTEM_COLUMNS` order) of the row stored as `id` (None:
/// not stored yet). pgmem has no tuple headers: `ctid` and `xmin` derive from the row id,
/// which changes with every new row version, as theirs do.
pub fn system_values(table: pgmem_catalog::Oid, id: Option<RowId>, xmax: i64) -> [Value; 6] {
    let id = id.unwrap_or(0);
    #[allow(clippy::cast_possible_truncation)]
    let ctid = Value::Tid((id >> 16) as u32, (id & 0xffff) as u16);
    let xmin = Value::Int8(i64::try_from(id & 0xffff_ffff).unwrap_or(0));
    [ctid, xmin, Value::Int8(0), Value::Int8(xmax), Value::Int8(0), Value::Oid(table)]
}

fn display(v: &Value) -> String {
    if v.is_null() { "null".into() } else { text::encode(v, &v.natural_type()).unwrap_or_default() }
}

/// `Failing row contains (1, null, x).`, or `Failing row contains (a, c) = (1, x).` with only
/// the columns the role may see; None when it may see none.
pub(crate) fn failing_row(table: &TableDef, row: &Row) -> Option<String> {
    // A row routed into a partition reads in the statement target's layout.
    if let Some(root) = crate::detail_privileges::routed_layout(table) {
        let mapped: Row =
            root.columns.iter().map(|c| table.column_index(&c.name).and_then(|i| row.get(i).cloned()).unwrap_or(Value::Null)).collect();
        return describe_row(&root, &mapped);
    }
    describe_row(table, row)
}

fn describe_row(table: &TableDef, row: &Row) -> Option<String> {
    let value = |i: usize| display(row.get(i).unwrap_or(&Value::Null));
    match crate::detail_privileges::row_columns(table) {
        None => {
            let vals: Vec<String> = table.live_columns().map(|(i, _)| value(i)).collect();
            Some(format!("Failing row contains ({}).", vals.join(", ")))
        }
        Some(cols) if cols.is_empty() => None,
        Some(cols) => {
            let names: Vec<&str> = cols.iter().map(|&i| table.columns[i].name.as_str()).collect();
            let vals: Vec<String> = cols.iter().map(|&i| value(i)).collect();
            Some(format!("Failing row contains ({}) = ({}).", names.join(", "), vals.join(", ")))
        }
    }
}

/// `e` with DETAIL `detail`, when there is one.
pub(crate) fn with_detail(e: SqlError, detail: Option<String>) -> SqlError {
    match detail {
        Some(d) => e.with_detail(d),
        None => e,
    }
}

pub(crate) fn pad(row: &mut Row, table: &TableDef) {
    while row.len() < table.columns.len() {
        let i = row.len();
        row.push(table.columns[i].missing.clone());
    }
}

fn check_not_null(table: &TableDef, row: &Row) -> SqlResult<()> {
    for (i, c) in table.live_columns() {
        if c.not_null && row.get(i).is_none_or(Value::is_null) {
            return Err(with_detail(
                SqlError::new(
                    code::NOT_NULL_VIOLATION,
                    format!("null value in column \"{}\" of relation \"{}\" violates not-null constraint", c.name, table.name),
                ),
                failing_row(table, row),
            )
            .with_table(&table.name)
            .with_column(&c.name));
        }
    }
    Ok(())
}

fn check_checks(rules: &RowRules, row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
    for (name, pred) in &rules.checks {
        // A CHECK passes unless it is FALSE (NULL passes).
        if matches!(eval(pred, row, ctx)?, Value::Bool(false)) {
            return Err(with_detail(
                SqlError::new(
                    code::CHECK_VIOLATION,
                    format!("new row for relation \"{}\" violates check constraint \"{name}\"", rules.table.name),
                ),
                failing_row(&rules.table, row),
            )
            .with_table(&rules.table.name)
            .with_constraint(name));
        }
    }
    Ok(())
}

fn check_option_violation(table: &TableDef, view: &str, row: &Row) -> SqlError {
    with_detail(SqlError::new("44000", format!("new row violates check option for view \"{view}\"")), failing_row(table, row))
}

/// WITH CHECK OPTION: a row written through a view must satisfy its WHERE.
fn check_view_options(table: &TableDef, checks: &[(String, crate::plan::Expr)], row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
    if checks.is_empty() {
        return Ok(());
    }
    // A view's condition can read the system columns.
    let mut whole = row.clone();
    whole.extend(system_values(table.oid, None, 0));
    for (view, pred) in checks {
        if !eval_pred(pred, &whole, ctx)? {
            return Err(check_option_violation(table, view, row));
        }
    }
    Ok(())
}

/// ON CONFLICT DO UPDATE through views: each must show the existing row `id`.
fn check_shown(table: &TableDef, filters: &[(String, crate::plan::Expr)], id: RowId, row: &Row, ctx: &EvalCtx) -> SqlResult<()> {
    if filters.is_empty() {
        return Ok(());
    }
    let mut whole = row.clone();
    whole.extend(system_values(table.oid, Some(id), 0));
    for (view, pred) in filters {
        if !eval_pred(pred, &whole, ctx)? {
            return Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("conflicting row is not visible through view \"{view}\""),
            ));
        }
    }
    Ok(())
}

fn apply_generated(rules: &RowRules, row: &mut Row, ctx: &EvalCtx) -> SqlResult<()> {
    for (i, g) in rules.generated.iter().enumerate() {
        if let Some(g) = g {
            let col = &rules.table.columns[i];
            // Virtual columns are computed when read; only a NOT NULL constraint needs the
            // value checked at write time, as Postgres does.
            if col.generated_kind == pgmem_ir::GeneratedKind::Virtual && !col.not_null {
                row[i] = Value::Null;
                continue;
            }
            let v = eval(g, row, ctx)?;
            row[i] = v;
        }
    }
    Ok(())
}

/// The key of `row` in a unique index, or None if the index doesn't apply (NULL in a key
/// column, or the partial-index predicate is false).
fn unique_key(u: &UniqueCheck, row: &Row, ctx: &EvalCtx) -> SqlResult<Option<Vec<GroupKey>>> {
    if let Some(p) = &u.predicate
        && !eval_pred(p, row, ctx)?
    {
        return Ok(None);
    }
    let vals: Vec<Value> = if u.exprs.is_empty() {
        u.columns.iter().map(|c| row.get(*c).cloned().unwrap_or(Value::Null)).collect()
    } else {
        u.exprs.iter().map(|e| eval(e, row, ctx)).collect::<SqlResult<Vec<_>>>()?
    };
    if !u.nulls_not_distinct && vals.iter().any(Value::is_null) {
        return Ok(None);
    }
    Ok(Some(row_key(&vals, &u.padded)))
}

fn unique_violation(table: &TableDef, u: &UniqueCheck, row: &Row, ctx: &EvalCtx) -> SqlError {
    let (cols, vals): (Vec<String>, Vec<String>) = if u.exprs.is_empty() {
        u.columns.iter().map(|c| (table.columns[*c].name.clone(), display(row.get(*c).unwrap_or(&Value::Null)))).unzip()
    } else {
        u.exprs
            .iter()
            .enumerate()
            .map(|(i, e)| {
                (
                    u.labels.get(u.columns.len() + i).cloned().unwrap_or_else(|| "expr".into()),
                    eval(e, row, ctx).map(|v| display(&v)).unwrap_or_default(),
                )
            })
            .unzip()
    };
    let keys: Vec<Option<usize>> = if u.exprs.is_empty() { u.columns.iter().map(|c| Some(*c)).collect() } else { vec![None] };
    let detail = crate::detail_privileges::key_visible(table.oid, keys)
        .then(|| format!("Key ({})=({}) already exists.", cols.join(", "), vals.join(", ")));
    with_detail(SqlError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", u.name)), detail)
        .with_table(&table.name)
        .with_constraint(&u.name)
}

/// Whether the index `name` enforces a DEFERRABLE constraint (checked at statement end or
/// commit rather than row by row).
fn deferrable(rules: &RowRules, name: &str) -> bool {
    rules.table.index_constraint(name).is_some_and(|c| c.deferrable)
}

fn key_equal(a: &[Value], b: &[Value]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|(x, y)| !x.is_null() && !y.is_null() && pgmem_types::compare_values(x, y).is_ok_and(|o| o.is_eq()))
}

/// The values of `columns` in `r`.
fn key_values(r: &Row, columns: &[usize]) -> Vec<Value> {
    columns.iter().map(|c| r.get(*c).cloned().unwrap_or(Value::Null)).collect()
}

/// The first of `keys` that equals `key`, both as their foreign key compares them.
fn key_position(keys: &[ComparedKey], key: &ComparedKey) -> Option<usize> {
    let key = key.as_ref()?;
    keys.iter().position(|k| k.as_ref().is_some_and(|k| key_equal(k, key)))
}

/// The statement's view of constraint timing: deferred checks are queued, not run.
#[derive(Clone, Copy)]
pub(crate) struct Checks<'a> {
    pub env: &'a SessionEnv,
    pub state: &'a StatementState,
}

impl Checks<'_> {
    /// Foreign keys are enforced by origin-only triggers: `session_replication_role = replica`
    /// skips their checks and referential actions.
    fn skips_foreign_keys(&self) -> bool {
        self.env.setting("session_replication_role").is_some_and(|r| r.eq_ignore_ascii_case("replica"))
    }

    fn is_deferred(&self, con: &pgmem_catalog::Constraint) -> bool {
        self.env.constraint_modes.deferred(con)
    }

    /// True (and the check queued for commit) when `con` of `table` is deferred.
    fn defer(&self, table: &TableDef, con: &pgmem_catalog::Constraint) -> bool {
        if !self.is_deferred(con) {
            return false;
        }
        let stored = self.state.stored.borrow_mut().extract_if(.., |(c, _)| *c == con.oid).map(|(_, s)| s).collect();
        triggers::queue_check(&mut self.state.deferred.borrow_mut(), table.oid, con.oid, Arc::new(stored));
        true
    }
}

/// The parent rows a foreign key check reads: those in the latest committed state at READ
/// COMMITTED, where Postgres takes a snapshot per check, else the transaction's.
struct Parents<'a> {
    table: &'a TableDef,
    columns: &'a [usize],
    types: KeyTypes,
    fresh: bool,
    /// The table, id and key of every row, read when an index lookup does not find a key.
    all: Option<Vec<(Oid, RowId, ComparedKey)>>,
}

impl Parents<'_> {
    /// The stored row that `key` of a referencing row references: its table (a partition of a partitioned
    /// parent) and id.
    fn find(&mut self, key: &[Value], txn: &Txn) -> SqlResult<Option<(Oid, RowId)>> {
        let Some(compared) = self.types.child(key.to_vec())? else { return Ok(None) };
        if !txn.catalog().is_partitioned(self.table.oid) {
            let probe = self.types.probe(key, &compared);
            let rows = if self.fresh {
                txn.lookup_current(self.table, self.columns, &probe)
            } else {
                txn.lookup_latest(self.table, self.columns, &probe)
            };
            for (id, mut p) in rows {
                pad(&mut p, self.table);
                if self.types.parent(key_values(&p, self.columns))?.is_some_and(|p| key_equal(&compared, &p)) {
                    return Ok(Some((self.table.oid, id)));
                }
            }
        }
        let all = match &mut self.all {
            Some(all) => all,
            none => {
                let rows = crate::partition::latest_rows(txn, self.table, self.fresh).into_iter();
                let keys = rows.map(|(oid, id, p)| Ok((oid, id, self.types.parent(key_values(&p, self.columns))?)));
                none.insert(keys.collect::<SqlResult<_>>()?)
            }
        };
        Ok(all.iter().find(|(_, _, p)| p.as_ref().is_some_and(|p| key_equal(&compared, p))).map(|(oid, id, _)| (*oid, *id)))
    }

    /// Whether a parent row has key `key`, locking it FOR KEY SHARE as Postgres' check does:
    /// it waits for a transaction that is deleting the row or changing its key, and keeps
    /// others from doing so until this transaction ends.
    fn lock(&mut self, key: &[Value], txn: &Txn) -> SqlResult<bool> {
        count_lookups(txn, self.table, self.columns, 1, 1);
        while let Some((oid, id)) = self.find(key, txn)? {
            if txn.lock_found(oid, id, RowLockMode::KeyShare)? {
                return Ok(true);
            }
            txn.start_over()?;
            if !self.fresh {
                // The version this transaction's snapshot shows is gone. A new version with the
                // same key does; without one Postgres fails.
                self.fresh = true;
                self.all = None;
                let found = self.lock(key, txn)?;
                self.fresh = false;
                self.all = None;
                return if found { Ok(true) } else { Err(concurrent_update()) };
            }
            self.all = None;
        }
        Ok(false)
    }
}

fn concurrent_update() -> SqlError {
    SqlError::new(code::SERIALIZATION_FAILURE, "could not serialize access due to concurrent update")
}

/// Child-side foreign key check: every non-NULL key in `rows` (each with the version it
/// replaces) must exist in the parent. A key the row keeps is not checked again, so an UPDATE
/// of other columns does not wait for a transaction that changes the parent, as in Postgres;
/// [`replace_row`] sees to the rows where Postgres does check it.
/// `only`: the one constraint to check, now even if it is deferred.
pub(crate) fn check_foreign_keys(
    table: &TableDef,
    rows: &[(Option<&Row>, &Row)],
    txn: &Txn,
    only: Option<Oid>,
    ck: Checks,
) -> SqlResult<()> {
    if ck.skips_foreign_keys() {
        return Ok(());
    }
    for con in &table.constraints {
        let ConstraintKind::ForeignKey { columns, ref_table, ref_columns, match_full, .. } = &con.kind else { continue };
        if only.is_some_and(|oid| con.oid != oid) {
            continue;
        }
        let key = |r: &Row| columns.iter().map(|c| r.get(*c).map_or(GroupKey::Null, Value::group_key)).collect::<Vec<_>>();
        let rows: Vec<&Row> = rows.iter().filter(|(old, new)| old.is_none_or(|old| key(old) != key(new))).map(|(_, new)| *new).collect();
        if rows.is_empty() || (only.is_none() && ck.defer(table, con)) {
            continue;
        }
        if *match_full {
            for row in &rows {
                let nulls = columns.iter().filter(|c| row.get(**c).is_none_or(Value::is_null)).count();
                if nulls > 0 && nulls < columns.len() {
                    return Err(SqlError::new(
                        code::FOREIGN_KEY_VIOLATION,
                        format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", table.name, con.name),
                    )
                    .with_detail("MATCH FULL does not allow mixing of null and nonnull key values.")
                    .with_table(&table.name)
                    .with_constraint(&con.name));
                }
            }
        }
        let parent = txn.catalog().table_q(ref_table).cloned().ok_or_else(|| SqlError::undefined_table(&ref_table.name))?;
        let fresh = txn.isolation() == Isolation::ReadCommitted;
        let types = KeyTypes::new(&con.name, (table, columns), (&parent, ref_columns))?;
        let mut parents = Parents { table: &parent, columns: ref_columns, types, fresh, all: None };
        for row in rows {
            let key = key_values(row, columns);
            if key.iter().any(Value::is_null) {
                continue;
            }
            if !parents.lock(&key, txn)? {
                let names: Vec<&str> = columns.iter().map(|c| table.columns[*c].name.as_str()).collect();
                let vals: Vec<String> = key.iter().map(display).collect();
                return Err(SqlError::new(
                    code::FOREIGN_KEY_VIOLATION,
                    format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", table.name, con.name),
                )
                .with_detail(if crate::detail_privileges::key_visible(table.oid, columns.iter().map(|c| Some(*c))) {
                    format!("Key ({})=({}) is not present in table \"{}\".", names.join(", "), vals.join(", "), ref_table.name)
                } else {
                    format!("Key is not present in table \"{}\".", ref_table.name)
                })
                .with_table(&table.name)
                .with_constraint(&con.name));
            }
        }
    }
    Ok(())
}

/// `Key (a)=(1) is still referenced from table "child".`, without the key when the role may
/// not select every referenced column of `table`.
fn still_referenced(table: &TableDef, ref_columns: &[usize], names: &[&str], vals: &[String], child: &str) -> String {
    if crate::detail_privileges::key_visible(table.oid, ref_columns.iter().map(|c| Some(*c))) {
        format!("Key ({})=({}) is still referenced from table \"{child}\".", names.join(", "), vals.join(", "))
    } else {
        format!("Key is still referenced from table \"{child}\".")
    }
}

/// The violation of foreign key `constraint` of table `child` by a change of a row of `rel` (`table` or a
/// partition of it) that had `key`.
fn still_referenced_error(table: &TableDef, ref_columns: &[usize], key: &[Value], rel: &str, constraint: &str, child: &str) -> SqlError {
    let names: Vec<&str> = ref_columns.iter().map(|c| table.columns[*c].name.as_str()).collect();
    let vals: Vec<String> = key.iter().map(display).collect();
    SqlError::new(
        code::FOREIGN_KEY_VIOLATION,
        format!("update or delete on table \"{rel}\" violates foreign key constraint \"{constraint}\" on table \"{child}\""),
    )
    .with_detail(still_referenced(table, ref_columns, &names, &vals, child))
    .with_table(child)
    .with_constraint(constraint)
}

/// The deferred check of a foreign key after rows of the table it references went
/// (`RI_FKey_noaction_del`): no row may reference a key of `gone` that no row has by now.
pub(crate) fn check_referenced(gone: &triggers::ReferencedKeys, txn: &Txn) -> SqlResult<()> {
    let catalog = txn.catalog().clone();
    let Some(table) = catalog.table_by_oid(gone.table) else { return Ok(()) };
    // Only for the error: the partition may be detached and dropped by now.
    let leaf = catalog.table_by_oid(gone.leaf).unwrap_or(table);
    let mut keys = referencing_keys(&catalog, table).into_iter();
    let Some(ReferencingKey { child, con, owner, declared, .. }) = keys.find(|k| k.child.oid == gone.child && k.con.oid == gone.constraint)
    else {
        return Ok(());
    };
    let ConstraintKind::ForeignKey { columns, ref_columns, .. } = &con.kind else { return Ok(()) };
    // READ COMMITTED reads the latest committed state (the check may have waited for another
    // transaction), the stricter levels their snapshot.
    let scan = |t: &TableDef| {
        let mut rows = if txn.isolation() == Isolation::ReadCommitted { txn.scan_current(t.oid) } else { txn.scan(t.oid) };
        rows.iter_mut().for_each(|(_, r)| pad(r, t));
        rows
    };
    let types = KeyTypes::new(&con.name, (&child, columns), (table, ref_columns))?;
    let gone_keys = gone.keys.iter().map(|k| types.parent(k.clone())).collect::<SqlResult<Vec<_>>>()?;
    // The first of the keys that a row references and no parent row has, with that row.
    let orphan = || -> SqlResult<Option<(usize, RowId)>> {
        let mut found: Vec<(usize, RowId)> = Vec::new();
        for (id, r) in scan(&child) {
            found.extend(key_position(&gone_keys, &types.child(key_values(&r, columns))?).map(|at| (at, id)));
        }
        if found.is_empty() {
            return Ok(None);
        }
        found.sort_unstable();
        let parts = if catalog.is_partitioned(table.oid) { catalog.partition_leaves(table.oid) } else { vec![Arc::clone(table)] };
        let mut present: Vec<Vec<Value>> = Vec::new();
        for part in &parts {
            for (_, r) in scan(part) {
                let r = if part.oid == table.oid { r } else { crate::partition::remap(&r, part, table) };
                present.push(unpadded(table, ref_columns, key_values(&r, ref_columns)));
            }
        }
        let mut at_present: BTreeMap<usize, bool> = BTreeMap::new();
        let has_parent = |at: usize| {
            let key = unpadded(table, ref_columns, gone.keys[at].clone());
            present.iter().any(|p| key_equal(&key, p))
        };
        Ok(found.into_iter().find(|(at, _)| !*at_present.entry(*at).or_insert_with(|| has_parent(*at))))
    };
    count_lookups(txn, table, ref_columns, gone.keys.len(), 0);
    count_lookups(txn, &child, columns, gone.keys.len(), 0);
    // Another transaction may be deleting the row that references the key.
    let mut met = std::collections::HashSet::new();
    while let Some((at, id)) = orphan()? {
        if txn.lock_found(child.oid, id, RowLockMode::KeyShare)? || !met.insert(id) {
            let name = crate::partition::fk_clone_name(&catalog, table, leaf, &owner, &declared);
            return Err(still_referenced_error(table, ref_columns, &gone.keys[at], &leaf.name, &name, &owner.name));
        }
        txn.start_over()?;
    }
    Ok(())
}

/// Rows of `table` that a foreign key's action changed, whose own referential actions are due.
struct Acted {
    table: Arc<TableDef>,
    removed: Vec<Row>,
    replaced: Vec<Row>,
    is_delete: bool,
    /// How many actions led to the change.
    depth: usize,
}

/// An updated row whose foreign keys and deferrable constraints are checked at the end of the statement.
#[derive(Debug)]
struct Updated {
    table: Arc<TableDef>,
    id: RowId,
    /// None when this transaction wrote that version: every key is checked then ([`replace_row`]).
    old: Option<Row>,
    new: Row,
}

/// The rows that the foreign key actions of a statement updated, whose own foreign keys and deferrable
/// unique and exclusion constraints are checked once all of the statement is done: another partition or
/// `WITH` query may still change a parent, or a row with the same key.
/// Also the rows of the transaction's own that the statement itself updated ([`replace_row`]).
#[derive(Debug, Default)]
pub(crate) struct ActedRows {
    rows: Vec<Updated>,
}

impl ActedRows {
    /// Checks the foreign keys of the rows, those of one table together: a BEFORE trigger may have
    /// changed any column. Then their deferrable constraints, whose triggers PostgreSQL names to fire after
    /// those of foreign keys. As in `RI_FKey_check` and `unique_key_recheck`, a version that is replaced by
    /// now is not checked: what replaced it sees to the keys of its own.
    pub(crate) fn check(&self, txn: &Txn, ck: Checks) -> SqlResult<()> {
        let mut tables: Vec<(&Arc<TableDef>, Vec<Written>)> = Vec::new();
        let mut places: BTreeMap<Oid, usize> = BTreeMap::new();
        for u in self.rows.iter().filter(|u| txn.has_current(u.table.oid, u.id)) {
            let place = *places.entry(u.table.oid).or_insert_with(|| {
                tables.push((&u.table, Vec::new()));
                tables.len() - 1
            });
            tables[place].1.push(Written { id: u.id, old: u.old.as_ref(), new: &u.new });
        }
        for (table, rows) in &tables {
            check_foreign_keys(table, &rows.iter().map(|r| (r.old, r.new)).collect::<Vec<_>>(), txn, None, ck)?;
        }
        for (table, rows) in &tables {
            if table.constraints.iter().any(|c| c.deferrable && c.is_index_backed()) {
                let rules = Binder::new(txn.catalog(), &[]).bind_row_rules(table)?;
                let ctx = EvalCtx::new(txn, &[], ck.env, ck.state);
                check_deferrable(&rules, &ctx, |name| check_written(&rules, name, rows, &[], &ctx))?;
            }
        }
        Ok(())
    }
}

/// Stores `new`, an UPDATE's version of row `id`, as `new_id`. When this transaction wrote the version it
/// replaces, all foreign keys of the row are checked at the end of the statement, also those it keeps, as
/// in `RI_FKey_fk_upd_check_required`: the check of the replaced version may be due still, and is
/// skipped now. Until then the statement's own cascades may change the row or its parents.
fn replace_row(txn: &mut Txn, table: &Arc<TableDef>, (id, new_id): (RowId, RowId), new: Row, state: &StatementState) {
    let has_key = table.constraints.iter().any(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }));
    if has_key && txn.wrote_version(table.oid, id) {
        let updated = Updated { table: Arc::clone(table), id: new_id, old: None, new: new.clone() };
        after_triggers::acted_rows(state, |acted| acted.rows.push(updated));
    }
    txn.update_as(table.oid, id, new_id, new);
}

/// Parent-side referential actions after rows of `table` were deleted or had referenced
/// keys changed. `removed` holds the old versions of those rows.
/// `replaced` holds the new versions of updated rows, aligned with `removed` (empty for a
/// delete).
///
/// PostgreSQL's queue of trigger events has them row by row: all foreign keys that reference one row have
/// their turn before the next row. What an action changes has its own actions done after those of all rows
/// changed before it. The foreign keys of the rows that actions update are checked at the end of the
/// statement ([`ActedRows`]).
fn referential_actions(txn: &mut Txn, table: &TableDef, removed: &[Row], replaced: &[Row], is_delete: bool, ck: Checks) -> SqlResult<()> {
    if ck.skips_foreign_keys() {
        return Ok(());
    }
    let mut after = Aftermath::default();
    act_on_rows(txn, table, (removed, replaced), is_delete, 0, ck, &mut after)?;
    while let Some(mut a) = after.due.pop_front() {
        // The rows that several actions changed in one table, one after the other, need one look at its keys.
        while let Some(next) = after.due.pop_front() {
            if (next.table.oid, next.is_delete, next.depth) != (a.table.oid, a.is_delete, a.depth) {
                after.due.push_front(next);
                break;
            }
            a.removed.extend(next.removed);
            a.replaced.extend(next.replaced);
        }
        act_on_rows(txn, &a.table, (&a.removed, &a.replaced), a.is_delete, a.depth, ck, &mut after)?;
    }
    let deferred = after.unchecked.into_iter().map(|keys| triggers::Deferred::Referenced(Arc::new(keys)));
    ck.state.deferred.borrow_mut().extend(deferred);
    Ok(())
}

/// What the referential actions of a statement leave to do.
#[derive(Default)]
struct Aftermath {
    due: VecDeque<Acted>,
    /// The keys gone from under deferred foreign keys, those of one foreign key together.
    unchecked: Vec<triggers::ReferencedKeys>,
    /// The rows by the keys that the actions look up without an index.
    kept: Rc<KeptKeys>,
}

impl Aftermath {
    /// Leaves it to the check of a deferred foreign key whether a row references `key`: one may be
    /// inserted before it.
    fn check_later(&mut self, fk: &Action, key: Vec<Value>) {
        let (child, constraint, table, leaf) = (fk.child.oid, fk.con.oid, fk.table.oid, fk.leaf.oid);
        let same = |u: &&mut triggers::ReferencedKeys| (u.child, u.constraint, u.table, u.leaf) == (child, constraint, table, leaf);
        match self.unchecked.iter_mut().find(same) {
            Some(u) => u.keys.push(key),
            None => self.unchecked.push(triggers::ReferencedKeys { child, constraint, table, leaf, keys: vec![key] }),
        }
    }
}

/// A foreign key that references the table whose rows changed.
struct ReferencingKey {
    order: (Oid, Oid),
    child: Arc<TableDef>,
    con: pgmem_catalog::Constraint,
    /// The table that declares the key, and its name there.
    owner: Arc<TableDef>,
    declared: String,
}

/// The triggers that a foreign key's action fires on the referencing table, whose UPDATE or DELETE
/// it is: the statement-level ones of the table that declares the key, the row-level ones of the
/// partition that stores the rows.
struct ActionTriggers<'a> {
    ck: Checks<'a>,
    declaring: &'a TableDef,
    child: &'a Arc<TableDef>,
    event: Event,
    /// The columns the action sets.
    set: Vec<String>,
    before_row: TriggerList,
    after_row: Rc<TriggerList>,
    /// The action runs as the owner of the table (`ri_PerformCheck`).
    by: Origin,
}

impl ActionTriggers<'_> {
    fn new<'a>(
        txn: &Txn,
        declaring: &'a TableDef,
        child: &'a Arc<TableDef>,
        event: Event,
        set: Vec<String>,
        depth: usize,
        ck: Checks<'a>,
    ) -> ActionTriggers<'a> {
        let role = crate::roles::owner_of(txn.catalog(), ck.env, declaring.oid);
        let before_row = triggers::load(txn, child, event, TriggerTiming::Before, true, Some(&set), ck.env);
        let after_row = Rc::new(triggers::load(txn, child, event, TriggerTiming::After, true, Some(&set), ck.env));
        ActionTriggers { ck, declaring, child, event, set, before_row, after_row, by: Origin { depth, role: Some(role.into()) } }
    }

    /// Runs `f`, which fires BEFORE triggers, inside the foreign key's own trigger.
    fn inside<R>(&self, txn: &mut Txn, f: impl FnOnce(&mut Txn, &SessionEnv) -> SqlResult<R>) -> SqlResult<R> {
        let depth = &self.ck.state.trigger_depth;
        let outer = depth.replace(depth.get() + 1);
        let result = triggers::as_role(self.by.role.as_deref(), txn, self.ck.env, f);
        depth.set(outer);
        result
    }

    fn statement(&self, when: TriggerTiming, txn: &mut Txn) -> SqlResult<()> {
        let list = triggers::load(txn, self.declaring, self.event, when, false, Some(&self.set), self.ck.env);
        self.inside(txn, |txn, env| triggers::statement(list, self.declaring, self.event, when, &self.by, txn, env, self.ck.state))
    }

    /// Fires the BEFORE ROW triggers for row `id`: the row to go on with, None to leave it alone.
    fn before_row(&self, txn: &mut Txn, id: RowId, old: &Row, new: Option<Row>) -> SqlResult<Option<Row>> {
        if self.before_row.is_empty() {
            return Ok(Some(new.unwrap_or_else(|| old.clone())));
        }
        let state = self.ck.state;
        let row = self.inside(txn, |txn, env| {
            triggers::fire_row(&self.before_row, self.child, self.event, new, Some(old), &mut Exec::Write { txn, env, state })
        })?;
        // The action also changes rows newer than the statement's snapshot.
        if row.is_some() && !txn.has_current(self.child.oid, id) {
            return Err(modified_by_trigger(if self.event == Event::Delete { "deleted" } else { "updated" }));
        }
        Ok(row)
    }

    /// Makes the action's `updates` (id, old row, new row): the old and new versions of those that the
    /// BEFORE triggers let through. Their foreign keys and deferrable constraints are left for
    /// [`ActedRows::check`].
    fn update(
        &self,
        txn: &mut Txn,
        updates: Vec<(RowId, Row, Row)>,
        rules: &RowRules,
        kept: &Rc<KeptKeys>,
    ) -> SqlResult<(Vec<Row>, Vec<Row>)> {
        let (mut old_versions, mut new_versions) = (Vec::new(), Vec::new());
        let mut inserter = Inserter::sharing(rules, false, Rc::clone(kept));
        for (id, old, new) in updates {
            let Some(mut new) = self.before_row(txn, id, &old, Some(new))? else { continue };
            if !self.before_row.is_empty() {
                // The triggers may have changed rows that the inserter has read or added.
                inserter = Inserter::sharing(rules, false, Rc::clone(kept));
            }
            let new_id = txn.reserve_row_id();
            finish_acted_row(&mut inserter, (id, &old), (new_id, &mut new), txn, self.ck)?;
            let replaced = (!txn.wrote_version(self.child.oid, id)).then(|| old.clone());
            txn.update_as(self.child.oid, id, new_id, new.clone());
            let updated = Updated { table: Arc::clone(self.child), id: new_id, old: replaced, new: new.clone() };
            after_triggers::acted_rows(self.ck.state, |acted| acted.rows.push(updated));
            old_versions.push(old);
            new_versions.push(new);
        }
        Ok((old_versions, new_versions))
    }

    /// Queues the AFTER triggers for the rows changed (`new` is empty for a DELETE).
    fn after(&self, txn: &mut Txn, old: &[Row], new: &[Row]) -> SqlResult<()> {
        let state = self.ck.state;
        let rows = old.iter().enumerate().map(|(i, old)| (new.get(i), Some(old)));
        after_triggers::queue_rows(state, &self.after_row, self.child, self.event, rows.clone(), &self.by);
        after_triggers::collect(txn, state, self.declaring, self.child, self.event, rows);
        self.statement(TriggerTiming::After, txn)
    }
}

/// Computes the generated columns of a row that a foreign key's action updates from the stored row `old`,
/// checks its constraints that are not deferrable and puts it into the indexes.
fn finish_acted_row(inserter: &mut Inserter, old: (RowId, &Row), (id, row): (RowId, &mut Row), txn: &Txn, ck: Checks) -> SqlResult<()> {
    let rules = inserter.rules;
    let ctx = EvalCtx::new(txn, &[], ck.env, ck.state);
    apply_generated(rules, row, &ctx)?;
    check_not_null(&rules.table, row)?;
    check_checks(rules, row, &ctx)?;
    inserter.add(Some(old), (id, row), &ctx)
}

/// The foreign keys that reference `table`, in the order PostgreSQL fires the triggers they have on
/// it, which are named by OID; a partition's copy of a key goes with that key.
fn referencing_keys(catalog: &pgmem_catalog::Catalog, table: &TableDef) -> Vec<ReferencingKey> {
    let qualified = table.qualified();
    let mut keys: Vec<ReferencingKey> = Vec::new();
    for child in catalog.tables_referring_to(&qualified) {
        for con in &child.constraints {
            if matches!(&con.kind, ConstraintKind::ForeignKey { ref_table, .. } if *ref_table == qualified) {
                // The violation names the foreign key as declared, not a referencing partition's copy.
                let (owner, declared) = crate::partition_fk::root(catalog, child, con);
                let declared_oid = owner.constraints.iter().find(|c| c.name == declared).map_or(con.oid, |c| c.oid);
                keys.push(ReferencingKey { order: (declared_oid, con.oid), child: Arc::clone(child), con: con.clone(), owner, declared });
            }
        }
    }
    keys.sort_by_key(|k| k.order);
    keys
}

/// Locks the rows `found` of `child` for a foreign key's action, or its check (`changes` is false),
/// waiting for transactions that change them; `find` finds them again after such a wait.
fn lock_referencing(
    txn: &Txn,
    child: &TableDef,
    mut found: Vec<(RowId, Row)>,
    mode: RowLockMode,
    changes: bool,
    find: impl Fn(&Txn) -> SqlResult<Vec<(RowId, Row)>>,
) -> SqlResult<Vec<(RowId, Row)>> {
    let read_committed = txn.isolation() == Isolation::ReadCommitted;
    'lock: while !found.is_empty() {
        for (id, _) in &found {
            if !txn.lock_found(child.oid, *id, mode)? {
                if !read_committed {
                    return Err(concurrent_update());
                }
                txn.start_over()?;
                found = find(txn)?;
                continue 'lock;
            }
            if changes {
                txn.claim_delete(child.oid, *id);
            }
        }
        break;
    }
    // An action may not change a row its transaction's snapshot does not show.
    if changes && !read_committed && found.iter().any(|(id, _)| !txn.in_snapshot(child.oid, *id)) {
        return Err(concurrent_update());
    }
    Ok(found)
}

/// A foreign key's action on the rows of `table`, with what it needs for each of them.
struct Action<'a> {
    /// The table the foreign key references: the one whose rows changed, or a partitioned table above it.
    table: &'a TableDef,
    /// The table the rows physically left; violations name it (and its copy of the foreign key), as
    /// PostgreSQL's per-partition triggers do.
    leaf: &'a TableDef,
    child: &'a Arc<TableDef>,
    con: &'a pgmem_catalog::Constraint,
    /// The table that declares the key, and the name that violations give it.
    owner: &'a TableDef,
    name: String,
    action: FkAction,
    is_delete: bool,
    columns: &'a [usize],
    ref_columns: &'a [usize],
    /// The columns that SET NULL and SET DEFAULT set.
    set: &'a [usize],
    types: KeyTypes,
    fired: ActionTriggers<'a>,
    kept: Rc<KeptKeys>,
    /// The referencing rows by key, for a key that [`KeyTypes::child_probe`] has no value to look up for.
    by_key: Rc<RowsByKey>,
    /// For an action that updates rows, once it meets one: the rules of their table, and for a CASCADE the
    /// values of `columns`, over the new row of `table`.
    update: std::cell::OnceCell<(RowRules, Vec<Expr>)>,
}

impl<'a> Action<'a> {
    fn new(
        txn: &Txn,
        (table, leaf): (&'a TableDef, &'a TableDef),
        key: &'a ReferencingKey,
        is_delete: bool,
        depth: usize,
        ck: Checks<'a>,
        kept: &Rc<KeptKeys>,
    ) -> SqlResult<Option<Action<'a>>> {
        let ReferencingKey { child, con, owner, declared, .. } = key;
        let ConstraintKind::ForeignKey { columns, ref_columns, on_delete, on_update, delete_set_columns, .. } = &con.kind else {
            return Ok(None);
        };
        let action = if is_delete { *on_delete } else { *on_update };
        // The action is an UPDATE or DELETE of the referencing table (`ri_PerformCheck`).
        let event = if is_delete && action == FkAction::Cascade { Event::Delete } else { Event::Update };
        // `ON DELETE SET NULL (cols)` sets only those columns.
        let set = if is_delete && !delete_set_columns.is_empty() { delete_set_columns } else { columns };
        let set_names = set.iter().map(|c| child.columns[*c].name.clone()).collect();
        Ok(Some(Action {
            table,
            leaf,
            child,
            con,
            owner,
            name: crate::partition::fk_clone_name(txn.catalog(), table, leaf, owner, declared),
            action,
            is_delete,
            columns,
            ref_columns,
            set,
            types: KeyTypes::new(&con.name, (child, columns), (table, ref_columns))?,
            fired: ActionTriggers::new(txn, owner, child, event, set_names, depth + 1, ck),
            kept: Rc::clone(kept),
            by_key: kept.of(KeyOf::Referencing { child: child.oid, constraint: con.oid, table: table.oid }),
            update: std::cell::OnceCell::new(),
        }))
    }

    /// The rows that reference `key` now: also ones committed after this statement started, which held it
    /// up at the parent row until then. Through an index, as this looks for each parent row.
    fn referencing(&self, key: &[Value], txn: &Txn) -> SqlResult<Vec<(RowId, Row)>> {
        let compared = self.types.parent(key.to_vec())?;
        let Some(compared) = compared else { return Ok(Vec::new()) };
        let mut rows = match self.types.child_probe(key) {
            Some(probe) => txn.lookup_current(self.child, self.columns, &probe),
            None => {
                let key = |r: &Row| Ok(self.types.child(key_values(r, self.columns))?.map(|k| row_key(&k, &[])));
                self.by_key.refresh(self.child, txn, key)?;
                self.by_key.rows(self.child, txn, &row_key(&compared, &[]))
            }
        };
        let mut found = Vec::new();
        for (id, mut r) in rows.drain(..) {
            pad(&mut r, self.child);
            if self.types.child(key_values(&r, self.columns))?.is_some_and(|k| key_equal(&compared, &k)) {
                found.push((id, r));
            }
        }
        Ok(found)
    }

    /// Whether a row of the referenced table has `key` now (`ri_Check_Pk_Match`).
    fn key_exists(&self, key: &[Value], txn: &Txn) -> bool {
        let catalog = txn.catalog();
        if !catalog.is_partitioned(self.table.oid) {
            return holds_key(txn, self.table, self.ref_columns, key);
        }
        let names: Vec<&str> = self.ref_columns.iter().map(|c| self.table.columns[*c].name.as_str()).collect();
        catalog.partition_leaves(self.table.oid).iter().any(|leaf| {
            let place = |name: &&str| leaf.live_columns().find(|(_, c)| c.name == **name).map(|(i, _)| i);
            names.iter().map(place).collect::<Option<Vec<_>>>().is_some_and(|columns| holds_key(txn, leaf, &columns, key))
        })
    }

    fn still_referenced(&self, key: &[Value]) -> SqlError {
        still_referenced_error(self.table, self.ref_columns, key, &self.leaf.name, &self.name, &self.owner.name)
    }

    fn restricted(&self, key: &[Value]) -> SqlError {
        let names: Vec<&str> = self.ref_columns.iter().map(|c| self.table.columns[*c].name.as_str()).collect();
        let vals: Vec<String> = key.iter().map(display).collect();
        let (rel, name, owner) = (&self.leaf.name, &self.name, &self.owner.name);
        SqlError::new(
            "23001",
            format!(
                "update or delete on table \"{rel}\" violates RESTRICT setting of foreign key constraint \"{name}\" on table \"{owner}\""
            ),
        )
        .with_detail(format!("Key ({})=({}) is referenced from table \"{owner}\".", names.join(", "), vals.join(", ")))
        .with_table(owner)
        .with_constraint(name)
    }

    /// Runs the action for the row `old`, which is deleted or replaced by `new`.
    fn run(&self, txn: &mut Txn, old: &Row, new: Option<&Row>, depth: usize, ck: Checks, after: &mut Aftermath) -> SqlResult<()> {
        let key = key_values(old, self.ref_columns);
        // No row references a key with a NULL, and a row that keeps its key keeps those that do
        // (`RI_FKey_pk_upd_check_required`).
        if key.iter().any(Value::is_null) || new.is_some_and(|new| same_values(&key, &key_values(new, self.ref_columns))) {
            return Ok(());
        }
        let changes = !matches!(self.action, FkAction::NoAction | FkAction::Restrict);
        if changes {
            txn.locker().lock(self.child.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
            self.fired.statement(TriggerTiming::Before, txn)?;
        } else if self.action == FkAction::NoAction {
            if ck.is_deferred(self.con) {
                after.check_later(self, key);
                return Ok(());
            }
            let exists = self.key_exists(&key, txn);
            count_lookups(txn, self.table, self.ref_columns, 1, usize::from(exists));
            if exists {
                return Ok(());
            }
        }
        let found = self.referencing(&key, txn)?;
        count_lookups(txn, self.child, self.columns, 1, found.len());
        // Each is locked as the action needs, waiting for a transaction that changes it;
        // one that is gone after the wait may have a new version that still references.
        let mode = match self.action {
            FkAction::NoAction | FkAction::Restrict => RowLockMode::KeyShare,
            FkAction::Cascade if self.is_delete => RowLockMode::Update,
            _ if self.child.indexes.iter().any(|i| i.unique && i.columns.iter().any(|c| self.columns.contains(c))) => RowLockMode::Update,
            _ => RowLockMode::NoKeyUpdate,
        };
        let referencing = lock_referencing(txn, self.child, found, mode, changes, |txn| self.referencing(&key, txn))?;
        if referencing.is_empty() {
            // The action's statement runs all the same.
            return if changes { self.fired.after(txn, &[], &[]) } else { Ok(()) };
        }
        let (removed, replaced) = match self.action {
            FkAction::Restrict => return Err(self.restricted(&key)),
            FkAction::NoAction => return Err(self.still_referenced(&key)),
            FkAction::Cascade if self.is_delete => (self.delete(txn, referencing)?, Vec::new()),
            FkAction::Cascade | FkAction::SetNull | FkAction::SetDefault => self.change(txn, referencing, new, ck)?,
        };
        // As `ri_set` does, look again for rows that reference the key when it is gone: their default is
        // that key, or a BEFORE trigger kept them.
        if self.action == FkAction::SetDefault && !self.referencing(&key, txn)?.is_empty() && !self.key_exists(&key, txn) {
            return Err(self.still_referenced(&key));
        }
        self.fired.after(txn, &removed, &replaced)?;
        if !removed.is_empty() {
            let is_delete = self.fired.event == Event::Delete;
            after.due.push_back(Acted { table: Arc::clone(self.child), removed, replaced, is_delete, depth: depth + 1 });
        }
        Ok(())
    }

    /// Deletes `referencing`, except the rows that a BEFORE trigger keeps.
    fn delete(&self, txn: &mut Txn, referencing: Vec<(RowId, Row)>) -> SqlResult<Vec<Row>> {
        let mut removed = Vec::new();
        for (id, row) in referencing {
            if self.fired.before_row(txn, id, &row, None)?.is_some() {
                txn.delete(self.child.oid, id);
                removed.push(row);
            }
        }
        Ok(removed)
    }

    /// Updates `referencing`: the old and new versions of the rows.
    fn change(&self, txn: &mut Txn, referencing: Vec<(RowId, Row)>, new: Option<&Row>, ck: Checks) -> SqlResult<(Vec<Row>, Vec<Row>)> {
        let (rules, values) = match self.update.get() {
            Some(update) => update,
            None => {
                let update = self.bind_update(txn)?;
                self.update.get_or_init(|| update)
            }
        };
        let mut updates = Vec::new();
        for (id, row) in referencing {
            let mut new_row = row.clone();
            match new {
                Some(new) if self.action == FkAction::Cascade => {
                    let ctx = EvalCtx::new(txn, &[], ck.env, ck.state);
                    for (c, value) in self.columns.iter().zip(values) {
                        new_row[*c] = eval(value, new, &ctx)?;
                    }
                }
                _ => {
                    let (env, state) = (SessionEnv::detached(), StatementState::default());
                    let ctx = EvalCtx::new(txn, &[], &env, &state);
                    for c in self.set {
                        let default = rules.defaults[*c].as_ref().filter(|_| self.action == FkAction::SetDefault);
                        new_row[*c] = default.map_or(Ok(Value::Null), |d| eval(d, &[], &ctx))?;
                    }
                }
            }
            updates.push((id, row, new_row));
        }
        self.fired.update(txn, updates, rules, &self.kept)
    }

    /// See [`Action::update`]. ON UPDATE CASCADE copies the new key by an assignment, which converts to the
    /// type and length of the column.
    fn bind_update(&self, txn: &Txn) -> SqlResult<(RowRules, Vec<Expr>)> {
        let b = Binder::new(txn.catalog(), &[]);
        let value = |(c, rc): (&usize, &usize)| {
            let (to, from) = (&self.child.columns[*c], &self.table.columns[*rc]);
            coerce_assignment(&b, Expr::Col(*rc), &from.ty, &to.ty, to.typmod, &to.name)
        };
        let cascades = self.action == FkAction::Cascade;
        let values = self.columns.iter().zip(self.ref_columns).filter(|_| cascades).map(value).collect::<SqlResult<_>>()?;
        Ok((b.bind_row_rules(self.child)?, values))
    }
}

/// `key` of `columns` of `table` without the padding of a `char(n)` or of an array's elements, which does not count
/// when two keys of one table are compared.
fn unpadded(table: &TableDef, columns: &[usize], key: Vec<Value>) -> Vec<Value> {
    let part = |(c, v): (&usize, Value)| if table.columns[*c].ty.is_padded() { crate::cast::bpchar_trim(v) } else { v };
    columns.iter().zip(key).map(part).collect()
}

/// Whether a stored row of `table` has `key` in `columns`.
fn holds_key(txn: &Txn, table: &TableDef, columns: &[usize], key: &[Value]) -> bool {
    let wanted = unpadded(table, columns, key.to_vec());
    txn.lookup_current(table, columns, key).into_iter().any(|(_, mut r)| {
        pad(&mut r, table);
        key_equal(&wanted, &unpadded(table, columns, key_values(&r, columns)))
    })
}

/// Whether two keys of a referenced row are the same to the letter: `1.0` is another `numeric` than `1`, and
/// `-0` another float than `0`, which ON UPDATE CASCADE passes on (`ri_KeysEqual`).
fn same_values(a: &[Value], b: &[Value]) -> bool {
    a.iter().zip(b).all(|(a, b)| a.same_image(b))
}

/// Runs the actions of the foreign keys that reference `table` for its rows `removed`, one row after the
/// other. `replaced` has their new versions, if it was an update.
fn act_on_rows(
    txn: &mut Txn,
    table: &TableDef,
    (removed, replaced): (&[Row], &[Row]),
    is_delete: bool,
    depth: usize,
    ck: Checks,
    after: &mut Aftermath,
) -> SqlResult<()> {
    if removed.is_empty() {
        return Ok(());
    }
    // Rows of a partition are rows of its ancestors, which foreign keys may reference.
    let mut above: Vec<Arc<TableDef>> = Vec::new();
    while let Some(of) = txn.catalog().partition_of(above.last().map_or(table.oid, |t| t.oid))
        && let Some(parent) = txn.catalog().table_by_oid(of.parent)
    {
        above.push(Arc::clone(parent));
    }
    let tables = above.iter().rev().map(Arc::as_ref).chain([table]);
    let keys: Vec<(&TableDef, Vec<ReferencingKey>)> =
        tables.map(|t| (t, referencing_keys(txn.catalog(), t))).filter(|(_, keys)| !keys.is_empty()).collect();
    let mut actions: Vec<(&TableDef, Vec<Action>)> = Vec::new();
    for (t, keys) in &keys {
        let bound = keys.iter().filter_map(|key| Action::new(txn, (t, table), key, is_delete, depth, ck, &after.kept).transpose());
        actions.push((t, bound.collect::<SqlResult<_>>()?));
    }
    for (i, old) in removed.iter().enumerate() {
        let new = replaced.get(i);
        for (t, actions) in &actions {
            if t.oid == table.oid {
                actions.iter().try_for_each(|a| a.run(txn, old, new, depth, ck, after))?;
                continue;
            }
            let (old, new) = (crate::partition::remap(old, table, t), new.map(|r| crate::partition::remap(r, table, t)));
            actions.iter().try_for_each(|a| a.run(txn, &old, new.as_ref(), depth, ck, after))?;
        }
    }
    Ok(())
}

/// The row RETURNING is evaluated over: the statement's row, then the old and the new
/// version of the target row with its system columns (all NULL when there is none).
pub(crate) fn returning_row(current: &[Value], old: Option<(&Row, &[Value])>, new: Option<(&Row, &[Value])>, width: usize) -> Row {
    let mut out = current.to_vec();
    for version in [old, new] {
        match version {
            Some((r, system)) => {
                out.extend(r.iter().take(width).cloned());
                out.extend(std::iter::repeat_n(Value::Null, width.saturating_sub(r.len())));
                out.extend(system.iter().cloned());
            }
            None => out.extend(std::iter::repeat_n(Value::Null, width + SYSTEM_COLUMNS.len())),
        }
    }
    out
}

/// [`returning_row`] for a statement on `table`, in the layout of partitioned table `root` when
/// it runs on the partition `table` for that one.
fn target_returning_row(
    table: &TableDef,
    root: Option<&Arc<TableDef>>,
    current: &[Value],
    old: Option<(&Row, &[Value])>,
    new: Option<(&Row, &[Value])>,
) -> Row {
    let width = table.columns.len();
    let Some(root) = root else { return returning_row(current, old, new, width) };
    let shown = |r: &[Value]| crate::partition::remap(&r.to_vec(), table, root);
    let mut row = shown(&current[..width]);
    row.extend_from_slice(&current[width..]);
    let version = |v: Option<(&Row, &[Value])>| v.map(|(r, system)| (shown(r), system.to_vec()));
    let (old, new) = (version(old), version(new));
    returning_row(&row, old.as_ref().map(|(r, s)| (r, s.as_slice())), new.as_ref().map(|(r, s)| (r, s.as_slice())), root.columns.len())
}

/// The system columns of the statement's target row in `combined` (target ++ system ++ ...).
fn system_of(combined: &[Value], width: usize) -> &[Value] {
    &combined[width..width + SYSTEM_COLUMNS.len()]
}

/// INSERT row `n` from its source values: explicit values in their slots, defaults elsewhere.
fn source_row(plan: &InsertPlan, table: &TableDef, n: usize, src: Vec<Option<Value>>, ctx: &EvalCtx, at: &Progress) -> SqlResult<Row> {
    at.set(Stage::Row(n));
    // The columns the source gives DEFAULT for: COPY evaluates those as it reads the field.
    let marked: Vec<usize> = src.iter().zip(&plan.columns).filter(|(v, _)| v.is_none()).map(|(_, slot)| *slot).collect();
    let width = table.columns.len();
    let mut row: Row = vec![Value::Null; width];
    let mut explicit = vec![false; width];
    for (pos, v) in src.into_iter().enumerate() {
        let slot = plan.columns[pos];
        if let Some(v) = v {
            let col = &table.columns[slot];
            if col.identity.is_some() && plan.overriding_user_value {
                continue;
            }
            row[slot] = v;
            explicit[slot] = true;
        }
    }
    for (i, c) in table.columns.iter().enumerate() {
        if !explicit[i]
            && !c.dropped
            && c.generated.is_none()
            && let Some(d) = &plan.rules.defaults[i]
        {
            at.set(if marked.contains(&i) { Stage::Value { row: n, slot: i } } else { Stage::Row(n) });
            row[i] = eval(d, &[], ctx)?;
        }
    }
    at.set(Stage::Row(n));
    Ok(row)
}

/// Runs `f` on the values of each source row, before those of the next are evaluated.
fn each_source(plan: &InsertPlan, ctx: &EvalCtx, at: &Progress, f: &mut dyn FnMut(Vec<Option<Value>>) -> SqlResult<()>) -> SqlResult<()> {
    let value = |row: usize, pos: usize, e: &Option<crate::plan::Expr>| {
        at.set(Stage::Value { row, slot: plan.columns[pos] });
        e.as_ref().map(|e| eval(e, &[], ctx)).transpose()
    };
    match &plan.rows {
        InsertRows::DefaultValues => f(Vec::new()),
        InsertRows::Values(rows) => {
            for (n, r) in rows.iter().enumerate() {
                f(r.iter().enumerate().map(|(pos, e)| value(n, pos, e)).collect::<SqlResult<_>>()?)?;
            }
            Ok(())
        }
        InsertRows::Query(rel) => each_row(rel, ctx, &mut |r| f(r.into_iter().map(Some).collect())),
    }
}

fn insert_sources(plan: &InsertPlan, ctx: &EvalCtx, at: &Progress) -> SqlResult<Vec<Vec<Option<Value>>>> {
    let mut sources = Vec::new();
    each_source(plan, ctx, at, &mut |src| {
        sources.push(src);
        Ok(())
    })?;
    Ok(sources)
}

/// The rows an INSERT would add (explicit values and defaults; generated columns left NULL),
/// without adding them: INSERT into a partitioned table routes them to its partitions.
pub(crate) fn insert_preview(
    plan: &InsertPlan,
    txn: &Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
    at: &Progress,
) -> SqlResult<Vec<Row>> {
    let ctx = EvalCtx::new(txn, params, env, state);
    defaults::check_insert(plan, &ctx)?;
    let table = Arc::clone(&plan.rules.table);
    let mut rows = Vec::new();
    for (n, src) in insert_sources(plan, &ctx, at)?.into_iter().enumerate() {
        // CHECKs are evaluated against the partition the row routes to, which names itself.
        rows.push(source_row(plan, &table, n, src, &ctx, at)?);
    }
    Ok(rows)
}

pub fn exec_insert(plan: &InsertPlan, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<DmlResult> {
    let copy = state.copy_rows.take();
    let at = Progress::default();
    insert(plan, txn, params, env, state, &at, copy.is_some()).map_err(|e| match &copy {
        Some(copy) => {
            let table = &plan.rules.table;
            copy.locate(e, at.get(), table, triggers::has_before_insert_row(txn.catalog(), table.oid))
        }
        None => e,
    })
}

fn insert(
    plan: &InsertPlan,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
    at: &Progress,
    copying: bool,
) -> SqlResult<DmlResult> {
    plan.check_arbiter()?;
    defaults::check_insert(plan, &EvalCtx::new(txn, params, env, state))?;
    let table = Arc::clone(&plan.rules.table);
    let width = table.columns.len();
    let routed = state.routed_leaf.get();
    let trig = Triggers::load(txn, &table, Event::Insert, None, env, state);
    // ON CONFLICT DO UPDATE fires the UPDATE triggers too: the row-level ones for the rows it
    // updates, the statement-level ones even when there are none.
    let on_update = plan.on_conflict.as_ref().and_then(|oc| oc.update.as_ref()).map(|up| {
        let set_columns: Vec<String> = up.assignments.iter().map(|(slot, _)| table.columns[*slot].name.clone()).collect();
        state.routed_leaf.set(routed);
        Triggers::load(txn, &table, Event::Update, Some(&set_columns), env, state)
    });
    let is_partition = txn.catalog().partition_of(table.oid).is_some();
    trig.statement(TriggerTiming::Before, &table, Event::Insert, txn, env, state)?;
    if let Some(on_update) = &on_update {
        on_update.statement(TriggerTiming::Before, &table, Event::Update, txn, env, state)?;
    }
    // Phase 1: compute rows (reads only).
    enum Effect {
        Insert(RowId, Row),
        /// The ids of both versions, and the versions.
        Update((RowId, RowId), Row, Row),
    }
    let mut effects: Vec<Effect> = Vec::new();
    let mut returning_rows = Vec::new();
    {
        let ctx = EvalCtx::new(txn, params, env, state);
        let mut inserter = Inserter::new(&plan.rules, plan.on_conflict.is_some());
        let on_conflict = plan.on_conflict.as_ref().map(|oc| (oc, Arbiters::new(&plan.rules, oc)));
        // The new versions of the rows ON CONFLICT DO UPDATE updated.
        let mut updated: BTreeMap<RowId, Row> = BTreeMap::new();
        let mut pending: Vec<Row> = Vec::new();
        let mut numbers = 0..;
        let mut store = |src: Vec<Option<Value>>| -> SqlResult<()> {
            let n = numbers.next().unwrap_or(usize::MAX);
            let mut row = source_row(plan, &table, n, src, &ctx, at)?;
            if !trig.before_row.is_empty() {
                let mut exec = Exec::Read(&ctx);
                match triggers::fire_row(&trig.before_row, &table, Event::Insert, Some(row), None, &mut exec)? {
                    Some(r) => row = r,
                    None => return Ok(()),
                }
            }
            apply_generated(&plan.rules, &mut row, &ctx)?;
            crate::rls::check_row(&plan.rls_checks, &row, &ctx)?;
            // Before looking for a conflict, as in Postgres' ExecInsert: a proposed row that breaks
            // a constraint fails even when ON CONFLICT would skip it or update another row.
            check_not_null(&table, &row)?;
            check_checks(&plan.rules, &row, &ctx)?;
            if is_partition && !crate::partition::satisfies_constraint(ctx.txn.catalog(), &table, &row, &ctx)? {
                return Err(crate::partition::constraint_error(&table, &row));
            }
            // ON CONFLICT: look for a row (existing or inserted by this statement) clashing on
            // an arbiter index (for bare DO NOTHING, any unique index).
            if let Some((oc, arbiters)) = &on_conflict
                && let Some(conflict) = arbiters.conflict(&mut inserter, &updated, &pending, &row, &ctx)?
            {
                match &oc.update {
                    None => return Ok(()),
                    Some(up) => {
                        let (assigns, filter) = (&up.assignments, &up.filter);
                        let Conflict::Stored(id, existing_row) = conflict else {
                            return Err(SqlError::new(
                                code::CARDINALITY_VIOLATION,
                                "ON CONFLICT DO UPDATE command cannot affect row a second time",
                            )
                            .with_hint(
                                "Ensure that no rows proposed for insertion within the same command have duplicate constrained values.",
                            ));
                        };
                        if updated.contains_key(&id) {
                            return Err(SqlError::new(
                                code::CARDINALITY_VIOLATION,
                                "ON CONFLICT DO UPDATE command cannot affect row a second time",
                            )
                            .with_hint(
                                "Ensure that no rows proposed for insertion within the same command have duplicate constrained values.",
                            ));
                        }
                        // Before the WHERE, as in Postgres: the statement fails even when
                        // the condition would leave the row alone.
                        crate::rls::check_row(&up.policies.existing, &existing_row, &ctx)?;
                        check_shown(&table, &up.view_filters, id, &existing_row, &ctx)?;
                        let mut combined = existing_row.clone();
                        combined.extend(row.iter().cloned());
                        // A column of the view named may show one of these.
                        combined.extend(system_values(table.oid, Some(id), 0));
                        if let Some(f) = filter
                            && !eval_pred(f, &combined, &ctx)?
                        {
                            return Ok(());
                        }
                        let mut new_row = existing_row.clone();
                        for (slot, e) in assigns {
                            new_row[*slot] = match e {
                                Some(e) => eval(e, &combined, &ctx)?,
                                None => match &plan.rules.defaults[*slot] {
                                    Some(d) => eval(d, &[], &ctx)?,
                                    None => Value::Null,
                                },
                            };
                        }
                        // Locks the row it updates, waiting for a concurrent holder.
                        let mode = upsert_lock_mode(&plan.rules, &existing_row, &new_row, &ctx);
                        ctx.txn.lock_conflicting_row(table.oid, id, mode)?;
                        if let Some(on_update) = on_update.as_ref().filter(|t| !t.before_row.is_empty()) {
                            let mut exec = Exec::Read(&ctx);
                            let was_self_modified = self_modified(&table, id, &ctx);
                            let fired = &on_update.before_row;
                            match triggers::fire_row(fired, &table, Event::Update, Some(new_row), Some(&existing_row), &mut exec)? {
                                Some(r) => new_row = r,
                                None => return Ok(()),
                            }
                            if !was_self_modified && self_modified(&table, id, &ctx) {
                                return Err(modified_by_trigger("updated"));
                            }
                            // A trigger may have changed the key.
                            let changed = upsert_lock_mode(&plan.rules, &existing_row, &new_row, &ctx);
                            if changed > mode {
                                ctx.txn.lock_conflicting_row(table.oid, id, changed)?;
                            }
                        }
                        apply_generated(&plan.rules, &mut new_row, &ctx)?;
                        // Unlike an UPDATE, it never moves the row, also when it names the partition itself.
                        if is_partition && !crate::partition::satisfies_constraint(ctx.txn.catalog(), &table, &new_row, &ctx)? {
                            return Err(crate::partition::on_conflict_move_error());
                        }
                        crate::rls::check_row(&up.policies.updated, &new_row, &ctx)?;
                        check_not_null(&table, &new_row)?;
                        check_checks(&plan.rules, &new_row, &ctx)?;
                        let new_id = ctx.txn.reserve_row_id();
                        inserter.add(Some((id, &existing_row)), (new_id, &new_row), &ctx)?;
                        // After the unique indexes, as in Postgres' ExecUpdateEpilogue.
                        check_view_options(&table, &plan.view_checks, &new_row, &ctx)?;
                        updated.insert(id, new_row.clone());
                        if !plan.returning.is_empty() {
                            // The locked-then-updated row version: xmax is the updating transaction.
                            let mut current = new_row.clone();
                            current.extend(system_values(table.oid, Some(id), env.txid));
                            let system = system_of(&current, width);
                            let versions = (Some((&existing_row, system)), Some((&new_row, system)));
                            let r = target_returning_row(&table, plan.returning_root.as_ref(), &current, versions.0, versions.1);
                            returning_rows.push(plan.returning.iter().map(|e| eval(e, &r, &ctx)).collect::<SqlResult<Vec<_>>>()?);
                        }
                        effects.push(Effect::Update((id, new_id), existing_row, new_row));
                        return Ok(());
                    }
                }
            }
            // Without a target, DO NOTHING also skips a row an exclusion constraint refuses.
            if let Some(oc) = &plan.on_conflict
                && !inserter.place(&row, oc.arbiters.as_deref(), &ctx)?
            {
                return Ok(());
            }
            at.set(Stage::Index(n));
            let new_id = ctx.txn.reserve_row_id();
            inserter.add(None, (new_id, &row), &ctx)?;
            // After the unique indexes and before RETURNING, as in Postgres' ExecInsert.
            check_view_options(&table, &plan.view_checks, &row, &ctx)?;
            if !plan.returning.is_empty() {
                let mut current = row.clone();
                current.extend(system_values(table.oid, None, 0));
                let new = Some((&row, system_of(&current, width)));
                let r = target_returning_row(&table, plan.returning_root.as_ref(), &current, None, new);
                returning_rows.push(plan.returning.iter().map(|e| eval(e, &r, &ctx)).collect::<SqlResult<Vec<_>>>()?);
            }
            pending.push(row.clone());
            effects.push(Effect::Insert(new_id, row));
            Ok(())
        };
        if copying {
            // COPY reads its rows ahead of storing them.
            insert_sources(plan, &ctx, at)?.into_iter().try_for_each(&mut store)?;
        } else {
            each_source(plan, &ctx, at, &mut store)?;
        }
        at.set(Stage::Statement);
        let new_rows: Vec<&Row> = effects
            .iter()
            .map(|e| match e {
                Effect::Insert(_, new) | Effect::Update(_, _, new) => new,
            })
            .collect();
        inserter.finish(&new_rows, &ctx)?;
    }
    // Phase 2: apply.
    let mut count = 0u64;
    // The rows as AFTER ROW triggers see them, in the order they were written: the version an
    // updated row had, and the new one.
    let mut changed_rows: Vec<(Option<Row>, Row)> = Vec::new();
    let mut inserted_rows: Vec<Row> = Vec::new();
    let mut old_versions: Vec<Row> = Vec::new();
    let mut updated_new: Vec<Row> = Vec::new();
    for e in effects {
        match e {
            Effect::Insert(id, row) => {
                changed_rows.push((None, row.clone()));
                inserted_rows.push(row.clone());
                txn.insert_as(table.oid, id, row);
            }
            Effect::Update(ids, old, new) => {
                changed_rows.push((Some(old.clone()), new.clone()));
                updated_new.push(new.clone());
                old_versions.push(old);
                replace_row(txn, &table, ids, new, state);
            }
        }
        count += 1;
    }
    let ck = Checks { env, state };
    let written: Vec<(Option<&Row>, &Row)> =
        inserted_rows.iter().map(|r| (None, r)).chain(old_versions.iter().map(Some).zip(&updated_new)).collect();
    if !crate::partition::postpone_foreign_keys(&table, &inserted_rows, state) {
        check_foreign_keys(&table, &written, txn, None, ck)?;
    }
    referential_actions(txn, &table, &old_versions, &updated_new, false, ck)?;
    for run in changed_rows.chunk_by(|(a, _), (b, _)| a.is_some() == b.is_some()) {
        let updates = run.iter().any(|(old, _)| old.is_some());
        let (fired, event) = if updates { (on_update.as_ref(), Event::Update) } else { (Some(&trig), Event::Insert) };
        if let Some(fired) = fired {
            fired.changed(&table, event, run.iter().map(|(old, new)| (Some(new), old.as_ref())), txn, state);
        }
    }
    if let Some(on_update) = &on_update {
        on_update.statement(TriggerTiming::After, &table, Event::Update, txn, env, state)?;
    }
    trig.statement(TriggerTiming::After, &table, Event::Insert, txn, env, state)?;
    Ok(DmlResult { count, rows: returning_rows })
}

/// Evaluates a WHERE over target rows, optionally joined with FROM/USING rows; returns the
/// matching target rows with the combined row used for evaluation.
///
/// Without FROM/USING the target table is scanned in heap order. With one, the FROM/USING rows
/// drive the join, as in the nested loop Postgres plans for the usual shape (a small or
/// `ORDER BY ... LIMIT` subquery joined to the target's key): target rows come out in the order
/// of the FROM rows that first match them, and a target row matched by several FROM rows is
/// changed once, with the first (Postgres skips the later joins as already updated by this
/// command). RETURNING follows this order (DESIGN.md, "DML row order").
///
/// Without FROM/USING, an error of the filter comes back with the rows that matched before it:
/// Postgres changes each row before it looks at the next, so an error in one of those comes first.
#[allow(clippy::type_complexity)]
fn matching_rows(
    table: &TableDef,
    extra: Option<&(crate::plan::Rel, usize)>,
    filter: Option<&crate::plan::Expr>,
    ctx: &EvalCtx,
) -> SqlResult<(Vec<(RowId, Row, Row)>, Option<SqlError>)> {
    let pass = |row: &Row| match filter {
        None => Ok(true),
        Some(f) => eval_pred(f, row, ctx),
    };
    // The statement's row: the target row, its system columns, then any FROM / USING row.
    let target_of = |id: RowId, mut row: Row| {
        pad(&mut row, table);
        let mut target = row.clone();
        target.extend(system_values(table.oid, Some(id), 0));
        (id, row, target)
    };
    let mut out = Vec::new();
    let Some((rel, _)) = extra else {
        let rows = match filter.and_then(|f| indexed::probe(table, f, ctx)) {
            Some((slot, v)) => {
                let rows = ctx.txn.lookup(table, &[slot], &[v]);
                count_lookups(ctx.txn, table, &[slot], 1, rows.len());
                rows
            }
            None => {
                let rows = ctx.txn.scan(table.oid);
                ctx.txn.count_seq_scan(table.oid, rows.len());
                rows
            }
        };
        #[cfg(test)]
        crate::keyscan::tests::count(rows.len());
        for (id, row, target) in rows.into_iter().map(|(id, row)| target_of(id, row)) {
            match pass(&target) {
                Ok(true) => out.push((id, row, target)),
                Ok(false) => {}
                // The statement runs again, or was told to end.
                Err(e) if [code::STATEMENT_RESTART, code::QUERY_CANCELED].contains(&e.code) => return Err(e),
                Err(e) => return Ok((out, Some(e))),
            }
        }
        return Ok((out, None));
    };
    let extra_rows = run(rel, ctx)?;
    let targets: Vec<(RowId, Row, Row)> = ctx.txn.scan(table.oid).into_iter().map(|(id, row)| target_of(id, row)).collect();
    ctx.txn.count_seq_scan(table.oid, targets.len());
    let mut done: HashSet<RowId> = HashSet::new();
    for er in &extra_rows {
        for (id, row, target) in &targets {
            if done.contains(id) {
                continue;
            }
            let mut combined = target.clone();
            combined.extend(er.iter().cloned());
            if pass(&combined)? {
                done.insert(*id);
                out.push((*id, row.clone(), combined));
            }
        }
    }
    Ok((out, None))
}

pub fn exec_update(plan: &UpdatePlan, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<DmlResult> {
    defaults::check_update(plan, &EvalCtx::new(txn, params, env, state))?;
    let table = Arc::clone(&plan.rules.table);
    let set_columns: Vec<String> = plan.assignments.iter().map(|(slot, _)| table.columns[*slot].name.clone()).collect();
    let trig = Triggers::load(txn, &table, Event::Update, Some(&set_columns), env, state);
    let is_partition = txn.catalog().partition_of(table.oid).is_some();
    let moving = is_partition && state.moved_rows.borrow().is_some();
    // Rows that move do so during the scan, for triggers to see: those that stay are stored in
    // step with them.
    let at_once = moving && state.moved_rows.borrow().as_ref().is_some_and(|m| m.at_once);
    trig.statement(TriggerTiming::Before, &table, Event::Update, txn, env, state)?;
    // The ids of both versions of each row, and the versions.
    let mut changes: Vec<((RowId, RowId), Row, Row)> = Vec::new();
    let mut returning_rows = Vec::new();
    {
        let ctx = EvalCtx::new(txn, params, env, state);
        let (mut targets, filter_error) = matching_rows(&table, plan.from.as_ref(), plan.filter.as_ref(), &ctx)?;
        // On a partition of a partitioned table's UPDATE: rows that UPDATE stored itself (moved
        // here from a partition scanned earlier) are not seen.
        if let Some(horizon) = state.moved_rows.borrow().as_ref().map(|m| m.horizon).filter(|_| is_partition) {
            targets.retain(|(id, _, _)| *id < horizon);
        }
        // A row version this transaction already replaced or deleted in this statement (a
        // data-modifying WITH run after it): Postgres finds it self-modified before firing
        // BEFORE ROW triggers or checking unique indexes, and skips it.
        targets.retain(|(id, _, _)| !ctx.txn.self_modified(table.oid, *id));
        let width = table.columns.len();
        let mut before_delete: Option<TriggerList> = None;
        let mut inserter = Inserter::new(&plan.rules, false);
        for (id, old, combined) in targets {
            let was_self_modified = self_modified(&table, id, &ctx);
            let mut new_row = old.clone();
            for (slot, e) in &plan.assignments {
                new_row[*slot] = match e {
                    Some(e) => eval(e, &combined, &ctx)?,
                    None => match &plan.rules.defaults[*slot] {
                        Some(d) => eval(d, &[], &ctx)?,
                        None => Value::Null,
                    },
                };
            }
            if !trig.before_row.is_empty() {
                // Changed by a trigger of a row scanned before it.
                if at_once && self_modified(&table, id, &ctx) {
                    return Err(modified_by_trigger("updated"));
                }
                let mut exec = Exec::Read(&ctx);
                match triggers::fire_row(&trig.before_row, &table, Event::Update, Some(new_row), Some(&old), &mut exec)? {
                    Some(r) => new_row = r,
                    None => continue,
                }
            }
            if !was_self_modified && self_modified(&table, id, &ctx) {
                return Err(modified_by_trigger("updated"));
            }
            apply_generated(&plan.rules, &mut new_row, &ctx)?;
            // A row whose new partition key belongs to another partition: moved there when the
            // UPDATE came through the partitioned table, an error otherwise.
            if is_partition && !crate::partition::satisfies_constraint(ctx.txn.catalog(), &table, &new_row, &ctx)? {
                if !moving {
                    return Err(crate::partition::constraint_error(&table, &new_row));
                }
                // It is deleted here, with this partition's DELETE triggers, and inserted there, with
                // that one's INSERT triggers. Its policies are checked there, after the BEFORE ones.
                let modified = || self_modified(&table, id, &ctx);
                let before_delete = before_delete
                    .get_or_insert_with(|| triggers::load(ctx.txn, &table, Event::Delete, TriggerTiming::Before, true, None, env));
                if !before_delete.is_empty() {
                    if modified() {
                        return Err(modified_by_trigger("updated"));
                    }
                    if triggers::fire_row(before_delete, &table, Event::Delete, None, Some(&old), &mut Exec::Read(&ctx))?.is_none() {
                        continue;
                    }
                }
                if modified() {
                    return Err(modified_by_trigger("deleted"));
                }
                let from = combined.iter().skip(width + system_values(table.oid, None, 0).len()).cloned().collect();
                let (pos, stayed) = (returning_rows.len(), changes.len());
                let reads = plan.reads;
                let moved = crate::eval::MovedRow { leaf: Arc::clone(&table), id, old, new: new_row, from, pos, reads, stayed };
                crate::partition::move_or_queue(moved, &ctx)?;
                continue;
            }
            crate::rls::check_row(&plan.rls_checks, &new_row, &ctx)?;
            check_not_null(&table, &new_row)?;
            check_checks(&plan.rules, &new_row, &ctx)?;
            let new_id = ctx.txn.reserve_row_id();
            if at_once {
                ctx.txn.with_statement_side(|txn| store_update(&plan.rules, (id, &old), (new_id, &new_row), txn, params, env, state))?;
            } else {
                // Row by row, as Postgres updates them: a row is locked, given up in its old version
                // and checked in its new one before the next is looked at.
                let mode = update_lock_mode(&plan.rules, &old, &new_row);
                if !ctx.txn.lock_row(table.oid, &table.name, id, mode, LockWait::Block)? {
                    // This transaction already replaced or deleted it in the same statement:
                    // Postgres skips a TM_SelfModified row.
                    continue;
                }
                inserter.add(Some((id, &old)), (new_id, &new_row), &ctx)?;
            }
            // After the unique indexes, as in Postgres' ExecUpdateEpilogue.
            check_view_options(&table, &plan.view_checks, &new_row, &ctx)?;
            if !plan.returning.is_empty() {
                let mut out_row = new_row.clone();
                out_row.extend(combined.iter().skip(width).cloned());
                let system = system_of(&combined, width);
                let versions = (Some((&old, system)), Some((&new_row, system)));
                let out_row = target_returning_row(&table, plan.returning_root.as_ref(), &out_row, versions.0, versions.1);
                returning_rows.push(plan.returning.iter().map(|e| eval(e, &out_row, &ctx)).collect::<SqlResult<Vec<_>>>()?);
            }
            changes.push(((id, new_id), old, new_row));
        }
        if let Some(e) = filter_error {
            return Err(e);
        }
        if !at_once {
            inserter.finish(&changes.iter().map(|(_, _, new)| new).collect::<Vec<_>>(), &ctx)?;
        }
    }
    if at_once {
        txn.settle();
        let ctx = EvalCtx::new(txn, params, env, state);
        check_deferrable(&plan.rules, &ctx, |name| check_deferred(&plan.rules, name, &[], &ctx))?;
    }
    let count = changes.len() as u64;
    let mut old_versions = Vec::new();
    let mut new_versions = Vec::new();
    for (ids, old, new) in changes {
        old_versions.push(old);
        new_versions.push(new.clone());
        if !at_once {
            replace_row(txn, &table, ids, new, state);
        }
    }
    let ck = Checks { env, state };
    check_foreign_keys(&table, &old_versions.iter().map(Some).zip(&new_versions).collect::<Vec<_>>(), txn, None, ck)?;
    referential_actions(txn, &table, &old_versions, &new_versions, false, ck)?;
    let after = new_versions.iter().map(Some).zip(old_versions.iter().map(Some));
    trig.changed(&table, Event::Update, after, txn, state);
    trig.statement(TriggerTiming::After, &table, Event::Update, txn, env, state)?;
    Ok(DmlResult { count, rows: returning_rows })
}

/// Stores one updated row while its statement still scans: locks the stored version `old`, checks
/// the new one's keys against the rows as they are now, and replaces it. The deferrable constraints
/// wait for the end of the statement ([`check_deferrable`]).
fn store_update(
    rules: &RowRules,
    (id, old): (RowId, &Row),
    (new_id, new): (RowId, &Row),
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let table = &rules.table;
    {
        let ctx = EvalCtx::new(txn, params, env, state);
        // Only a version that this transaction already replaced or deleted is refused here.
        if !ctx.txn.lock_row(table.oid, &table.name, id, update_lock_mode(rules, old, new), LockWait::Block)? {
            return Err(modified_by_trigger("updated"));
        }
        Inserter::new(rules, false).add(Some((id, old)), (new_id, new), &ctx)?;
    }
    replace_row(txn, table, (id, new_id), new.clone(), state);
    Ok(())
}

/// Runs `check` for the name of each deferrable unique and exclusion constraint that is not deferred;
/// the deferred ones are queued.
fn check_deferrable(rules: &RowRules, ctx: &EvalCtx, check: impl Fn(&str) -> SqlResult<()>) -> SqlResult<()> {
    let ck = Checks { env: ctx.env, state: ctx.state };
    let names = rules.uniques.iter().map(|u| &u.name).chain(rules.exclusions.iter().map(|x| &x.name));
    for name in names {
        if rules.table.index_constraint(name).is_some_and(|c| c.deferrable && !ck.defer(&rules.table, c)) {
            check(name)?;
        }
    }
    Ok(())
}

/// A BEFORE trigger changed or deleted the row that the statement is about to change.
fn modified_by_trigger(verb: &str) -> SqlError {
    SqlError::new(
        code::TRIGGERED_DATA_CHANGE_VIOLATION,
        format!("tuple to be {verb} was already modified by an operation triggered by the current command"),
    )
    .with_hint("Consider using an AFTER trigger instead of a BEFORE trigger to propagate changes to other rows.")
}

/// Drops the target rows `lock_row` said to skip (this transaction already replaced or
/// deleted them in the same statement, as Postgres skips a TM_SelfModified row), with their
/// RETURNING rows (pushed in step with the targets when there is a RETURNING list).
fn skip_self_modified<T>(targets: Vec<T>, keep: &[bool], returning: &mut Vec<Vec<Value>>) -> Vec<T> {
    if keep.iter().all(|k| *k) {
        return targets;
    }
    if returning.len() == keep.len() {
        let mut k = keep.iter();
        returning.retain(|_| k.next().copied().unwrap_or(true));
    }
    targets.into_iter().zip(keep).filter(|(_, k)| **k).map(|(t, _)| t).collect()
}

/// The row lock an UPDATE takes: FOR UPDATE when a unique key changes, else FOR NO KEY
/// UPDATE (as Postgres' UPDATE). Keys are compared as stored: `-0` is another key than `0`.
fn update_lock_mode(rules: &RowRules, old: &Row, new: &Row) -> RowLockMode {
    let same = |c: &usize| match (old.get(*c), new.get(*c)) {
        (Some(old), Some(new)) => old.same_image(new),
        (old, new) => old.is_none() && new.is_none(),
    };
    let key_changed = rules.uniques.iter().any(|u| !u.columns.iter().all(same));
    if key_changed { RowLockMode::Update } else { RowLockMode::NoKeyUpdate }
}

/// `update_lock_mode` for a new row whose generated columns are not computed yet: a unique key
/// may be one. A BEFORE trigger may still change what they are computed from, so an expression
/// that fails here is no error yet; the row then gets the stronger lock.
fn upsert_lock_mode(rules: &RowRules, old: &Row, new: &Row, ctx: &EvalCtx) -> RowLockMode {
    let mut computed = new.clone();
    match apply_generated(rules, &mut computed, ctx) {
        Ok(()) => update_lock_mode(rules, old, &computed),
        Err(_) => RowLockMode::Update,
    }
}

pub fn exec_delete(plan: &DeletePlan, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<DmlResult> {
    let table = Arc::clone(&plan.table);
    let trig = Triggers::load(txn, &table, Event::Delete, None, env, state);
    trig.statement(TriggerTiming::Before, &table, Event::Delete, txn, env, state)?;
    let mut targets = Vec::new();
    let mut returning_rows = Vec::new();
    {
        let ctx = EvalCtx::new(txn, params, env, state);
        let (matched, filter_error) = matching_rows(&table, plan.using.as_ref(), plan.filter.as_ref(), &ctx)?;
        if let Some(e) = filter_error {
            return Err(e);
        }
        for (id, row, combined) in matched {
            // Self-modified in this statement: skipped before any trigger, as in Postgres.
            if ctx.txn.self_modified(table.oid, id) {
                continue;
            }
            if !trig.before_row.is_empty() {
                let mut exec = Exec::Read(&ctx);
                if triggers::fire_row(&trig.before_row, &table, Event::Delete, None, Some(&row), &mut exec)?.is_none() {
                    continue;
                }
            }
            if !plan.returning.is_empty() {
                let width = table.columns.len();
                let old = Some((&row, system_of(&combined, width)));
                let r = target_returning_row(&table, plan.returning_root.as_ref(), &combined, old, None);
                returning_rows.push(plan.returning.iter().map(|e| eval(e, &r, &ctx)).collect::<SqlResult<Vec<_>>>()?);
            }
            targets.push((id, row));
        }
    }
    let mut keep = Vec::with_capacity(targets.len());
    for (id, _) in &targets {
        let locked = txn.lock_row(table.oid, &table.name, *id, RowLockMode::Update, LockWait::Block)?;
        if locked {
            txn.claim_delete(table.oid, *id);
        }
        keep.push(locked);
    }
    let targets = skip_self_modified(targets, &keep, &mut returning_rows);
    let count = targets.len() as u64;
    let mut removed = Vec::new();
    for (id, row) in targets {
        txn.delete(table.oid, id);
        removed.push(row);
    }
    referential_actions(txn, &table, &removed, &[], true, Checks { env, state })?;
    let after = removed.iter().map(|old| (None, Some(old)));
    trig.changed(&table, Event::Delete, after, txn, state);
    trig.statement(TriggerTiming::After, &table, Event::Delete, txn, env, state)?;
    Ok(DmlResult { count, rows: returning_rows })
}
