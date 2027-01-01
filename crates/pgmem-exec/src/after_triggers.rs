//! The AFTER triggers of a statement (`AfterTriggersQueryData`): its events wait in a queue until
//! all of the statement is done, WITH queries and foreign key actions included, and the rows it
//! changes are collected for the transition tables of the triggers that name some.

use crate::dml::{ActedRows, Checks};
use crate::eval::StatementState;
use crate::functions::Exec;
use crate::plan::Row;
use crate::session::SessionEnv;
use crate::transition::{TransitionTables, tables_of};
use crate::triggers::{Event, TriggerList, fire_row_with, fire_statement, live};
use pgmem_catalog::{Oid, TableDef, TriggerDef, TriggerTiming};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::rc::Rc;
use std::sync::Arc;

/// The rows a statement changed in one table with one kind of event (`AfterTriggersTableData`),
/// as the live columns of that table.
#[derive(Debug)]
struct Changed {
    table: Oid,
    event: Event,
    old: Rc<Vec<Row>>,
    new: Rc<Vec<Row>>,
}

/// The rows collected for the transition tables.
#[derive(Debug, Default)]
pub(crate) struct Collected(Vec<Changed>);

impl Collected {
    /// The transition tables `trigger` of `table` names.
    pub(crate) fn of(&self, trigger: &TriggerDef, table: &TableDef, event: Event) -> TransitionTables {
        if trigger.old_table.is_none() && trigger.new_table.is_none() {
            return Rc::new([]);
        }
        match self.0.iter().find(|c| c.table == table.oid && c.event == event) {
            Some(c) => tables_of(trigger, table, &c.old, &c.new),
            None => tables_of(trigger, table, &Rc::default(), &Rc::default()),
        }
    }

    fn entry(&mut self, table: Oid, event: Event) -> &mut Changed {
        let i = self.0.iter().position(|c| c.table == table && c.event == event).unwrap_or_else(|| {
            self.0.push(Changed { table, event, old: Rc::default(), new: Rc::default() });
            self.0.len() - 1
        });
        &mut self.0[i]
    }
}

#[derive(Debug)]
enum Change {
    /// Physical rows of the event's table.
    Row {
        new: Option<Row>,
        old: Option<Row>,
        /// The row's place among the rows of the partition being changed ([`order`]).
        place: usize,
    },
    Statement,
}

#[derive(Debug)]
struct Queued {
    triggers: Rc<TriggerList>,
    table: Arc<TableDef>,
    event: Event,
    change: Change,
    /// How many foreign key actions led to it. PostgreSQL's queue gets what an action does behind
    /// the events that were there when it ran.
    depth: usize,
    /// The role whose change it was, when a foreign key's action made it as the table's owner.
    role: Option<Rc<str>>,
}

/// Who changes rows: the statement itself, or an action of a foreign key.
#[derive(Clone, Default)]
pub(crate) struct Origin {
    pub depth: usize,
    pub role: Option<Rc<str>>,
}

#[derive(Debug, Default)]
pub struct AfterQueue {
    events: Vec<Queued>,
    collected: Collected,
    acted: ActedRows,
    /// The tables whose BEFORE STATEMENT triggers fired: they do once, whatever parts of the
    /// statement change the table.
    before_done: Vec<(Oid, Event)>,
    /// The tables with AFTER STATEMENT triggers in `events`.
    after_queued: Vec<(Oid, Event)>,
    /// While the leaves of a partitioned table or inheritance parent are changed: the table the
    /// statement names, whose transition tables get their rows.
    root: Option<Arc<TableDef>>,
}

/// Runs `f`, a whole statement or a part of one, then checks the rows that foreign key actions
/// updated and fires the AFTER triggers of the whole.
pub(crate) fn statement<R>(
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
    f: impl FnOnce(&mut Txn) -> SqlResult<R>,
) -> SqlResult<R> {
    if state.after.borrow().is_some() {
        return f(txn);
    }
    *state.after.borrow_mut() = Some(AfterQueue::default());
    let result = f(txn);
    let queue = state.after.take().unwrap_or_default();
    let result = result?;
    queue.acted.check(txn, Checks { env, state })?;
    queue.fire(txn, env, state)?;
    Ok(result)
}

impl AfterQueue {
    fn fire(mut self, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        self.events.sort_by_key(|e| e.depth);
        for e in self.events {
            crate::triggers::as_role(e.role.as_deref(), txn, env, |txn, env| {
                let mut exec = Exec::Write { txn, env, state };
                match e.change {
                    Change::Row { new, old, .. } => {
                        fire_row_with(&self.collected, &e.triggers, &e.table, e.event, new, old.as_ref(), &mut exec).map(drop)
                    }
                    Change::Statement => fire_statement(&self.collected, &e.triggers, &e.table, e.event, &mut exec),
                }
            })?;
        }
        Ok(())
    }
}

/// Runs `f` on the rows that the statement's foreign key actions updated.
pub(crate) fn acted_rows(state: &StatementState, f: impl FnOnce(&mut ActedRows)) {
    f(&mut state.after.borrow_mut().get_or_insert_default().acted);
}

/// Whether the BEFORE STATEMENT triggers of `table` are yet to fire in this statement; they count
/// as fired from now on (`before_stmt_triggers_fired`).
pub(crate) fn first_before(state: &StatementState, table: Oid, event: Event) -> bool {
    let mut after = state.after.borrow_mut();
    let Some(queue) = after.as_mut() else { return true };
    if queue.before_done.contains(&(table, event)) {
        return false;
    }
    queue.before_done.push((table, event));
    true
}

/// Queues the AFTER STATEMENT triggers of `table`. Those an earlier part of the statement queued
/// for the same event do not fire (`cancel_prior_stmt_triggers`).
pub(crate) fn queue_statement(state: &StatementState, triggers: TriggerList, table: &TableDef, event: Event, by: &Origin) {
    let mut after = state.after.borrow_mut();
    let queue = after.get_or_insert_default();
    // A foreign key action on the table comes later, though it is queued already.
    let mut last = true;
    let queued = queue.after_queued.contains(&(table.oid, event));
    // There is one at most, and near the end: an action comes here for each row it is for.
    let prior =
        |e: &&mut Queued| matches!(e.change, Change::Statement) && e.table.oid == table.oid && e.event == event && !e.triggers.is_empty();
    if queued && let Some(e) = queue.events.iter_mut().rev().find(prior) {
        if e.depth > by.depth {
            last = false;
        } else {
            e.triggers = Rc::default();
        }
    }
    if last && !triggers.is_empty() {
        if !queued {
            queue.after_queued.push((table.oid, event));
        }
        let (depth, role) = (by.depth, by.role.clone());
        queue.events.push(Queued {
            triggers: Rc::new(triggers),
            table: Arc::new(table.clone()),
            event,
            change: Change::Statement,
            depth,
            role,
        });
    }
}

/// Queues the AFTER ROW triggers `list` for changed rows (new, old) of `table`.
pub(crate) fn queue_rows<'r>(
    state: &StatementState,
    list: &Rc<TriggerList>,
    table: &Arc<TableDef>,
    event: Event,
    rows: impl Iterator<Item = (Option<&'r Row>, Option<&'r Row>)>,
    by: &Origin,
) {
    if list.is_empty() {
        return;
    }
    let mut after = state.after.borrow_mut();
    // Odd places: a row moved away between two others takes the even one.
    after.get_or_insert_default().events.extend(rows.enumerate().map(|(i, (new, old))| Queued {
        triggers: Rc::clone(list),
        table: Arc::clone(table),
        event,
        change: Change::Row { new: new.cloned(), old: old.cloned(), place: 2 * i + 1 },
        depth: by.depth,
        role: by.role.clone(),
    }));
}

/// Runs `f`, the part of a statement on `root` that changes its leaves (partitions, or the parent
/// and its children).
pub(crate) fn on_leaves<R>(state: &StatementState, root: &TableDef, f: impl FnOnce() -> R) -> R {
    let set = |root| state.after.borrow_mut().as_mut().and_then(|q| std::mem::replace(&mut q.root, root));
    let outer = set(Some(Arc::new(root.clone())));
    let result = f();
    set(outer);
    result
}

/// The table named by the statement whose leaves are being changed.
pub(crate) fn statement_root(state: &StatementState) -> Option<Arc<TableDef>> {
    state.after.borrow().as_ref().and_then(|q| q.root.clone())
}

/// Whether an AFTER trigger of `root` has a transition table.
pub(crate) fn collects(txn: &Txn, root: &TableDef) -> bool {
    txn.catalog().table_triggers(root.oid).iter().any(|t| t.old_table.is_some() || t.new_table.is_some())
}

/// Collects rows (new, old) of `table`, changed by a statement on `root`, when an AFTER trigger of
/// `root` has a transition table for them (`TransitionTableAddTuple`).
pub(crate) fn collect<'r>(
    txn: &Txn,
    state: &StatementState,
    root: &TableDef,
    table: &TableDef,
    event: Event,
    rows: impl Iterator<Item = (Option<&'r Row>, Option<&'r Row>)>,
) {
    let (mut wants_old, mut wants_new) = (false, false);
    for t in txn.catalog().table_triggers(root.oid) {
        if t.timing == TriggerTiming::After && event.fires(&t) {
            wants_old |= t.old_table.is_some();
            wants_new |= t.new_table.is_some();
        }
    }
    if !wants_old && !wants_new {
        return;
    }
    let shown = |row: &Row| live(root, &crate::partition::remap(row, table, root));
    let mut after = state.after.borrow_mut();
    let changed = after.get_or_insert_default().collected.entry(root.oid, event);
    let (old_rows, new_rows) = (Rc::make_mut(&mut changed.old), Rc::make_mut(&mut changed.new));
    for (new, old) in rows {
        old_rows.extend(old.filter(|_| wants_old).map(shown));
        new_rows.extend(new.filter(|_| wants_new).map(shown));
    }
}

/// How many events are queued.
pub(crate) fn queued(state: &StatementState) -> usize {
    state.after.borrow().as_ref().map_or(0, |q| q.events.len())
}

/// Gives the row events queued since `from` the place before the partition's `stayed`-th row that
/// did not move.
pub(crate) fn place(state: &StatementState, from: usize, stayed: usize) {
    for e in state.after.borrow_mut().iter_mut().flat_map(|q| &mut q.events).skip(from) {
        if let Change::Row { place, .. } = &mut e.change
            && e.depth == 0
        {
            *place = 2 * stayed;
        }
    }
}

/// Puts the events queued since `from`, those of one partition's UPDATE, in the order its rows
/// were scanned, moved or not.
pub(crate) fn order(state: &StatementState, from: usize) {
    if let Some(events) = state.after.borrow_mut().as_mut().and_then(|q| q.events.get_mut(from..)) {
        events.sort_by_key(|e| match e.change {
            Change::Row { place, .. } if e.depth == 0 => (0, place),
            _ => (1, e.depth),
        });
    }
}
