//! What Postgres' planner does to a query before it runs, as far as a client can see it: constant
//! folding (`eval_const_expressions`) and leaving out the columns of a subquery that nothing reads.
//!
//! A constant expression that fails, such as `1 / 0`, fails the statement whether or not a row
//! needs it, and before any row is read; one in a branch folding drops (`CASE WHEN false THEN ...`,
//! what follows `false AND`) never fails. The constants of a subquery the planner would pull up
//! (`SELECT x + 1 FROM (SELECT 1 / 0 AS x FROM t) s`) fold with the expressions that use them.
//!
//! Expressions are folded in about the order `subquery_planner` takes them, which decides which of
//! two failures is reported: the select list, the conditions of joins and WHERE, HAVING, LIMIT.

mod inline;

use crate::bind::SYSTEM_COLUMNS;
use crate::bind::dml::{DeletePlan, InsertPlan, InsertRows, UpdatePlan};
use crate::bind::expr::USER_FUNCTION;
use crate::bind::merge::{MergeActionPlan, MergePlan};
use crate::bind::merge_view::MergeView;
use crate::bind::sublink::simplify_bound_exists;
use crate::eval::{EvalCtx, StatementState, eval};
use crate::plan::{
    AggCall, AggKind, CtePlan, Expr, Frame, FrameBound, FrameUnits, Func, JoinKind, Rel, SortKey, Srf, StoreStep, SubqueryKind,
    SubscriptPart, WinCall, WinKind,
};
use crate::rls::RlsCheck;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, TableDef};
use pgmem_ir::MergeMatch;
use pgmem_storage::{Database, Isolation, Txn};
use pgmem_types::{SqlResult, Type, Value, code};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

pub(crate) use inline::Body;

/// The columns of a relation that something reads; None: all of them.
pub(crate) type Live = Option<BTreeSet<usize>>;

/// The constant each column of a relation is, for those that are one. Columns past the end are none.
pub(crate) type Constants = Vec<Option<Value>>;

/// How a WITH query is used.
struct Cte {
    scans: usize,
    /// The reads in what was left out: they still count for whether the query is inlined.
    dropped: usize,
    live: Live,
    constants: Constants,
    /// It becomes a subquery where it is read.
    inlined: bool,
    /// How often the statement names it.
    written: usize,
}

struct Folder<'a, 'c> {
    ctx: &'a EvalCtx<'c>,
    ctes: HashMap<usize, Cte>,
    /// What is folded was folded before, without the constants now known.
    again: bool,
    /// The parameters whose values the planner knows, if not all of the context's.
    params: Option<Vec<Option<Value>>>,
    /// The constants known in the row of each query level, innermost last: that of the expression
    /// being folded, then those that `Expr::Outer` reads.
    rows: RefCell<Vec<Constants>>,
    /// The SQL functions whose bodies are being folded: a recursive call is not inlined again.
    inlined: Vec<pgmem_catalog::Oid>,
    /// An expression stored with a table is folded: the `reg*` constants it keeps marked stay casts,
    /// as the stored form is what a rename or a drop follows.
    stored: bool,
}

/// How a statement uses each WITH query: the scans, the reads in what was left out and the columns.
type Reads = Vec<(usize, usize, usize, Live)>;

/// An expression whose subqueries are folded before the relation it is over, to know which columns
/// they read of it. Their failures come after those of the relation.
struct Planned {
    /// The expression without its subqueries folded.
    expr: Expr,
    /// With them folded, if they read columns, and what WITH queries they use.
    folded: Option<(SqlResult<Expr>, Reads)>,
}

impl Planned {
    /// The expression that says which columns are read.
    fn reads(&self) -> &Expr {
        match &self.folded {
            Some((Ok(e), _)) => e,
            _ => &self.expr,
        }
    }
}

/// How many subqueries `e` has, not counting those in them.
fn subquery_count(e: &Expr) -> usize {
    let mut n = 0;
    e.walk(&mut |x| n += usize::from(matches!(x, Expr::Subquery { .. })));
    n
}

/// `rel` as the planner leaves it, or the error of a constant expression in it.
pub(crate) fn query(rel: Rel, ctx: &EvalCtx) -> SqlResult<Rel> {
    let mut f = Folder::new(ctx);
    if !f.is_generic(&rel) {
        return f.rel(rel, None);
    }
    f.params = Some(Vec::new());
    if ctx.state.body.get() != Body::Set {
        return f.rel(rel, None);
    }
    // The calling query was checked for the constants that fail (`Folder::set_call`), without the
    // columns that it does not read.
    let written = rel.clone();
    match f.rel(rel, None) {
        Err(e) if e.code != code::QUERY_CANCELED => Ok(written),
        done => done,
    }
}

/// [`query`] for a WITH query that is computed on its own, of whose columns only `live` are read.
pub(crate) fn cte(cte: CtePlan, live: Live, ctx: &EvalCtx) -> SqlResult<CtePlan> {
    Folder::new(ctx).cte(cte, live)
}

/// An expression stored with a table (a CHECK constraint, an index key), as the planner leaves it when
/// a row needs it. One that fails when folded is left to fail for the row.
pub(crate) fn stored(e: Expr) -> Expr {
    check_stored(&e).unwrap_or(e)
}

/// [`stored`], or the error of a constant expression in it.
pub(crate) fn check_stored(e: &Expr) -> SqlResult<Expr> {
    thread_local! {
        /// An immutable builtin function reads nothing: an empty database will do.
        static NOWHERE: (Txn, SessionEnv) =
            (Arc::new(Database::new()).begin(Isolation::ReadCommitted), SessionEnv::detached());
    }
    let mut constants = false;
    e.walk(&mut |x| constants |= matches!(x, Expr::Const(_)));
    if !constants {
        return Ok(e.clone());
    }
    NOWHERE.with(|(txn, env)| {
        let state = StatementState::default();
        let ctx = EvalCtx::new(txn, &[], env, &state);
        let mut folder = Folder::new(&ctx);
        folder.stored = true;
        folder.simplify(e.clone())
    })
}

pub(crate) fn insert(plan: &mut InsertPlan, ctx: &EvalCtx) -> SqlResult<()> {
    Folder::new(ctx).insert(plan)
}

pub(crate) fn update(plan: &mut UpdatePlan, ctx: &EvalCtx) -> SqlResult<()> {
    Folder::new(ctx).update(plan)
}

pub(crate) fn delete(plan: &mut DeletePlan, ctx: &EvalCtx) -> SqlResult<()> {
    Folder::new(ctx).delete(plan)
}

pub(crate) fn merge(plan: &mut MergePlan, ctx: &EvalCtx) -> SqlResult<()> {
    Folder::new(ctx).merge(plan)
}

/// A bound statement, or one that is a WITH query of another.
pub(crate) enum Part {
    /// Nothing is planned: a rule takes its place.
    Nothing,
    Query(Box<Rel>),
    Insert(Box<InsertPlan>),
    Update(Box<UpdatePlan>),
    Delete(Box<DeletePlan>),
    Merge(Box<MergePlan>),
}

/// A WITH query of a statement.
pub(crate) enum WithPart {
    Select(Box<CtePlan>),
    Modify(Part),
}

impl Part {
    /// The relations and expressions right in it.
    fn parts(&self) -> (Vec<&Rel>, Vec<&Expr>) {
        fn set(assignments: &[(usize, Option<Expr>)]) -> impl Iterator<Item = &Expr> {
            assignments.iter().filter_map(|(_, e)| e.as_ref())
        }
        match self {
            Part::Nothing => (Vec::new(), Vec::new()),
            Part::Query(rel) => (vec![rel], Vec::new()),
            Part::Insert(plan) => {
                let mut exprs: Vec<&Expr> = plan.view_checks.iter().map(|(_, e)| e).chain(&plan.returning).collect();
                if let Some(update) = plan.on_conflict.as_ref().and_then(|c| c.update.as_ref()) {
                    exprs.extend(set(&update.assignments).chain(&update.filter));
                    exprs.extend(update.view_filters.iter().map(|(_, e)| e));
                }
                match &plan.rows {
                    InsertRows::DefaultValues => (Vec::new(), exprs),
                    InsertRows::Values(rows) => (Vec::new(), exprs.into_iter().chain(rows.iter().flatten().flatten()).collect()),
                    InsertRows::Query(rel) => (vec![rel], exprs),
                }
            }
            Part::Update(plan) => {
                let checks = plan.view_checks.iter().map(|(_, e)| e);
                let exprs = set(&plan.assignments).chain(checks).chain(&plan.returning).chain(&plan.filter);
                (plan.from.iter().map(|(rel, _)| rel).collect(), exprs.collect())
            }
            Part::Delete(plan) => (plan.using.iter().map(|(rel, _)| rel).collect(), plan.returning.iter().chain(&plan.filter).collect()),
            Part::Merge(plan) => {
                let mut exprs: Vec<&Expr> = plan.returning.iter().chain([&plan.on]).collect();
                for clause in &plan.clauses {
                    exprs.extend(&clause.condition);
                    match &clause.action {
                        MergeActionPlan::Update(assignments) => exprs.extend(set(assignments)),
                        MergeActionPlan::Insert { values, .. } => exprs.extend(values.iter().flatten().flatten()),
                        MergeActionPlan::Delete | MergeActionPlan::DoNothing => {}
                    }
                }
                (vec![&plan.source], exprs)
            }
        }
    }
}

/// How a statement uses one of its WITH queries.
#[derive(Default)]
pub(crate) struct WithUse {
    /// The columns that something reads.
    pub live: Live,
    /// The constants its readers see, if it becomes a subquery there.
    pub constants: Constants,
}

/// Plans a whole statement for the errors of its planner. The result says how it uses each of its
/// WITH queries.
pub(crate) fn statement(with: Vec<WithPart>, mut body: Part, ctx: &EvalCtx) -> SqlResult<Vec<WithUse>> {
    let mut f = Folder::new(ctx);
    let mut written = HashMap::new();
    count_part_scans(&body, &mut written);
    for w in &with {
        match w {
            WithPart::Select(c) => count_cte_scans(c, &mut written),
            WithPart::Modify(part) => count_part_scans(part, &mut written),
        }
    }
    for w in &with {
        if let WithPart::Select(c) = w {
            f.announce(c, &written);
        }
    }
    f.part(&mut body)?;
    let mut uses = Vec::with_capacity(with.len());
    let mut constants = false;
    for w in with.into_iter().rev() {
        uses.push(match w {
            WithPart::Select(c) => {
                let id = c.id.0;
                let (planned, live) = f.with_query(*c)?;
                constants |= planned.is_some_and(|(_, constants)| constants);
                WithUse { live, constants: f.ctes.get(&id).map(|c| c.constants.clone()).unwrap_or_default() }
            }
            WithPart::Modify(mut part) => {
                f.part(&mut part)?;
                WithUse::default()
            }
        });
    }
    if constants {
        f.repeat(|f| f.part(&mut body))?;
    }
    uses.reverse();
    Ok(uses)
}

/// Whether some column of the WITH query `cte` is a constant.
pub(crate) fn has_constants(cte: &CtePlan, ctx: &EvalCtx) -> bool {
    Folder::new(ctx).constants(&cte.plan, None).iter().any(Option::is_some)
}

fn take_rel(rel: &mut Rel, f: impl FnOnce(Rel) -> SqlResult<Rel>) -> SqlResult<()> {
    let taken = std::mem::replace(rel, Rel::Values { rows: Vec::new() });
    *rel = f(taken)?;
    Ok(())
}

fn constant(e: &Expr) -> Option<&Value> {
    if let Expr::Const(v) = e { Some(v) } else { None }
}

fn is_null(e: &Expr) -> bool {
    constant(e).is_some_and(Value::is_null)
}

/// Adds the columns of the current row that `e` reads.
fn note_columns(e: &Expr, live: &mut Live) {
    e.walk(&mut |x| match x {
        Expr::Subquery { correlated: true, plan, .. } => note_outer_columns(plan, 1, live),
        Expr::Grouping { .. } | Expr::AggCall(_) | Expr::WindowCall(_) => *live = None,
        Expr::Col(i) => {
            if let Some(live) = live {
                live.insert(*i);
            }
        }
        _ => {}
    });
}

/// Adds the columns that `rel` reads of the row `depth` levels out.
fn note_outer_columns(rel: &Rel, depth: usize, live: &mut Live) {
    // Too deep to tell: folding it fails for the same reason.
    if live.is_none() || pgmem_types::stack::check().is_err() {
        *live = None;
        return;
    }
    let (rels, exprs) = rel.parts();
    for e in exprs {
        e.walk(&mut |x| match x {
            Expr::Subquery { plan, .. } => note_outer_columns(plan, depth + 1, live),
            Expr::Grouping { .. } | Expr::AggCall(_) | Expr::WindowCall(_) => *live = None,
            Expr::Outer { depth: d, idx } if *d == depth => {
                if let Some(live) = live {
                    live.insert(*idx);
                }
            }
            _ => {}
        });
    }
    if let Rel::Join { left, right, lateral: true, .. } = rel {
        // The right side sees the left row as one more level.
        note_outer_columns(left, depth, live);
        note_outer_columns(right, depth + 1, live);
    } else {
        rels.into_iter().for_each(|r| note_outer_columns(r, depth, live));
    }
}

fn columns_of<'e>(exprs: impl IntoIterator<Item = &'e Expr>) -> Live {
    let mut live = Some(BTreeSet::new());
    exprs.into_iter().for_each(|e| note_columns(e, &mut live));
    live
}

fn union(a: Live, b: Live) -> Live {
    a.zip(b).map(|(mut a, b)| {
        a.extend(b);
        a
    })
}

fn is_live(live: &Live, column: usize) -> bool {
    live.as_ref().is_none_or(|l| l.contains(&column))
}

/// The constants of a row that has `constants` from column `start` on.
fn after(start: usize, constants: &Constants) -> Constants {
    if constants.is_empty() {
        return Vec::new();
    }
    let mut row = vec![None; start];
    row.extend_from_slice(constants);
    row
}

/// Where the FROM row starts in what an UPDATE or DELETE of `table` reads: after the row of the
/// table and its system columns.
fn from_start(table: &TableDef) -> usize {
    table.columns.len().saturating_add(SYSTEM_COLUMNS.len())
}

/// Counts how often `rel` names each WITH query.
fn count_scans(rel: &Rel, scans: &mut HashMap<usize, usize>) {
    // One too deep fails to fold.
    if pgmem_types::stack::check().is_err() {
        return;
    }
    if let Rel::CteScan { id } = rel {
        *scans.entry(id.0).or_default() += 1;
    }
    let Rel::Window { input, calls, .. } = rel else { return count_scans_in(rel.parts(), scans) };
    let exprs = calls.iter().flat_map(|c| {
        // The bounds of a RANGE repeat its key and offsets.
        let frame: Vec<&Expr> =
            if c.frame.units == FrameUnits::Range { c.frame.range_offsets.iter().collect() } else { c.frame.exprs().collect() };
        c.own_exprs().chain(frame)
    });
    count_scans_in((vec![input], exprs.collect()), scans);
}

/// [`count_scans`] for the parts of a relation or statement.
fn count_scans_in((rels, exprs): (Vec<&Rel>, Vec<&Expr>), scans: &mut HashMap<usize, usize>) {
    for e in exprs {
        e.walk(&mut |x| {
            if let Expr::Subquery { plan, .. } = x {
                count_scans(plan, scans);
            }
        });
    }
    rels.into_iter().for_each(|r| count_scans(r, scans));
}

fn count_cte_scans(c: &CtePlan, scans: &mut HashMap<usize, usize>) {
    count_scans(&c.plan, scans);
    c.recursive.iter().for_each(|(step, _)| count_scans(step, scans));
}

fn count_part_scans(part: &Part, scans: &mut HashMap<usize, usize>) {
    count_scans_in(part.parts(), scans);
}

/// The columns from `start` on, up to `end`, counted from `start`.
fn part(live: &Live, start: usize, end: usize) -> Live {
    live.as_ref().map(|l| l.range(start..end).map(|i| i - start).collect())
}

/// Whether a subquery that is a select list over `rel` has no grouping, window functions,
/// set-returning functions or locking clause of its own. What else is there is its FROM and WHERE.
pub(crate) fn is_flat(rel: &Rel) -> bool {
    match rel {
        Rel::Filter { input, .. } => is_flat(input),
        Rel::Aggregate { .. } | Rel::Window { .. } | Rel::ProjectSet { .. } | Rel::LockRows { .. } => false,
        _ => true,
    }
}

fn user_volatility(catalog: &Catalog, args: &[Expr]) -> char {
    match args.first() {
        Some(Expr::Const(Value::Oid(oid))) => catalog.function_by_oid(*oid).map_or('v', |f| f.volatility),
        _ => 'v',
    }
}

fn calls_volatile(catalog: &Catalog, func: &Func, args: &[Expr]) -> bool {
    if func.name == USER_FUNCTION {
        return user_volatility(catalog, args) == 'v';
    }
    func.immutable != Some(true) && (func.name.starts_with("__pgmem") || crate::catalog_views::builtin_function_volatile(func.name))
}

fn set_volatile(catalog: &Catalog, srf: &Srf, args: &[Expr]) -> bool {
    if srf.name == crate::functions::USER_SRF.name {
        return user_volatility(catalog, args) == 'v';
    }
    crate::catalog_views::builtin_function_volatile(srf.name)
}

/// Whether `rel` calls a volatile function anywhere, also in its subqueries
/// (`contain_volatile_functions`).
fn has_volatile(catalog: &Catalog, rel: &Rel) -> bool {
    // Too deep to tell: folding it fails for the same reason.
    if pgmem_types::stack::check().is_err() {
        return true;
    }
    let sets = match rel {
        Rel::FuncScan { srf, args, .. } => set_volatile(catalog, srf, args),
        Rel::ProjectSet { srfs, .. } => srfs.iter().any(|(srf, args, _)| set_volatile(catalog, srf, args)),
        _ => false,
    };
    let (rels, exprs) = rel.parts();
    sets || exprs.into_iter().any(|e| calls_any_volatile(catalog, e)) || rels.into_iter().any(|r| has_volatile(catalog, r))
}

/// [`has_volatile`] for an expression.
pub(crate) fn calls_any_volatile(catalog: &Catalog, e: &Expr) -> bool {
    let mut volatile = false;
    e.walk(&mut |x| {
        volatile = volatile
            || match x {
                Expr::Call { func, args } => calls_volatile(catalog, func, args),
                Expr::SrfCall { srf, args, .. } => set_volatile(catalog, srf, args),
                Expr::Subquery { plan, .. } => has_volatile(catalog, plan),
                _ => false,
            };
    });
    volatile
}

/// An aggregate that nothing reads and that computes nothing, to keep the place of its column.
fn unread_aggregate() -> AggCall {
    AggCall {
        kind: AggKind::Count,
        args: Vec::new(),
        distinct: false,
        padded: Vec::new(),
        filter: None,
        order_by: Vec::new(),
        arg_ty: Type::Int8,
        ty: Type::Int8,
        levels_up: 0,
        user: None,
    }
}

impl<'a, 'c> Folder<'a, 'c> {
    fn new(ctx: &'a EvalCtx<'c>) -> Folder<'a, 'c> {
        Folder {
            ctx,
            ctes: HashMap::new(),
            again: false,
            params: None,
            rows: RefCell::new(vec![Vec::new()]),
            inlined: Vec::new(),
            stored: false,
        }
    }

    fn part(&mut self, part: &mut Part) -> SqlResult<()> {
        match part {
            Part::Nothing => Ok(()),
            Part::Query(rel) => take_rel(rel, |r| self.rel(r, None)),
            Part::Insert(plan) => {
                self.insert(plan)?;
                plan.check_arbiter()
            }
            Part::Update(plan) => self.update(plan),
            Part::Delete(plan) => self.delete(plan),
            Part::Merge(plan) => self.merge(plan),
        }
    }

    /// Folds the expressions of an INSERT: its rows, the conditions new rows must meet, RETURNING,
    /// then ON CONFLICT. A VALUES of several rows is a relation the INSERT reads: it comes last.
    fn insert(&mut self, plan: &mut InsertPlan) -> SqlResult<()> {
        let mut several = None;
        match &mut plan.rows {
            InsertRows::DefaultValues => {}
            InsertRows::Values(rows) => match rows.as_mut_slice() {
                [row] => self.value_rows(std::slice::from_mut(row))?,
                rows => several = Some(rows),
            },
            InsertRows::Query(rel) => take_rel(rel, |r| self.rel(r, None))?,
        }
        self.rls_checks(&mut plan.rls_checks)?;
        let mut update = plan.on_conflict.as_mut().and_then(|c| c.update.as_mut());
        if let Some(update) = &mut update {
            self.rls_checks(&mut update.policies.existing)?;
            self.rls_checks(&mut update.policies.updated)?;
            // They include the conditions of `view_checks`, in the same order.
            self.view_checks(&mut update.view_filters)?;
        }
        self.view_checks(&mut plan.view_checks)?;
        self.fold_all(&mut plan.returning)?;
        if let Some(update) = update {
            self.assignments(&mut update.assignments, &Vec::new())?;
            update.filter.iter_mut().try_for_each(|e| self.fold(e))?;
        }
        several.map_or(Ok(()), |rows| self.value_rows(rows))
    }

    fn value_rows(&mut self, rows: &mut [Vec<Option<Expr>>]) -> SqlResult<()> {
        rows.iter_mut().flatten().flatten().try_for_each(|e| self.fold(e))
    }

    fn update(&mut self, plan: &mut UpdatePlan) -> SqlResult<()> {
        let table = &plan.rules.table;
        let from = self.constants_of_from(plan.from.as_ref());
        self.assignments(&mut plan.assignments, &after(from_start(table), &from))?;
        self.rls_checks(&mut plan.rls_checks)?;
        self.view_checks(&mut plan.view_checks)?;
        let set = columns_of(plan.assignments.iter().filter_map(|(_, e)| e.as_ref()));
        let returning = (&mut *plan.returning, plan.returning_root.as_ref().unwrap_or(table));
        self.fold_from_and_filter(plan.from.as_mut(), &mut plan.filter, table, set, returning, &from)
    }

    /// Folds the conditions a row must meet for the views it is written through.
    fn view_checks(&mut self, checks: &mut [(String, Expr)]) -> SqlResult<()> {
        checks.iter_mut().try_for_each(|(_, e)| self.fold(e))
    }

    /// Folds the conditions of row-level security policies that rows must meet. They come before those
    /// of the views.
    fn rls_checks(&mut self, checks: &mut [RlsCheck]) -> SqlResult<()> {
        checks.iter_mut().try_for_each(|c| self.fold(&mut c.pred))
    }

    /// Folds the WHERE of the view at `level` of those a MERGE names. What the levels below it select
    /// is folded with it as far as it reads that: it takes the place of the columns. The other columns are
    /// left out, volatile ones too: they are in no expression that is planned (`rewriteTargetView`).
    fn view_condition(&mut self, view: &mut MergeView, level: usize) -> SqlResult<()> {
        let (below, rest) = view.levels.split_at_mut(level);
        let Some(filter) = rest.first_mut().and_then(|l| l.filter.as_mut()) else { return Ok(()) };
        let mut live = columns_of([&*filter]);
        let mut rows = Vec::with_capacity(below.len());
        for l in below.iter().rev() {
            let read = |(i, e): (usize, &Expr)| if is_live(&live, i) { e.clone() } else { Expr::null() };
            let exprs: Vec<Expr> = l.exprs.iter().enumerate().map(read).collect();
            live = columns_of(&exprs);
            rows.push(exprs);
        }
        let input = Rel::Values { rows: Vec::new() };
        let input = rows.into_iter().rev().fold(input, |input, exprs| Rel::Project { input: Box::new(input), exprs });
        let rel = Rel::Filter { input: Box::new(input), pred: filter.clone() };
        if let Rel::Filter { pred, .. } = self.rel(rel, Some(BTreeSet::new()))? {
            *filter = pred;
        }
        Ok(())
    }

    /// Folds the conditions of the views a MERGE names that `which` picks (`checked`, `barrier`), the
    /// outermost first, or the innermost.
    fn view_conditions(&mut self, view: &mut Option<MergeView>, outer_first: bool, which: impl Fn(bool, bool) -> bool) -> SqlResult<()> {
        let Some(view) = view else { return Ok(()) };
        let picked = view.levels.iter().enumerate().filter(|(_, l)| which(l.checked, l.barrier)).map(|(i, _)| i);
        let mut picked: Vec<usize> = picked.collect();
        if outer_first {
            picked.reverse();
        }
        picked.into_iter().try_for_each(|level| self.view_condition(view, level))
    }

    fn delete(&mut self, plan: &mut DeletePlan) -> SqlResult<()> {
        let from = self.constants_of_from(plan.using.as_ref());
        let returning = (&mut *plan.returning, plan.returning_root.as_ref().unwrap_or(&plan.table));
        self.fold_from_and_filter(plan.using.as_mut(), &mut plan.filter, &plan.table, Some(BTreeSet::new()), returning, &from)
    }

    /// The constants known of the FROM of an UPDATE or DELETE.
    fn constants_of_from(&self, from: Option<&(Rel, usize)>) -> Constants {
        from.map(|(rel, _)| self.constants(rel, None)).unwrap_or_default()
    }

    /// Folds the RETURNING list, the FROM (with its width) and WHERE of an UPDATE or DELETE. The WHERE, and `read` (the
    /// columns SET reads), are over the row of `table`, its system columns, then the FROM row.
    /// `returning` is over the same with its own table's row first. `constants` are those of FROM.
    fn fold_from_and_filter(
        &mut self,
        from: Option<&mut (Rel, usize)>,
        filter: &mut Option<Expr>,
        table: &TableDef,
        mut read: Live,
        returning: (&mut [Expr], &Arc<TableDef>),
        constants: &Constants,
    ) -> SqlResult<()> {
        self.fold_over(&mut *returning.0, &after(from_start(returning.1), constants))?;
        let constants = after(from_start(table), constants);
        // The conditions of the joins in FROM come first.
        let folded = filter.take().map(|mut e| {
            self.substitute(&mut e, &constants)?;
            self.over(&constants, |f| f.simplify(e).map(|e| f.planned(e)))
        });
        let folded = folded.transpose();
        if let Some((rel, width)) = from {
            let from_row = |live: Live, table: &TableDef| {
                let start = from_start(table);
                part(&live, start, start.saturating_add(*width))
            };
            folded.iter().flatten().for_each(|e| note_columns(e.reads(), &mut read));
            let returned = columns_of(&*returning.0);
            let live = union(from_row(read, table), from_row(returned, returning.1));
            let live = self.with_row_marks(rel, live);
            take_rel(rel, |r| self.rel(r, live))?;
        }
        *filter = folded?.map(|e| self.over(&constants, |f| f.finish(e))).transpose()?;
        Ok(())
    }

    fn merge(&mut self, plan: &mut MergePlan) -> SqlResult<()> {
        // An action for rows without a source row makes the join an outer one (`transform_MERGE_to_join`).
        let acts = |kind| plan.clauses.iter().any(|c| c.kind == kind && !matches!(c.action, MergeActionPlan::DoNothing));
        let by_source = acts(MergeMatch::NotMatchedBySource);
        let full = by_source && acts(MergeMatch::NotMatchedByTarget);
        let joined = if full { Vec::new() } else { after(plan.target_width, &self.constants(&plan.source, None)) };
        // Above that join the source's columns can be NULL, so none is a constant.
        let constants = if by_source { Vec::new() } else { joined.clone() };
        // The policies of every command, whatever the actions are.
        let policies = &mut plan.policies;
        for checks in [&mut policies.update_target, &mut policies.updated, &mut policies.delete_target, &mut policies.inserted] {
            self.rls_checks(checks)?;
        }
        // A CHECK OPTION counts if an action stores a row. What is folded for it needs no second time.
        let stores = plan.clauses.iter().any(|c| matches!(c.action, MergeActionPlan::Insert { .. } | MergeActionPlan::Update(_)));
        self.view_conditions(&mut plan.view, false, |checked, _| stores && checked)?;
        self.fold_over(&mut plan.returning, &constants)?;
        // The rows of a view with INSTEAD OF triggers: all its columns are read. Unless it is pulled up,
        // it is planned after the statement.
        let pulled_up = |f: &Self, rel: &Rel| f.with_row_marks(rel, Some(BTreeSet::new())).is_some();
        let mut separate = None;
        match &mut plan.instead_of {
            Some(rel) if pulled_up(self, rel) => take_rel(rel, |r| self.rel(r, None))?,
            rel => separate = rel.as_mut(),
        }
        // The views' conditions filter the target below the join; those of security barriers come last.
        self.view_conditions(&mut plan.view, true, |checked, barrier| !(stores && checked || barrier))?;
        if by_source {
            // The join has a copy of ON; the other tells above it whether there was a source row.
            let mut on = plan.on.clone();
            self.uncounted(|f| f.fold_over([&mut on], &joined))?;
        } else {
            self.fold_over([&mut plan.on], &joined)?;
        }
        for clause in &mut plan.clauses {
            match &mut clause.action {
                MergeActionPlan::Update(assignments) => self.assignments(assignments, &constants)?,
                MergeActionPlan::Insert { values, .. } => {
                    self.fold_over(values.iter_mut().flatten().flatten(), &constants)?;
                }
                MergeActionPlan::Delete | MergeActionPlan::DoNothing => {}
            }
            self.fold_over(&mut clause.condition, &constants)?;
        }
        if by_source {
            self.fold_over([&mut plan.on], &constants)?;
        }
        let clauses = plan.clauses.iter().flat_map(|c| {
            let (set, values) = match &c.action {
                MergeActionPlan::Update(assignments) => (assignments.as_slice(), &[][..]),
                MergeActionPlan::Insert { values, .. } => (&[][..], values.as_deref().unwrap_or_default()),
                MergeActionPlan::Delete | MergeActionPlan::DoNothing => (&[][..], &[][..]),
            };
            set.iter().filter_map(|(_, e)| e.as_ref()).chain(values.iter().flatten()).chain(&c.condition)
        });
        let read = columns_of(clauses.chain(&plan.returning).chain([&plan.on]));
        let live = part(&read, plan.target_width, plan.target_width.saturating_add(plan.source_width));
        let live = self.with_row_marks(&plan.source, live);
        if let Some(rel) = separate {
            take_rel(rel, |r| self.rel(r, None))?;
        }
        take_rel(&mut plan.source, |r| self.rel(r, live))?;
        self.view_conditions(&mut plan.view, false, |checked, barrier| barrier && !(stores && checked))
    }

    /// `live`, with what an UPDATE, DELETE or MERGE reads of the relations it joins its table to: the
    /// whole row of a subquery that is not pulled up (`preprocess_rowmarks`).
    fn with_row_marks(&self, rel: &Rel, live: Live) -> Live {
        match rel {
            Rel::Filter { input, .. } => self.with_row_marks(input, live),
            Rel::Join { left, right, left_width, right_width, .. } => {
                let end = left_width.saturating_add(*right_width);
                let left = self.with_row_marks(left, part(&live, 0, *left_width));
                let right = self.with_row_marks(right, part(&live, *left_width, end));
                let mut both = left.unwrap_or_else(|| (0..*left_width).collect());
                both.extend(right.unwrap_or_else(|| (0..*right_width).collect()).into_iter().map(|i| left_width + i));
                Some(both)
            }
            Rel::Project { input, exprs } if is_flat(input) && !exprs.iter().any(|e| self.calls_any_volatile(e)) => live,
            Rel::Scan { .. } | Rel::Virtual { .. } | Rel::CteScan { .. } | Rel::FuncScan { .. } | Rel::Values { .. } => live,
            _ => None,
        }
    }

    /// Folds `e` and the subqueries in it.
    fn fold(&mut self, e: &mut Expr) -> SqlResult<()> {
        let taken = std::mem::replace(e, Expr::null());
        let folded = self.simplify(taken)?;
        *e = self.subqueries(folded)?;
        Ok(())
    }

    /// Folds `exprs`, which are over a row of which `constants` are known.
    fn fold_over<'e>(&mut self, exprs: impl IntoIterator<Item = &'e mut Expr>, constants: &Constants) -> SqlResult<()> {
        exprs.into_iter().try_for_each(|e| {
            self.substitute(e, constants)?;
            self.over(constants, |f| f.fold(e))
        })
    }

    fn fold_all(&mut self, exprs: &mut [Expr]) -> SqlResult<()> {
        exprs.iter_mut().try_for_each(|e| self.fold(e))
    }

    /// Folds a SET list, in the order of the table's columns.
    fn assignments(&mut self, assignments: &mut [(usize, Option<Expr>)], constants: &Constants) -> SqlResult<()> {
        let mut order: Vec<&mut (usize, Option<Expr>)> = assignments.iter_mut().collect();
        order.sort_by_key(|(slot, _)| *slot);
        self.fold_over(order.into_iter().filter_map(|(_, e)| e.as_mut()), constants)
    }

    fn keys(&mut self, keys: Vec<SortKey>) -> SqlResult<Vec<SortKey>> {
        keys.into_iter().map(|k| Ok(SortKey { expr: self.whole(k.expr)?, ..k })).collect()
    }

    /// [`Self::fold`] by value.
    fn whole(&mut self, mut e: Expr) -> SqlResult<Expr> {
        self.fold(&mut e)?;
        Ok(e)
    }

    fn wholes(&mut self, exprs: Vec<Expr>) -> SqlResult<Vec<Expr>> {
        exprs.into_iter().map(|e| self.whole(e)).collect()
    }

    fn boxed(&mut self, rel: Box<Rel>, live: Live) -> SqlResult<Box<Rel>> {
        self.rel(*rel, live).map(Box::new)
    }

    /// Folds `rel`, of whose columns only `live` are read.
    fn rel(&mut self, rel: Rel, live: Live) -> SqlResult<Rel> {
        pgmem_types::stack::check()?;
        Ok(match rel {
            Rel::Project { input, exprs } => self.project(*input, exprs, &live)?,
            Rel::Filter { input, pred } => {
                let mut pred = pred;
                // What is a constant as written is known before anything is folded.
                self.substitute_condition(&mut pred, &input)?;
                let constants = self.constants(&input, None);
                // The conditions of the joins below come first.
                let pred = self.over(&constants, |f| f.simplify(pred).map(|e| f.planned(e)));
                let mut below = live;
                if let Ok(pred) = &pred {
                    note_columns(pred.reads(), &mut below);
                }
                let input = self.boxed(input, below)?;
                let mut pred = pred?;
                self.settle(&mut pred, |f, e| f.substitute_condition(e, &input))?;
                let constants = self.constants(&input, None);
                let pred = self.over(&constants, |f| f.finish(pred))?;
                Rel::Filter { input, pred }
            }
            Rel::Join { kind, left, right, on, lateral, left_width, right_width } => {
                let known_left = self.constants(&left, None);
                let mut constants = Vec::new();
                // Its own condition sees the columns of either side as they are, before the join
                // gives no row for them. A FULL join's does not.
                if kind != JoinKind::Full {
                    constants.clone_from(&known_left);
                    constants.resize(left_width, None);
                    constants.extend(if lateral {
                        self.lateral_constants(&right, &known_left, None)
                    } else {
                        self.constants(&right, None)
                    });
                }
                let on = on.map(|mut e| {
                    self.substitute(&mut e, &constants)?;
                    self.over(&constants, |f| f.simplify(e).map(|e| f.planned(e)))
                });
                let on = on.transpose();
                let mut below = live;
                if let Ok(Some(on)) = &on {
                    note_columns(on.reads(), &mut below);
                }
                let mut on_left = part(&below, 0, left_width);
                let on_right = part(&below, left_width, left_width.saturating_add(right_width));
                let (left, right) = if lateral {
                    // What the right side reads of the left row is known once it is folded, but a
                    // failure on the left comes first.
                    let right = self.over(&known_left, |f| f.inside(|f| f.boxed(right, on_right)));
                    match &right {
                        Ok(right) => note_outer_columns(right, 1, &mut on_left),
                        Err(_) => on_left = None,
                    }
                    (self.boxed(left, on_left)?, right?)
                } else {
                    (self.boxed(left, on_left)?, self.boxed(right, on_right)?)
                };
                let on = on?.map(|e| self.over(&constants, |f| f.finish(e))).transpose()?;
                Rel::Join { kind, left, right, on, lateral, left_width, right_width }
            }
            Rel::Values { rows } => Rel::Values { rows: rows.into_iter().map(|r| self.wholes(r)).collect::<SqlResult<_>>()? },
            Rel::FuncScan { srf, args, json_defaults, ordinality } => {
                // They are folded before any subquery is pulled up (`preprocess_function_rtes`).
                let rows = self.rows.replace(vec![Vec::new()]);
                let folded = self.simples(args).and_then(|args| Ok((args, self.simples(json_defaults)?)));
                self.rows.replace(rows);
                let (args, json_defaults) = folded?;
                let (args, json_defaults) = (self.wholes(args)?, self.wholes(json_defaults)?);
                Rel::FuncScan { srf: self.set_call(srf, &args, ordinality, live)?, args, json_defaults, ordinality }
            }
            Rel::ProjectSet { input, width, srfs } => {
                let constants = self.constants(&input, None);
                let args = |(srf, mut args, cols): (Srf, Vec<Expr>, _)| {
                    self.fold_over(&mut args, &constants)?;
                    Ok((srf, args, cols))
                };
                let srfs = srfs.into_iter().map(args).collect::<SqlResult<Vec<_>>>()?;
                let below = union(part(&live, 0, width), columns_of(srfs.iter().flat_map(|(_, args, _)| args)));
                Rel::ProjectSet { input: self.boxed(input, below)?, width, srfs }
            }
            Rel::Barrier { input } => Rel::Barrier { input: self.boxed(input, live)? },
            Rel::Aggregate { input, mut group, padded, aggs, sets } => {
                let constants = self.constants(&input, None);
                self.fold_over(&mut group, &constants)?;
                let aggs = aggs.into_iter().enumerate();
                let aggs = aggs
                    .map(|(i, a)| {
                        if is_live(&live, group.len() + i) {
                            return self.aggregate(a, &constants);
                        }
                        self.forget(a.exprs());
                        Ok(unread_aggregate())
                    })
                    .collect::<SqlResult<Vec<_>>>()?;
                let parts = aggs.iter().flat_map(AggCall::exprs);
                let below = columns_of(group.iter().chain(parts));
                Rel::Aggregate { input: self.boxed(input, below)?, group, padded, aggs, sets }
            }
            Rel::Window { input, width, calls } => {
                let constants = self.constants(&input, None);
                let calls = calls.into_iter().enumerate();
                let mut calls = calls.map(|(i, c)| self.window(c, is_live(&live, width + i), &constants)).collect::<SqlResult<Vec<_>>>()?;
                let read = columns_of(calls.iter().flat_map(WinCall::exprs));
                let input = self.boxed(input, union(part(&live, 0, width), read))?;
                calls.iter_mut().try_for_each(|c| self.frame(&mut c.frame))?;
                for (i, c) in calls.iter_mut().enumerate() {
                    if !is_live(&live, width + i) {
                        c.frame = Frame::default_frame();
                    }
                }
                Rel::Window { input, width, calls }
            }
            Rel::Sort { input, keys } => {
                let keys = self.keys(keys)?;
                let mut below = live;
                keys.iter().for_each(|k| note_columns(&k.expr, &mut below));
                Rel::Sort { input: self.boxed(input, below)?, keys }
            }
            Rel::Limit { input, limit, offset, ties } => {
                let mut below = live;
                ties.iter().flatten().for_each(|k| note_columns(&k.expr, &mut below));
                let input = self.boxed(input, below)?;
                let offset = offset.map(|e| self.whole(e)).transpose()?;
                let limit = limit.map(|e| self.whole(e)).transpose()?;
                Rel::Limit { input, limit, offset, ties }
            }
            Rel::Distinct { input, on, padded } => {
                // DISTINCT ON reads only its own columns.
                let below = on.as_ref().and_then(|on| union(live, columns_of(on)));
                Rel::Distinct { input: self.boxed(input, below)?, on, padded }
            }
            Rel::SetOp { op, all, left, right, padded } => {
                let left = self.boxed(left, None)?;
                Rel::SetOp { op, all, left, right: self.boxed(right, None)?, padded }
            }
            Rel::LockRows { input, targets, limit, offset, visible } => {
                let input = self.boxed(input, None)?;
                let offset = offset.map(|e| self.whole(e)).transpose()?;
                let limit = limit.map(|e| self.whole(e)).transpose()?;
                Rel::LockRows { input, targets, limit, offset, visible }
            }
            Rel::CteScan { id } => {
                if let Some(cte) = self.ctes.get_mut(&id.0) {
                    cte.scans += 1;
                    cte.live = union(cte.live.take(), live);
                }
                Rel::CteScan { id }
            }
            Rel::With { ctes, body } => self.with(ctes, *body, live)?,
            rel @ (Rel::Scan { .. } | Rel::Virtual { .. }) => rel,
        })
    }

    fn project(&mut self, input: Rel, exprs: Vec<Expr>, live: &Live) -> SqlResult<Rel> {
        // What is a constant as written is known before anything is folded.
        let constants = self.constants(&input, None);
        let volatile = exprs.iter().any(|e| self.calls_any_volatile(e));
        let mut kept = BTreeSet::new();
        self.kept_calls(&input, &mut kept);
        let reads_kept = |e: &Expr| {
            let mut any = false;
            e.walk(&mut |x| any |= matches!(x, Expr::Col(i) if kept.contains(i)));
            any
        };
        let mut out = Vec::with_capacity(exprs.len());
        for (i, mut e) in exprs.into_iter().enumerate() {
            self.substitute(&mut e, &constants)?;
            let unread = !is_live(live, i) && !matches!(e, Expr::Const(_) | Expr::Col(_)) && !self.is_volatile(&e) && !reads_kept(&e);
            if unread {
                self.forget([&e]);
                e = Expr::null();
            }
            out.push(self.over(&constants, |f| f.simplify(e).map(|e| f.planned(e)))?);
        }
        // A column passed on that nothing reads is no use of it.
        let used =
            out.iter().map(Planned::reads).enumerate().filter(|(i, e)| is_live(live, *i) || !matches!(e, Expr::Col(_)) || reads_kept(e));
        let below = columns_of(used.map(|(_, e)| e));
        let input = self.rel(input, below)?;
        let constants = self.constants(&input, None);
        for e in &mut out {
            self.settle(e, |f, e| f.substitute(e, &constants))?;
        }
        let exprs = self.over(&constants, |f| out.into_iter().map(|e| f.finish(e)).collect::<SqlResult<Vec<_>>>())?;
        // What is pulled up is decided before folding.
        let hidden = volatile && !exprs.iter().any(|e| self.calls_any_volatile(e));
        let rel = Rel::Project { input: Box::new(input), exprs };
        Ok(if hidden { Rel::Barrier { input: Box::new(rel) } } else { rel })
    }

    /// The columns of `rel`, the input of a select list, that are aggregates and window functions with
    /// a volatile argument or set-returning functions: a subquery computes them even if nothing reads
    /// them (`remove_unused_subquery_outputs`).
    fn kept_calls(&self, rel: &Rel, kept: &mut BTreeSet<usize>) {
        let agg = |a: &AggCall| a.exprs().any(|e| self.calls_any_volatile(e));
        match rel {
            Rel::Filter { input, .. } => self.kept_calls(input, kept),
            Rel::Aggregate { group, aggs, .. } => {
                kept.extend(aggs.iter().enumerate().filter(|(_, a)| agg(a)).map(|(i, _)| group.len() + i));
            }
            Rel::Window { input, width, calls } => {
                self.kept_calls(input, kept);
                let volatile = |c: &WinCall| c.args.iter().any(|e| self.calls_any_volatile(e)) || c.agg.iter().any(agg);
                kept.extend(calls.iter().enumerate().filter(|(_, c)| volatile(c)).map(|(i, _)| width + i));
            }
            Rel::ProjectSet { input, width, srfs } => {
                self.kept_calls(input, kept);
                kept.extend(*width..width + srfs.len());
            }
            _ => {}
        }
    }

    /// WITH queries, once what reads them is known. One that is inlined becomes a subquery where it
    /// is read (`inline_cte`); one that nothing reads is not planned, nor run.
    fn with(&mut self, ctes: Vec<CtePlan>, body: Rel, live: Live) -> SqlResult<Rel> {
        if self.again {
            return self.with_again(ctes, body, live);
        }
        let mut written = HashMap::new();
        count_scans(&body, &mut written);
        ctes.iter().for_each(|c| count_cte_scans(c, &mut written));
        ctes.iter().for_each(|c| self.announce(c, &written));
        let mut body = self.rel(body, live.clone())?;
        let mut folded = Vec::with_capacity(ctes.len());
        let mut constants = false;
        // Each can read those before it.
        for c in ctes.into_iter().rev() {
            if let (Some((c, known)), _) = self.with_query(c)? {
                constants |= known;
                folded.push(c);
            }
        }
        if constants {
            body = self.repeat(|f| f.rel(body, live))?;
        }
        folded.reverse();
        Ok(Rel::With { ctes: folded, body: Box::new(body) })
    }

    /// [`Self::with`] for one it has folded: which queries are inlined is known, and the columns
    /// nothing reads are gone. Folding the body once keeps nested WITHs from doubling the work at
    /// each level.
    fn with_again(&mut self, ctes: Vec<CtePlan>, body: Rel, live: Live) -> SqlResult<Rel> {
        let mut folded = Vec::with_capacity(ctes.len());
        for c in ctes {
            let c = self.cte(c, None)?;
            self.note_constants(&c);
            folded.push(c);
        }
        Ok(Rel::With { ctes: folded, body: Box::new(self.rel(body, live)?) })
    }

    /// Starts to count what reads the WITH query `c`, and finds what is known of it, with how often the
    /// statement names each. Those that `c` can read come first.
    fn announce(&mut self, c: &CtePlan, written: &HashMap<usize, usize>) {
        let written = written.get(&c.id.0).copied().unwrap_or_default();
        let inlined = self.is_inlined(c, written);
        let constants = if inlined { self.constants(&c.plan, None) } else { Vec::new() };
        self.ctes.insert(c.id.0, Cte { scans: 0, dropped: 0, live: Some(BTreeSet::new()), constants, inlined, written });
    }

    /// Whether a WITH query that the statement names `written` times becomes a subquery there
    /// (`SS_process_ctes`).
    fn is_inlined(&self, c: &CtePlan, written: usize) -> bool {
        let wanted = match c.materialized {
            Some(materialized) => !materialized,
            None => written == 1,
        };
        wanted && c.recursive.is_none() && !self.has_volatile(&c.plan)
    }

    /// Folds a WITH query, once all that can read it is folded: with whether it has constants for
    /// those, or None if nothing reads it. Also the columns that are read.
    fn with_query(&mut self, c: CtePlan) -> SqlResult<(Option<(CtePlan, bool)>, Live)> {
        let (written, scans, dropped, live) =
            self.ctes.get_mut(&c.id.0).map_or((0, 0, 0, None), |u| (u.written, u.scans, u.dropped, u.live.take()));
        let inlined = self.is_inlined(&c, written);
        if scans == 0 {
            // One that is not inlined is planned if the statement names it, though nothing runs it.
            if inlined || dropped == 0 {
                self.forget_rel(&c.plan);
                c.recursive.iter().for_each(|(step, _)| self.forget_rel(step));
            } else {
                self.cte(c, None)?;
            }
            return Ok((None, Some(BTreeSet::new())));
        }
        if let Some(cte) = self.ctes.get_mut(&c.id.0) {
            cte.inlined = inlined;
        }
        let live = if inlined { live } else { None };
        let c = self.cte(c, live.clone())?;
        let constants = self.note_constants(&c);
        Ok((Some((c, constants)), live))
    }

    /// Lets what reads the folded WITH query `c` know its constants; whether it has any.
    fn note_constants(&mut self, c: &CtePlan) -> bool {
        if !self.ctes.get(&c.id.0).is_some_and(|cte| cte.inlined) {
            return false;
        }
        let known = self.constants(&c.plan, None);
        let any = known.iter().any(Option::is_some);
        if let Some(cte) = self.ctes.get_mut(&c.id.0) {
            cte.constants = known;
        }
        any
    }

    /// Counts the reads of WITH queries in expressions that are left out.
    fn forget<'e>(&mut self, exprs: impl IntoIterator<Item = &'e Expr>) {
        for e in exprs {
            e.walk(&mut |x| {
                if let Expr::Subquery { plan, .. } = x {
                    self.forget_rel(plan);
                }
            });
        }
    }

    /// [`Self::forget`] for a relation.
    fn forget_rel(&mut self, rel: &Rel) {
        // One too deep is left out all the same.
        if self.ctes.is_empty() || pgmem_types::stack::check().is_err() {
            return;
        }
        if let Rel::CteScan { id } = rel
            && let Some(cte) = self.ctes.get_mut(&id.0)
        {
            cte.dropped += 1;
        }
        let (rels, exprs) = rel.parts();
        self.forget(exprs);
        rels.into_iter().for_each(|r| self.forget_rel(r));
    }

    /// Runs `f`, which folds again what was folded.
    fn repeat<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        let outer = std::mem::replace(&mut self.again, true);
        let folded = self.uncounted(f);
        self.again = outer;
        folded
    }

    /// Runs `f`, which folds expressions whose reads of WITH queries are counted already.
    fn uncounted<T>(&mut self, f: impl FnOnce(&mut Self) -> SqlResult<T>) -> SqlResult<T> {
        let counted: Vec<_> = self.ctes.iter().map(|(id, c)| (*id, c.scans, c.dropped, c.live.clone())).collect();
        let folded = f(self)?;
        for (id, scans, dropped, live) in counted {
            if let Some(cte) = self.ctes.get_mut(&id) {
                cte.scans = scans;
                cte.dropped = dropped;
                cte.live = live;
            }
        }
        Ok(folded)
    }

    fn cte(&mut self, c: CtePlan, live: Live) -> SqlResult<CtePlan> {
        let plan = self.rel(c.plan, live)?;
        let recursive = c.recursive.map(|(step, all)| Ok::<_, pgmem_types::SqlError>((self.rel(step, None)?, all))).transpose()?;
        Ok(CtePlan { plan, recursive, ..c })
    }

    /// The columns of `rel` that are constants in every row, as an expression of the query above it
    /// sees them. The planner pulls most subqueries up (`is_simple_subquery`), but not one whose
    /// select list calls a volatile function: only a condition that reads none of its volatile
    /// columns and no other relation moves into it. `condition` has the columns a condition reads.
    fn constants(&self, rel: &Rel, condition: Option<&BTreeSet<usize>>) -> Constants {
        match rel {
            Rel::Project { exprs, input } if is_flat(input) => {
                let volatile = |e: &Expr| self.calls_any_volatile(e);
                let moves = |read: &BTreeSet<usize>| !read.iter().filter_map(|i| exprs.get(*i)).any(volatile);
                if exprs.iter().any(volatile) && !condition.is_some_and(moves) {
                    return Vec::new();
                }
                let read = condition.and_then(|read| columns_of(read.iter().filter_map(|i| exprs.get(*i))));
                let below = self.constants(input, read.as_ref());
                exprs.iter().map(|e| self.known(e, &below)).collect()
            }
            Rel::Values { rows } if let [row] = rows.as_slice() => {
                if row.iter().any(|e| self.calls_any_volatile(e)) {
                    return Vec::new();
                }
                row.iter().map(|e| self.known(e, &Vec::new())).collect()
            }
            Rel::Filter { input, .. } => self.constants(input, condition),
            // The side an outer join may give no row for keeps its columns (`PlaceHolderVar`).
            Rel::Join { kind, left, right, left_width, lateral, .. } => {
                // A condition that reads one side alone moves there.
                let (on_left, on_right) = match condition {
                    Some(read) => (
                        read.iter().all(|i| i < left_width).then(|| read.clone()),
                        read.iter().map(|i| i.checked_sub(*left_width)).collect::<Live>(),
                    ),
                    None => (None, None),
                };
                let mut out = match kind {
                    JoinKind::Inner | JoinKind::Left => self.constants(left, on_left.as_ref()),
                    _ => Vec::new(),
                };
                // Walked once where it can be: with two walks for each item, a list of LATERAL items takes 2^n.
                if matches!(kind, JoinKind::Inner | JoinKind::Right) {
                    let right = if *lateral {
                        let again = (on_left.is_some() || *kind == JoinKind::Right).then(|| self.constants(left, None));
                        self.lateral_constants(right, again.as_ref().unwrap_or(&out), on_right.as_ref())
                    } else {
                        self.constants(right, on_right.as_ref())
                    };
                    if !right.is_empty() {
                        out.resize(*left_width, None);
                        out.extend(right);
                    }
                }
                out
            }
            Rel::CteScan { id } => match self.ctes.get(&id.0) {
                Some(cte) => cte.constants.clone(),
                None => self.ctx.state.cte_constants.borrow().get(&id.0).cloned().unwrap_or_default(),
            },
            _ => Vec::new(),
        }
    }

    /// The constant that `e` is, over a row of which `below` is known. A user function could raise a
    /// notice each time.
    fn known(&self, e: &Expr, below: &Constants) -> Option<Value> {
        match e {
            Expr::Const(v) => return Some(v.clone()),
            Expr::Col(i) => return below.get(*i).cloned().flatten(),
            _ => {}
        }
        let mut open = false;
        e.walk(&mut |x| {
            open |= match x {
                Expr::Col(i) => below.get(*i).is_none_or(Option::is_none),
                Expr::Call { func, .. } => func.name == USER_FUNCTION,
                Expr::Subquery { .. } | Expr::SrfCall { .. } | Expr::AggCall(_) | Expr::WindowCall(_) | Expr::Grouping { .. } => true,
                _ => false,
            };
        });
        if open {
            return None;
        }
        let mut e = e.clone();
        self.substitute(&mut e, below).ok()?;
        constant(&self.simplify(e).ok()?).cloned()
    }

    /// Runs `f`, which folds expressions over a row of which `constants` are known.
    fn over<T>(&mut self, constants: &Constants, f: impl FnOnce(&mut Self) -> T) -> T {
        let outer = self.enter_row(constants.clone());
        let result = f(self);
        self.enter_row(outer);
        result
    }

    /// Makes `constants` those of the innermost row; the ones it had.
    fn enter_row(&self, constants: Constants) -> Constants {
        self.rows.borrow_mut().last_mut().map(|row| std::mem::replace(row, constants)).unwrap_or_default()
    }

    /// Runs `f`, which folds what is one query level further in.
    fn inside<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> T {
        self.rows.borrow_mut().push(Vec::new());
        let result = f(self);
        self.rows.borrow_mut().pop();
        result
    }

    /// [`Self::constants`] of the right side of a LATERAL join, which reads `left` as a level further out.
    fn lateral_constants(&self, right: &Rel, left: &Constants, condition: Option<&BTreeSet<usize>>) -> Constants {
        let outer = self.enter_row(left.clone());
        self.rows.borrow_mut().push(Vec::new());
        let constants = self.constants(right, condition);
        self.rows.borrow_mut().pop();
        self.enter_row(outer);
        constants
    }

    /// Puts the constants of `input` in the place of the columns that `pred`, a condition over it,
    /// reads; whether there were any. Each part of an AND is a condition of its own.
    fn substitute_condition(&self, pred: &mut Expr, input: &Rel) -> SqlResult<bool> {
        if let Expr::And(items) = pred {
            let mut any = false;
            for e in items {
                any |= self.substitute_condition(e, input)?;
            }
            return Ok(any);
        }
        // One with a subquery that runs for each row stays where it is (`contain_subplans`).
        let mut stays = false;
        pred.walk(&mut |x| {
            stays |= match x {
                Expr::Subquery { correlated, kind, .. } => *correlated || matches!(kind, SubqueryKind::Quantified { .. }),
                _ => false,
            };
        });
        let read = if stays { None } else { columns_of([&*pred]) };
        let constants = self.constants(input, read.as_ref());
        self.substitute(pred, &constants)
    }

    /// Puts the `constants` of the input in the place of the columns `e` reads; whether there were any.
    fn substitute(&self, e: &mut Expr, constants: &Constants) -> SqlResult<bool> {
        let known = |i: &usize| constants.get(*i).and_then(Option::as_ref);
        let mut any = false;
        e.walk(&mut |x| any |= matches!(x, Expr::Col(i) if known(i).is_some()));
        // A column alone gains nothing.
        if !any || matches!(e, Expr::Col(_)) {
            return Ok(false);
        }
        let taken = std::mem::replace(e, Expr::null());
        *e = taken.transform(&mut |x| {
            Ok(match &x {
                Expr::Col(i) => known(i).cloned().map_or(x, Expr::Const),
                _ => x,
            })
        })?;
        Ok(true)
    }

    fn aggregate(&mut self, mut a: AggCall, constants: &Constants) -> SqlResult<AggCall> {
        self.fold_over(&mut a.args, constants)?;
        self.fold_over(a.order_by.iter_mut().map(|k| &mut k.expr), constants)?;
        self.fold_over(&mut a.filter, constants)?;
        Ok(a)
    }

    /// Folds a window function. One that is not `read` is not computed, but its window is planned.
    fn window(&mut self, mut w: WinCall, read: bool, constants: &Constants) -> SqlResult<WinCall> {
        if !read {
            self.forget(w.args.iter().chain(w.agg.iter().flat_map(AggCall::exprs)));
            w = WinCall { kind: WinKind::RowNumber, args: Vec::new(), agg: None, ..w };
        }
        self.fold_over(&mut w.args, constants)?;
        w.agg = w.agg.map(|a| self.aggregate(a, constants)).transpose()?;
        self.fold_over(&mut w.partition_by, constants)?;
        self.fold_over(w.order_by.iter_mut().map(|k| &mut k.expr), constants)?;
        Ok(w)
    }

    /// The bounds of a window's frame, which the planner folds after the conditions.
    fn frame(&mut self, frame: &mut Frame) -> SqlResult<()> {
        self.fold_all(&mut frame.range_offsets)?;
        let range = frame.units == FrameUnits::Range;
        let bounds = [&mut frame.start, &mut frame.end].into_iter().filter_map(|b| match b {
            FrameBound::Preceding(e) | FrameBound::Following(e) => Some(e),
            FrameBound::UnboundedPreceding | FrameBound::CurrentRow | FrameBound::UnboundedFollowing => None,
        });
        let mut exprs = bounds.chain(&mut frame.range_key);
        if !range {
            return exprs.try_for_each(|e| self.fold(e));
        }
        // The bounds of a RANGE repeat its key and offsets, which are read once as written.
        self.uncounted(|f| {
            exprs.try_for_each(|e| {
                // The key plus the offset is not an expression of the query: a row may fail on it.
                *e = f.simplify(e.clone()).unwrap_or_else(|_| e.clone());
                let taken = std::mem::replace(e, Expr::null());
                *e = f.subqueries(taken)?;
                Ok(())
            })
        })
    }

    /// `e`, which is simplified, with its subqueries folded if they read columns of its row.
    fn planned(&mut self, expr: Expr) -> Planned {
        let mut correlated = false;
        expr.walk(&mut |x| correlated |= matches!(x, Expr::Subquery { correlated: true, .. }));
        let folded = correlated.then(|| self.apart(|f| f.subqueries(expr.clone())));
        Planned { expr, folded }
    }

    /// Puts the constants of the relation below into `p`, once that is folded.
    fn settle(&self, p: &mut Planned, substitute: impl Fn(&Self, &mut Expr) -> SqlResult<bool>) -> SqlResult<()> {
        let into = |e: &mut Expr| {
            let any = substitute(self, e)?;
            if any {
                let taken = std::mem::replace(e, Expr::null());
                *e = self.simplify(taken)?;
            }
            Ok::<_, pgmem_types::SqlError>(any)
        };
        if !into(&mut p.expr)? {
            return Ok(());
        }
        // A subquery that a constant drops is not planned: neither its failure nor what it reads counts.
        let same = match &mut p.folded {
            Some((Ok(e), _)) => {
                let before = subquery_count(e);
                into(e)?;
                subquery_count(e) == before
            }
            _ => false,
        };
        if !same {
            p.folded = None;
        }
        Ok(())
    }

    /// The folded expression, or the failure of a subquery in it.
    fn finish(&mut self, p: Planned) -> SqlResult<Expr> {
        let Some((folded, reads)) = p.folded else { return self.subqueries(p.expr) };
        for (id, scans, dropped, live) in reads {
            if let Some(cte) = self.ctes.get_mut(&id) {
                cte.scans += scans;
                cte.dropped += dropped;
                cte.live = union(cte.live.take(), live);
            }
        }
        folded
    }

    /// Runs `f`, with what it reads of the WITH queries counted apart.
    fn apart<T>(&mut self, f: impl FnOnce(&mut Self) -> T) -> (T, Reads) {
        let outer: Reads = self.ctes.iter().map(|(id, c)| (*id, c.scans, c.dropped, c.live.clone())).collect();
        for cte in self.ctes.values_mut() {
            (cte.scans, cte.dropped, cte.live) = (0, 0, Some(BTreeSet::new()));
        }
        let result = f(self);
        let mut reads = Vec::with_capacity(outer.len());
        for (id, scans, dropped, live) in outer {
            if let Some(cte) = self.ctes.get_mut(&id) {
                reads.push((id, cte.scans, cte.dropped, std::mem::replace(&mut cte.live, live)));
                (cte.scans, cte.dropped) = (scans, dropped);
            }
        }
        (result, reads)
    }

    /// Folds the subqueries in the expression `e`.
    fn subqueries(&mut self, e: Expr) -> SqlResult<Expr> {
        let mut any = false;
        e.walk(&mut |x| any |= matches!(x, Expr::Subquery { .. }));
        if !any {
            return Ok(e);
        }
        let mut fold = |x| {
            Ok(match x {
                Expr::Subquery { id, names, plan, kind, correlated } => {
                    // EXISTS reads no column, but only a simple subquery is planned without them.
                    let (plan, live) = match kind {
                        SubqueryKind::Exists { .. } => {
                            let (plan, simple) = simplify_bound_exists(*plan);
                            (plan, simple.then(BTreeSet::new))
                        }
                        _ => (*plan, None),
                    };
                    let plan = Box::new(self.inside(|f| f.rel(plan, live))?);
                    Expr::Subquery { id, names, plan, kind, correlated }
                }
                x => x,
            })
        };
        e.transform(&mut fold)
    }

    /// [`calls_any_volatile`] of an expression of this statement.
    fn calls_any_volatile(&self, e: &Expr) -> bool {
        calls_any_volatile(self.ctx.txn.catalog(), e)
    }

    /// [`has_volatile`] of a relation of this statement.
    fn has_volatile(&self, rel: &Rel) -> bool {
        has_volatile(self.ctx.txn.catalog(), rel)
    }

    /// Whether `e` calls a volatile function or returns a set: it is computed even if nothing reads it.
    fn is_volatile(&self, e: &Expr) -> bool {
        let mut volatile = false;
        e.walk(&mut |x| {
            volatile |= matches!(x, Expr::SrfCall { .. } | Expr::AggCall(_) | Expr::WindowCall(_));
        });
        volatile || self.calls_any_volatile(e)
    }

    /// Whether calling `func` on these constants has one answer whatever the settings and the time.
    fn is_immutable(&self, func: &Func, args: &[Expr]) -> bool {
        let mut values = args.iter().filter_map(constant);
        // `timestamptz + interval` depends on the time zone.
        let zoned = matches!(func.name, "+" | "-") && values.any(|v| matches!(v, Value::Timestamptz(_)));
        !zoned && crate::funcs::is_immutable(func)
    }

    /// The value of `e`, whose parts are all constants. What pgmem cannot compute is left for a row
    /// to need it.
    fn evaluate(&self, e: Expr) -> SqlResult<Expr> {
        match eval(&e, &[], self.ctx) {
            Ok(v) => Ok(Expr::Const(v)),
            Err(err) if matches!(err.code, code::FEATURE_NOT_SUPPORTED | code::INTERNAL_ERROR) => Ok(e),
            Err(err) => Err(err),
        }
    }

    /// `e`, evaluated if all of `parts` are constants.
    fn generic(&self, e: Expr, all_constant: bool) -> SqlResult<Expr> {
        if all_constant { self.evaluate(e) } else { Ok(e) }
    }

    fn simple(&self, e: Expr) -> SqlResult<Box<Expr>> {
        self.simplify(e).map(Box::new)
    }

    fn simples(&self, exprs: Vec<Expr>) -> SqlResult<Vec<Expr>> {
        exprs.into_iter().map(|e| self.simplify(e)).collect()
    }

    /// Whether the planner converts the elements of a constant array with `element`: it only calls immutable
    /// functions. An enum's input and output are not, and a domain's checks wait for the row.
    fn is_fixed_conversion(&self, element: &Expr) -> bool {
        let mut fixed = true;
        element.walk(&mut |e| {
            fixed &= match e {
                Expr::Const(_) | Expr::Element => true,
                Expr::ArrayCoerce(_) => true,
                Expr::Call { func, args } if func.name == USER_FUNCTION => user_volatility(self.ctx.txn.catalog(), args) == 'i',
                _ => false,
            };
        });
        fixed
    }

    /// `eval_const_expressions`, without the plans of subqueries.
    fn simplify(&self, e: Expr) -> SqlResult<Expr> {
        pgmem_types::stack::check()?;
        Ok(match e {
            Expr::Const(_) | Expr::Col(_) | Expr::Element | Expr::Grouping { .. } => e,
            Expr::Outer { depth, idx } => {
                let rows = self.rows.borrow();
                let row = rows.len().checked_sub(depth + 1).and_then(|level| rows.get(level));
                row.and_then(|r| r.get(idx).cloned().flatten()).map_or(e, Expr::Const)
            }
            Expr::Param(i) => match &self.params {
                None => self.ctx.params.get(i).cloned(),
                Some(known) => known.get(i).cloned().flatten(),
            }
            .map_or(e, Expr::Const),
            Expr::Call { func, args } => {
                let args = self.simples(args)?;
                if func.name == USER_FUNCTION {
                    return self.user_call(func, args);
                }
                if func.strict && args.iter().any(is_null) {
                    return Ok(Expr::null());
                }
                let fixed = args.iter().all(|a| constant(a).is_some()) && self.is_immutable(&func, &args);
                self.generic(Expr::Call { func, args }, fixed)?
            }
            Expr::Cast { expr, to, typmod, explicit, total } => {
                let expr = self.simple(*expr)?;
                if is_null(&expr) {
                    return Ok(Expr::null());
                }
                let marked = self.stored && matches!(to.element().unwrap_or(&to), Type::Reg(kind) if crate::reg::is_marked(*kind));
                // Whether a stored expression is immutable depends on it, so no guess at the type will do.
                let unclear = self.stored && constant(&expr).is_some_and(hides_element_type);
                let fixed =
                    !marked && !unclear && constant(&expr).is_some_and(|v| crate::catalog_views::cast_immutable(&source_type(v, &to), &to));
                self.generic(Expr::Cast { expr, to, typmod, explicit, total }, fixed)?
            }
            Expr::And(items) => self.junction(items, true)?,
            Expr::Or(items) => self.junction(items, false)?,
            Expr::Not(e) => {
                let e = self.simple(*e)?;
                let fixed = constant(&e).is_some();
                self.generic(Expr::Not(e), fixed)?
            }
            Expr::IsNull { expr, negated } => {
                let expr = self.simple(*expr)?;
                let fixed = constant(&expr).is_some();
                self.generic(Expr::IsNull { expr, negated }, fixed)?
            }
            Expr::IsDistinct { left, right, negated } => {
                let (left, right) = (self.simple(*left)?, self.simple(*right)?);
                let fixed = constant(&left).is_some() && constant(&right).is_some();
                self.generic(Expr::IsDistinct { left, right, negated }, fixed)?
            }
            Expr::NullIf(a, b) => {
                let (a, b) = (self.simple(*a)?, self.simple(*b)?);
                if is_null(&a) || is_null(&b) {
                    return Ok(*a);
                }
                let fixed = constant(&a).is_some() && constant(&b).is_some();
                self.generic(Expr::NullIf(a, b), fixed)?
            }
            Expr::Case { operand, whens, else_result } => self.case(operand, whens, else_result)?,
            Expr::Coalesce(items) => {
                let mut kept = Vec::with_capacity(items.len());
                for e in items {
                    let e = self.simplify(e)?;
                    if is_null(&e) {
                        continue;
                    }
                    let last = constant(&e).is_some();
                    kept.push(e);
                    if last {
                        break;
                    }
                }
                match kept.len() {
                    0 => Expr::null(),
                    1 => kept.swap_remove(0),
                    _ => Expr::Coalesce(kept),
                }
            }
            Expr::MinMax { args, greatest } => {
                let args = self.simples(args)?;
                let fixed = args.iter().all(|a| constant(a).is_some());
                self.generic(Expr::MinMax { args, greatest }, fixed)?
            }
            Expr::InList { probe, list, cmp, negated } => {
                let probe = self.simple(*probe)?;
                let list = self.simples(list)?;
                if is_null(&probe) || matches!(list.as_slice(), [e] if is_null(e)) {
                    return Ok(Expr::null());
                }
                let fixed = constant(&probe).is_some() && list.iter().all(|e| constant(e).is_some());
                self.generic(Expr::InList { probe, list, cmp, negated }, fixed)?
            }
            Expr::AnyAll { left, array, cmp, all } => {
                let (left, array) = (self.simple(*left)?, self.simple(*array)?);
                let fixed = constant(&left).is_some() && constant(&array).is_some();
                self.generic(Expr::AnyAll { left, array, cmp, all }, fixed)?
            }
            e => self.simplify_rest(e)?,
        })
    }

    /// [`Self::simplify`] for the less usual nodes.
    fn simplify_rest(&self, e: Expr) -> SqlResult<Expr> {
        Ok(match e {
            Expr::Array { items, stacked } => {
                let items = self.simples(items)?;
                let fixed = items.iter().all(|a| constant(a).is_some());
                self.generic(Expr::Array { items, stacked }, fixed)?
            }
            Expr::Subscript { expr, subs, slice } => {
                let expr = self.simple(*expr)?;
                let subs = subs.into_iter().map(|s| s.try_map(&mut |e| self.simplify(e))).collect::<SqlResult<Vec<_>>>()?;
                let bounds = |s: &SubscriptPart| s.lower.iter().chain(&s.upper).all(|e| constant(e).is_some());
                let fixed = constant(&expr).is_some() && subs.iter().all(bounds);
                self.generic(Expr::Subscript { expr, subs, slice }, fixed)?
            }
            Expr::Row { fields, types, type_oid, whole: None } => Expr::Row { fields: self.simples(fields)?, types, type_oid, whole: None },
            Expr::Field { expr, idx } => Expr::Field { expr: self.simple(*expr)?, idx },
            Expr::Store { expr, steps, value } => Expr::Store {
                expr: self.simple(*expr)?,
                steps: steps.into_iter().map(|s: StoreStep| s.try_map(&mut |e| self.simplify(e))).collect::<SqlResult<_>>()?,
                value: self.simple(*value)?,
            },
            // The domain's checks run with the row: its constraints can change (`CoerceToDomain`).
            Expr::CoerceToDomain(mut d) => {
                d.expr = self.simplify(d.expr)?;
                Expr::CoerceToDomain(d)
            }
            Expr::ArrayCoerce(mut a) => {
                a.expr = self.simplify(a.expr)?;
                if is_null(&a.expr) {
                    return Ok(Expr::null());
                }
                a.element = self.simplify(a.element)?;
                let fixed = constant(&a.expr).is_some() && self.is_fixed_conversion(&a.element);
                self.generic(Expr::ArrayCoerce(a), fixed)?
            }
            Expr::JsonDefaults { call, defaults } => Expr::JsonDefaults { call: self.simple(*call)?, defaults: self.simples(defaults)? },
            Expr::SrfCall { srf, args, cols } => Expr::SrfCall { srf, args: self.simples(args)?, cols },
            Expr::Subquery { id, names, plan, kind: SubqueryKind::Quantified { probe, cmp, all }, correlated } => {
                let kind = SubqueryKind::Quantified { probe: self.simple(*probe)?, cmp, all };
                Expr::Subquery { id, names, plan, kind, correlated }
            }
            e => e,
        })
    }

    /// `simplify_and_arguments`, `simplify_or_arguments`: what follows a constant that decides the
    /// result is dropped unseen.
    fn junction(&self, items: Vec<Expr>, and: bool) -> SqlResult<Expr> {
        let mut kept = Vec::with_capacity(items.len());
        let mut null = false;
        for e in items {
            match self.simplify(e)? {
                Expr::Const(Value::Null) => null = true,
                Expr::Const(Value::Bool(b)) if b == and => {}
                e @ Expr::Const(Value::Bool(_)) => return Ok(e),
                e => kept.push(e),
            }
        }
        if null {
            kept.push(Expr::null());
        }
        Ok(match kept.len() {
            0 => Expr::Const(Value::Bool(and)),
            1 => kept.swap_remove(0),
            _ if and => Expr::And(kept),
            _ => Expr::Or(kept),
        })
    }

    fn case(&self, operand: Option<Box<Expr>>, whens: Vec<(Expr, Expr)>, otherwise: Option<Box<Expr>>) -> SqlResult<Expr> {
        let operand = operand.map(|o| self.simple(*o)).transpose()?;
        let mut kept = Vec::with_capacity(whens.len());
        let mut decided = None;
        for (condition, result) in whens {
            let condition = self.simplify(condition)?;
            match constant(&condition) {
                Some(v) if v.is_true() => {
                    decided = Some(self.simplify(result)?);
                    break;
                }
                Some(_) => {}
                None => kept.push((condition, self.simplify(result)?)),
            }
        }
        let otherwise = match decided {
            Some(e) => Some(Box::new(e)),
            None => otherwise.map(|e| self.simple(*e)).transpose()?,
        };
        if kept.is_empty() {
            return Ok(otherwise.map_or_else(Expr::null, |e| *e));
        }
        Ok(Expr::Case { operand, whens: kept, else_result: otherwise })
    }
}

/// The type a constant is converted from: that of the value, but for the arrays and strings whose
/// values do not tell.
fn source_type(v: &Value, to: &Type) -> Type {
    match v {
        // The output function of an array is not immutable, whatever its elements.
        Value::Array(items) | Value::BoundedArray(_, items) if items.is_empty() && to.element().is_some() => to.clone(),
        v => v.natural_type(),
    }
}

/// Whether `v` is an array without an element that tells its type.
fn hides_element_type(v: &Value) -> bool {
    match v {
        Value::Array(items) | Value::BoundedArray(_, items) => items.iter().all(|v| v.is_null() || hides_element_type(v)),
        _ => false,
    }
}
