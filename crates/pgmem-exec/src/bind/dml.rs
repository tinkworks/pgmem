//! INSERT / UPDATE / DELETE planning.

use super::expr::output_name;
use super::select::BoundQuery;
use super::view_row::{self, TargetView, ViewStep};
use super::{Binder, Clause, Ctx, Level, Purpose, Scope, ScopeCol, coerce_assignment};
use crate::plan::{Expr, OutCol, Rel, StoreStep, SubscriptPart};
use crate::stored_names;
use crate::system_domains::domain_def;
use pgmem_catalog::{Catalog, ColumnDef, ConstraintKind, Identity, IndexDef, TableDef};
use pgmem_ir as ir;
use pgmem_types::{ErrorRef, SqlError, SqlResult, Type, code};
use std::borrow::Cow;
use std::collections::BTreeSet;
use std::sync::Arc;

/// A unique index to enforce, with its key expressions bound against the physical row.
#[derive(Clone, Debug)]
pub struct UniqueCheck {
    pub name: String,
    pub columns: Vec<usize>,
    pub labels: Vec<String>,
    /// Expression keys (bound against the physical row), used instead of `columns` when set.
    pub exprs: Vec<Expr>,
    /// The keys that are equal whatever their trailing spaces ([`crate::plan::padded_columns`]).
    pub padded: Vec<usize>,
    pub predicate: Option<Expr>,
    pub nulls_not_distinct: bool,
}

/// An exclusion constraint, bound against the physical row.
#[derive(Clone, Debug)]
pub struct ExclusionCheck {
    pub name: String,
    pub keys: Vec<Expr>,
    /// Each key's operator, applied as `new op existing`.
    pub ops: Vec<crate::plan::Func>,
    pub predicate: Option<Expr>,
    /// Key names for messages.
    pub columns: Vec<String>,
}

/// Row-level rules shared by INSERT and UPDATE.
#[derive(Clone, Debug)]
pub struct RowRules {
    pub table: Arc<TableDef>,
    /// Per physical slot: DEFAULT expression (bound in an empty scope).
    pub defaults: Vec<Option<Expr>>,
    /// Per physical slot: GENERATED ALWAYS AS expression (bound against the physical row).
    pub generated: Vec<Option<Expr>>,
    pub checks: Vec<(String, Expr)>,
    pub uniques: Vec<UniqueCheck>,
    /// The other indexes with expressions or a predicate.
    pub computed: Vec<ComputedIndex>,
    pub exclusions: Vec<ExclusionCheck>,
    /// All of these in the order of their indexes' creation, in which a row goes into them.
    pub indexes: Vec<IndexRule>,
    /// The columns an UPDATE must change for the new version to get an entry in the indexes of `exclusions`
    /// (see [`ComputedIndex::entered_by`]). Empty without any.
    pub excluded_by: Arc<[usize]>,
}

/// An index that a row goes into, by its place in the list of [`RowRules`] that has it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndexRule {
    Unique(usize),
    Computed(usize),
    Exclusion(usize),
}

/// An index that enforces nothing. Storing a row still computes its entry, which can fail.
#[derive(Clone, Debug)]
pub struct ComputedIndex {
    pub exprs: Vec<Expr>,
    pub predicate: Option<Expr>,
    /// The columns an UPDATE must change to get an entry here. If it changes no indexed column of the table,
    /// Postgres adds none (`heap_update`: HOT), and if only BRIN indexes have the changed ones, only to those.
    pub entered_by: Arc<[usize]>,
}

/// The columns that the indexes of a table use, in keys, expressions, predicates and `INCLUDE`.
struct IndexedColumns {
    all: Arc<[usize]>,
    /// Those that an index other than BRIN uses.
    lasting: Arc<[usize]>,
}

impl IndexedColumns {
    /// [`ComputedIndex::entered_by`] of `index`.
    fn entering(&self, index: &IndexDef) -> Arc<[usize]> {
        Arc::clone(if summarizing(index) { &self.all } else { &self.lasting })
    }
}

/// Whether `index` has entries for blocks of rows, not for each row (`amsummarizing`).
fn summarizing(index: &IndexDef) -> bool {
    index.method == "brin"
}

#[derive(Clone, Debug)]
pub enum InsertRows {
    /// `None` marks a DEFAULT keyword.
    Values(Vec<Vec<Option<Expr>>>),
    Query(Rel),
    DefaultValues,
}

#[derive(Clone, Debug)]
pub struct OnConflictPlan {
    /// The arbiter unique indexes (`None` with DO NOTHING means "any unique violation").
    pub arbiters: Option<Vec<UniqueCheck>>,
    /// The error when no index fits the clause, raised once the statement is planned
    /// ([`InsertPlan::check_arbiter`]).
    pub unmatched: Option<SqlError>,
    pub update: Option<DoUpdatePlan>,
}

/// ON CONFLICT DO UPDATE: assignments over (existing row ++ excluded row), `None` meaning
/// DEFAULT, and the optional WHERE filter.
#[derive(Clone, Debug)]
pub struct DoUpdatePlan {
    pub assignments: Vec<(usize, Option<Expr>)>,
    pub filter: Option<Expr>,
    pub policies: super::rls::UpsertPolicies,
    /// The WHERE clauses of the views written through, innermost first, which the existing row must
    /// satisfy: (view name, predicate over that row and its system columns).
    pub view_filters: Vec<(String, Expr)>,
}

#[derive(Clone, Debug)]
pub struct InsertPlan {
    pub rules: RowRules,
    /// Physical slots targeted by the source columns, in order.
    pub columns: Vec<usize>,
    pub rows: InsertRows,
    pub overriding_system_value: bool,
    pub overriding_user_value: bool,
    pub on_conflict: Option<OnConflictPlan>,
    pub returning: Vec<Expr>,
    pub returning_cols: Vec<OutCol>,
    /// The partitioned table the statement names, when it runs on this partition for it:
    /// RETURNING reads the rows in that one's layout.
    pub returning_root: Option<Arc<TableDef>>,
    /// WITH CHECK OPTION of the view written through: (view name, predicate over the row).
    pub view_checks: Vec<(String, Expr)>,
    /// Row-level security checks of new rows.
    pub rls_checks: Vec<crate::rls::RlsCheck>,
}

impl InsertPlan {
    /// Fails when ON CONFLICT names columns no unique index has, or a constraint without an index. The
    /// planner looks for the index (`infer_arbiter_indexes`), after it has folded the statement's constants.
    pub fn check_arbiter(&self) -> SqlResult<()> {
        match self.on_conflict.as_ref().and_then(|oc| oc.unmatched.as_ref()) {
            Some(e) => Err(e.clone()),
            None => Ok(()),
        }
    }
}

#[derive(Clone, Debug)]
pub struct UpdatePlan {
    pub rules: RowRules,
    /// Assignments over (target row ++ FROM row); `None` is `SET col = DEFAULT`.
    pub assignments: Vec<(usize, Option<Expr>)>,
    pub from: Option<(Rel, usize)>,
    pub filter: Option<Expr>,
    pub returning: Vec<Expr>,
    pub returning_cols: Vec<OutCol>,
    /// The partitioned table the statement names, when it runs on this partition for it:
    /// RETURNING reads the rows in that one's layout.
    pub returning_root: Option<Arc<TableDef>>,
    pub view_checks: Vec<(String, Expr)>,
    /// Row-level security checks of new rows.
    pub rls_checks: Vec<crate::rls::RlsCheck>,
    /// The statement reads the target's columns.
    pub reads: bool,
}

#[derive(Clone, Debug)]
pub struct DeletePlan {
    pub table: Arc<TableDef>,
    pub using: Option<(Rel, usize)>,
    pub filter: Option<Expr>,
    pub returning: Vec<Expr>,
    pub returning_cols: Vec<OutCol>,
    /// The partitioned table the statement names, when it runs on this partition for it:
    /// RETURNING reads the rows in that one's layout.
    pub returning_root: Option<Arc<TableDef>>,
}

/// [`physical_scope`] followed by the system columns: the row UPDATE / DELETE filters and
/// RETURNING see.
pub fn target_scope(table: &TableDef, qualifier: &str) -> Scope {
    let mut cols = physical_scope(table, qualifier).cols;
    cols.extend(super::system_scope_cols(qualifier).into_iter().map(|mut c| {
        c.perm = Some((table.oid, c.attnum));
        c
    }));
    Scope::from_cols(cols)
}

/// The scope of a table's physical row (dropped columns occupy unaddressable slots).
pub fn physical_scope(table: &TableDef, qualifier: &str) -> Scope {
    let cols = table
        .columns
        .iter()
        .enumerate()
        .map(|(i, c)| {
            let mut sc = ScopeCol::new(Some(qualifier.to_owned()), c.name.clone(), c.ty.clone());
            sc.dropped = c.dropped;
            sc.table_oid = table.oid;
            sc.attnum = i16::try_from(i + 1).unwrap_or(i16::MAX);
            sc.typmod = c.typmod;
            sc.doubt = super::describe::Described::stored(c).doubt;
            sc.collation = c.collation;
            sc.perm = Some((table.oid, sc.attnum));
            if c.generated_kind == pgmem_ir::GeneratedKind::Virtual {
                sc.generated.clone_from(&c.generated);
            }
            sc
        })
        .collect();
    Scope::from_cols(cols)
}

/// A DML target that is an automatically updatable view: the base table and the view's
/// restrictions.
struct ViewTarget {
    view: Arc<pgmem_catalog::ViewDef>,
    u: crate::views::Updatable,
    /// The base table, also when only a child of it is written.
    root: Arc<TableDef>,
}

/// A view that an INSERT goes through, and per column of it the slot of the target that it is, if any.
pub(super) struct ViewColumns {
    pub view: Arc<pgmem_catalog::ViewDef>,
    pub slots: Vec<Option<usize>>,
    /// Per column: it is a column of the view below.
    pub from_view: Vec<bool>,
}

/// The error for writing (`verb`) `column` of `view`, which computes it.
fn not_a_base_column(verb: &str, column: &str, view: &pgmem_catalog::ViewDef) -> SqlError {
    SqlError::feature_not_supported(format!("cannot {verb} column \"{column}\" of view \"{}\"", view.name))
        .with_detail("View columns that are not columns of their base relation are not updatable.")
}

/// A statement bound on the base table of the view it names.
struct Through<T> {
    plan: T,
    /// The WHERE clauses of the views, and those of them that new rows must satisfy, over the base
    /// table's row and its system columns.
    filters: Vec<(String, Expr)>,
    checks: Vec<(String, Expr)>,
}

/// Postgres' error for a write (`verb`: insert / update / delete) to a view that cannot take it.
fn not_updatable(view: &pgmem_catalog::ViewDef, verb: &str, reason: &str) -> SqlError {
    let (what, gerund, cmd) = match verb {
        "insert" => ("insert into", "inserting into", "INSERT"),
        "update" => ("update", "updating", "UPDATE"),
        _ => ("delete from", "deleting from", "DELETE"),
    };
    SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot {what} view \"{}\"", view.name)).with_detail(reason).with_hint(
        format!("To enable {gerund} the view, provide an INSTEAD OF {cmd} trigger or an unconditional ON {cmd} DO INSTEAD rule."),
    )
}

/// The view `name` names, when it does: resolved for writing (`verb`: insert / update /
/// delete), or Postgres' error for a view that is not automatically updatable.
fn view_target(b: &Binder, name: &ir::ObjectName, verb: &str) -> SqlResult<Option<ViewTarget>> {
    let Some(pgmem_catalog::Relation::View(v)) = b.catalog.find_relation(name)? else { return Ok(None) };
    let as_table = match b.purpose.get() {
        // What takes the statement over ran before it was bound.
        Purpose::Run => false,
        Purpose::Create => {
            let event = match verb {
                "insert" => ir::RuleEvent::Insert,
                "update" => ir::RuleEvent::Update,
                _ => ir::RuleEvent::Delete,
            };
            crate::rules::takes_over(b.catalog, pgmem_catalog::Relation::View(Arc::clone(&v)), event)
        }
        Purpose::Read => true,
    };
    if as_table {
        return Ok(None);
    }
    b.lock(v.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    match crate::views::resolve(b.catalog, &v)? {
        Ok(u) => {
            let root = lookup_table(b, &u.base)?;
            Ok(Some(ViewTarget { view: v, u, root }))
        }
        Err(reason) => Err(not_updatable(&v, verb, reason)),
    }
}

impl ViewTarget {
    /// Writes to `child` alone, one of the base table's inheritance tree, when given.
    fn write_to(&mut self, child: Option<&TableDef>) {
        if let Some(child) = child {
            self.u.base = crate::partition::leaf_name(child);
            self.u.only = true;
        }
    }

    /// The base table as the target of the statement that names the view as `name`.
    fn base_target(&self, b: &Binder, name: &ir::ObjectName) -> SqlResult<ir::ObjectName> {
        Ok(stored_names::through_view(name, &self.view, &self.u.columns, &*lookup_table(b, &self.u.base)?))
    }

    /// Binds `f` (`verb` on the base table, for the statement that names the view as `name`) with the
    /// view's columns as the target's.
    fn bind_through<T>(&self, b: &Binder, name: &ir::ObjectName, verb: &str, f: impl FnOnce() -> SqlResult<T>) -> SqlResult<Through<T>> {
        let base = lookup_table(b, &self.u.base)?;
        let attnums = base
            .columns
            .iter()
            .map(|c| {
                let shown = self.u.columns.iter().position(|(_, bc)| bc.as_deref() == Some(c.name.as_str()));
                shown.map_or(0, |j| i16::try_from(j + 1).unwrap_or(i16::MAX))
            })
            .collect();
        // Before the relations that the view's own subqueries read.
        b.lock(base.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
        let mut steps = vec![ViewStep { view: &self.view, checked: self.u.checked }];
        steps.extend(self.u.below.iter().map(|(view, checked)| ViewStep { view, checked: *checked }));
        let row = view_row::bind(b, &steps, &self.root, &base)?
            .ok_or_else(|| not_updatable(&self.view, verb, "Views that return set-returning functions are not automatically updatable."))?;
        let target = TargetView { base: base.oid, view: self.view.oid, attnums, cols: TargetView::shown(row.cols, name) };
        let plan = b.as_view_owner(&self.view, || b.with_target_view(target, f))?;
        let checks = row.filters.iter().filter(|(_, _, checked)| *checked).map(|(view, e, _)| (view.clone(), e.clone())).collect();
        Ok(Through { plan, filters: row.filters.into_iter().map(|(view, e, _)| (view, e)).collect(), checks })
    }

    /// Notes that the statement uses the view's columns `names`, for privilege `p`.
    fn note_named<'n>(&self, b: &Binder, names: impl IntoIterator<Item = &'n String>, p: char) {
        for name in names {
            if let Some(i) = self.u.columns.iter().position(|(n, _)| n == name) {
                b.note_use(self.view.oid, i16::try_from(i + 1).unwrap_or(i16::MAX), p);
            }
        }
    }

    /// The base column a view column writes (Postgres' error for a computed one).
    fn base_column(&self, column: &str, verb: &str) -> SqlResult<String> {
        match self.u.columns.iter().find(|(n, _)| n == column) {
            Some((_, Some(base))) => Ok(base.clone()),
            Some((_, None)) => Err(not_a_base_column(verb, column, &self.view)),
            None => Err(SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", self.view.name))),
        }
    }

    /// The views down to the base table `base`, outermost first.
    fn levels(&self, b: &Binder, base: &TableDef) -> SqlResult<Vec<ViewColumns>> {
        let slots = |columns: &crate::views::Columns| {
            let slot = |name: &String| base.live_columns().find(|(_, c)| c.name == *name).map(|(i, _)| i);
            columns.iter().map(|(_, from)| from.as_ref().and_then(slot)).collect()
        };
        let mut out =
            vec![ViewColumns { view: Arc::clone(&self.view), slots: slots(&self.u.columns), from_view: self.u.from_view.clone() }];
        for (view, _) in &self.u.below {
            let below = crate::views::resolve(b.catalog, view)?.map_err(|reason| not_updatable(view, "insert", reason))?;
            out.push(ViewColumns { view: Arc::clone(view), slots: slots(&below.columns), from_view: below.from_view });
        }
        Ok(out)
    }

    /// Makes a SET list name the base table's columns.
    fn assign_to_base(&self, b: &Binder, assignments: &mut [ir::Assignment]) -> SqlResult<()> {
        self.note_named(b, assignments.iter().flat_map(|a| &a.columns).filter_map(|path| path.first()), 'w');
        // Two columns of the view can be one of the table: that is reported as the table's column.
        let mut whole: Vec<String> = Vec::new();
        for a in assignments {
            let in_part = matches!(&a.value, ir::Expr::Function(f) if f.name.base() == ir::STORE_FUNCTION);
            for path in &mut a.columns {
                let is_whole = path.len() == 1 && !in_part;
                let Some(column) = path.first_mut() else { continue };
                let base = self.base_column(column, "update")?;
                if is_whole && whole.contains(column) {
                    return Err(SqlError::syntax(format!("multiple assignments to same column \"{column}\"")));
                }
                let named = std::mem::replace(column, base);
                if is_whole {
                    whole.push(named);
                }
            }
        }
        Ok(())
    }

    /// [`Self::insert_columns`] of an INSERT without a column list whose rows have `width` values.
    fn leading_columns(&self, b: &Binder, width: usize) -> SqlResult<Vec<String>> {
        // Postgres counts them before it looks at what the view's columns are.
        if width > self.u.columns.len() {
            return Err(SqlError::syntax("INSERT has more expressions than target columns"));
        }
        let names: Vec<String> = self.u.columns.iter().take(width).map(|(n, _)| n.clone()).collect();
        self.insert_columns(b, &names)
    }

    /// The base table's columns that an INSERT into the view's columns `names` writes.
    fn insert_columns(&self, b: &Binder, names: &[String]) -> SqlResult<Vec<String>> {
        self.note_named(b, names, 'a');
        let mut columns: Vec<String> = Vec::with_capacity(names.len());
        for (n, name) in names.iter().enumerate() {
            let base = self.base_column(name, "insert into")?;
            let earlier = names[..n].iter().filter(|e| *e == name).count();
            if earlier > 0 {
                return Err(specified_twice(name, earlier));
            }
            if columns.contains(&base) {
                return Err(SqlError::syntax(format!("multiple assignments to same column \"{base}\"")));
            }
            columns.push(base);
        }
        Ok(columns)
    }
}

/// The table that a statement writes through the view `name`, called as the conditions of the statement call
/// its columns: the names of the view's.
pub(crate) fn written_through(b: &Binder, name: &ir::ObjectName, verb: &str) -> SqlResult<ir::ObjectName> {
    match view_target(b, name, verb)? {
        Some(vt) => vt.base_target(b, name),
        None => Ok(name.clone()),
    }
}

/// The conditions that a new row of `leaf` must satisfy when an UPDATE through the view `name` of its partitioned
/// table moves it there.
pub(crate) fn moved_row_checks(b: &Binder, name: &ir::ObjectName, leaf: &TableDef) -> SqlResult<Vec<(String, Expr)>> {
    let Some(mut vt) = view_target(b, name, "update")? else { return Ok(Vec::new()) };
    vt.write_to(Some(leaf));
    Ok(vt.bind_through(b, name, "update", || Ok(()))?.checks)
}

/// The error for column `name` of an INSERT's list, which comes after `earlier` others of that name.
fn specified_twice(name: &str, earlier: usize) -> SqlError {
    // Postgres points at the repeat.
    SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{name}\" specified more than once"))
        .about(ErrorRef::Nth(Box::new(ErrorRef::Target(name.to_owned())), earlier))
}

/// Refuses `WHERE CURRENT OF cursor`, the condition `selection`, for a target `name` that is a view.
pub(crate) fn check_current_of(catalog: &pgmem_catalog::Catalog, name: &ir::ObjectName, selection: Option<&ir::Expr>) -> SqlResult<()> {
    let current_of = matches!(selection, Some(ir::Expr::Function(f)) if f.name.base() == pgmem_parse::CURRENT_OF_FN);
    if current_of && matches!(catalog.find_relation(name)?, Some(pgmem_catalog::Relation::View(_))) {
        return Err(SqlError::feature_not_supported("WHERE CURRENT OF on a view is not implemented"));
    }
    Ok(())
}

/// ANDs the view's restrictions into a DML filter.
fn and_filters(filter: Option<Expr>, extra: Vec<(String, Expr)>) -> Option<Expr> {
    let mut all: Vec<Expr> = filter.into_iter().collect();
    all.extend(extra.into_iter().map(|(_, e)| e));
    match all.len() {
        0 => None,
        1 => all.pop(),
        _ => Some(Expr::And(all)),
    }
}

pub(crate) fn lookup_table(b: &Binder, name: &ir::ObjectName) -> SqlResult<Arc<TableDef>> {
    let base = name.base();
    match b.catalog.find_relation(name)? {
        // One that `view_target` left as the target.
        Some(pgmem_catalog::Relation::View(v)) if b.purpose.get() != Purpose::Run => Ok(Arc::new(super::merge_view::view_table(&v))),
        Some(pgmem_catalog::Relation::Table(t)) if t.matview.is_some() && b.purpose.get() == Purpose::Run => {
            Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot change materialized view \"{base}\"")))
        }
        Some(pgmem_catalog::Relation::Table(t)) => Ok(t),
        Some(pgmem_catalog::Relation::View(_)) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot modify view \"{base}\""))
            .with_detail("Views that do not select from a single table or view are not automatically updatable.")),
        Some(other) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot modify {} \"{base}\"", other.kind_name()))),
        None => Err(b.catalog.missing_relation(name).about(ErrorRef::Relation(name.0.join(".")))),
    }
}

impl Binder<'_> {
    /// [`target_scope`] of `table` in a statement with target `name`, which is `named`: that table, or one
    /// it is a partition of. A view, which is the target itself only in a function body being created or
    /// read, shows no system columns.
    fn statement_scope(&self, name: &ir::ObjectName, named: &TableDef, table: &TableDef, qualifier: &str) -> Scope {
        let is_view = || matches!(self.catalog.relation_by_oid(table.oid), Some(pgmem_catalog::Relation::View(_)));
        let scope = if self.purpose.get() != Purpose::Run && is_view() {
            super::merge_view::shown_scope(table, qualifier)
        } else {
            target_scope(table, qualifier)
        };
        self.target_cols(stored_names::name_target(scope, name, named, table))
    }

    /// Binds the expression-valued rules of a table: defaults, generated columns, CHECKs and
    /// unique indexes.
    pub fn bind_row_rules(&self, table: &Arc<TableDef>) -> SqlResult<RowRules> {
        // Defaults, generated columns and constraints read no privileges of the role.
        self.quietly(|| self.bind_row_rules_inner(table))
    }

    fn bind_row_rules_inner(&self, table: &Arc<TableDef>) -> SqlResult<RowRules> {
        let empty = Level::new(Scope::default());
        let empty_ctx = Ctx::new(&empty).with_clause(Clause::Default);
        let row_level = Level::new(physical_scope(table, &table.name));
        let row_ctx = Ctx::new(&row_level).with_clause(Clause::Check);
        let mut defaults = Vec::with_capacity(table.columns.len());
        let mut generated = Vec::with_capacity(table.columns.len());
        self.deferring_conversions(|| {
            for c in &table.columns {
                defaults.push(match &c.default {
                    Some(d) if !c.dropped => {
                        let (e, t) = self.bind_expr(d, &empty_ctx)?;
                        Some(coerce_assignment(self, e, &t, &c.ty, c.typmod, &c.name)?)
                    }
                    None if !c.dropped && c.identity.is_none() && c.generated.is_none() && c.ty.is_domain() => {
                        self.domain_default(&c.ty, c.typmod, &c.name, &empty_ctx)?
                    }
                    _ => None,
                });
                generated.push(match &c.generated {
                    Some(g) if !c.dropped => {
                        let (e, t) = self.bind_expr(g, &row_ctx)?;
                        Some(crate::fold::stored(coerce_assignment(self, e, &t, &c.ty, c.typmod, &c.name)?))
                    }
                    _ => None,
                });
            }
            Ok::<_, SqlError>(())
        })?;
        let mut checks = Vec::new();
        for con in &table.constraints {
            if let ConstraintKind::Check { expr } = &con.kind {
                checks.push((con.name.clone(), crate::fold::stored(self.bind_predicate(expr, "CHECK", &row_ctx)?)));
            }
        }
        // `CheckNNConstraintFetch` sorts them by name, so the first failing one by name is reported.
        checks.sort_by(|(a, _), (b, _)| a.cmp(b));
        let mut uniques = Vec::new();
        let mut computed = Vec::new();
        let mut indexes = Vec::new();
        let excluding: Vec<&str> =
            table.constraints.iter().filter(|c| matches!(c.kind, ConstraintKind::Exclude { .. })).map(|c| c.name.as_str()).collect();
        let mut indexed = None;
        // An index that is not ready is not maintained, so it enforces nothing.
        for idx in table.indexes.iter().filter(|i| i.ready) {
            // An exclusion constraint computes the entries of its own index.
            let exclusion = excluding.iter().position(|name| *name == idx.name).map(IndexRule::Exclusion);
            if !idx.unique && (idx.exprs.is_empty() && idx.predicate.is_none() || exclusion.is_some()) {
                indexes.extend(exclusion);
                continue;
            }
            let bound = idx.exprs.iter().map(|e| self.bind_expr(e, &row_ctx)).collect::<SqlResult<Vec<_>>>()?;
            let padded = if bound.is_empty() {
                crate::plan::padded_columns(idx.columns.iter().map(|c| &table.columns[*c].ty))
            } else {
                crate::plan::padded_columns(bound.iter().map(|(_, t)| t))
            };
            let exprs: Vec<Expr> = bound.into_iter().map(|(e, _)| crate::fold::stored(e)).collect();
            let predicate = idx.predicate.as_ref().map(|p| self.bind_predicate(p, "WHERE", &row_ctx)).transpose()?.map(crate::fold::stored);
            if !idx.unique {
                let indexed = match &indexed {
                    Some(found) => found,
                    None => indexed.insert(self.indexed_columns(table, &row_ctx)?),
                };
                indexes.push(IndexRule::Computed(computed.len()));
                computed.push(ComputedIndex { exprs, predicate, entered_by: indexed.entering(idx) });
                continue;
            }
            indexes.push(IndexRule::Unique(uniques.len()));
            indexes.extend(exclusion);
            uniques.push(UniqueCheck {
                name: idx.name.clone(),
                columns: idx.columns.clone(),
                labels: (0..idx.key_count())
                    .map(|k| {
                        let text = crate::deparse::deparse_index_column(self.catalog, table, idx, k + 1)?;
                        Ok(if text.starts_with("((") && text.ends_with("))") { text[1..text.len() - 1].to_owned() } else { text })
                    })
                    .collect::<SqlResult<Vec<_>>>()?,
                exprs,
                padded,
                predicate,
                nulls_not_distinct: idx.nulls_not_distinct,
            });
        }
        let mut exclusions = Vec::new();
        for con in &table.constraints {
            let ConstraintKind::Exclude { elements, predicate, .. } = &con.kind else { continue };
            let mut keys = Vec::new();
            let mut ops = Vec::new();
            let mut columns = Vec::new();
            for (e, op) in elements {
                let (k, t) = self.bind_expr(e, &row_ctx)?;
                ops.push(crate::funcs::resolve_binary(op, &t, &t)?.func);
                keys.push(k);
                columns.push(match e {
                    ir::Expr::Column(p) => p.last().cloned().unwrap_or_default(),
                    other => super::like_key_name(other),
                });
            }
            let predicate = predicate.as_ref().map(|p| self.bind_predicate(p, "WHERE", &row_ctx)).transpose()?;
            exclusions.push(ExclusionCheck { name: con.name.clone(), keys, ops, predicate, columns });
        }
        // One without an index of its name is enforced all the same, after the others.
        for i in 0..exclusions.len() {
            if !indexes.iter().any(|x| matches!(x, IndexRule::Exclusion(at) if *at == i)) {
                indexes.push(IndexRule::Exclusion(i));
            }
        }
        let excluded_by = match indexed {
            _ if exclusions.is_empty() => Arc::default(),
            Some(found) => found.lasting,
            None => self.indexed_columns(table, &row_ctx)?.lasting,
        };
        Ok(RowRules { table: Arc::clone(table), defaults, generated, checks, uniques, computed, exclusions, indexes, excluded_by })
    }

    /// The columns that the indexes of `table` use.
    fn indexed_columns(&self, table: &TableDef, row_ctx: &Ctx) -> SqlResult<IndexedColumns> {
        let (mut all, mut lasting) = (BTreeSet::new(), BTreeSet::new());
        for i in &table.indexes {
            let mut slots = BTreeSet::new();
            slots.extend(i.columns.iter().chain(&i.include));
            // As they are stored: folding could drop a column.
            let keys = i.exprs.iter().map(|e| Ok(self.bind_expr(e, row_ctx)?.0));
            for e in keys.chain(i.predicate.iter().map(|p| self.bind_predicate(p, "WHERE", row_ctx))) {
                e?.walk(&mut |x| {
                    if let Expr::Col(slot) = x {
                        slots.insert(*slot);
                    }
                });
            }
            if !summarizing(i) {
                lasting.extend(&slots);
            }
            all.extend(slots);
        }
        Ok(IndexedColumns { all: all.into_iter().collect(), lasting: lasting.into_iter().collect() })
    }

    /// The default of a column without its own DEFAULT whose type is a domain: the domain's, else NULL
    /// coerced to the domain (so its NOT NULL and CHECK constraints apply), else none.
    fn domain_default(&self, ty: &Type, typmod: i32, column: &str, ctx: &Ctx) -> SqlResult<Option<Expr>> {
        let (default, constrained) = self.declared_default(ty);
        if let Some(d) = default {
            let (e, t) = self.bind_expr(&d, ctx)?;
            return Ok(Some(coerce_assignment(self, e, &t, ty, typmod, column)?));
        }
        if !constrained {
            return Ok(None);
        }
        Ok(Some(coerce_assignment(self, Expr::null(), &Type::Unknown, ty, typmod, column)?))
    }

    /// The DEFAULT of `ty` when it is a domain, and whether that or a domain it is based on has constraints. The
    /// default of a base domain doesn't count: `CREATE DOMAIN` copied it, and either may have changed since.
    fn declared_default(&self, ty: &Type) -> (Option<ir::Expr>, bool) {
        let mut cur = ty.clone();
        let mut own = None;
        let mut constrained = false;
        while let Type::Domain(oid) = cur {
            let Some(def) = domain_def(self.catalog, oid).filter(|t| t.oid == oid) else { break };
            let pgmem_catalog::TypeDefKind::Domain { base, not_null, default, checks, .. } = &def.kind else { break };
            if cur == *ty {
                own.clone_from(default);
            }
            constrained |= not_null.is_some() || !checks.is_empty();
            cur = base.clone();
        }
        (own, constrained)
    }

    /// Makes an INSERT (`verb`: insert into / merge into) through the views `levels`, outermost first, use the
    /// default of a column's type before the table's own, which `rules` have. Each view gives the columns it
    /// shows, whether or not the statement or the view above names them (`rewriteTargetListIU` runs on every
    /// view before the table), so one that cannot be written fails.
    pub(super) fn default_through_views(&self, rules: &mut RowRules, levels: &[ViewColumns], verb: &str) -> SqlResult<()> {
        // A statement that is only stored is not rewritten.
        if self.rule_action.get() {
            return Ok(());
        }
        // The outermost view that computes one refuses it. One that a view below computes is that view's to refuse.
        for level in levels {
            let computed = |(i, (ty, _)): &(usize, &(Type, i32))| {
                level.slots.get(*i).is_none_or(Option::is_none)
                    && !level.from_view.get(*i).is_some_and(|below| *below)
                    && self.declared_default(ty).0.is_some()
            };
            if let Some((i, _)) = level.view.column_types.iter().enumerate().find(computed) {
                let column = level.view.columns.get(i).map_or("", String::as_str);
                return Err(not_a_base_column(verb, column, &level.view));
            }
        }
        let table = Arc::clone(&rules.table);
        let mut filled = Vec::new();
        for level in levels {
            let shown: Vec<usize> = level.slots.iter().copied().flatten().collect();
            for (n, &slot) in shown.iter().enumerate() {
                let col = &table.columns[slot];
                if self.declared_default(&col.ty).0.is_none() {
                    continue;
                }
                if shown[..n].contains(&slot) {
                    return Err(SqlError::syntax(format!("multiple assignments to same column \"{}\"", col.name)));
                }
                if !filled.contains(&slot) {
                    filled.push(slot);
                }
            }
        }
        // To the table, the view's default is a value.
        check_inserted(self, &table, filled.iter().copied(), true)?;
        for slot in filled {
            rules.defaults[slot] = Some(self.view_default(&table.columns[slot])?);
        }
        Ok(())
    }

    /// What `DEFAULT` gives the column of a view that shows `col`: the default of its type, or
    /// NULL. The table's own default is not the view's (`rewriteTargetListIU` runs on the view first).
    pub(crate) fn view_default(&self, col: &ColumnDef) -> SqlResult<Expr> {
        let empty = Level::new(Scope::default());
        let ctx = Ctx::new(&empty).with_clause(Clause::Default);
        let of_type = self.quietly(|| self.deferring_conversions(|| self.domain_default(&col.ty, col.typmod, &col.name, &ctx)))?;
        Ok(of_type.unwrap_or_else(Expr::null))
    }

    /// Binds RETURNING over the statement's row followed by the old and the new version of
    /// the target row, each with its system columns (Postgres 18's `old.col` / `new.col`, renamed by
    /// `RETURNING WITH (OLD AS o, NEW AS n)`), as the executor evaluates it.
    pub(crate) fn bind_returning(&self, items: &[ir::SelectItem], ctx: &Ctx, table: &TableDef) -> SqlResult<(Vec<Expr>, Vec<OutCol>)> {
        let (aliases, items) = returning_aliases(items);
        if items.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let current = &ctx.current().scope;
        // The statement's row, and after it the columns of the view it names, which stand for expressions.
        let (row, shown) = current.cols.split_at(current.row_width());
        let mut cols = row.to_vec();
        let is_view = matches!(self.catalog.relation_by_oid(table.oid), Some(pgmem_catalog::Relation::View(_)));
        // The target's columns come first.
        let names: Vec<String> = current.cols.iter().take(table.columns.len()).map(|c| c.name.clone()).collect();
        for alias in [&aliases.0, &aliases.1] {
            let mut version = physical_scope(table, alias).cols;
            stored_names::name_row(&mut version, &names);
            let system: Vec<ScopeCol> =
                if is_view { super::merge_view::hidden_system_cols(alias).collect() } else { super::system_scope_cols(alias) };
            let through = self.through_view(table);
            cols.extend(self.target_cols(Scope::from_cols(version)).cols.into_iter().chain(system).map(|mut c| {
                c.hidden_unqualified = true;
                c.dropped |= through;
                c
            }));
        }
        let versions = cols.len() - row.len();
        cols.extend(shown.iter().cloned());
        for (n, alias) in [&aliases.0, &aliases.1].into_iter().enumerate() {
            let at = row.len() + n * versions / 2;
            // Its `tableoid` is there when the version is.
            let present = at + versions / 2 - 1;
            for c in shown {
                cols.push(ScopeCol { hidden_unqualified: true, ..c.of_row(alias, |i| i + at, Some(present))? });
            }
        }
        let star = current.star.iter().map(|i| if *i < row.len() { *i } else { i + versions }).collect();
        let level = Level::new(Scope { cols, star });
        let rctx = ctx.nested_same_level(&level).with_clause(Clause::Returning);
        let scope = &level.scope;
        let mut exprs = Vec::new();
        let mut cols = Vec::new();
        for item in items {
            match item {
                ir::SelectItem::Wildcard => {
                    for &i in &scope.star {
                        let c = &scope.cols[i];
                        self.note_read(c);
                        exprs.push(self.column_expr(scope, i, 0)?);
                        cols.push(OutCol::of_scope(c));
                    }
                }
                ir::SelectItem::QualifiedWildcard(q) => {
                    for (e, column) in self.bind_qualified_star(q, scope)? {
                        exprs.push(e);
                        cols.push(column);
                    }
                }
                ir::SelectItem::FieldStar(expr) => {
                    for (fe, name, ty, described) in self.bind_field_star(expr, &rctx)? {
                        exprs.push(fe);
                        let mut col = OutCol::new(name, ty);
                        col.describe(described);
                        cols.push(col);
                    }
                }
                ir::SelectItem::Expr { expr, alias } => {
                    let ((e, t), collation) = self.bind_with_collation(expr, &rctx)?;
                    let described = self.described.get();
                    let t = if t == Type::Unknown { Type::Text } else { t };
                    let mut col = OutCol::new(alias.clone().unwrap_or_else(|| output_name(expr)), t);
                    col.collation = collation.of_output();
                    col.describe(described);
                    exprs.push(e);
                    cols.push(col);
                }
            }
        }
        Ok((exprs, cols))
    }
}

/// RETURNING of an UPDATE or DELETE on `table`, whose scope with FROM / USING is `level`: over the
/// partitioned table `root` instead when the statement names that one.
fn bind_target_returning(
    b: &Binder,
    items: &[ir::SelectItem],
    level: &Level,
    ctx: &Ctx,
    (name, table): (&ir::ObjectName, &TableDef),
    root: Option<&Arc<TableDef>>,
    qualifier: &str,
) -> SqlResult<(Vec<Expr>, Vec<OutCol>)> {
    let Some(root) = root else { return b.bind_returning(items, ctx, table) };
    let own = table.columns.len() + super::SYSTEM_COLUMNS.len();
    let mut scope = b.statement_scope(name, table, root, qualifier);
    let width = scope.width();
    scope.star.extend(level.scope.star.iter().filter(|i| **i >= own).map(|i| i - own + width));
    scope.cols.extend(level.scope.cols[own..].iter().cloned());
    let level = Level::sharing(scope, level);
    b.bind_returning(items, &ctx.nested_same_level(&level), root)
}

/// The index locks `infer_arbiter_indexes` keeps: it opens the table's indexes, in the order of
/// their OIDs, up to that of the constraint the clause names.
fn lock_arbiters(b: &Binder, table: &TableDef, target: &ir::ConflictTarget) -> SqlResult<()> {
    let named = match target {
        ir::ConflictTarget::None => return Ok(()),
        ir::ConflictTarget::Columns { .. } => None,
        ir::ConflictTarget::Constraint(name) => table.indexes.iter().find(|i| i.name == *name).map(|i| i.oid),
    };
    let mut indexes: Vec<_> = table.indexes.iter().map(|i| i.oid).filter(|oid| named.is_none_or(|last| *oid <= last)).collect();
    indexes.sort_unstable();
    indexes.into_iter().try_for_each(|oid| b.lock(oid, crate::lock_levels::ROW_EXCLUSIVE))
}

/// The error for `ON CONFLICT ON CONSTRAINT name` when `relation` has no such constraint. A view has none.
pub(crate) fn undefined_constraint(name: &str, relation: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{name}\" for table \"{relation}\" does not exist"))
}

/// The error when no index of the table fits `target`.
fn no_arbiter(target: &ir::ConflictTarget) -> SqlError {
    match target {
        ir::ConflictTarget::Constraint(_) => {
            SqlError::new(code::WRONG_OBJECT_TYPE, "constraint in ON CONFLICT clause has no associated index")
        }
        ir::ConflictTarget::None | ir::ConflictTarget::Columns { .. } => SqlError::new(
            code::INVALID_COLUMN_REFERENCE,
            "there is no unique or exclusion constraint matching the ON CONFLICT specification",
        ),
    }
}

/// Whether `name` is a constraint of `table` that no index backs: a `CHECK`, foreign key, `NOT NULL`
/// or that of a constraint trigger.
fn is_constraint_without_index(catalog: &Catalog, table: &TableDef, name: &str) -> bool {
    table.constraints.iter().any(|c| c.name == name && !c.is_index_backed())
        || table.live_columns().any(|(_, c)| c.not_null && table.not_null_name(c) == name)
        || catalog.triggers().any(|t| t.table == table.oid && t.constraint != 0 && t.constraint_name == name)
}

/// Finds the unique indexes matching an ON CONFLICT column list (order-insensitive), as
/// Postgres' `infer_arbiter_indexes` does, or that of the constraint it names. None fits when the
/// list is empty ([`no_arbiter`]).
fn arbiters_for(
    b: &Binder,
    ins: &ir::Insert,
    rules: &RowRules,
    table: &Arc<TableDef>,
    row_scope: &Scope,
    target: &ir::ConflictTarget,
    via: Option<(&ViewTarget, &ir::Insert)>,
) -> SqlResult<Option<Vec<UniqueCheck>>> {
    // The table as the statement names it.
    let written = via.map_or(&ins.table, |(_, written)| &written.table);
    match target {
        ir::ConflictTarget::None => Ok(None),
        ir::ConflictTarget::Columns { columns, exprs, selection } => {
            // A partial unique index is only inferred when the ON CONFLICT WHERE clause
            // matches its predicate (Postgres accepts any clause that implies it).
            let row_level = Level::new(row_scope.clone());
            let row_ctx = Ctx::new(&row_level).with_clause(Clause::Check);
            // The index has the functions its constants name as OIDs.
            let as_stored =
                |e: &ir::Expr| crate::stored_exprs::rewrite_over_table(e, table, &crate::enum_labels::RegConstants::new(b.catalog));
            let selection =
                selection.as_ref().map(|s| b.bind_predicate(&as_stored(s), "WHERE", &row_ctx)).transpose()?.map(crate::fold::stored);
            let mut wanted = Vec::new();
            for c in columns {
                let slot = stored_names::listed_slot(&ins.table, table, c);
                wanted.push(slot.ok_or_else(|| {
                    let e = SqlError::undefined_column(&format!("\"{c}\""));
                    super::at_part(e, "conflict target", written)
                })?);
            }
            // The arbiter's columns are read: a view's by the names the statement gives them.
            match via.map(|(vt, written)| (vt, written.on_conflict.as_ref().map(|oc| &oc.target))) {
                Some((vt, Some(ir::ConflictTarget::Columns { columns, .. }))) => vt.note_named(b, columns, 'r'),
                _ => {
                    for &i in &wanted {
                        b.note_target_use(table.oid, i16::try_from(i + 1).unwrap_or(i16::MAX), 'r');
                    }
                }
            }
            wanted.sort_unstable();
            wanted.dedup();
            // With expression elements, the index's key expressions must be the same set.
            let mut keys: Vec<Expr> = wanted.iter().map(|i| Expr::Col(*i)).collect();
            for e in exprs {
                // The collation must exist; Postgres does not ask whether the type takes one.
                let e = match e {
                    ir::Expr::Collate { expr, collation } => {
                        crate::collation::lookup(b.catalog, collation).map_err(|e| super::at_part(e, "conflict target", written))?;
                        expr.as_ref()
                    }
                    e => e,
                };
                let bound = crate::fold::stored(b.bind_expr(&as_stored(e), &row_ctx)?.0);
                if !keys.contains(&bound) {
                    keys.push(bound);
                }
            }
            let same_keys = |u: &UniqueCheck| {
                if u.exprs.is_empty() {
                    let mut cols = u.columns.clone();
                    cols.sort_unstable();
                    exprs.is_empty() && cols == wanted
                } else {
                    u.exprs.len() == keys.len() && u.exprs.iter().all(|e| keys.contains(e))
                }
            };
            // One that is constant true (`WHERE true`, `WHERE 1 < 2`) is implied by any clause, or none.
            let implied = |p: &Expr| matches!(p, Expr::Const(pgmem_types::Value::Bool(true))) || selection.as_ref() == Some(p);
            let matches = |u: &&UniqueCheck| u.predicate.as_ref().is_none_or(implied) && same_keys(u);
            // An insert through a partitioned table infers there: a partition's own indexes, below none
            // of that table's, are no arbiters (`ExecInitPartitionInfo`).
            let root = b.partition_root(table);
            let inherited: Option<Vec<&str>> = root.as_ref().map(|r| {
                let own = |i: &IndexDef| crate::partition_index::below(b.catalog, i.oid, table).map(|x| x.name.as_str());
                r.indexes.iter().filter_map(own).collect()
            });
            let of_root = |u: &&UniqueCheck| inherited.as_ref().is_none_or(|names| names.contains(&u.name.as_str()));
            let found: Vec<UniqueCheck> = rules.uniques.iter().filter(matches).filter(of_root).cloned().collect();
            Ok(Some(found))
        }
        ir::ConflictTarget::Constraint(name) => {
            // A view has no constraints: its table's are not looked at.
            let (relation, uniques) = via.map_or((&table.name, rules.uniques.as_slice()), |(vt, _)| (&vt.view.name, &[]));
            // An index alone is no constraint. For a partition, `leaf_conflict` has found the index
            // below that of the partitioned table's constraint.
            let named = |u: &&UniqueCheck| u.name == *name && (table.index_constraint(name).is_some() || b.partition_root(table).is_some());
            let Some(arbiter) = uniques.iter().find(named).cloned() else {
                return match via {
                    None if is_constraint_without_index(b.catalog, table, name) => Ok(Some(Vec::new())),
                    _ => Err(undefined_constraint(name, relation)),
                };
            };
            // Naming the constraint reads its columns, as listing them does.
            for c in &arbiter.columns {
                b.note_target_use(table.oid, i16::try_from(c + 1).unwrap_or(i16::MAX), 'r');
            }
            Ok(Some(vec![arbiter]))
        }
    }
}

/// `ins` with each `(expr).*` in its `VALUES` written out as the fields of that value, if there is any.
pub(crate) fn expand_insert(b: &Binder, ins: &ir::Insert, ctx: &Ctx) -> SqlResult<Option<ir::Insert>> {
    let ir::InsertSource::Values(rows) = &ins.source else { return Ok(None) };
    if !rows.iter().flatten().any(|e| super::expr::field_star(e).is_some()) {
        return Ok(None);
    }
    let rows = b.expand_rows(rows, ctx)?.into_iter().map(|r| r.into_iter().map(Cow::into_owned).collect()).collect();
    Ok(Some(ir::Insert { source: ir::InsertSource::Values(rows), ..ins.clone() }))
}

/// The first RETURNING item `RETURNING WITH (OLD AS o, NEW AS n)` is parsed into.
const RETURNING_ALIASES: &str = "__pgmem_returning_aliases";

/// What `RETURNING` calls the old and the new row, and its items.
pub(crate) fn returning_aliases(items: &[ir::SelectItem]) -> ((String, String), &[ir::SelectItem]) {
    match items.split_first() {
        Some((ir::SelectItem::Expr { expr: ir::Expr::Function(f), .. }, items)) if f.name.base() == RETURNING_ALIASES => {
            let name = |i: usize| match f.args.get(i) {
                Some(ir::Expr::Literal(ir::Literal::String(s))) => s.clone(),
                _ => String::new(),
            };
            ((name(0), name(1)), items)
        }
        _ => (("old".to_owned(), "new".to_owned()), items),
    }
}

pub fn bind_insert(b: &Binder, ins: &ir::Insert, outer: &Ctx) -> SqlResult<InsertPlan> {
    bind_insert_on(b, ins, outer, None)
}

/// [`bind_insert`] into the partition `leaf` alone, for an INSERT into a view of its partitioned table that
/// has the rows ready: they, and the list of their columns, are the partition's.
pub(crate) fn bind_insert_on(b: &Binder, ins: &ir::Insert, outer: &Ctx, leaf: Option<&TableDef>) -> SqlResult<InsertPlan> {
    let rows = match &ins.source {
        ir::InsertSource::Values(rows) => b.expand_rows(rows, outer)?,
        ir::InsertSource::Query(_) | ir::InsertSource::DefaultValues => Vec::new(),
    };
    crate::transition::check_target(&ins.table)?;
    if let Some(mut vt) = view_target(b, &ins.table, "insert")? {
        vt.write_to(leaf);
        // INSERT through a view: the base table, the view's columns mapped onto it.
        let mut base = ins.clone();
        base.table = vt.base_target(b, &ins.table)?;
        base.alias = Some(ins.alias.clone().unwrap_or_else(|| ins.table.base().to_owned()));
        base.columns = match &ins.source {
            _ if leaf.is_some() => ins.columns.clone(),
            _ if !ins.columns.is_empty() => vt.insert_columns(b, &ins.columns)?,
            ir::InsertSource::Values(_) => {
                let width = rows.first().map_or(0, Vec::len);
                let shown = vt.u.columns.len();
                let at = |e: SqlError| if width > shown { super::at_value(e, &rows, 0, shown) } else { e };
                vt.leading_columns(b, width).map_err(at)?
            }
            // A query's width is known once it is bound; DEFAULT VALUES names no column.
            ir::InsertSource::Query(_) | ir::InsertSource::DefaultValues => Vec::new(),
        };
        if let Some(conflict) = &mut base.on_conflict {
            if let ir::ConflictTarget::Columns { columns, exprs, .. } = &mut conflict.target {
                for c in std::mem::take(columns) {
                    match vt.u.columns.iter().find(|(n, _)| *n == c) {
                        Some((_, Some(base))) => columns.push(base.clone()),
                        // Computed by the view: an index on that expression can match.
                        Some((_, None)) => exprs.push(ir::Expr::Column(vec![c])),
                        None => {
                            let e = SqlError::undefined_column(&format!("\"{c}\""));
                            return Err(super::at_part(e, "conflict target", &ins.table));
                        }
                    }
                }
            }
            if let ir::ConflictAction::Update { assignments, .. } = &mut conflict.action {
                vt.assign_to_base(b, assignments)?;
            }
        }
        let mut bound = vt.bind_through(b, &ins.table, "insert", || bind_table_insert(b, &base, &rows, outer, Some((&vt, ins))))?;
        // The rows for a partition have their defaults.
        if leaf.is_none() {
            let levels = vt.levels(b, &bound.plan.rules.table)?;
            b.default_through_views(&mut bound.plan.rules, &levels, "insert into")?;
        }
        bound.plan.view_checks.append(&mut bound.checks);
        if let Some(up) = bound.plan.on_conflict.as_mut().and_then(|oc| oc.update.as_mut()) {
            up.view_filters = bound.filters;
        }
        return Ok(bound.plan);
    }
    bind_table_insert(b, ins, &rows, outer, None)
}

/// An INSERT into a table, `via` the view that the statement as it was written names. `rows` are those of its
/// `VALUES`, from [`Binder::expand_rows`].
fn bind_table_insert(
    b: &Binder,
    ins: &ir::Insert,
    rows: &[Vec<Cow<ir::Expr>>],
    outer: &Ctx,
    via: Option<(&ViewTarget, &ir::Insert)>,
) -> SqlResult<InsertPlan> {
    let table = lookup_table(b, &ins.table)?;
    b.lock(table.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    let qualifier = ins.alias.clone().unwrap_or_else(|| ins.table.base().to_owned());
    let rules = b.bind_row_rules(&table)?;
    let slot_of = |c: &str| stored_names::listed_slot(&ins.table, &table, c).ok_or_else(|| undefined_target(&table, c));
    let mut columns: Vec<usize> = if ins.columns.is_empty() {
        // Without a column list, the source fills the leading columns (the rest get defaults).
        let n = match &ins.source {
            ir::InsertSource::Values(_) => rows.first().map_or(usize::MAX, Vec::len),
            _ => usize::MAX,
        };
        table.live_columns().map(|(i, _)| i).take(n).collect()
    } else {
        let mut out = Vec::new();
        for (n, c) in ins.columns.iter().enumerate() {
            let idx = slot_of(c)?;
            if out.contains(&idx) {
                return Err(specified_twice(c, ins.columns[..n].iter().filter(|e| *e == c).count()));
            }
            out.push(idx);
        }
        out
    };
    let empty = Level::new(Scope::default());
    let mut vctx = outer.from_item(&[&empty]).with_clause(Clause::Values);
    if let Some(with) = &ins.with {
        let _ = with;
        return Err(super::feature("WITH on INSERT"));
    }
    vctx.ctes = outer.ctes.clone();
    let note_inserted = |columns: &[usize]| {
        for &slot in columns {
            b.note_target_use(table.oid, i16::try_from(slot + 1).unwrap_or(i16::MAX), 'a');
        }
    };
    let rows = match &ins.source {
        ir::InsertSource::DefaultValues => InsertRows::DefaultValues,
        ir::InsertSource::Values(_) => {
            let mut out = Vec::with_capacity(rows.len());
            for (n, row) in rows.iter().enumerate() {
                if n > 0 && row.len() != rows[0].len() {
                    return Err(super::at_value(SqlError::syntax("VALUES lists must all be the same length"), rows, n, 0));
                }
                if row.len() > columns.len() {
                    let e = SqlError::syntax("INSERT has more expressions than target columns");
                    return Err(super::at_value(e, rows, n, columns.len()));
                }
                if row.len() < columns.len() {
                    return Err(missing_expressions(&ins.columns, row.len()));
                }
                // The whole row is bound before a column gives a parameter its type.
                let source = row
                    .iter()
                    .map(|e| if matches!(**e, ir::Expr::Default) { Ok(None) } else { b.bind_expr(e, &vctx).map(Some) })
                    .collect::<SqlResult<Vec<_>>>()?;
                let mut bound = Vec::with_capacity(row.len());
                for ((e, source), &slot) in row.iter().zip(source).zip(&columns) {
                    let col = &table.columns[slot];
                    let Some((x, t)) = source else {
                        bound.push(None);
                        continue;
                    };
                    let cast = coerce_assignment(b, x, &t, &col.ty, col.typmod, &col.name);
                    bound.push(Some(cast.map_err(|err| match &**e {
                        ir::Expr::Param(p) if err.code == code::AMBIGUOUS_PARAMETER => {
                            let before = rows[..n].iter().flatten().chain(&row[..bound.len()]);
                            super::at_param(err, p - 1, before.filter(|x| *x == e).count())
                        }
                        _ => match err.subject() {
                            // The literal itself, which other rows may repeat.
                            Some(ErrorRef::Literal(_)) if matches!(**e, ir::Expr::Literal(_)) => {
                                super::at_value(err.without_position(), rows, n, bound.len())
                            }
                            None if err.code == code::DATATYPE_MISMATCH => super::at_value(err, rows, n, bound.len()),
                            _ => super::at_uncastable(err, e),
                        },
                    })?));
                }
                out.push(bound);
            }
            note_inserted(&columns);
            InsertRows::Values(out)
        }
        ir::InsertSource::Query(q) => {
            let bound = b.bind_query(q, &vctx.with_clause(Clause::InsertSource))?;
            if ins.columns.is_empty() {
                match via {
                    Some((vt, _)) => {
                        let names = vt.leading_columns(b, bound.columns.len())?;
                        columns = names.iter().map(|c| slot_of(c)).collect::<SqlResult<_>>()?;
                    }
                    None => columns.truncate(bound.columns.len()),
                }
            }
            let rel = assign_columns(b, bound, &table, &columns, Some((&q.body, &ins.columns)))?;
            note_inserted(&columns);
            InsertRows::Query(rel)
        }
    };
    let row_scope = b.target_cols(stored_names::name_target(physical_scope(&table, &qualifier), &ins.table, &table, &table));
    let row_scope = b.show_target(row_scope, &table, &qualifier, table.columns.len());
    let returning_root = b.returning_root(&table);
    let ((mut on_conflict, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        let on_conflict = bind_on_conflict(b, ins, &rules, &table, &row_scope, via)?;
        let shown = returning_root.as_ref().unwrap_or(&table);
        let returning_scope = b.statement_scope(&ins.table, &table, shown, &qualifier);
        let width = returning_scope.width();
        let returning_level = Level::new(b.show_target(returning_scope, shown, &qualifier, width));
        Ok((on_conflict, b.bind_returning(&ins.returning, &Ctx::new(&returning_level), shown)?))
    })?;
    let given: Vec<usize> = match &rows {
        InsertRows::DefaultValues => Vec::new(),
        InsertRows::Values(rows) => {
            columns.iter().enumerate().filter(|(i, _)| rows.iter().any(|r| r[*i].is_some())).map(|(_, slot)| *slot).collect()
        }
        InsertRows::Query(Rel::Project { exprs, .. }) => columns.iter().copied().take(exprs.len()).collect(),
        InsertRows::Query(_) => columns.clone(),
    };
    check_inserted(b, &table, given.into_iter(), ins.overriding_system_value || ins.overriding_user_value)?;
    if let Some(up) = on_conflict.as_mut().and_then(|oc| oc.update.as_mut()) {
        check_updated(b, &table, &up.assignments)?;
        up.policies = b.rls_upsert(&table, reads)?;
    }
    let rls = b.rls_target(&table, 'a', reads)?;
    Ok(InsertPlan {
        rules,
        columns,
        rows,
        overriding_system_value: ins.overriding_system_value,
        overriding_user_value: ins.overriding_user_value,
        on_conflict,
        returning,
        returning_cols,
        returning_root,
        view_checks: Vec::new(),
        rls_checks: rls.checks,
    })
}

/// The rows of `source`, the query of an INSERT, as values of the columns `slots` of `table`. Literals
/// and parameters without a type take the column's, as in a VALUES list. `written`: the query's body and the
/// column list in the statement, which errors point into.
pub(crate) fn assign_columns(
    b: &Binder,
    source: BoundQuery,
    table: &TableDef,
    slots: &[usize],
    written: Option<(&ir::SetExpr, &[String])>,
) -> SqlResult<Rel> {
    let BoundQuery { rel, columns, untyped, .. } = source;
    let at_output = |e: SqlError, i: usize| match written {
        Some((body, _)) => super::at_output(e, body, i),
        None => e,
    };
    if columns.len() > slots.len() {
        return Err(at_output(SqlError::syntax("INSERT has more expressions than target columns"), slots.len()));
    }
    if columns.len() < slots.len() {
        return Err(missing_expressions(written.map_or(&[], |(_, names)| names), columns.len()));
    }
    let mut exprs = Vec::with_capacity(slots.len());
    for (i, (out, &slot)) in columns.iter().zip(slots).enumerate() {
        let col = &table.columns[slot];
        let value = untyped.iter().find(|(n, _)| *n == i).map_or(Expr::Col(i), |(_, e)| e.clone());
        let assigned = coerce_assignment(b, value.clone(), &out.ty, &col.ty, col.typmod, &col.name);
        exprs.push(assigned.map_err(|e| match value {
            // Postgres points at the use that does not fit.
            Expr::Param(p) if e.code == code::AMBIGUOUS_PARAMETER => {
                super::at_param(e, p, untyped.iter().filter(|(n, x)| *n < i && *x == value).count())
            }
            _ if matches!(e.subject(), Some(ErrorRef::Literal(_))) => at_output(e.without_position(), i),
            _ if e.code == code::DATATYPE_MISMATCH => at_output(e, i),
            _ => e,
        })?);
    }
    Ok(Rel::Project { input: Box::new(rel), exprs })
}

/// An INSERT with only `given` values for its column list `columns`: about the first column
/// without one.
fn missing_expressions(columns: &[String], given: usize) -> SqlError {
    let e = SqlError::syntax("INSERT has more target columns than expressions");
    match columns.get(given) {
        Some(c) => e.about(ErrorRef::Target(c.clone())),
        None => e,
    }
}

/// What ON CONFLICT DO UPDATE sees: the existing row, the proposed one as `excluded`, and the existing one's
/// system columns, which only the expressions of a view's columns read. `target` is the existing row and what the
/// view named shows of it.
fn conflict_scope(target: &Scope) -> SqlResult<Scope> {
    let width = target.row_width();
    let (row, shown) = target.cols.split_at(width);
    // The proposed row is no read of the table.
    let excluded = |c: ScopeCol| ScopeCol { qualifier: Some("excluded".into()), perm: None, ..c };
    let mut cols = row.to_vec();
    cols.extend(row.iter().cloned().map(excluded));
    if !shown.is_empty() {
        cols.extend(super::merge_view::hidden_system_cols("excluded"));
    }
    for c in shown {
        let qualifier = c.qualifier.clone().unwrap_or_default();
        cols.push(c.of_row(&qualifier, |i| if i < width { i } else { i + width }, None)?);
    }
    // It has no system columns: PostgreSQL has an internal error for them.
    for c in shown.iter().filter(|c| !c.reads_from(width)) {
        cols.push(excluded(c.of_row("excluded", |i| i + width, None)?));
    }
    Ok(Scope { star: target.star.iter().copied().filter(|i| *i < width).collect(), cols })
}

/// The ON CONFLICT clause of an INSERT into `table`.
fn bind_on_conflict(
    b: &Binder,
    ins: &ir::Insert,
    rules: &RowRules,
    table: &Arc<TableDef>,
    row_scope: &Scope,
    via: Option<(&ViewTarget, &ir::Insert)>,
) -> SqlResult<Option<OnConflictPlan>> {
    Ok(match &ins.on_conflict {
        None => None,
        Some(oc) => {
            let arbiters = arbiters_for(b, ins, rules, table, row_scope, &oc.target, via)?;
            lock_arbiters(b, table, &oc.target)?;
            let update = match &oc.action {
                ir::ConflictAction::Nothing => None,
                ir::ConflictAction::Update { assignments, selection } => {
                    if matches!(oc.target, ir::ConflictTarget::None) {
                        let e = SqlError::syntax("ON CONFLICT DO UPDATE requires inference specification or constraint name")
                            .with_hint("For example, ON CONFLICT (column_name).");
                        return Err(super::at_part(e, "on conflict", via.map_or(&ins.table, |(_, written)| &written.table)));
                    }
                    let combined = Level::new(conflict_scope(row_scope)?);
                    let uctx = Ctx::new(&combined);
                    let assigns = bind_assignments(b, (&ins.table, table), assignments, &uctx)?;
                    let filter = selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &uctx.with_clause(Clause::Where))).transpose()?;
                    let policies = super::rls::UpsertPolicies::default();
                    Some(DoUpdatePlan { assignments: assigns, filter, policies, view_filters: Vec::new() })
                }
            };
            let unmatched = arbiters.as_ref().is_some_and(Vec::is_empty).then(|| no_arbiter(&oc.target));
            Some(OnConflictPlan { arbiters, unmatched, update })
        }
    })
}

/// `transformMultiAssignRef`: the source of `SET (a, ...) = source` is a sub-SELECT, whose width is
/// checked once it is bound, or a row with a value for each column.
pub(crate) fn check_assignment_source(a: &ir::Assignment) -> SqlResult<()> {
    if a.columns.len() == 1 && !a.parenthesized {
        return Ok(());
    }
    match &a.value {
        ir::Expr::Subquery(_) => Ok(()),
        ir::Expr::Row(values) if values.len() == a.columns.len() => Ok(()),
        ir::Expr::Row(_) => Err(SqlError::syntax("number of columns does not match number of values")),
        _ => Err(SqlError::feature_not_supported("source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression")),
    }
}

/// The SET list of a statement that calls `table` `name`.
pub(crate) fn bind_assignments(
    b: &Binder,
    (name, table): (&ir::ObjectName, &TableDef),
    assignments: &[ir::Assignment],
    ctx: &Ctx,
) -> SqlResult<Vec<(usize, Option<Expr>)>> {
    let mut out: Vec<(usize, Option<Expr>)> = Vec::new();
    // Columns assigned in part, which may be assigned in part again.
    let mut partly = Vec::new();
    // Assignments (positions in `out`) of a parameter without a type, which gets its column's only
    // after every value is bound.
    let mut untyped = Vec::new();
    for (n, a) in assignments.iter().enumerate() {
        let at_assigned = |e| super::at_part(e, "assigned", &(pgmem_types::node_hash(&a.value), n));
        check_assignment_source(a).map_err(at_assigned)?;
        if a.columns.len() > 1
            && let ir::Expr::Subquery(q) = &a.value
        {
            // SET (a, b) = (SELECT x, y ...): one record, its fields assigned in order.
            let (sub, types) = b.bind_row_subquery(q, &ctx.with_clause(Clause::UpdateSet))?;
            if types.len() != a.columns.len() {
                return Err(at_assigned(SqlError::syntax("number of columns does not match number of values")));
            }
            for (i, (target, ty)) in a.columns.iter().zip(&types).enumerate() {
                let column = target.last().map_or("", String::as_str);
                let slot = stored_names::listed_slot(name, table, column).ok_or_else(|| undefined_target(table, column))?;
                let col = &table.columns[slot];
                let field = Expr::Field { expr: Box::new(sub.clone()), idx: i };
                let value = coerce_assignment(b, field, ty, &col.ty, col.typmod, &col.name)
                    .map_err(|e| if e.code == code::DATATYPE_MISMATCH { super::at_output(e, &q.body, i) } else { e })?;
                out.push((slot, Some(value)));
            }
        } else if a.columns.len() > 1 {
            // SET (a, b) = (x, y)
            let ir::Expr::Row(values) = &a.value else { return Err(SqlError::internal("SET list without a row")) };
            for (i, (c, v)) in a.columns.iter().zip(values).enumerate() {
                let at = || ErrorRef::Part("assigned", pgmem_types::node_hash(&(pgmem_types::node_hash(&a.value), n, i)));
                bind_one_assignment(b, (name, table), c, v, ctx, &mut out, &mut partly, &mut untyped)
                    .map_err(|e| super::about(e, &[code::DATATYPE_MISMATCH], at))?;
            }
        } else {
            bind_one_assignment(b, (name, table), &a.columns[0], &a.value, ctx, &mut out, &mut partly, &mut untyped)
                .map_err(|e| if e.code == code::DATATYPE_MISMATCH { at_assigned(e) } else { e })?;
        }
    }
    for i in untyped {
        let (slot, value) = &mut out[i];
        let col = &table.columns[*slot];
        if let Some(e) = value.take() {
            *value = Some(coerce_assignment(b, e, &Type::Unknown, &col.ty, col.typmod, &col.name)?);
        }
    }
    let mut seen = std::collections::HashSet::new();
    for (slot, _) in &out {
        if !seen.insert(*slot) {
            return Err(SqlError::syntax(format!("multiple assignments to same column \"{}\"", table.columns[*slot].name)));
        }
        b.note_target_use(table.oid, i16::try_from(*slot + 1).unwrap_or(i16::MAX), 'w');
    }
    Ok(out)
}

/// Fails for the first column, in the table's order, that a statement gives a value though only
/// the server may: `rewriteTargetListIU`, which runs once the whole statement is analyzed and
/// before anything is evaluated. A statement that is only stored is not rewritten.
fn check_generated(
    b: &Binder,
    table: &TableDef,
    given: impl Iterator<Item = usize>,
    identity_too: bool,
    error: impl Fn(&ColumnDef) -> SqlError,
) -> SqlResult<()> {
    if b.purpose.get() == Purpose::Read || b.rule_action.get() {
        return Ok(());
    }
    let refused = |slot: &usize| {
        let col = &table.columns[*slot];
        col.generated.is_some() || identity_too && col.identity == Some(Identity::Always)
    };
    let Some(col) = given.filter(refused).min().map(|slot| &table.columns[slot]) else { return Ok(()) };
    let kind = if col.generated.is_some() { "a generated column" } else { "an identity column defined as GENERATED ALWAYS" };
    Err(error(col).with_detail(format!("Column \"{}\" is {kind}.", col.name)))
}

/// [`check_generated`] for the SET list of an UPDATE.
pub(crate) fn check_updated(b: &Binder, table: &TableDef, assignments: &[(usize, Option<Expr>)]) -> SqlResult<()> {
    let given = assignments.iter().filter(|(_, value)| value.is_some()).map(|(slot, _)| *slot);
    check_generated(b, table, given, true, |col| {
        SqlError::new(code::GENERATED_ALWAYS, format!("column \"{}\" can only be updated to DEFAULT", col.name))
    })
}

/// [`check_generated`] for the columns an INSERT gives a value in some row.
pub(crate) fn check_inserted(b: &Binder, table: &TableDef, given: impl Iterator<Item = usize>, overriding: bool) -> SqlResult<()> {
    check_generated(b, table, given, !overriding, |col| {
        let e = SqlError::new(code::GENERATED_ALWAYS, format!("cannot insert a non-DEFAULT value into column \"{}\"", col.name));
        if col.generated.is_some() { e } else { e.with_hint("Use OVERRIDING SYSTEM VALUE to override.") }
    })
}

/// A column an INSERT or UPDATE names that `table` does not have.
fn undefined_target(table: &TableDef, column: &str) -> SqlError {
    SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", table.name)).about(ErrorRef::Target(column.to_owned()))
}

/// One SET target: `col`, or a part of it (`col.field`, `col[i].field`). A qualified target whose
/// first part is not a column is an error, as in Postgres, which reads it as a field too.
#[allow(clippy::too_many_arguments)]
fn bind_one_assignment(
    b: &Binder,
    (name, table): (&ir::ObjectName, &TableDef),
    target: &[String],
    value: &ir::Expr,
    ctx: &Ctx,
    out: &mut Vec<(usize, Option<Expr>)>,
    partly: &mut Vec<usize>,
    untyped: &mut Vec<usize>,
) -> SqlResult<()> {
    let column = target.first().map_or("", String::as_str);
    let slot = stored_names::listed_slot(name, table, column).ok_or_else(|| undefined_target(table, column))?;
    let col = &table.columns[slot];
    let (steps, value) = target_steps(target, value)?;
    if steps.is_empty() && matches!(value, ir::Expr::Default) {
        out.push((slot, if b.through_view(table) { Some(b.view_default(col)?) } else { None }));
        return Ok(());
    }
    if steps.is_empty() {
        let (e, t) = b.bind_expr(value, &ctx.with_clause(Clause::UpdateSet))?;
        if matches!((&e, &t), (Expr::Param(_), Type::Unknown)) {
            untyped.push(out.len());
            out.push((slot, Some(e)));
            return Ok(());
        }
        let cast = coerce_assignment(b, e, &t, &col.ty, col.typmod, &col.name);
        out.push((slot, Some(cast.map_err(|err| super::at_uncastable(err, value))?)));
        return Ok(());
    }
    // `SET c.a = x, c.b = y`: each changes what the ones before it made.
    let earlier = if partly.contains(&slot) { out.iter_mut().find(|(s, _)| *s == slot) } else { None };
    match earlier {
        Some((_, e)) => *e = Some(bind_store(b, col, e.take().unwrap_or(Expr::Col(slot)), &steps, value, ctx)?),
        None => {
            out.push((slot, Some(bind_store(b, col, Expr::Col(slot), &steps, value, ctx)?)));
            partly.push(slot);
        }
    }
    Ok(())
}

/// A step of a SET target below its column, as written.
pub(crate) enum TargetStep<'a> {
    Field(&'a str),
    /// Lower and upper bound of each subscript, and whether it is a range.
    Subscripts(Vec<(Option<&'a ir::Expr>, Option<&'a ir::Expr>, bool)>),
}

/// The steps of the SET target `target` below its column, and the value stored there: the
/// parser hands over the part from the first subscript on with the value
/// ([`ir::STORE_FUNCTION`]).
pub(crate) fn target_steps<'a>(target: &'a [String], value: &'a ir::Expr) -> SqlResult<(Vec<TargetStep<'a>>, &'a ir::Expr)> {
    let mut steps: Vec<TargetStep> = target.iter().skip(1).map(|f| TargetStep::Field(f)).collect();
    let ir::Expr::Function(f) = value else { return Ok((steps, value)) };
    if f.name.base() != ir::STORE_FUNCTION {
        return Ok((steps, value));
    }
    let malformed = || SqlError::internal("malformed assignment target");
    let (value, path) = f.args.split_last().ok_or_else(malformed)?;
    let given = |e: &'a ir::Expr| (!matches!(e, ir::Expr::Literal(ir::Literal::Null))).then_some(e);
    let mut path = path.iter();
    while let Some(ir::Expr::Literal(ir::Literal::String(kind))) = path.next() {
        let first = path.next().ok_or_else(malformed)?;
        let subscript = match (kind.as_str(), first) {
            (".", ir::Expr::Literal(ir::Literal::String(field))) => {
                steps.push(TargetStep::Field(field));
                continue;
            }
            ("r", lower) => (given(lower), given(path.next().ok_or_else(malformed)?), true),
            ("i", index) => (Some(index), None, false),
            _ => return Err(malformed()),
        };
        match steps.last_mut() {
            Some(TargetStep::Subscripts(subs)) => subs.push(subscript),
            _ => steps.push(TargetStep::Subscripts(vec![subscript])),
        }
    }
    Ok((steps, value))
}

/// `SET col.field = value`, `SET col[i].field = value`: `old`, the column's value, with the
/// part `steps` lead to replaced (`transformAssignmentIndirection`).
fn bind_store(b: &Binder, col: &ColumnDef, old: Expr, steps: &[TargetStep], value: &ir::Expr, ctx: &Ctx) -> SqlResult<Expr> {
    let at_target = |e: SqlError| e.about(ErrorRef::Target(col.name.clone()));
    if matches!(value, ir::Expr::Default) {
        let what = if matches!(steps, [TargetStep::Field(_), ..]) { "a subfield" } else { "an array element" };
        return Err(at_target(SqlError::feature_not_supported(format!("cannot set {what} to DEFAULT"))));
    }
    let ctx = &ctx.with_clause(Clause::UpdateSet);
    let (mut ty, mut typmod) = (col.ty.clone(), col.typmod);
    let mut bound = Vec::with_capacity(steps.len());
    for step in steps {
        match step {
            TargetStep::Field(field) => {
                let cannot = |code, why: String| {
                    at_target(SqlError::new(code, format!("cannot assign to field \"{field}\" of column \"{}\" because {why}", col.name)))
                };
                let Type::Composite(oid) = ty.base() else {
                    return Err(cannot(code::DATATYPE_MISMATCH, format!("its type {} is not a composite type", ty.name())));
                };
                let fields = crate::usertypes::composite_fields(oid);
                let idx = fields
                    .iter()
                    .position(|f| f.name == *field)
                    .ok_or_else(|| cannot(code::UNDEFINED_COLUMN, format!("there is no such column in data type {}", ty.name())))?;
                b.note_field(&ty, field);
                b.note_attribute(&ty, field);
                (ty, typmod) = (fields[idx].ty.clone(), fields[idx].typmod);
                bound.push(StoreStep::Field { idx, type_oid: oid, width: fields.len() });
            }
            TargetStep::Subscripts(subs) => {
                // Elements of a domain over an array take the domain's typmod.
                if let Type::Domain(oid) = ty {
                    typmod = pgmem_types::usertype::domain_base(oid).map_or(-1, |(_, m)| m);
                }
                let Type::Array(element) = ty.base() else {
                    return Err(at_target(SqlError::datatype_mismatch(format!(
                        "cannot subscript type {} because it does not support subscripting",
                        ty.name()
                    ))));
                };
                let subscript = |e: &ir::Expr| -> SqlResult<Expr> {
                    let (x, t) = b.bind_expr(e, ctx)?;
                    super::coerce(b, x, &t, &Type::Int4, crate::cast::CoercionContext::Assignment)
                };
                let part = |(lower, upper, range): &(Option<&ir::Expr>, Option<&ir::Expr>, bool)| -> SqlResult<SubscriptPart> {
                    Ok(SubscriptPart { lower: lower.map(subscript).transpose()?, upper: upper.map(subscript).transpose()?, range: *range })
                };
                bound.push(StoreStep::Subscripts(subs.iter().map(part).collect::<SqlResult<_>>()?));
                if subs.iter().all(|(_, _, range)| !range) {
                    ty = *element;
                }
            }
        }
    }
    let (e, t) = b.bind_expr(value, ctx)?;
    let value = coerce_assignment(b, e, &t, &ty, typmod, &col.name).map_err(|e| {
        if e.code != code::DATATYPE_MISMATCH {
            return e;
        }
        // Named after the last field on the way, the column when there is none.
        let name = steps.iter().rev().find_map(|s| if let TargetStep::Field(f) = s { Some(*f) } else { None }).unwrap_or(&col.name);
        let (want, got) = (ty.name(), t.name());
        let message = match steps.last() {
            Some(TargetStep::Subscripts(_)) => {
                format!("subscripted assignment to \"{name}\" requires type {want} but expression is of type {got}")
            }
            _ => format!("subfield \"{name}\" is of type {want} but expression is of type {got}"),
        };
        at_target(SqlError::datatype_mismatch(message).with_hint("You will need to rewrite or cast the expression."))
    })?;
    let stored = Expr::Store { expr: Box::new(old), steps: bound, value: Box::new(value) };
    coerce_assignment(b, stored, &col.ty.base(), &col.ty, -1, &col.name)
}

pub fn bind_update(b: &Binder, upd: &ir::Update, outer: &Ctx) -> SqlResult<UpdatePlan> {
    bind_update_on(b, upd, outer, None)
}

/// [`bind_update`] of `child` alone, for an UPDATE of its inheritance parent or of a view of it.
pub(crate) fn bind_update_on(b: &Binder, upd: &ir::Update, outer: &Ctx, child: Option<&TableDef>) -> SqlResult<UpdatePlan> {
    crate::transition::check_target(&upd.table)?;
    check_current_of(b.catalog, &upd.table, upd.selection.as_ref())?;
    let _marks = b.marking_rows(true);
    if let Some(mut vt) = view_target(b, &upd.table, "update")? {
        vt.write_to(child);
        let mut base = upd.clone();
        base.table = vt.base_target(b, &upd.table)?;
        base.only = vt.u.only;
        base.alias = Some(upd.alias.clone().unwrap_or_else(|| upd.table.base().to_owned()));
        vt.assign_to_base(b, &mut base.assignments)?;
        let mut bound = vt.bind_through(b, &upd.table, "update", || bind_update(b, &base, outer))?;
        bound.plan.filter = and_filters(bound.plan.filter.take(), bound.filters);
        bound.plan.view_checks.append(&mut bound.checks);
        return Ok(bound.plan);
    }
    if let Some(child) = child {
        let upd =
            ir::Update { table: stored_names::child_target(&upd.table, &*lookup_table(b, &upd.table)?, child), only: true, ..upd.clone() };
        return bind_update_on(b, &upd, outer, None);
    }
    let table = lookup_table(b, &upd.table)?;
    // Rows of the partitions the WHERE clause rules out are not read or written; a row moved
    // to another partition locks that one when it is routed there.
    let qualifier = upd.alias.clone().unwrap_or_else(|| upd.table.base().to_owned());
    let (hint, from_hints) = crate::partition_prune::dml_hints(
        b.catalog,
        &upd.table,
        upd.alias.as_deref(),
        &upd.from,
        upd.selection.as_ref(),
        b.bound_params(),
        &b.params.borrow(),
    );
    b.lock_table_pruned(&table, crate::lock_levels::ROW_EXCLUSIVE, upd.only, hint.as_ref())?;
    if !upd.only {
        b.lock_inherit_children(&table, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    let rules = b.bind_row_rules(&table)?;
    let target_scope = b.statement_scope(&upd.table, &table, &table, &qualifier);
    let width = target_scope.width();
    let (from, scope) = if upd.from.is_empty() {
        (None, target_scope)
    } else {
        let empty = Level::new(Scope::default());
        let fctx = outer.from_item(&[&empty]);
        let (rel, fscope) = b.with_prune(from_hints, || b.bind_from(&upd.from, &fctx))?;
        let fscope = fscope.without_merged();
        let fw = fscope.width();
        let mut cols = target_scope.cols.clone();
        cols.extend(fscope.cols.iter().cloned());
        let mut star = target_scope.star.clone();
        star.extend(fscope.star.iter().map(|i| i + width));
        (Some((rel, fw)), Scope { cols, star })
    };
    let scope = b.show_target(scope, &table, &qualifier, width);
    let level = Level::new(scope);
    let ctx = outer.from_item(&[&level]);
    let returning_root = b.returning_root(&table);
    let ((assignments, filter, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        // In PostgreSQL's order: a parameter gets its type from its first use.
        let filter = upd.selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
        let returning = bind_target_returning(b, &upd.returning, &level, &ctx, (&upd.table, &table), returning_root.as_ref(), &qualifier)?;
        Ok((bind_assignments(b, (&upd.table, &table), &upd.assignments, &ctx)?, filter, returning))
    })?;
    check_updated(b, &table, &assignments)?;
    let rls = b.rls_target(&table, 'w', reads)?;
    let filter = super::rls::and_first(rls.quals, filter);
    Ok(UpdatePlan {
        rules,
        assignments,
        from,
        filter,
        returning,
        returning_cols,
        returning_root,
        view_checks: Vec::new(),
        rls_checks: rls.checks,
        reads,
    })
}

pub fn bind_delete(b: &Binder, del: &ir::Delete, outer: &Ctx) -> SqlResult<DeletePlan> {
    bind_delete_on(b, del, outer, None)
}

/// [`bind_delete`] from `child` alone, for a DELETE from its inheritance parent or a view of it.
pub(crate) fn bind_delete_on(b: &Binder, del: &ir::Delete, outer: &Ctx, child: Option<&TableDef>) -> SqlResult<DeletePlan> {
    crate::transition::check_target(&del.table)?;
    check_current_of(b.catalog, &del.table, del.selection.as_ref())?;
    let _marks = b.marking_rows(true);
    if let Some(mut vt) = view_target(b, &del.table, "delete")? {
        vt.write_to(child);
        let mut base = del.clone();
        base.table = vt.base_target(b, &del.table)?;
        base.only = vt.u.only;
        base.alias = Some(del.alias.clone().unwrap_or_else(|| del.table.base().to_owned()));
        let mut bound = vt.bind_through(b, &del.table, "delete", || bind_delete(b, &base, outer))?;
        bound.plan.filter = and_filters(bound.plan.filter.take(), bound.filters);
        return Ok(bound.plan);
    }
    if let Some(child) = child {
        let del =
            ir::Delete { table: stored_names::child_target(&del.table, &*lookup_table(b, &del.table)?, child), only: true, ..del.clone() };
        return bind_delete_on(b, &del, outer, None);
    }
    let table = lookup_table(b, &del.table)?;
    let qualifier = del.alias.clone().unwrap_or_else(|| del.table.base().to_owned());
    let (hint, using_hints) = crate::partition_prune::dml_hints(
        b.catalog,
        &del.table,
        del.alias.as_deref(),
        &del.using,
        del.selection.as_ref(),
        b.bound_params(),
        &b.params.borrow(),
    );
    b.lock_table_pruned(&table, crate::lock_levels::ROW_EXCLUSIVE, del.only, hint.as_ref())?;
    if !del.only {
        b.lock_inherit_children(&table, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    let target_scope = b.statement_scope(&del.table, &table, &table, &qualifier);
    let width = target_scope.width();
    let (using, scope) = if del.using.is_empty() {
        (None, target_scope)
    } else {
        let empty = Level::new(Scope::default());
        let fctx = outer.from_item(&[&empty]);
        let (rel, uscope) = b.with_prune(using_hints, || b.bind_from(&del.using, &fctx))?;
        let uscope = uscope.without_merged();
        let uw = uscope.width();
        let mut cols = target_scope.cols.clone();
        cols.extend(uscope.cols.iter().cloned());
        let mut star = target_scope.star.clone();
        star.extend(uscope.star.iter().map(|i| i + width));
        (Some((rel, uw)), Scope { cols, star })
    };
    let scope = b.show_target(scope, &table, &qualifier, width);
    let level = Level::new(scope);
    let ctx = outer.from_item(&[&level]);
    let returning_root = b.returning_root(&table);
    let ((filter, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        let filter = del.selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
        Ok((filter, bind_target_returning(b, &del.returning, &level, &ctx, (&del.table, &table), returning_root.as_ref(), &qualifier)?))
    })?;
    let filter = super::rls::and_first(b.rls_target(&table, 'd', reads)?.quals, filter);
    Ok(DeletePlan { table, using, filter, returning, returning_cols, returning_root })
}
