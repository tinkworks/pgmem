//! INSERT / UPDATE / DELETE planning.

use super::expr::output_name;
use super::written_view::WrittenView;
use super::{Binder, Clause, Ctx, Level, Purpose, Scope, ScopeCol, coerce_assignment};
use crate::plan::{Expr, OutCol, Rel, StoreStep, SubscriptPart};
use pgmem_catalog::{ColumnDef, ConstraintKind, Identity, TableDef};
use pgmem_ir as ir;
use pgmem_types::{ErrorRef, SqlError, SqlResult, Type, code};
use std::rc::Rc;
use std::sync::Arc;

/// A unique index to enforce, with its key expressions bound against the physical row.
#[derive(Clone, Debug)]
pub struct UniqueCheck {
    pub name: String,
    pub columns: Vec<usize>,
    pub labels: Vec<String>,
    /// Expression keys (bound against the physical row), used instead of `columns` when set.
    pub exprs: Vec<Expr>,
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
    pub exclusions: Vec<ExclusionCheck>,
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
    /// The arbiter unique index (`None` with DO NOTHING means "any unique violation").
    pub arbiter: Option<UniqueCheck>,
    pub update: Option<DoUpdatePlan>,
}

/// ON CONFLICT DO UPDATE: assignments over (existing row ++ excluded row), `None` meaning
/// DEFAULT, and the optional WHERE filter.
#[derive(Clone, Debug)]
pub struct DoUpdatePlan {
    pub assignments: Vec<(usize, Option<Expr>)>,
    pub filter: Option<Expr>,
    pub policies: super::rls::UpsertPolicies,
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
    view: String,
    u: crate::views::Updatable,
    root: Arc<TableDef>,
    chain: Vec<Arc<pgmem_catalog::ViewDef>>,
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
            Ok(Some(ViewTarget { view: v.name.clone(), u, root, chain: super::written_view::chain(b.catalog, v) }))
        }
        Err(reason) => {
            let (what, gerund, cmd) = match verb {
                "insert" => ("insert into", "inserting into", "INSERT"),
                "update" => ("update", "updating", "UPDATE"),
                _ => ("delete from", "deleting from", "DELETE"),
            };
            Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot {what} view \"{}\"", v.name))
                .with_detail(reason)
                .with_hint(format!(
                    "To enable {gerund} the view, provide an INSTEAD OF {cmd} trigger or an unconditional ON {cmd} DO INSTEAD rule."
                )))
        }
    }
}

impl ViewTarget {
    /// Writes to `child` alone, one of the base table's inheritance tree, when given.
    fn write_to(&mut self, child: Option<&ir::ObjectName>) {
        if let Some(child) = child {
            self.u.base = child.clone();
            self.u.only = true;
        }
    }

    /// Binds `f` (the statement on the base table) with the view's columns as the target's, and the
    /// uses of those noted on the view.
    fn bind_through<T>(&self, b: &Binder, f: impl FnOnce() -> SqlResult<T>) -> SqlResult<T> {
        let written = Rc::new(self.written(b)?);
        b.as_view_owner(&self.chain[0], || b.with_written_view(written, f))
    }

    fn written(&self, b: &Binder) -> SqlResult<WrittenView> {
        let table = lookup_table(b, &self.u.base)?;
        let attnum = |c: &ColumnDef| {
            let shown = self.u.columns.iter().position(|(_, bc)| bc.as_deref() == Some(c.name.as_str()));
            shown.map_or(0, |j| i16::try_from(j + 1).unwrap_or(i16::MAX))
        };
        let attnums = table.columns.iter().map(attnum).collect();
        Ok(WrittenView {
            written: table.oid,
            root: Arc::clone(&self.root),
            chain: self.chain.clone(),
            attnums,
            columns: self.u.columns.clone(),
        })
    }

    /// Names the columns the `assignments` set as the base table does.
    fn assign_base(&self, assignments: &mut [ir::Assignment]) -> SqlResult<()> {
        for target in assignments.iter_mut().flat_map(|a| &mut a.columns) {
            if let Some(first) = target.first_mut() {
                *first = self.base_column(first, "update")?;
            }
        }
        Ok(())
    }

    /// The base column a view column writes (Postgres' error for a computed one).
    fn base_column(&self, column: &str, verb: &str) -> SqlResult<String> {
        match self.u.columns.iter().find(|(n, _)| n == column) {
            Some((_, Some(base))) => Ok(base.clone()),
            Some((_, None)) => Err(SqlError::feature_not_supported(format!("cannot {verb} column \"{column}\" of view \"{}\"", self.view))
                .with_detail("View columns that are not columns of their base relation are not updatable.")),
            None => Err(SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", self.view))),
        }
    }

    /// The view's WHERE clauses (`checks`: its CHECK OPTION predicates instead), bound over
    /// the base table's physical row.
    fn bind_predicates(&self, b: &Binder, table: &TableDef, checks: bool) -> SqlResult<Vec<(String, Expr)>> {
        // The view's own conditions run with its owner's privileges.
        b.quietly(|| self.bind_predicates_inner(b, table, checks))
    }

    fn bind_predicates_inner(&self, b: &Binder, table: &TableDef, checks: bool) -> SqlResult<Vec<(String, Expr)>> {
        let written = self.written(b)?;
        let mut out = Vec::new();
        for (n, layer) in written.layers(b, table)?.iter().enumerate() {
            let at = self.chain.len() - 1 - n;
            let view = &self.chain[at];
            // A view's CHECK OPTION reaches the views below it when CASCADED.
            let checked = || {
                crate::views::check_mode(view).is_some()
                    || self.chain[..at].iter().any(|outer| crate::views::check_mode(outer) == Some(true))
            };
            if checks && !checked() {
                continue;
            }
            if let Some(filter) = written.as_owner(b, n, || layer.bind_filter(b))? {
                out.push((if checks { view.name.clone() } else { self.view.clone() }, filter));
            }
        }
        Ok(out)
    }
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
        None => Err(SqlError::undefined_table(&name.to_string()).about(ErrorRef::Relation(name.0.join(".")))),
    }
}

impl Binder<'_> {
    /// [`target_scope`] of what a statement modifies. A view, which is that itself only in a function
    /// body being created or read, shows no system columns.
    fn statement_scope(&self, table: &TableDef, qualifier: &str) -> Scope {
        if self.purpose.get() != Purpose::Run && matches!(self.catalog.relation_by_oid(table.oid), Some(pgmem_catalog::Relation::View(_))) {
            return super::merge_view::shown_scope(table, qualifier);
        }
        target_scope(table, qualifier)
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
                        Some(coerce_assignment(self, e, &t, &c.ty, c.typmod, &c.name)?)
                    }
                    _ => None,
                });
            }
            Ok::<_, SqlError>(())
        })?;
        let mut checks = Vec::new();
        for con in &table.constraints {
            if let ConstraintKind::Check { expr } = &con.kind {
                checks.push((con.name.clone(), self.bind_predicate(expr, "CHECK", &row_ctx)?));
            }
        }
        let mut uniques = Vec::new();
        // An index that is not ready is not maintained, so it enforces nothing.
        for idx in table.indexes.iter().filter(|i| i.unique && i.ready) {
            let exprs = idx.exprs.iter().map(|e| Ok(self.bind_expr(e, &row_ctx)?.0)).collect::<SqlResult<Vec<_>>>()?;
            let predicate = idx.predicate.as_ref().map(|p| self.bind_predicate(p, "WHERE", &row_ctx)).transpose()?;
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
        Ok(RowRules { table: Arc::clone(table), defaults, generated, checks, uniques, exclusions })
    }

    /// The default of a column without its own DEFAULT whose type is a domain: the nearest
    /// domain DEFAULT along the domain's base chain, else NULL coerced to the domain (so its
    /// NOT NULL and CHECK constraints apply), else none.
    fn domain_default(&self, ty: &Type, typmod: i32, column: &str, ctx: &Ctx) -> SqlResult<Option<Expr>> {
        let mut cur = ty.clone();
        let mut constrained = false;
        while let Type::Domain(oid) = cur {
            let Some(def) = self.catalog.type_by_oid(oid).filter(|t| t.oid == oid) else { break };
            let pgmem_catalog::TypeDefKind::Domain { base, not_null, default, checks, .. } = &def.kind else { break };
            if let Some(d) = default {
                let (e, t) = self.bind_expr(d, ctx)?;
                return Ok(Some(coerce_assignment(self, e, &t, ty, typmod, column)?));
            }
            constrained |= not_null.is_some() || !checks.is_empty();
            cur = base.clone();
        }
        if !constrained {
            return Ok(None);
        }
        Ok(Some(coerce_assignment(self, Expr::null(), &Type::Unknown, ty, typmod, column)?))
    }

    /// Binds RETURNING over the statement's row followed by the old and the new version of
    /// the target row, each with its system columns (Postgres 18's `old.col` / `new.col`, renamed by
    /// `RETURNING WITH (OLD AS o, NEW AS n)`), as the executor evaluates it.
    pub(crate) fn bind_returning(&self, items: &[ir::SelectItem], ctx: &Ctx, table: &TableDef) -> SqlResult<(Vec<Expr>, Vec<OutCol>)> {
        let (aliases, items) = match items.first() {
            Some(ir::SelectItem::Expr { expr: ir::Expr::Function(f), .. }) if f.name.base() == RETURNING_ALIASES => {
                let name = |i: usize| match f.args.get(i) {
                    Some(ir::Expr::Literal(ir::Literal::String(s))) => s.clone(),
                    _ => String::new(),
                };
                ((name(0), name(1)), &items[1..])
            }
            _ => (("old".to_owned(), "new".to_owned()), items),
        };
        if items.is_empty() {
            return Ok((Vec::new(), Vec::new()));
        }
        let current = &ctx.current().scope;
        // The columns of a view the statement is written through stay last.
        let (mut cols, shown): (Vec<ScopeCol>, Vec<ScopeCol>) = current.cols.iter().cloned().partition(|c| c.view_column.is_none());
        let row = cols.len();
        let is_view = matches!(self.catalog.relation_by_oid(table.oid), Some(pgmem_catalog::Relation::View(_)));
        for alias in [&aliases.0, &aliases.1] {
            let system: Vec<ScopeCol> =
                if is_view { super::merge_view::hidden_system_cols(alias).collect() } else { super::system_scope_cols(alias) };
            cols.extend(self.target_cols(physical_scope(table, alias)).cols.into_iter().chain(system).map(|mut c| {
                c.hidden_unqualified = true;
                c
            }));
        }
        let versions = cols.len() - row;
        cols.extend(shown);
        let star = current.star.iter().map(|&i| if i < row { i } else { i + versions }).collect();
        let mut scope = Scope { cols, star };
        self.show_view(&mut scope, table, &aliases.0, row)?;
        self.show_view(&mut scope, table, &aliases.1, row + versions / 2)?;
        let level = Level::new(scope);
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
                        cols.push(OutCol {
                            name: c.name.clone(),
                            ty: c.ty.clone(),
                            table_oid: c.table_oid,
                            attnum: c.attnum,
                            typmod: c.typmod,
                            collation: c.collation,
                        });
                    }
                }
                ir::SelectItem::QualifiedWildcard(q) => {
                    for (e, column) in self.bind_qualified_star(q, scope)? {
                        exprs.push(e);
                        cols.push(column);
                    }
                }
                ir::SelectItem::FieldStar(expr) => {
                    let (e, t) = self.bind_expr(expr, &rctx)?;
                    for (fe, name, ty) in super::expr::expand_fields(e, &t)? {
                        exprs.push(fe);
                        cols.push(OutCol::new(name, ty));
                    }
                }
                ir::SelectItem::Expr { expr, alias } => {
                    let ((e, t), collation) = self.bind_with_collation(expr, &rctx)?;
                    let t = if t == Type::Unknown { Type::Text } else { t };
                    let mut col = OutCol::new(alias.clone().unwrap_or_else(|| output_name(expr)), t);
                    col.collation = collation.of_output();
                    if let Expr::Col(i) = &e
                        && let Some(c) = scope.cols.get(*i)
                    {
                        let named = |v: &&ScopeCol| {
                            v.view_column.is_some()
                                && v.qualifier == c.qualifier
                                && matches!(expr, ir::Expr::Column(parts) if parts.last() == Some(&v.name))
                        };
                        let c = scope.cols.iter().find(named).unwrap_or(c);
                        col.table_oid = c.table_oid;
                        col.attnum = c.attnum;
                        col.typmod = c.typmod;
                    }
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
    table: &TableDef,
    root: Option<&Arc<TableDef>>,
    qualifier: &str,
) -> SqlResult<(Vec<Expr>, Vec<OutCol>)> {
    let Some(root) = root else { return b.bind_returning(items, ctx, table) };
    let own = table.columns.len() + super::SYSTEM_COLUMNS.len();
    let mut scope = b.target_cols(b.statement_scope(root, qualifier));
    let width = scope.width();
    let others = || level.scope.cols[own..].iter().take_while(|c| c.view_column.is_none());
    let end = own + others().count();
    scope.star.extend(level.scope.star.iter().filter(|i| (own..end).contains(*i)).map(|i| i - own + width));
    scope.cols.extend(others().cloned());
    b.show_view(&mut scope, root, qualifier, 0)?;
    let level = Level::sharing(scope, level);
    b.bind_returning(items, &ctx.nested_same_level(&level), root)
}

fn no_arbiter() -> SqlError {
    SqlError::new(code::INVALID_COLUMN_REFERENCE, "there is no unique or exclusion constraint matching the ON CONFLICT specification")
}

/// Finds the unique index matching an ON CONFLICT column list (order-insensitive), as
/// Postgres' `infer_arbiter_indexes` does.
///
/// `inserted` is the table as the statement names it.
fn arbiter_for(
    b: &Binder,
    rules: &RowRules,
    table: &Arc<TableDef>,
    inserted: &ir::ObjectName,
    target: &ir::ConflictTarget,
) -> SqlResult<Option<UniqueCheck>> {
    match target {
        ir::ConflictTarget::None => Ok(None),
        ir::ConflictTarget::Columns { columns, exprs, selection } => {
            // A partial unique index is only inferred when the ON CONFLICT WHERE clause
            // matches its predicate (Postgres accepts any clause that implies it).
            let mut row = b.target_cols(physical_scope(table, &table.name));
            b.show_view(&mut row, table, &table.name, 0)?;
            let row_level = Level::new(row);
            let row_ctx = Ctx::new(&row_level).with_clause(Clause::Check);
            let selection = selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &row_ctx)).transpose()?;
            let mut wanted = Vec::new();
            for c in columns {
                wanted.push(table.column_index(c).ok_or_else(|| {
                    let e = SqlError::undefined_column(&format!("\"{c}\""));
                    super::at_part(e, "conflict target", inserted)
                })?);
            }
            // The arbiter's columns are read.
            for &i in &wanted {
                b.note_target_use(table.oid, i16::try_from(i + 1).unwrap_or(i16::MAX), 'r');
            }
            wanted.sort_unstable();
            wanted.dedup();
            // With expression elements, the index's key expressions must be the same set.
            let mut keys: Vec<Expr> = wanted.iter().map(|i| Expr::Col(*i)).collect();
            for e in exprs {
                // The collation must exist; Postgres does not ask whether the type takes one.
                let e = match e {
                    ir::Expr::Collate { expr, collation } => {
                        crate::collation::lookup(b.catalog, collation).map_err(|e| super::at_part(e, "conflict target", inserted))?;
                        expr.as_ref()
                    }
                    e => e,
                };
                let bound = b.bind_expr(e, &row_ctx)?.0;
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
            rules
                .uniques
                .iter()
                .find(|u| (u.predicate.is_none() || u.predicate == selection) && same_keys(u))
                .cloned()
                .map(Some)
                // The planner looks for the index.
                .or_else(|| (b.purpose.get() != Purpose::Run).then_some(None))
                .ok_or_else(no_arbiter)
        }
        ir::ConflictTarget::Constraint(name) => {
            let arbiter = rules.uniques.iter().find(|u| &u.name == name).cloned().ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{name}\" for table \"{}\" does not exist", table.name))
            })?;
            // Naming the constraint reads its columns, as listing them does.
            for c in &arbiter.columns {
                b.note_target_use(table.oid, i16::try_from(c + 1).unwrap_or(i16::MAX), 'r');
            }
            Ok(Some(arbiter))
        }
    }
}

/// The first RETURNING item `RETURNING WITH (OLD AS o, NEW AS n)` is parsed into.
const RETURNING_ALIASES: &str = "__pgmem_returning_aliases";

/// `ins` with each `(expr).*` in its `VALUES` written out as the fields of that value, if there is any.
pub(crate) fn expand_insert(b: &Binder, ins: &ir::Insert, ctx: &Ctx) -> SqlResult<Option<ir::Insert>> {
    let ir::InsertSource::Values(rows) = &ins.source else { return Ok(None) };
    let Some(rows) = b.expand_rows(rows, ctx)? else { return Ok(None) };
    Ok(Some(ir::Insert { source: ir::InsertSource::Values(rows), ..ins.clone() }))
}

pub fn bind_insert(b: &Binder, ins: &ir::Insert, outer: &Ctx) -> SqlResult<InsertPlan> {
    if let Some(ins) = expand_insert(b, ins, outer)? {
        return bind_insert(b, &ins, outer);
    }
    if let Some(vt) = view_target(b, &ins.table, "insert")? {
        // INSERT through a view: the base table, the view's columns mapped onto it.
        let mut base = ins.clone();
        base.table = vt.u.base.clone();
        base.alias = Some(ins.alias.clone().unwrap_or_else(|| vt.view.clone()));
        let names: Vec<String> =
            if ins.columns.is_empty() { vt.u.columns.iter().map(|(n, _)| n.clone()).collect() } else { ins.columns.clone() };
        let needed = match &ins.source {
            ir::InsertSource::Values(rows) => rows.first().map_or(names.len(), Vec::len),
            _ => names.len(),
        };
        base.columns = names.iter().take(needed).map(|c| vt.base_column(c, "insert into")).collect::<SqlResult<Vec<_>>>()?;
        if let Some(oc) = &mut base.on_conflict {
            if let ir::ConflictTarget::Columns { columns, .. } = &mut oc.target {
                for c in columns {
                    match vt.u.columns.iter().find(|(n, _)| n == c) {
                        Some((_, Some(base))) => c.clone_from(base),
                        Some((_, None)) => return Err(no_arbiter()),
                        None => {
                            let e = SqlError::undefined_column(&format!("\"{c}\""));
                            return Err(super::at_part(e, "conflict target", &ins.table));
                        }
                    }
                }
            }
            if let ir::ConflictAction::Update { assignments, .. } = &mut oc.action {
                vt.assign_base(assignments)?;
            }
        }
        let mut plan = vt.bind_through(b, || bind_insert(b, &base, outer))?;
        plan.view_checks.extend(vt.bind_predicates(b, &plan.rules.table, true)?);
        return Ok(plan);
    }
    let table = lookup_table(b, &ins.table)?;
    b.lock(table.oid, crate::lock_levels::ROW_EXCLUSIVE)?;
    let qualifier = ins.alias.clone().unwrap_or_else(|| table.name.clone());
    let rules = b.bind_row_rules(&table)?;
    let columns: Vec<usize> = if ins.columns.is_empty() {
        // Without a column list, the source fills the leading columns (the rest get defaults).
        let n = match &ins.source {
            ir::InsertSource::Values(rows) => rows.first().map_or(usize::MAX, Vec::len),
            _ => usize::MAX,
        };
        table.live_columns().map(|(i, _)| i).take(n).collect()
    } else {
        let mut out = Vec::new();
        for (n, c) in ins.columns.iter().enumerate() {
            let idx = table.column_index(c).ok_or_else(|| undefined_target(&table, c))?;
            if out.contains(&idx) {
                // Postgres points at the repeat.
                let earlier = ins.columns[..n].iter().filter(|e| table.column_index(e) == Some(idx)).count();
                return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{c}\" specified more than once"))
                    .about(ErrorRef::Nth(Box::new(ErrorRef::Target(c.clone())), earlier)));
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
        ir::InsertSource::Values(rows) => {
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
                let mut bound = Vec::with_capacity(row.len());
                for (i, (e, &slot)) in row.iter().zip(&columns).enumerate() {
                    let col = &table.columns[slot];
                    if matches!(e, ir::Expr::Default) {
                        bound.push(None);
                        continue;
                    }
                    let (x, t) = b.bind_expr(e, &vctx)?;
                    let value = coerce_assignment(b, x, &t, &col.ty, col.typmod, &col.name).map_err(|err| match err.subject() {
                        // The literal itself, which other rows may repeat.
                        Some(ErrorRef::Literal(_)) if matches!(e, ir::Expr::Literal(_)) => {
                            super::at_value(err.without_position(), rows, n, i)
                        }
                        None if err.code == code::DATATYPE_MISMATCH => super::at_value(err, rows, n, i),
                        _ => err,
                    })?;
                    bound.push(Some(value));
                }
                out.push(bound);
            }
            note_inserted(&columns);
            InsertRows::Values(out)
        }
        ir::InsertSource::Query(q) => {
            let bound = b.bind_query(q, &vctx.with_clause(Clause::InsertSource))?;
            let columns: Vec<usize> =
                if ins.columns.is_empty() { columns.iter().copied().take(bound.columns.len()).collect() } else { columns.clone() };
            if bound.columns.len() > columns.len() {
                let e = SqlError::syntax("INSERT has more expressions than target columns");
                return Err(super::at_output(e, &q.body, columns.len()));
            }
            if bound.columns.len() < columns.len() {
                return Err(missing_expressions(&ins.columns, bound.columns.len()));
            }
            note_inserted(&columns);
            let mut exprs = Vec::new();
            for (i, (out, &slot)) in bound.columns.iter().zip(&columns).enumerate() {
                let col = &table.columns[slot];
                let convert = |x, from: &Type| coerce_assignment(b, x, from, &col.ty, col.typmod, &col.name);
                b.check_output_constant(&q.body, i, &out.ty, convert)?;
                // An untyped parameter takes the column's type.
                if let (Type::Unknown, Some(ir::Expr::Param(n))) = (&out.ty, super::output_expr(&q.body, i)) {
                    b.set_param_type(n - 1, &col.ty);
                }
                exprs.push(
                    convert(Expr::Col(i), &out.ty)
                        .map_err(|e| if e.code == code::DATATYPE_MISMATCH { super::at_output(e, &q.body, i) } else { e })?,
                );
            }
            InsertRows::Query(Rel::Project { input: Box::new(bound.rel), exprs })
        }
    };
    let row_scope = b.target_cols(physical_scope(&table, &qualifier));
    let returning_root = b.returning_root(&table);
    let ((mut on_conflict, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        let on_conflict = bind_on_conflict(b, ins, &rules, &table, &row_scope)?;
        let shown = returning_root.as_ref().unwrap_or(&table);
        let mut returning_scope = b.target_cols(b.statement_scope(shown, &qualifier));
        b.show_view(&mut returning_scope, shown, &qualifier, 0)?;
        let returning_level = Level::new(returning_scope);
        Ok((on_conflict, b.bind_returning(&ins.returning, &Ctx::new(&returning_level), shown)?))
    })?;
    if let Some(up) = on_conflict.as_mut().and_then(|oc| oc.update.as_mut()) {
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

/// An INSERT with only `given` values for its column list `columns`: about the first column
/// without one.
fn missing_expressions(columns: &[String], given: usize) -> SqlError {
    let e = SqlError::syntax("INSERT has more target columns than expressions");
    match columns.get(given) {
        Some(c) => e.about(ErrorRef::Target(c.clone())),
        None => e,
    }
}

/// The ON CONFLICT clause of an INSERT into `table`.
fn bind_on_conflict(
    b: &Binder,
    ins: &ir::Insert,
    rules: &RowRules,
    table: &Arc<TableDef>,
    row_scope: &Scope,
) -> SqlResult<Option<OnConflictPlan>> {
    Ok(match &ins.on_conflict {
        None => None,
        Some(oc) => {
            let arbiter = arbiter_for(b, rules, table, &ins.table, &oc.target)?;
            if let Some(a) = &arbiter
                && b.purpose.get() == Purpose::Run
                && table.constraints.iter().any(|c| c.name == a.name && c.deferrable)
            {
                return Err(SqlError::new(
                    code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                    "ON CONFLICT does not support deferrable unique constraints/exclusion constraints as arbiters",
                ));
            }
            let update = match &oc.action {
                ir::ConflictAction::Nothing => None,
                ir::ConflictAction::Update { assignments, selection } => {
                    if matches!(oc.target, ir::ConflictTarget::None) {
                        let e = SqlError::syntax("ON CONFLICT DO UPDATE requires inference specification or constraint name")
                            .with_hint("For example, ON CONFLICT (column_name).");
                        return Err(super::at_part(e, "on conflict", &ins.table));
                    }
                    let mut cols = row_scope.cols.clone();
                    for c in &row_scope.cols {
                        let mut e = c.clone();
                        e.qualifier = Some("excluded".into());
                        // The proposed row is no read of the table.
                        e.perm = None;
                        cols.push(e);
                    }
                    let mut combined = Scope { star: row_scope.star.clone(), cols };
                    b.show_view(&mut combined, table, ins.alias.as_deref().unwrap_or(&table.name), 0)?;
                    b.show_view(&mut combined, table, "excluded", row_scope.width())?;
                    let combined = Level::new(combined);
                    let uctx = Ctx::new(&combined);
                    let assigns = bind_assignments(b, table, assignments, &uctx)?;
                    let filter = selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &uctx.with_clause(Clause::Where))).transpose()?;
                    Some(DoUpdatePlan { assignments: assigns, filter, policies: super::rls::UpsertPolicies::default() })
                }
            };
            Some(OnConflictPlan { arbiter, update })
        }
    })
}

pub(crate) fn bind_assignments(
    b: &Binder,
    table: &TableDef,
    assignments: &[ir::Assignment],
    ctx: &Ctx,
) -> SqlResult<Vec<(usize, Option<Expr>)>> {
    let mut out: Vec<(usize, Option<Expr>)> = Vec::new();
    // Columns assigned in part, which may be assigned in part again.
    let mut partly = Vec::new();
    for (n, a) in assignments.iter().enumerate() {
        let at_assigned = |e| super::at_part(e, "assigned", &(pgmem_types::node_hash(&a.value), n));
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
                let slot = table.column_index(column).ok_or_else(|| undefined_target(table, column))?;
                let col = &table.columns[slot];
                let field = Expr::Field { expr: Box::new(sub.clone()), idx: i };
                let value = coerce_assignment(b, field, ty, &col.ty, col.typmod, &col.name)
                    .map_err(|e| if e.code == code::DATATYPE_MISMATCH { super::at_output(e, &q.body, i) } else { e })?;
                out.push((slot, Some(value)));
            }
        } else if a.columns.len() > 1 {
            // SET (a, b) = (x, y)
            let ir::Expr::Row(values) = &a.value else {
                return Err(at_assigned(SqlError::feature_not_supported(
                    "source for a multiple-column UPDATE item must be a sub-SELECT or ROW() expression",
                )));
            };
            if values.len() != a.columns.len() {
                return Err(at_assigned(SqlError::syntax("number of columns does not match number of values")));
            }
            for (i, (c, v)) in a.columns.iter().zip(values).enumerate() {
                let at = || ErrorRef::Part("assigned", pgmem_types::node_hash(&(pgmem_types::node_hash(&a.value), n, i)));
                bind_one_assignment(b, table, c, v, ctx, &mut out, &mut partly)
                    .map_err(|e| super::about(e, &[code::DATATYPE_MISMATCH], at))?;
            }
        } else {
            bind_one_assignment(b, table, &a.columns[0], &a.value, ctx, &mut out, &mut partly)
                .map_err(|e| if e.code == code::DATATYPE_MISMATCH { at_assigned(e) } else { e })?;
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

/// A column an INSERT or UPDATE names that `table` does not have.
fn undefined_target(table: &TableDef, column: &str) -> SqlError {
    SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", table.name)).about(ErrorRef::Target(column.to_owned()))
}

/// One SET target: `col`, or a part of it (`col.field`, `col[i].field`). A qualified target whose
/// first part is not a column is an error, as in Postgres, which reads it as a field too.
fn bind_one_assignment(
    b: &Binder,
    table: &TableDef,
    target: &[String],
    value: &ir::Expr,
    ctx: &Ctx,
    out: &mut Vec<(usize, Option<Expr>)>,
    partly: &mut Vec<usize>,
) -> SqlResult<()> {
    let column = target.first().map_or("", String::as_str);
    let slot = table.column_index(column).ok_or_else(|| undefined_target(table, column))?;
    let col = &table.columns[slot];
    let (steps, value) = target_steps(target, value)?;
    if steps.is_empty() && matches!(value, ir::Expr::Default) {
        out.push((slot, None));
        return Ok(());
    }
    if col.generated.is_some() {
        return Err(SqlError::new(code::GENERATED_ALWAYS, format!("column \"{column}\" can only be updated to DEFAULT"))
            .with_detail(format!("Column \"{column}\" is a generated column.")));
    }
    if col.identity == Some(Identity::Always) {
        return Err(SqlError::new(code::GENERATED_ALWAYS, format!("column \"{column}\" can only be updated to DEFAULT"))
            .with_detail(format!("Column \"{column}\" is an identity column defined as GENERATED ALWAYS.")));
    }
    if steps.is_empty() {
        let (e, t) = b.bind_expr(value, &ctx.with_clause(Clause::UpdateSet))?;
        out.push((slot, Some(coerce_assignment(b, e, &t, &col.ty, col.typmod, &col.name)?)));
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
pub(crate) fn bind_update_on(b: &Binder, upd: &ir::Update, outer: &Ctx, child: Option<&ir::ObjectName>) -> SqlResult<UpdatePlan> {
    let _marks = b.marking_rows(true);
    if let Some(mut vt) = view_target(b, &upd.table, "update")? {
        vt.write_to(child);
        let mut base = upd.clone();
        base.table = vt.u.base.clone();
        base.only = vt.u.only;
        base.alias = Some(upd.alias.clone().unwrap_or_else(|| vt.view.clone()));
        vt.assign_base(&mut base.assignments)?;
        let mut plan = vt.bind_through(b, || bind_update(b, &base, outer))?;
        let filters = vt.bind_predicates(b, &plan.rules.table, false)?;
        plan.filter = and_filters(plan.filter.take(), filters);
        plan.view_checks.extend(vt.bind_predicates(b, &plan.rules.table, true)?);
        return Ok(plan);
    }
    if let Some(child) = child {
        let upd = ir::Update { table: child.clone(), only: true, ..upd.clone() };
        return bind_update_on(b, &upd, outer, None);
    }
    let table = lookup_table(b, &upd.table)?;
    // Rows of the partitions the WHERE clause rules out are not read or written; a row moved
    // to another partition locks that one when it is routed there.
    let qualifier = upd.alias.clone().unwrap_or_else(|| table.name.clone());
    let selection = b.pruning_selection(&table, &qualifier, upd.selection.as_ref());
    let (hint, from_hints) = crate::partition_prune::dml_hints(
        b.catalog,
        &upd.table,
        upd.alias.as_deref(),
        &upd.from,
        selection.as_deref(),
        b.bound_params(),
        &b.params.borrow(),
    );
    b.lock_table_pruned(&table, crate::lock_levels::ROW_EXCLUSIVE, hint.as_ref())?;
    if !upd.only {
        b.lock_inherit_children(&table, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    let rules = b.bind_row_rules(&table)?;
    let target_scope = b.target_cols(b.statement_scope(&table, &qualifier));
    let width = target_scope.width();
    let (from, scope) = if upd.from.is_empty() {
        (None, target_scope)
    } else {
        let empty = Level::new(Scope::default());
        let fctx = outer.from_item(&[&empty]);
        let (rel, fscope) = b.with_prune(from_hints, || b.bind_from(&upd.from, &fctx))?;
        let fw = fscope.width();
        let mut cols = target_scope.cols.clone();
        cols.extend(fscope.cols.iter().cloned());
        let mut star = target_scope.star.clone();
        star.extend(fscope.star.iter().map(|i| i + width));
        (Some((rel, fw)), Scope { cols, star })
    };
    let mut scope = scope;
    b.show_view(&mut scope, &table, &qualifier, 0)?;
    let level = Level::new(scope);
    let ctx = outer.from_item(&[&level]);
    let returning_root = b.returning_root(&table);
    let ((assignments, filter, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        let assignments = bind_assignments(b, &table, &upd.assignments, &ctx)?;
        let filter = upd.selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
        Ok((assignments, filter, bind_target_returning(b, &upd.returning, &level, &ctx, &table, returning_root.as_ref(), &qualifier)?))
    })?;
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
pub(crate) fn bind_delete_on(b: &Binder, del: &ir::Delete, outer: &Ctx, child: Option<&ir::ObjectName>) -> SqlResult<DeletePlan> {
    let _marks = b.marking_rows(true);
    if let Some(mut vt) = view_target(b, &del.table, "delete")? {
        vt.write_to(child);
        let mut base = del.clone();
        base.table = vt.u.base.clone();
        base.only = vt.u.only;
        base.alias = Some(del.alias.clone().unwrap_or_else(|| vt.view.clone()));
        let mut plan = vt.bind_through(b, || bind_delete(b, &base, outer))?;
        let filters = vt.bind_predicates(b, &plan.table, false)?;
        plan.filter = and_filters(plan.filter.take(), filters);
        return Ok(plan);
    }
    if let Some(child) = child {
        let del = ir::Delete { table: child.clone(), only: true, ..del.clone() };
        return bind_delete_on(b, &del, outer, None);
    }
    let table = lookup_table(b, &del.table)?;
    let qualifier = del.alias.clone().unwrap_or_else(|| table.name.clone());
    let selection = b.pruning_selection(&table, &qualifier, del.selection.as_ref());
    let (hint, using_hints) = crate::partition_prune::dml_hints(
        b.catalog,
        &del.table,
        del.alias.as_deref(),
        &del.using,
        selection.as_deref(),
        b.bound_params(),
        &b.params.borrow(),
    );
    b.lock_table_pruned(&table, crate::lock_levels::ROW_EXCLUSIVE, hint.as_ref())?;
    if !del.only {
        b.lock_inherit_children(&table, crate::lock_levels::ROW_EXCLUSIVE)?;
    }
    let target_scope = b.target_cols(b.statement_scope(&table, &qualifier));
    let width = target_scope.width();
    let (using, scope) = if del.using.is_empty() {
        (None, target_scope)
    } else {
        let empty = Level::new(Scope::default());
        let fctx = outer.from_item(&[&empty]);
        let (rel, uscope) = b.with_prune(using_hints, || b.bind_from(&del.using, &fctx))?;
        let uw = uscope.width();
        let mut cols = target_scope.cols.clone();
        cols.extend(uscope.cols.iter().cloned());
        let mut star = target_scope.star.clone();
        star.extend(uscope.star.iter().map(|i| i + width));
        (Some((rel, uw)), Scope { cols, star })
    };
    let mut scope = scope;
    b.show_view(&mut scope, &table, &qualifier, 0)?;
    let level = Level::new(scope);
    let ctx = outer.from_item(&[&level]);
    let returning_root = b.returning_root(&table);
    let ((filter, (returning, returning_cols)), reads) = b.tracking_target_reads(table.oid, || {
        let filter = del.selection.as_ref().map(|s| b.bind_predicate(s, "WHERE", &ctx.with_clause(Clause::Where))).transpose()?;
        Ok((filter, bind_target_returning(b, &del.returning, &level, &ctx, &table, returning_root.as_ref(), &qualifier)?))
    })?;
    let filter = super::rls::and_first(b.rls_target(&table, 'd', reads)?.quals, filter);
    Ok(DeletePlan { table, using, filter, returning, returning_cols, returning_root })
}
