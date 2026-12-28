//! MERGE execution (Postgres' `ExecMerge`): each source row is joined with the target rows
//! it matches; the first WHEN clause of the matching kind whose condition holds decides the
//! action. Effects are computed against the statement's snapshot, validated, then applied.
//!
//! A partitioned target's rows are its leaf partitions': rows are handled in the target's
//! layout, inserted rows are routed to their leaf, and an UPDATE whose new row belongs to
//! another partition moves it there.
//!
//! An inheritance parent's rows are its own and its children's (without `ONLY`). A child's row
//! is matched in the parent's layout and changed in its own, under the child's constraints,
//! generated columns and row triggers; inserted rows go to the parent, as for INSERT.
//!
//! Triggers fire as in Postgres: the target's statement triggers for every action type the
//! WHEN clauses list (BEFORE: INSERT, UPDATE, DELETE; AFTER: DELETE, UPDATE, INSERT), and the
//! row triggers of the leaf each row is stored in (a move is a DELETE from one leaf and an
//! INSERT into the other). BEFORE row triggers may change the new row or skip it.
//!
//! Through a view (`bind::merge_view`) the expressions read the view's row, computed from the
//! target's: only the rows the view shows are target rows. A view with INSTEAD OF triggers has
//! no stored rows: its query gives them, and the triggers fire in place of the changes.

use super::unique::Inserter;
use super::{
    Checks, DmlResult, apply_generated, check_checks, check_foreign_keys, check_not_null, check_option_violation, identity_always_error,
    pad, referential_actions, replace_row, returning_row, system_values, update_lock_mode,
};
use crate::after_triggers::{self, Origin};
use crate::bind::dml::RowRules;
use crate::bind::merge::{MergeActionPlan, MergeClausePlan, MergePlan};
use crate::bind::{Binder, SYSTEM_COLUMNS};
use crate::eval::{EvalCtx, StatementState, eval, eval_pred};
use crate::functions::Exec;
use crate::partition::{constraint_error, remap, route};
use crate::plan::{Expr, Row};
use crate::rls::check_row;
use crate::run::run;
use crate::session::SessionEnv;
use crate::triggers::{self, Event};
use pgmem_catalog::{FunctionDef, Identity, Oid, TableDef, TriggerDef, TriggerTiming};
use pgmem_ir::MergeMatch;
use pgmem_storage::locks::RowLockMode;
use pgmem_storage::{LockWait, RowId, Txn};
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::cell::RefCell;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::rc::Rc;
use std::sync::Arc;

type TriggerList = Vec<(Arc<TriggerDef>, Arc<FunctionDef>)>;

/// The triggers a MERGE fires: the target's statement triggers for each action type listed,
/// and the row triggers of each leaf, loaded on first use.
struct MergeTriggers {
    /// The action types the WHEN clauses list, in BEFORE STATEMENT order.
    events: Vec<Event>,
    /// The columns of every UPDATE action: what `UPDATE OF` matches.
    updated: Vec<String>,
    rows: RefCell<HashMap<(Oid, Event, TriggerTiming), Rc<TriggerList>>>,
}

impl MergeTriggers {
    fn new(plan: &MergePlan) -> MergeTriggers {
        let table = &plan.rules.table;
        let mut updated: Vec<String> = Vec::new();
        let mut listed = [false; 3];
        for c in &plan.clauses {
            match &c.action {
                MergeActionPlan::Insert { .. } => listed[0] = true,
                MergeActionPlan::Update(assignments) => {
                    listed[1] = true;
                    for (slot, _) in assignments {
                        let name = &table.columns[*slot].name;
                        if !updated.contains(name) {
                            updated.push(name.clone());
                        }
                    }
                }
                MergeActionPlan::Delete => listed[2] = true,
                MergeActionPlan::DoNothing => {}
            }
        }
        let events = [Event::Insert, Event::Update, Event::Delete].into_iter().zip(listed).filter(|(_, l)| *l).map(|(e, _)| e).collect();
        MergeTriggers { events, updated, rows: RefCell::default() }
    }

    fn load(&self, txn: &Txn, table: &TableDef, event: Event, when: TriggerTiming, row: bool, env: &SessionEnv) -> TriggerList {
        triggers::load(txn, table, event, when, row, (event == Event::Update).then_some(self.updated.as_slice()), env)
    }

    /// `leaf`'s row triggers for `event`.
    fn row(&self, txn: &Txn, target: &Arc<TableDef>, leaf: Oid, event: Event, when: TriggerTiming, env: &SessionEnv) -> Rc<TriggerList> {
        let key = (leaf, event, when);
        if let Some(list) = self.rows.borrow().get(&key) {
            return Rc::clone(list);
        }
        let list = Rc::new(self.load(txn, &leaf_def(txn, target, leaf), event, when, true, env));
        self.rows.borrow_mut().insert(key, Rc::clone(&list));
        list
    }

    /// The target's statement triggers: BEFORE in INSERT, UPDATE, DELETE order, AFTER in reverse.
    fn statement(&self, when: TriggerTiming, table: &TableDef, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        let mut events = self.events.clone();
        if when == TriggerTiming::After {
            events.reverse();
        }
        for event in events {
            let list = self.load(txn, table, event, when, false, env);
            triggers::statement(list, table, event, when, &Origin::default(), txn, env, state)?;
        }
        Ok(())
    }

    /// Queues the AFTER row triggers of each applied change (rows in their leaf's layout).
    fn after_rows(&self, changes: Vec<AfterRow>, target: &Arc<TableDef>, txn: &Txn, env: &SessionEnv, state: &StatementState) {
        for (leaf, event, new, old) in changes {
            let list = self.row(txn, target, leaf, event, TriggerTiming::After, env);
            if !list.is_empty() {
                let rows = std::iter::once((new.as_ref(), old.as_ref()));
                after_triggers::queue_rows(state, &list, &leaf_def(txn, target, leaf), event, rows, &Origin::default());
            }
        }
    }
}

/// An applied change for the AFTER row triggers: (leaf, event, new row, old row).
type AfterRow = (Oid, Event, Option<Row>, Option<Row>);

/// A change and the table that stores the row: the target, a leaf partition of it or an
/// inheritance child. Inserted and moved rows are in the target's layout, updated and deleted
/// ones in their table's. `new_id` is the id the new row gets, which RETURNING showed.
enum Effect {
    Insert {
        to: Oid,
        new_id: RowId,
        new: Row,
    },
    Update {
        of: Oid,
        id: RowId,
        new_id: RowId,
        old: Row,
        new: Row,
    },
    Delete(Oid, RowId, Row),
    /// An UPDATE whose new row belongs to another leaf: deleted from `from`, inserted into `to`.
    Move {
        from: Oid,
        id: RowId,
        to: Oid,
        new_id: RowId,
        old: Row,
        new: Row,
    },
}

impl Effect {
    /// The leaves it changes.
    fn leaves(&self) -> Vec<Oid> {
        match self {
            Effect::Insert { to: oid, .. } | Effect::Update { of: oid, .. } | Effect::Delete(oid, ..) => vec![*oid],
            Effect::Move { from, to, .. } => vec![*from, *to],
        }
    }
}

/// A stored target row.
struct Target {
    leaf: Oid,
    id: RowId,
    /// In the target's layout.
    row: Row,
    /// An inheritance child's row in the child's layout, which can have more columns.
    own: Option<Row>,
}

/// A row of `target`'s layout in `leaf`'s.
fn leaf_row(txn: &Txn, target: &TableDef, leaf: Oid, row: &Row) -> Row {
    match txn.catalog().table_by_oid(leaf) {
        Some(l) if l.oid != target.oid => remap(row, target, l),
        _ => row.clone(),
    }
}

fn leaf_def(txn: &Txn, target: &Arc<TableDef>, leaf: Oid) -> Arc<TableDef> {
    txn.catalog().table_by_oid(leaf).map_or_else(|| Arc::clone(target), Arc::clone)
}

struct Merger<'a, 'c> {
    plan: &'a MergePlan,
    ctx: &'a EvalCtx<'c>,
    triggers: &'a MergeTriggers,
    /// The width of the row the statement's expressions read, the target's or its view's; the
    /// target's system columns follow in the combined row.
    width: usize,
    effects: Vec<Effect>,
    /// Rows INSTEAD OF triggers took care of.
    fired: u64,
    returning: Vec<Row>,
    /// Target rows already updated or deleted by this command.
    touched: HashSet<(Oid, RowId)>,
    /// The row rules of the inheritance children the command reaches.
    children: HashMap<Oid, RowRules>,
    /// The row rules of the leaf partitions rows are written to.
    leaves: RefCell<HashMap<Oid, Rc<RowRules>>>,
}

impl<'a> Merger<'a, '_> {
    /// Where the combined row's source columns start.
    fn source_start(&self) -> usize {
        self.width + SYSTEM_COLUMNS.len()
    }

    /// The first clause of `kind` whose condition holds for `combined`.
    fn clause(&self, kind: MergeMatch, combined: &Row) -> SqlResult<Option<&'a MergeClausePlan>> {
        let plan: &'a MergePlan = self.plan;
        for c in plan.clauses.iter().filter(|c| c.kind == kind) {
            match &c.condition {
                Some(cond) if !eval_pred(cond, combined, self.ctx)? => {}
                _ => return Ok(Some(c)),
            }
        }
        Ok(None)
    }

    /// The system columns of the target row in `combined` (target ++ system ++ source).
    fn system<'r>(&self, combined: &'r Row) -> &'r [Value] {
        &combined[self.width..self.source_start()]
    }

    /// `row` of the target (its layout, with its system columns) as the statement sees it: the
    /// view's row, None when its WHERE leaves the row out.
    fn shown(&self, row: &Row, system: &[Value]) -> SqlResult<Option<Row>> {
        let Some(view) = &self.plan.view else { return Ok(Some(row.clone())) };
        let mut below = row.clone();
        below.extend_from_slice(system);
        for level in &view.levels {
            if let Some(f) = &level.filter
                && !eval_pred(f, &below, self.ctx)?
            {
                return Ok(None);
            }
            below = self.projected(&level.exprs, &below)?;
        }
        below.truncate(self.width);
        Ok(Some(below))
    }

    /// A view's row over the row `below` it, with room for system columns, which it has none of.
    fn projected(&self, exprs: &[Expr], below: &Row) -> SqlResult<Row> {
        let mut out = exprs.iter().map(|e| eval(e, below, self.ctx)).collect::<SqlResult<Row>>()?;
        out.extend(std::iter::repeat_n(Value::Null, SYSTEM_COLUMNS.len()));
        Ok(out)
    }

    /// The new row `row` of the target as the statement sees it, WHERE or not. It must
    /// pass the CHECK OPTION of each view it is written through.
    fn written(&self, row: &Row, system: &[Value]) -> SqlResult<Row> {
        let Some(view) = &self.plan.view else { return Ok(row.clone()) };
        let mut below = row.clone();
        below.extend_from_slice(system);
        for level in &view.levels {
            if let Some(f) = level.filter.as_ref().filter(|_| level.checked)
                && !eval_pred(f, &below, self.ctx)?
            {
                return Err(check_option_violation(&self.plan.rules.table, &level.view, row));
            }
            below = self.projected(&level.exprs, &below)?;
        }
        below.truncate(self.width);
        Ok(below)
    }

    /// The row rules of `leaf`, where a row of the target is stored: a partition has its own
    /// constraints and generation expressions.
    fn rules(&self, leaf: Oid) -> SqlResult<Rc<RowRules>> {
        if let Some(rules) = self.leaves.borrow().get(&leaf) {
            return Ok(Rc::clone(rules));
        }
        let table = &self.plan.rules.table;
        let rules = Rc::new(if leaf == table.oid {
            self.plan.rules.clone()
        } else {
            Binder::new(self.ctx.txn.catalog(), &[]).bind_row_rules(&leaf_def(self.ctx.txn, table, leaf))?
        });
        self.leaves.borrow_mut().insert(leaf, Rc::clone(&rules));
        Ok(rules)
    }

    /// `row` (the target's layout) with the generated columns `leaf` computes.
    fn generated(&self, leaf: Oid, row: Row) -> SqlResult<Row> {
        let rules = self.rules(leaf)?;
        if rules.generated.iter().all(Option::is_none) {
            return Ok(row);
        }
        let table = &self.plan.rules.table;
        let mut own = leaf_row(self.ctx.txn, table, leaf, &row);
        apply_generated(&rules, &mut own, self.ctx)?;
        Ok(if leaf == table.oid { own } else { remap(&own, &rules.table, table) })
    }

    /// Checks the NOT NULL and CHECK constraints of `leaf` on `row` (the target's layout).
    fn check_constraints(&self, leaf: Oid, row: &Row) -> SqlResult<()> {
        let rules = self.rules(leaf)?;
        let own = leaf_row(self.ctx.txn, &self.plan.rules.table, leaf, row);
        check_not_null(&rules.table, &own)?;
        check_checks(&rules, &own, self.ctx)
    }

    /// Fires the target view's INSTEAD OF triggers for `event`: the row they return (the old one
    /// for DELETE), or None when one skipped it.
    fn instead(&self, event: Event, new: Option<Row>, old: Option<&Row>) -> SqlResult<Option<Row>> {
        let table = &self.plan.rules.table;
        let list = self.triggers.row(self.ctx.txn, table, table.oid, event, TriggerTiming::InsteadOf, self.ctx.env);
        triggers::fire_row(&list, table, event, new, old, &mut Exec::Read(self.ctx))
    }

    fn emit(&mut self, action: &'static str, current: &Row, old: Option<(&Row, &[Value])>, new: Option<(&Row, &[Value])>) -> SqlResult<()> {
        if self.plan.returning.is_empty() {
            return Ok(());
        }
        self.ctx.state.merge_action.set(action);
        let r = returning_row(current, old, new, self.width);
        self.returning.push(self.plan.returning.iter().map(|e| eval(e, &r, self.ctx)).collect::<SqlResult<Vec<_>>>()?);
        Ok(())
    }

    /// `row ++ system columns of (leaf, id) ++ source`: the row RETURNING sees.
    fn current(&self, row: &Row, leaf: Oid, id: Option<RowId>, combined: &Row) -> Row {
        let mut out = row.clone();
        out.extend(system_values(leaf, id, 0));
        out.extend(combined[self.source_start()..].iter().cloned());
        out
    }

    /// The leaf partition a new row of the target (its layout) is stored in: the target's
    /// own partition constraint first, then routing below a partitioned target.
    fn place(&self, row: &Row) -> SqlResult<Oid> {
        let table = &self.plan.rules.table;
        let catalog = self.ctx.txn.catalog();
        if catalog.partition_of(table.oid).is_some() && !crate::partition::satisfies_constraint(catalog, table, row, self.ctx)? {
            return Err(constraint_error(table, row));
        }
        if catalog.is_partitioned(table.oid) {
            let (leaf, leaf_row) = route(catalog, &Binder::new(catalog, &[]), table, row, self.ctx)?;
            crate::partition::lock_route(catalog, table, &leaf, std::slice::from_ref(&leaf_row), self.ctx)?;
            return Ok(leaf.oid);
        }
        Ok(table.oid)
    }

    /// The leaf a new row of a partitioned target routes to (the target itself otherwise).
    fn route(&self, row: &Row) -> SqlResult<Oid> {
        let table = &self.plan.rules.table;
        let catalog = self.ctx.txn.catalog();
        if catalog.is_partitioned(table.oid) {
            let (leaf, leaf_row) = route(catalog, &Binder::new(catalog, &[]), table, row, self.ctx)?;
            crate::partition::lock_route(catalog, table, &leaf, std::slice::from_ref(&leaf_row), self.ctx)?;
            return Ok(leaf.oid);
        }
        Ok(table.oid)
    }

    /// [`Self::place`], which must be `leaf` (a BEFORE INSERT trigger of `leaf` may have
    /// changed the partition key).
    fn place_in(&self, leaf: Oid, row: &Row) -> SqlResult<()> {
        if self.place(row)? == leaf {
            return Ok(());
        }
        let (txn, table) = (self.ctx.txn, &self.plan.rules.table);
        let def = leaf_def(txn, table, leaf);
        Err(constraint_error(&def, &leaf_row(txn, table, leaf, row)))
    }

    /// Fires `leaf`'s BEFORE row triggers for `event` on rows of the target's layout: the row
    /// to use (the old one for DELETE), or `None` when a trigger skipped it.
    fn before_row(&self, leaf: Oid, event: Event, new: Option<Row>, old: Option<&Row>) -> SqlResult<Option<Row>> {
        let (txn, table) = (self.ctx.txn, &self.plan.rules.table);
        if self.triggers.row(txn, table, leaf, event, TriggerTiming::Before, self.ctx.env).is_empty() {
            return Ok(new.or_else(|| old.cloned()));
        }
        let def = leaf_def(txn, table, leaf);
        let to_leaf = |r: &Row| leaf_row(txn, table, leaf, r);
        let out = self.before_own_row(&def, event, new.as_ref().map(to_leaf), old.map(to_leaf).as_ref())?;
        Ok(out.map(|r| if def.oid == table.oid { r } else { remap(&r, &def, table) }))
    }

    /// [`Self::before_row`] on rows of `def`'s own layout.
    fn before_own_row(&self, def: &TableDef, event: Event, new: Option<Row>, old: Option<&Row>) -> SqlResult<Option<Row>> {
        let list = self.triggers.row(self.ctx.txn, &self.plan.rules.table, def.oid, event, TriggerTiming::Before, self.ctx.env);
        if list.is_empty() {
            return Ok(new.or_else(|| old.cloned()));
        }
        triggers::fire_row(&list, def, event, new, old, &mut Exec::Read(self.ctx))
    }

    /// The inheritance child's row `own` with the columns the UPDATE sets taken from `new` (the
    /// target's layout), after the child's BEFORE triggers, generated columns and constraints;
    /// `None` when a trigger skipped it. The target's policies check it.
    fn updated_child_row(&self, rules: &RowRules, own: &Row, new: &Row, assignments: &[(usize, Option<Expr>)]) -> SqlResult<Option<Row>> {
        let mut row = own.clone();
        for (slot, _) in assignments {
            if let Some(i) = rules.table.column_index(&self.plan.rules.table.columns[*slot].name) {
                row[i] = new[*slot].clone();
            }
        }
        let Some(mut row) = self.before_own_row(&rules.table, Event::Update, Some(row), Some(own))? else { return Ok(None) };
        apply_generated(rules, &mut row, self.ctx)?;
        if !self.plan.policies.updated.is_empty() {
            check_row(&self.plan.policies.updated, &remap(&row, &rules.table, &self.plan.rules.table), self.ctx)?;
        }
        check_not_null(&rules.table, &row)?;
        check_checks(rules, &row, self.ctx)?;
        Ok(Some(row))
    }

    /// The new row of an UPDATE of `leaf`'s row `old` after the BEFORE triggers, with the leaf
    /// it goes to; `None` when a trigger skipped it. A row moving to another leaf is deleted
    /// from its own (BEFORE DELETE triggers) and inserted into the other (BEFORE INSERT).
    fn updated_row(&self, leaf: Oid, old: &Row, new_row: Row) -> SqlResult<Option<(Oid, Row)>> {
        let Some(new_row) = self.before_row(leaf, Event::Update, Some(new_row), Some(old))? else { return Ok(None) };
        let new_row = self.generated(leaf, new_row)?;
        let to = self.place(&new_row)?;
        if to == leaf {
            check_row(&self.plan.policies.updated, &new_row, self.ctx)?;
            self.check_constraints(to, &new_row)?;
            return Ok(Some((to, new_row)));
        }
        if self.before_row(leaf, Event::Delete, None, Some(old))?.is_none() {
            return Ok(None);
        }
        let Some(new_row) = self.before_row(to, Event::Insert, Some(new_row), None)? else { return Ok(None) };
        let new_row = self.generated(to, new_row)?;
        check_row(&self.plan.policies.updated, &new_row, self.ctx)?;
        self.check_constraints(to, &new_row)?;
        self.place_in(to, &new_row)?;
        Ok(Some((to, new_row)))
    }

    /// WHEN MATCHED / NOT MATCHED BY SOURCE for target row `t` (`combined` = target ++ system
    /// columns ++ source).
    fn target_action(&mut self, kind: MergeMatch, t: &Target, combined: &Row) -> SqlResult<()> {
        let Some(clause) = self.clause(kind, combined)? else { return Ok(()) };
        let (leaf, id, target) = (t.leaf, t.id, &t.row);
        let seen: Row = combined[..self.width].to_vec();
        let child = t.own.as_ref().zip(self.children.get(&leaf));
        let in_leaf = |r: &Row| leaf_row(self.ctx.txn, &self.plan.rules.table, leaf, r);
        // The action's USING policies: an error when the row does not pass, not a skipped row.
        match &clause.action {
            MergeActionPlan::Update(_) => check_row(&self.plan.policies.update_target, target, self.ctx)?,
            MergeActionPlan::Delete => check_row(&self.plan.policies.delete_target, target, self.ctx)?,
            MergeActionPlan::DoNothing | MergeActionPlan::Insert { .. } => {}
        }
        match &clause.action {
            MergeActionPlan::DoNothing | MergeActionPlan::Insert { .. } => return Ok(()),
            MergeActionPlan::Delete if self.plan.instead_of.is_some() => {
                if self.instead(Event::Delete, None, Some(target))?.is_some() {
                    self.fired += 1;
                    self.emit("DELETE", combined, Some((&seen, self.system(combined))), None)?;
                }
            }
            MergeActionPlan::Update(assignments) if self.plan.instead_of.is_some() => {
                let new_row = self.assigned(assignments, target, combined)?;
                let Some(new_row) = self.instead(Event::Update, Some(new_row), Some(target))? else { return Ok(()) };
                self.fired += 1;
                let old_system = self.system(combined);
                let new_seen = self.written(&new_row, old_system)?;
                let current = self.current(&new_seen, leaf, None, combined);
                self.emit("UPDATE", &current, Some((&seen, old_system)), Some((&new_seen, old_system)))?;
            }
            MergeActionPlan::Update(_) | MergeActionPlan::Delete if self.touched.contains(&(leaf, id)) => {
                return Err(SqlError::new(code::CARDINALITY_VIOLATION, "MERGE command cannot affect row a second time")
                    .with_hint("Ensure that not more than one source row matches any one target row."));
            }
            MergeActionPlan::Delete => {
                let kept = match child {
                    Some((own, rules)) => self.before_own_row(&rules.table, Event::Delete, None, Some(own))?,
                    None => self.before_row(leaf, Event::Delete, None, Some(target))?,
                };
                if kept.is_none() {
                    return Ok(());
                }
                let old = t.own.clone().unwrap_or_else(|| in_leaf(target));
                self.touched.insert((leaf, id));
                self.emit("DELETE", combined, Some((&seen, self.system(combined))), None)?;
                self.effects.push(Effect::Delete(leaf, id, old));
            }
            MergeActionPlan::Update(assignments) => {
                let new_row = self.assigned(assignments, target, combined)?;
                let new_id = self.ctx.txn.reserve_row_id();
                let (to, new_row, effect) = if let Some((own, rules)) = child {
                    let Some(new_own) = self.updated_child_row(rules, own, &new_row, assignments)? else { return Ok(()) };
                    let new_row = remap(&new_own, &rules.table, &self.plan.rules.table);
                    (leaf, new_row, Effect::Update { of: leaf, id, new_id, old: own.clone(), new: new_own })
                } else {
                    let Some((to, new_row)) = self.updated_row(leaf, target, new_row)? else { return Ok(()) };
                    let effect = if to == leaf {
                        Effect::Update { of: leaf, id, new_id, old: in_leaf(target), new: in_leaf(&new_row) }
                    } else {
                        Effect::Move { from: leaf, id, to, new_id, old: target.clone(), new: new_row.clone() }
                    };
                    (to, new_row, effect)
                };
                self.touched.insert((leaf, id));
                let new_system = system_values(to, Some(new_id), 0);
                let new_seen = self.written(&new_row, &new_system)?;
                let current = self.current(&new_seen, to, Some(new_id), combined);
                self.emit("UPDATE", &current, Some((&seen, self.system(combined))), Some((&new_seen, &new_system)))?;
                self.effects.push(effect);
            }
        }
        Ok(())
    }

    /// The target row `row` with an UPDATE's `assignments`, evaluated over `combined`.
    fn assigned(&self, assignments: &[(usize, Option<Expr>)], row: &Row, combined: &Row) -> SqlResult<Row> {
        let mut out = row.clone();
        for (slot, e) in assignments {
            out[*slot] = match e {
                Some(e) => eval(e, combined, self.ctx)?,
                None => match &self.plan.rules.defaults[*slot] {
                    Some(d) => eval(d, &[], self.ctx)?,
                    None => Value::Null,
                },
            };
        }
        Ok(out)
    }

    /// WHEN NOT MATCHED [BY TARGET] for a source row (`combined` = NULL target ++ source).
    fn source_action(&mut self, combined: &Row) -> SqlResult<()> {
        let Some(clause) = self.clause(MergeMatch::NotMatchedByTarget, combined)? else { return Ok(()) };
        let MergeActionPlan::Insert { columns, values, overriding_system_value } = &clause.action else { return Ok(()) };
        let table = Arc::clone(&self.plan.rules.table);
        let mut row: Row = vec![Value::Null; table.columns.len()];
        let mut explicit = vec![false; table.columns.len()];
        for (pos, &slot) in columns.iter().enumerate() {
            let Some(Some(e)) = values.as_ref().map(|v| &v[pos]) else { continue };
            let col = &table.columns[slot];
            if col.generated.is_some() {
                return Err(SqlError::new(
                    code::GENERATED_ALWAYS,
                    format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name),
                )
                .with_detail(format!("Column \"{}\" is a generated column.", col.name)));
            }
            if col.identity == Some(Identity::Always) && !overriding_system_value {
                return Err(identity_always_error(&col.name));
            }
            row[slot] = eval(e, combined, self.ctx)?;
            explicit[slot] = true;
        }
        for (i, c) in table.columns.iter().enumerate() {
            if !explicit[i]
                && !c.dropped
                && c.generated.is_none()
                && let Some(d) = &self.plan.rules.defaults[i]
            {
                row[i] = eval(d, &[], self.ctx)?;
            }
        }
        if self.plan.instead_of.is_some() {
            let Some(row) = self.instead(Event::Insert, Some(row), None)? else { return Ok(()) };
            self.fired += 1;
            let system = system_values(table.oid, None, 0);
            let seen = self.written(&row, &system)?;
            let current = self.current(&seen, table.oid, None, combined);
            return self.emit("INSERT", &current, None, Some((&seen, &system)));
        }
        let leaf = self.route(&row)?;
        let Some(row) = self.before_row(leaf, Event::Insert, Some(row), None)? else { return Ok(()) };
        let row = self.generated(leaf, row)?;
        check_row(&self.plan.policies.inserted, &row, self.ctx)?;
        self.check_constraints(leaf, &row)?;
        self.place_in(leaf, &row)?;
        let new_id = self.ctx.txn.reserve_row_id();
        let system = system_values(leaf, Some(new_id), 0);
        let seen = self.written(&row, &system)?;
        let current = self.current(&seen, leaf, Some(new_id), combined);
        self.emit("INSERT", &current, None, Some((&seen, &system)))?;
        self.effects.push(Effect::Insert { to: leaf, new_id, new: row });
        Ok(())
    }

    /// Locks the rows each leaf loses and checks the unique and exclusion constraints of those
    /// it receives (constraints named after the leaf), its effects in order.
    fn check_uniques(&self) -> SqlResult<()> {
        let txn = self.ctx.txn;
        let table = &self.plan.rules.table;
        let leaves: BTreeSet<Oid> = self.effects.iter().flat_map(Effect::leaves).collect();
        for oid in leaves {
            let leaf = leaf_def(txn, table, oid);
            let rules = self.rules(oid)?;
            let mut inserter = Inserter::new(&rules, false);
            let mut rows: Vec<Row> = Vec::new();
            let in_leaf = |r: &Row| leaf_row(txn, table, oid, r);
            let lock = |id: RowId, mode: RowLockMode| txn.lock_row(oid, &leaf.name, id, mode, LockWait::Block);
            for e in &self.effects {
                match e {
                    Effect::Insert { to, new, .. } if *to == oid => rows.push(in_leaf(new)),
                    Effect::Move { to, new, .. } if *to == oid => rows.push(in_leaf(new)),
                    Effect::Update { of, id, old, new, .. } if *of == oid => {
                        lock(*id, update_lock_mode(&rules, old, new))?;
                        inserter.add(Some((*id, old)), new, self.ctx)?;
                        rows.push(new.clone());
                        continue;
                    }
                    Effect::Delete(from, id, _) | Effect::Move { from, id, .. } if *from == oid => {
                        lock(*id, RowLockMode::Update)?;
                        inserter.remove(*id, self.ctx);
                        continue;
                    }
                    _ => continue,
                }
                if let Some(new) = rows.last() {
                    inserter.add(None, new, self.ctx)?;
                }
            }
            inserter.finish(&rows.iter().collect::<Vec<_>>(), self.ctx)?;
        }
        Ok(())
    }
}

/// The target's stored rows: a partitioned target's from its leaves, an inheritance parent's
/// own and then those of `children`.
fn target_rows(txn: &Txn, table: &TableDef, children: &[Arc<TableDef>]) -> Vec<Target> {
    if let Some(rows) = crate::partition::scan(txn, table.oid) {
        return rows.into_iter().map(|(leaf, id, row)| Target { leaf, id, row, own: None }).collect();
    }
    let mut out = Vec::new();
    for (id, mut row) in txn.scan(table.oid) {
        pad(&mut row, table);
        out.push(Target { leaf: table.oid, id, row, own: None });
    }
    for child in children {
        txn.note_read(child.oid);
        for (id, mut own) in txn.scan(child.oid) {
            pad(&mut own, child);
            out.push(Target { leaf: child.oid, id, row: remap(&own, child, table), own: Some(own) });
        }
    }
    out
}

/// A target row as the join sees it: the row the statement reads, then the system columns.
type Seen = (Target, Row);

/// Joins the source with the target and decides each row's action.
fn plan_effects(m: &mut Merger) -> SqlResult<()> {
    let (plan, ctx) = (m.plan, m.ctx);
    let sources = run(&plan.source, ctx)?;
    let catalog = ctx.txn.catalog();
    let children = if plan.only { Vec::new() } else { catalog.inherit_descendants(plan.rules.table.oid) };
    for child in &children {
        m.children.insert(child.oid, Binder::new(catalog, &[]).bind_row_rules(child)?);
    }
    let stored = match &plan.instead_of {
        // The rows of a view have no identity: triggers may see one twice.
        Some(rows) => {
            let leaf = plan.rules.table.oid;
            run(rows, ctx)?.into_iter().map(|row| Target { leaf, id: 0, row, own: None }).collect()
        }
        None => target_rows(ctx.txn, &plan.rules.table, &children),
    };
    // Rows the SELECT policies or the view hide are neither matched nor "not matched by source".
    let mut targets: Vec<Seen> = Vec::with_capacity(stored.len());
    for t in stored {
        let system = system_values(t.leaf, Some(t.id), 0);
        if let Some(quals) = &plan.policies.quals {
            let mut row = t.row.clone();
            row.extend_from_slice(&system);
            if !eval_pred(quals, &row, ctx)? {
                continue;
            }
        }
        if let Some(mut row) = m.shown(&t.row, &system)? {
            row.extend(system);
            targets.push((t, row));
        }
    }
    let mut matched = vec![false; targets.len()];
    for s in &sources {
        let mut any = false;
        for (i, (t, seen)) in targets.iter().enumerate() {
            let mut combined = seen.clone();
            combined.extend(s.iter().cloned());
            if !eval_pred(&plan.on, &combined, ctx)? {
                continue;
            }
            any = true;
            matched[i] = true;
            m.target_action(MergeMatch::Matched, t, &combined)?;
        }
        if !any {
            let mut combined = vec![Value::Null; m.source_start()];
            combined.extend(s.iter().cloned());
            m.source_action(&combined)?;
        }
    }
    if plan.clauses.iter().any(|c| c.kind == MergeMatch::NotMatchedBySource) {
        for (i, (t, seen)) in targets.iter().enumerate() {
            if !matched[i] {
                let mut combined = seen.clone();
                combined.extend(std::iter::repeat_n(Value::Null, plan.source_width));
                m.target_action(MergeMatch::NotMatchedBySource, t, &combined)?;
            }
        }
    }
    m.check_uniques()
}

/// One leaf's applied changes (rows in its layout), for the foreign key checks and actions.
#[derive(Default)]
struct LeafChanges {
    inserted: Vec<Row>,
    updated_old: Vec<Row>,
    updated_new: Vec<Row>,
    deleted: Vec<Row>,
}

pub fn exec_merge(plan: &MergePlan, txn: &mut Txn, params: &[Value], env: &SessionEnv, state: &StatementState) -> SqlResult<DmlResult> {
    super::defaults::check_merge(plan, &EvalCtx::new(txn, params, env, state))?;
    let table = Arc::clone(&plan.rules.table);
    let trig = MergeTriggers::new(plan);
    trig.statement(TriggerTiming::Before, &table, txn, env, state)?;
    let (effects, returning, fired) = {
        let ctx = EvalCtx::new(txn, params, env, state);
        let mut m = Merger {
            plan,
            ctx: &ctx,
            triggers: &trig,
            width: plan.view.as_ref().map_or(table.columns.len(), |v| v.width),
            effects: Vec::new(),
            fired: 0,
            returning: Vec::new(),
            touched: HashSet::new(),
            children: HashMap::new(),
            leaves: RefCell::default(),
        };
        plan_effects(&mut m)?;
        (m.effects, m.returning, m.fired)
    };
    let count = effects.len() as u64 + fired;
    let mut leaves: BTreeMap<Oid, LeafChanges> = BTreeMap::new();
    // Rows moved between partitions: an update of the target's row (its layout).
    let (mut moved_old, mut moved_new) = (Vec::new(), Vec::new());
    let mut after: Vec<AfterRow> = Vec::new();
    if after_triggers::collects(txn, &table) {
        let collect = |stored: Oid, event, new: Option<&Row>, old: Option<&Row>| {
            after_triggers::collect(txn, state, &table, &leaf_def(txn, &table, stored), event, std::iter::once((new, old)));
        };
        for e in &effects {
            match e {
                Effect::Insert { new, .. } => collect(table.oid, Event::Insert, Some(new), None),
                Effect::Update { of, old, new, .. } => collect(*of, Event::Update, Some(new), Some(old)),
                Effect::Delete(oid, _, old) => collect(*oid, Event::Delete, None, Some(old)),
                // Unlike an UPDATE's, for PostgreSQL.
                Effect::Move { old, new, .. } => {
                    collect(table.oid, Event::Delete, None, Some(old));
                    collect(table.oid, Event::Insert, Some(new), None);
                }
            }
        }
    }
    for e in effects {
        match e {
            Effect::Insert { to: oid, new_id, new: row } => {
                let row = leaf_row(txn, &table, oid, &row);
                leaves.entry(oid).or_default().inserted.push(row.clone());
                after.push((oid, Event::Insert, Some(row.clone()), None));
                txn.insert_as(oid, new_id, row);
            }
            Effect::Update { of: oid, id, new_id, old, new } => {
                let lc = leaves.entry(oid).or_default();
                lc.updated_new.push(new.clone());
                lc.updated_old.push(old.clone());
                after.push((oid, Event::Update, Some(new.clone()), Some(old)));
                let leaf = leaf_def(txn, &table, oid);
                replace_row(txn, &leaf, (id, new_id), new, state);
            }
            Effect::Delete(oid, id, old) => {
                leaves.entry(oid).or_default().deleted.push(old.clone());
                after.push((oid, Event::Delete, None, Some(old)));
                txn.delete(oid, id);
            }
            Effect::Move { from, id, to, new_id, old, new } => {
                let row = leaf_row(txn, &table, to, &new);
                leaves.entry(to).or_default().inserted.push(row.clone());
                after.push((from, Event::Delete, None, Some(leaf_row(txn, &table, from, &old))));
                after.push((to, Event::Insert, Some(row.clone()), None));
                txn.delete(from, id);
                txn.insert_as(to, new_id, row);
                moved_old.push(old);
                moved_new.push(new);
            }
        }
    }
    let ck = Checks { env, state };
    for (oid, lc) in &leaves {
        let leaf = leaf_def(txn, &table, *oid);
        let written: Vec<(Option<&Row>, &Row)> =
            lc.inserted.iter().map(|r| (None, r)).chain(lc.updated_old.iter().map(Some).zip(&lc.updated_new)).collect();
        check_foreign_keys(&leaf, &written, txn, None, ck)?;
        referential_actions(txn, &leaf, &lc.updated_old, &lc.updated_new, false, ck)?;
        referential_actions(txn, &leaf, &lc.deleted, &[], true, ck)?;
    }
    referential_actions(txn, &table, &moved_old, &moved_new, false, ck)?;
    trig.after_rows(after, &table, txn, env, state);
    trig.statement(TriggerTiming::After, &table, txn, env, state)?;
    Ok(DmlResult { count, rows: returning })
}
