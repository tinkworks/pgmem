//! FOR UPDATE / SHARE while binding (`transformLockingClause`): each clause is resolved against the items of its
//! query's FROM once, and what it locks decides both the rows locked and the UPDATE policies applied. A locked
//! subquery or view passes the lock to every table and subquery of its own FROM.

use super::{Binder, Ctx, Scope, ScopeCol};
use crate::plan::{Expr, JoinKind, LockTarget, Rel, RowLock};
use pgmem_ir as ir;
use pgmem_storage::LockWait;
use pgmem_storage::locks::RowLockMode;
use pgmem_types::{ErrorRef, SqlError, SqlResult, Type, code};

impl RowLock {
    fn of(l: &ir::LockClause) -> RowLock {
        let mode = match l.strength {
            ir::LockStrength::KeyShare => RowLockMode::KeyShare,
            ir::LockStrength::Share => RowLockMode::Share,
            ir::LockStrength::NoKeyUpdate => RowLockMode::NoKeyUpdate,
            ir::LockStrength::Update => RowLockMode::Update,
        };
        let wait = if l.nowait {
            LockWait::NoWait
        } else if l.skip_locked {
            LockWait::SkipLocked
        } else {
            LockWait::Block
        };
        RowLock { mode, wait }
    }

    /// What two clauses ask of one table together (`applyLockingClause`).
    fn and(self, other: RowLock) -> RowLock {
        let rank = |w: LockWait| match w {
            LockWait::Block => 0,
            LockWait::SkipLocked => 1,
            LockWait::NoWait => 2,
        };
        let wait = if rank(other.wait) > rank(self.wait) { other.wait } else { self.wait };
        RowLock { mode: self.mode.max(other.mode), wait }
    }
}

/// The clause as messages name it.
fn clause_name(mode: RowLockMode) -> &'static str {
    match mode {
        RowLockMode::Update => "FOR UPDATE",
        RowLockMode::NoKeyUpdate => "FOR NO KEY UPDATE",
        RowLockMode::Share => "FOR SHARE",
        RowLockMode::KeyShare => "FOR KEY SHARE",
    }
}

/// A lock that reaches a query from the one it is a FROM item of.
#[derive(Clone, Copy, Debug)]
pub(crate) struct OuterLock {
    lock: RowLock,
    /// It came through a view, whose query is not checked as a subquery written in the statement is.
    through_view: bool,
}

/// The items of a FROM clause that are locked, by address ([`item_key`]).
#[derive(Default)]
pub(crate) struct FromLocks {
    items: Vec<(usize, RowLock)>,
    through_view: bool,
}

fn item_key(t: &ir::TableRef) -> usize {
    std::ptr::from_ref(t) as usize
}

/// An item of the range table.
struct Item<'a> {
    /// What OF can call it.
    name: Option<&'a str>,
    /// Why it can't be locked, if so.
    refused: Option<&'static str>,
    at: &'a ir::TableRef,
}

/// Adds the items of `t` in the order of the range table, where a join follows its sides.
fn add_items<'a>(t: &'a ir::TableRef, ctx: &Ctx, out: &mut Vec<Item<'a>>) {
    fn called(alias: Option<&ir::TableAlias>) -> Option<&str> {
        alias.map(|a| a.name.as_str())
    }
    let (name, refused) = match t {
        ir::TableRef::Table { name, alias, .. } => {
            let cte = ctx.ctes.iter().rev().find(|c| name.0.len() == 1 && c.name == name.base());
            let refused = cte.map(|c| if c.transition { "a named tuplestore" } else { "a WITH query" });
            (called(alias.as_ref()).or(Some(name.base())), refused)
        }
        ir::TableRef::Subquery { alias, .. } => (called(alias.as_ref()), None),
        ir::TableRef::Function { call, alias, .. } => {
            let table = crate::funcs::json::record_function(call.name.base()) == Some(crate::funcs::json::RecordFn::JsonTable);
            (called(alias.as_ref()).or(Some(call.name.base())), Some(if table { "a table function" } else { "a function" }))
        }
        ir::TableRef::Join { left, right, using_alias, alias, .. } => {
            add_items(left, ctx, out);
            add_items(right, ctx, out);
            (called(alias.as_ref()).or(using_alias.as_deref()), Some("a join"))
        }
    };
    out.push(Item { name, refused, at: t });
}

/// What the clauses of a query, and the lock that reaches it from outside, lock of its FROM.
pub(crate) fn resolve(from: &[ir::TableRef], locking: &[ir::LockClause], outer: Option<OuterLock>, ctx: &Ctx) -> SqlResult<FromLocks> {
    let mut locks = FromLocks { items: Vec::new(), through_view: outer.is_some_and(|o| o.through_view) };
    if locking.is_empty() && outer.is_none() {
        return Ok(locks);
    }
    let mut items = Vec::new();
    from.iter().for_each(|t| add_items(t, ctx, &mut items));
    let mut add = |item: &Item, lock: RowLock| {
        let key = item_key(item.at);
        match locks.items.iter_mut().find(|(k, _)| *k == key) {
            Some((_, l)) => *l = l.and(lock),
            None => locks.items.push((key, lock)),
        }
    };
    for l in locking {
        let lock = RowLock::of(l);
        let clause = clause_name(lock.mode);
        if l.of.is_empty() {
            items.iter().filter(|i| i.refused.is_none()).for_each(|i| add(i, lock));
        }
        for name in &l.of {
            let fail = |e: SqlError| e.about(ErrorRef::LockTarget(name.0.join(".")));
            if name.0.len() > 1 {
                return Err(fail(SqlError::syntax(format!("{clause} must specify unqualified relation names"))));
            }
            // A name means the first item it fits.
            let Some(item) = items.iter().find(|i| i.name == Some(name.base())) else {
                let message = format!("relation \"{}\" in {clause} clause not found in FROM clause", name.base());
                return Err(fail(SqlError::new(code::UNDEFINED_TABLE, message)));
            };
            if let Some(what) = item.refused {
                return Err(fail(SqlError::feature_not_supported(format!("{clause} cannot be applied to {what}"))));
            }
            add(item, lock);
        }
    }
    if let Some(o) = outer {
        items.iter().filter(|i| i.refused.is_none()).for_each(|i| add(i, o.lock));
    }
    Ok(locks)
}

/// The names of the relations that take ROW SHARE for the clauses of a query (empty: all). Every relation with a
/// name in OF does, though only the rows of the first are locked: PostgreSQL opens the relations before it looks
/// up what OF means (`isLockedRefname`).
pub(crate) fn row_share_names(locking: &[ir::LockClause], outer: Option<OuterLock>) -> Vec<String> {
    if outer.is_some() || locking.iter().any(|l| l.of.is_empty()) {
        return Vec::new();
    }
    locking.iter().flat_map(|l| l.of.iter().map(|n| n.base().to_owned())).collect()
}

/// The strength a query's first locking clause has in messages, or that of the lock that reaches it from outside.
pub(crate) fn clause_strength(locking: &[ir::LockClause], outer: Option<OuterLock>) -> Option<RowLockMode> {
    locking.first().map(|l| RowLock::of(l).mode).or(outer.map(|o| o.lock.mode))
}

pub(crate) fn lock_misuse(mode: RowLockMode, what: &str) -> SqlError {
    SqlError::feature_not_supported(format!("{} is not allowed with {what}", clause_name(mode)))
}

/// Refuses to lock the rows of a set operation. Inside a view it is not refused: nothing is locked.
pub(crate) fn check_set_operation(locking: &[ir::LockClause], outer: Option<OuterLock>, body: &ir::SetExpr) -> SqlResult<()> {
    let outer = outer.filter(|o| !o.through_view && matches!(body, ir::SetExpr::SetOp { .. }));
    clause_strength(locking, outer).map_or(Ok(()), |mode| Err(lock_misuse(mode, "UNION/INTERSECT/EXCEPT")))
}

/// Marks the columns of a locked table that tell its rows apart.
pub(super) fn mark_locked(cols: &mut [ScopeCol], lock: RowLock) {
    for c in cols.iter_mut().filter(|c| c.system && matches!(c.name.as_str(), "ctid" | "tableoid")) {
        c.lock = Some(lock);
    }
}

/// Adds to `cols`, the columns an aliased join shows of `scope`, those that tell the rows of the locked tables
/// inside it apart. Nothing in the query can name them. `shown` has the position in `scope` of each column.
pub(super) fn carry_lock_targets(scope: &Scope, cols: &mut Vec<ScopeCol>, shown: &mut Vec<usize>) {
    for (i, c) in scope.cols.iter().enumerate().filter(|(_, c)| c.lock.is_some()) {
        cols.push(ScopeCol { qualifier: None, dropped: true, ..c.clone() });
        shown.push(i);
    }
}

/// The columns that follow the visible ones of a subquery whose rows are locked in the query that reads it
/// ([`super::select::BoundQuery::locks`]).
pub(super) fn carried_cols(locks: &[RowLock]) -> impl Iterator<Item = ScopeCol> + '_ {
    let col = |name: &str, ty: Type, lock: RowLock| {
        let hidden = ScopeCol::new(None, name, ty);
        ScopeCol { dropped: true, system: true, lock: Some(lock), ..hidden }
    };
    locks.iter().flat_map(move |l| [col("tableoid", Type::Oid, *l), col("ctid", Type::Tid, *l)])
}

/// The `(tableoid, ctid)` columns of each locked table of a FROM, and its lock.
pub(super) fn lock_targets(scope: &Scope) -> (Vec<Expr>, Vec<RowLock>) {
    let locked = |name: &'static str| scope.cols.iter().enumerate().filter(move |(_, c)| c.lock.is_some() && c.name == name);
    // Each table has both columns, so the n-th of one kind goes with the n-th of the other.
    let pairs = locked("tableoid").zip(locked("ctid"));
    pairs.filter_map(|((oid, c), (ctid, _))| c.lock.map(|l| ([Expr::Col(oid), Expr::Col(ctid)], l))).fold(
        (Vec::new(), Vec::new()),
        |(mut cols, mut locks), (pair, lock)| {
            cols.extend(pair);
            locks.push(lock);
            (cols, locks)
        },
    )
}

/// LockRows over a SELECT whose rows carry a (tableoid, ctid) pair for each of `locks` after `visible`
/// columns; LIMIT / OFFSET count the rows that were locked (SKIP LOCKED ones do not count).
pub(super) fn lock_rows(input: Rel, locks: &[RowLock], visible: usize, limit: Option<Expr>, offset: Option<Expr>) -> Rel {
    let target = |(i, lock): (usize, &RowLock)| LockTarget { table: visible + 2 * i, row: visible + 2 * i + 1, lock: *lock };
    Rel::LockRows { input: Box::new(input), targets: locks.iter().enumerate().map(target).collect(), limit, offset, visible }
}

impl Binder<'_> {
    /// Runs `f` (binding a SELECT's FROM) with the items locked.
    pub(crate) fn with_from_locks<T>(&self, locks: FromLocks, f: impl FnOnce() -> T) -> T {
        let previous = self.from_locks.replace(locks);
        let r = f();
        *self.from_locks.borrow_mut() = previous;
        r
    }

    /// The lock on the FROM item being bound.
    pub(crate) fn lock_of(&self, t: &ir::TableRef) -> Option<RowLock> {
        let key = item_key(t);
        self.from_locks.borrow().items.iter().find(|(k, _)| *k == key).map(|(_, l)| *l)
    }

    /// Runs `f` (binding the query of a FROM subquery or view) with `lock` reaching every table and subquery of
    /// that query's FROM.
    pub(crate) fn locking_into<T>(&self, lock: Option<RowLock>, view: bool, f: impl FnOnce() -> T) -> T {
        let through_view = view || self.from_locks.borrow().through_view;
        self.outer_lock.set(lock.map(|lock| OuterLock { lock, through_view }));
        let r = f();
        self.outer_lock.set(None);
        r
    }

    /// Takes the lock [`Binder::locking_into`] passes to the query about to be bound.
    pub(crate) fn take_outer_lock(&self) -> Option<OuterLock> {
        self.outer_lock.take()
    }

    /// `rel` filtered by `pred`. What `pred` asks of the rows of one subquery that locks them itself is asked before
    /// it does, as the planner pushes it down: the other rows are not locked.
    pub(super) fn filter_before_locking(&self, mut rel: Rel, pred: Expr) -> Rel {
        if !reaches_lock(&rel) {
            return Rel::Filter { input: Box::new(rel), pred };
        }
        match self.push_conjuncts(pred, |c| self.push(&mut rel, c)) {
            Some(pred) => Rel::Filter { input: Box::new(rel), pred },
            None => rel,
        }
    }

    /// The condition of a join, without what it asks of the rows of one subquery that locks them itself: that is
    /// asked before it does ([`Binder::filter_before_locking`]). Only a side whose rows the join drops when they have
    /// no match can be filtered.
    pub(super) fn join_before_locking(&self, kind: JoinKind, left: &mut Rel, right: &mut Rel, left_width: usize, on: Expr) -> Option<Expr> {
        let in_left = matches!(kind, JoinKind::Inner | JoinKind::Right) && reaches_lock(left);
        let in_right = matches!(kind, JoinKind::Inner | JoinKind::Left) && reaches_lock(right);
        if !in_left && !in_right {
            return Some(on);
        }
        self.push_conjuncts(on, |c| self.push_to_side((in_left, left), (in_right, right), left_width, c))
    }

    /// What is left of `pred` when the conjuncts that `push` takes are gone.
    fn push_conjuncts(&self, pred: Expr, mut push: impl FnMut(&Expr) -> bool) -> Option<Expr> {
        let conjuncts = match pred {
            Expr::And(v) => v,
            e => vec![e],
        };
        let mut rest: Vec<Expr> = conjuncts.into_iter().filter(|c| !(reads_columns(c) && self.can_push(c) && push(c))).collect();
        if rest.len() > 1 { Some(Expr::And(rest)) } else { rest.pop() }
    }

    /// Whether `e` has nothing that depends on where or how often it runs.
    fn can_push(&self, e: &Expr) -> bool {
        let mut fixed = false;
        e.walk(&mut |x| fixed |= matches!(x, Expr::Outer { .. } | Expr::Subquery { .. }));
        !fixed && !crate::fold::calls_any_volatile(self.catalog, e)
    }

    /// Filters the rows a subquery in `rel` locks by `pred`, if it reads only those.
    fn push(&self, rel: &mut Rel, pred: &Expr) -> bool {
        match rel {
            Rel::LockRows { input, limit: None, offset: None, .. } => {
                if self.reads_volatile(input, pred) {
                    return false;
                }
                // A subquery in its FROM may lock rows before it does.
                if !(reaches_lock(input) && self.push(input, pred)) {
                    let below = std::mem::replace(&mut **input, Rel::Values { rows: Vec::new() });
                    **input = Rel::Filter { input: Box::new(below), pred: pred.clone() };
                }
                true
            }
            Rel::Filter { input, .. } | Rel::Sort { input, .. } => self.push(input, pred),
            Rel::Project { input, exprs } => below_project(pred, exprs).is_some_and(|p| self.can_push(&p) && self.push(input, &p)),
            Rel::Join { kind, left, right, left_width, .. } => {
                let in_left = matches!(kind, JoinKind::Inner | JoinKind::Left);
                let in_right = matches!(kind, JoinKind::Inner | JoinKind::Right);
                self.push_to_side((in_left, left), (in_right, right), *left_width, pred)
            }
            _ => false,
        }
    }

    /// [`Binder::push`] to the side of a join that `pred` reads, if that side may be filtered.
    fn push_to_side(&self, left: (bool, &mut Rel), right: (bool, &mut Rel), left_width: usize, pred: &Expr) -> bool {
        let (mut in_left, mut in_right) = left_and_right(pred, left_width);
        in_left &= left.0;
        in_right &= right.0;
        if in_left {
            return self.push(left.1, pred);
        }
        let shifted = |e: &Expr| {
            e.clone().transform(&mut |x| {
                Ok(match x {
                    Expr::Col(i) => Expr::Col(i - left_width),
                    other => other,
                })
            })
        };
        in_right && shifted(pred).is_ok_and(|p| self.push(right.1, &p))
    }

    /// Whether `pred`, on the output of the query `rel`, reads a column that a volatile function computes in its
    /// select list (`check_output_expressions`): below its locks it would run another time, for other rows.
    fn reads_volatile(&self, rel: &Rel, pred: &Expr) -> bool {
        match rel {
            // A filter here is a condition that came before `pred`.
            Rel::Sort { input, .. } | Rel::Filter { input, .. } => self.reads_volatile(input, pred),
            // Drops the sort keys that are not in the select list.
            Rel::Project { input, exprs } if matches!(**input, Rel::Sort { .. }) => {
                below_project(pred, exprs).is_none_or(|p| self.reads_volatile(input, &p))
            }
            Rel::Project { exprs, .. } => {
                let mut volatile = false;
                pred.walk(&mut |x| {
                    if let Expr::Col(i) = x {
                        volatile = volatile || exprs.get(*i).is_none_or(|e| crate::fold::calls_any_volatile(self.catalog, e));
                    }
                });
                volatile
            }
            _ => true,
        }
    }
}

/// Whether a filter on the rows of `rel` can come to a subquery that locks its rows.
fn reaches_lock(rel: &Rel) -> bool {
    match rel {
        Rel::LockRows { limit, offset, .. } => limit.is_none() && offset.is_none(),
        Rel::Filter { input, .. } | Rel::Sort { input, .. } | Rel::Project { input, .. } => reaches_lock(input),
        Rel::Join { left, right, .. } => reaches_lock(left) || reaches_lock(right),
        _ => false,
    }
}

fn reads_columns(e: &Expr) -> bool {
    let mut reads = false;
    e.walk(&mut |x| reads |= matches!(x, Expr::Col(_)));
    reads
}

/// Whether `e`, on the rows of a join, reads columns of the left side alone, and of the right side alone.
fn left_and_right(e: &Expr, left_width: usize) -> (bool, bool) {
    let (mut left, mut right) = (true, true);
    e.walk(&mut |x| {
        if let Expr::Col(i) = x {
            left &= *i < left_width;
            right &= *i >= left_width;
        }
    });
    (left, right)
}

/// The largest condition that is moved below a select list. Each of a stack of subqueries such as `SELECT a + a AS a`
/// doubles it.
const MAX_PUSHED_NODES: usize = 10_000;

/// `pred`, on the output of a select list, as a condition on the rows that the list is computed from.
fn below_project(pred: &Expr, exprs: &[Expr]) -> Option<Expr> {
    let nodes = |e: &Expr| {
        let mut n = 0_usize;
        e.walk(&mut |_| n += 1);
        n
    };
    let (mut size, mut known) = (0_usize, true);
    pred.walk(&mut |x| {
        size = size.saturating_add(match x {
            Expr::Col(i) => exprs.get(*i).map_or(0, nodes),
            _ => 1,
        });
        known &= !matches!(x, Expr::Col(i) if *i >= exprs.len());
    });
    if !known || size > MAX_PUSHED_NODES {
        return None;
    }
    let below = pred.clone().transform(&mut |x| {
        Ok(match x {
            Expr::Col(i) => exprs.get(i).cloned().unwrap_or(Expr::Col(i)),
            other => other,
        })
    });
    below.ok()
}
