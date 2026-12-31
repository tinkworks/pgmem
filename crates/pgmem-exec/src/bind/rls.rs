//! Row-level security while binding (`rewrite/rowsecurity.c`): the USING quals of a table's
//! policies filter its scans and the rows UPDATE / DELETE see (`add_security_quals`), and the
//! WITH CHECK conditions new rows of INSERT / UPDATE must satisfy (`add_with_check_options`).
//! Policies apply as the current role, or inside a view as the view's owner (unless the view
//! is `security_invoker`).

use super::{Binder, Clause, Ctx, Level, Scope, ScopeCol};
use crate::plan::{Expr, Rel};
use crate::rls::{CheckKind, RlsCheck, RlsUser};
use pgmem_catalog::{Oid, PolicyDef, PolicyExpr, TableDef};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::sync::Arc;

/// What the policies of a DML target add: quals on the rows it reads, checks on the rows it
/// writes.
#[derive(Default)]
pub struct TargetPolicies {
    pub quals: Option<Expr>,
    pub checks: Vec<RlsCheck>,
}

/// The policies of ON CONFLICT DO UPDATE.
#[derive(Clone, Debug, Default)]
pub struct UpsertPolicies {
    /// Checks on the conflicting row.
    pub existing: Vec<RlsCheck>,
    /// Checks on its new version.
    pub updated: Vec<RlsCheck>,
}

/// The policies of a MERGE's target, by action.
#[derive(Clone, Debug, Default)]
pub struct MergePolicies {
    /// Which of the target's rows the statement sees.
    pub quals: Option<Expr>,
    pub update_target: Vec<RlsCheck>,
    pub updated: Vec<RlsCheck>,
    pub delete_target: Vec<RlsCheck>,
    pub inserted: Vec<RlsCheck>,
}

/// The FROM items a FOR UPDATE / SHARE clause locks.
pub(crate) enum LockedItems {
    All,
    /// Those named in OF and not bound yet.
    Named(Vec<String>),
}

impl LockedItems {
    /// What the clauses of one query lock together.
    pub(crate) fn of(locking: &[ir::LockClause]) -> LockedItems {
        let names: Vec<String> = locking.iter().flat_map(|l| l.of.iter().map(|n| n.base().to_owned())).collect();
        if names.is_empty() { LockedItems::All } else { LockedItems::Named(names) }
    }
}

fn false_const() -> Expr {
    Expr::Const(Value::Bool(false))
}

fn or_all(mut v: Vec<Expr>) -> Expr {
    if v.len() == 1 { v.remove(0) } else { Expr::Or(v) }
}

/// `left AND right` with `left` evaluated first (security quals run before the user's).
pub fn and_first(left: Option<Expr>, right: Option<Expr>) -> Option<Expr> {
    match (left, right) {
        (Some(l), Some(r)) => Some(Expr::And(vec![l, r])),
        (l, r) => l.or(r),
    }
}

impl Binder<'_> {
    /// Applies row-level security as `user` to statements bound from now on.
    pub fn set_rls(&self, user: RlsUser) {
        *self.rls.borrow_mut() = Some(user);
    }

    /// Runs `f` with policies applied as `view`'s owner, unless the view is
    /// `security_invoker`.
    pub(crate) fn as_view_owner<T>(&self, view: &pgmem_catalog::ViewDef, f: impl FnOnce() -> T) -> T {
        let current = self.rls.borrow().clone();
        let Some(user) = current else { return f() };
        if crate::reloptions::bool_option(&view.reloptions, "security_invoker") {
            return f();
        }
        let previous = self.rls.replace(Some(user.as_owner_of(self.catalog, view.oid)));
        let r = f();
        *self.rls.borrow_mut() = previous;
        r
    }

    /// Whether `table`'s policies apply to the statement (42501 when `row_security` is off
    /// and they would).
    fn rls_enabled(&self, table: &TableDef) -> SqlResult<Option<String>> {
        let user = self.rls.borrow().clone();
        let Some(user) = user else { return Ok(None) };
        Ok(crate::rls::enabled_for(self.catalog, &user, table, false)?.then_some(user.role))
    }

    /// Binds policy expressions of `table` over `scope` (the table's own name qualifies its
    /// columns), detecting policies that read their own table. Each binds with the names its
    /// expression was stored with, as Postgres' stored parse trees do. `check`: they check
    /// rows rather than filter them.
    fn bind_policy_exprs(&self, table: &TableDef, scope: &Scope, exprs: &[&PolicyExpr], check: bool) -> SqlResult<Vec<Expr>> {
        if self.rls_expanding.borrow().contains(&table.oid) {
            return Err(SqlError::new(
                code::INVALID_OBJECT_DEFINITION,
                format!("infinite recursion detected in policy for relation \"{}\"", table.name),
            ));
        }
        self.rls_expanding.borrow_mut().push(table.oid);
        let level = Level::new(scope.clone());
        let ctx = Ctx::new(&level).with_clause(Clause::Policy);
        let bind = |e: &&PolicyExpr| self.recording_policy(e, check, || e.in_context(|| self.bind_predicate(&e.expr, "POLICY", &ctx)));
        let r = exprs.iter().map(bind).collect::<SqlResult<Vec<_>>>();
        self.rls_expanding.borrow_mut().pop();
        r
    }

    /// Runs `f`, which binds policy expression `e`, noting what it uses apart from what the
    /// statement does.
    fn recording_policy<T>(&self, e: &PolicyExpr, check: bool, f: impl FnOnce() -> T) -> T {
        if self.column_use.borrow().is_none() {
            return f();
        }
        let columns = self.column_use.replace(Some(Vec::new()));
        let functions = self.function_use.take();
        let quiet = self.quiet.replace(0);
        let r = f();
        self.quiet.set(quiet);
        let columns = self.column_use.replace(columns).unwrap_or_default();
        let functions = self.function_use.replace(functions);
        let role = self.rls.borrow().as_ref().map(|u| u.role.clone()).unwrap_or_default();
        self.policy_uses.borrow_mut().push(crate::rls::PolicyUse { role, check, expr: e.clone(), columns, functions });
        r
    }

    /// The policy expressions bound since column uses are recorded, those checking rows first.
    pub(crate) fn policy_uses(&self) -> Vec<crate::rls::PolicyUse> {
        let mut uses = self.policy_uses.borrow().clone();
        uses.sort_by_key(|u| !u.check);
        uses
    }

    /// `add_security_quals`: restrictive USING quals ANDed, then the permissive ones ORed
    /// (FALSE without a permissive USING).
    fn security_quals(&self, table: &TableDef, scope: &Scope, cmd: char, role: &str) -> SqlResult<Vec<Expr>> {
        let (permissive, restrictive) = crate::rls::applicable(self.catalog, table.oid, cmd, role);
        let perm: Vec<&PolicyExpr> = permissive.iter().filter_map(|p| p.using.as_ref()).collect();
        if perm.is_empty() {
            return Ok(vec![false_const()]);
        }
        let restr: Vec<&PolicyExpr> = restrictive.iter().filter_map(|p| p.using.as_ref()).collect();
        let mut out = self.bind_policy_exprs(table, scope, &restr, false)?;
        out.push(or_all(self.bind_policy_exprs(table, scope, &perm, false)?));
        Ok(out)
    }

    /// `add_with_check_options`: one check ORing the permissive policies' WITH CHECK (or
    /// USING), then one per restrictive policy; a FALSE check without permissive ones.
    /// `using_only`: the USING expressions (SELECT policies checked on new rows, and the
    /// policies the stored row of an upsert or MERGE must pass).
    /// The checks bind over `row`'s physical row (a partition of `table` for a statement run
    /// on the partitions of partitioned `table`).
    fn with_checks(
        &self,
        (table, row): (&TableDef, &TableDef),
        cmd: char,
        role: &str,
        using_only: bool,
        kind: CheckKind,
    ) -> SqlResult<Vec<RlsCheck>> {
        let (permissive, restrictive) = crate::rls::applicable(self.catalog, table.oid, cmd, role);
        let scope = super::dml::physical_scope(row, &table.name);
        let check = |policy: Option<String>, pred: Expr| RlsCheck { kind, policy, table: table.name.clone(), pred };
        let perm: Vec<&PolicyExpr> = permissive.iter().filter_map(|p| wco_qual(p, using_only)).collect();
        if perm.is_empty() {
            return Ok(vec![check(None, false_const())]);
        }
        let mut out = vec![check(None, or_all(self.bind_policy_exprs(table, &scope, &perm, true)?))];
        for p in &restrictive {
            if let Some(e) = wco_qual(p, using_only) {
                let mut bound = self.bind_policy_exprs(table, &scope, &[e], true)?;
                out.push(check(Some(p.name.clone()), bound.remove(0)));
            }
        }
        Ok(out)
    }

    /// Runs `f` (binding a SELECT's FROM) with the relations locked by its FOR UPDATE / SHARE
    /// clauses (None: no locking clause).
    pub(crate) fn with_lock_mode<T>(&self, items: Option<LockedItems>, f: impl FnOnce() -> T) -> T {
        let previous = self.rls_lock.replace(items);
        let r = f();
        *self.rls_lock.borrow_mut() = previous;
        r
    }

    /// Whether the FROM item named `qualifier` is locked by the locking clause being bound. Asked once for each
    /// item, in the order of the FROM clause: a name in OF means the first item it fits (`transformLockingClause`),
    /// and a table inside an aliased join can have the name of another one.
    pub(crate) fn take_locked(&self, qualifier: &str) -> bool {
        match self.rls_lock.borrow_mut().as_mut() {
            None => false,
            Some(LockedItems::All) => true,
            Some(LockedItems::Named(names)) => {
                let before = names.len();
                names.retain(|n| n != qualifier);
                names.len() < before
            }
        }
    }

    /// Whether a locking clause applies to the SELECT whose FROM is being bound.
    pub(crate) fn locks_rows(&self) -> bool {
        self.rls_lock.borrow().is_some()
    }

    /// Runs `f` (binding the query of FROM subquery or view `qualifier`) with every relation
    /// of that query's FROM locked when the locking clause reaches it.
    pub(crate) fn locking_into<T>(&self, qualifier: &str, f: impl FnOnce() -> T) -> T {
        self.rls_lock_next.set(self.take_locked(qualifier));
        let r = f();
        self.rls_lock_next.set(false);
        r
    }

    /// Takes the lock mode [`Binder::locking_into`] passes to the query about to be bound.
    pub(crate) fn take_lock_next(&self) -> Option<LockedItems> {
        self.rls_lock_next.replace(false).then_some(LockedItems::All)
    }

    /// A scan of `table` (columns `cols`, before any alias) filtered by its SELECT policies,
    /// and by its UPDATE policies when a FOR UPDATE / SHARE clause locks it (`locked`).
    pub(crate) fn rls_scan(&self, table: &TableDef, rel: Rel, cols: &[ScopeCol], locked: bool) -> SqlResult<Rel> {
        let Some(role) = self.rls_enabled(table)? else { return Ok(rel) };
        let cols = cols
            .iter()
            .cloned()
            .map(|mut c| {
                c.qualifier = Some(table.name.clone());
                c
            })
            .collect();
        let scope = Scope::from_cols(cols);
        let mut quals = self.security_quals(table, &scope, 'r', &role)?;
        if locked {
            quals.extend(self.security_quals(table, &scope, 'w', &role)?);
        }
        Ok(Rel::Filter { input: Box::new(rel), pred: and_all(quals) })
    }

    /// The policies of DML target `table` for command `cmd` (`a`, `w`, `d`); `reads`: the
    /// statement reads the target's columns, so SELECT policies apply too.
    /// While the statement runs on the partitions of a partitioned table, a partition takes
    /// that table's policies.
    pub(crate) fn rls_target(&self, target: &TableDef, cmd: char, reads: bool) -> SqlResult<TargetPolicies> {
        let (cmd, reads) = match self.rls_moved.get() {
            Some(update_reads) if cmd == 'a' => ('m', update_reads),
            _ => (cmd, reads),
        };
        let root = self.rls_root.borrow().clone();
        let table = root.as_deref().filter(|r| r.oid != target.oid).unwrap_or(target);
        let Some(role) = self.rls_enabled(table)? else { return Ok(TargetPolicies::default()) };
        if cmd == 'm' {
            // Stored by an UPDATE, the row passes the UPDATE policies.
            return Ok(TargetPolicies { quals: None, checks: self.updated_row_checks((table, target), &role, reads)? });
        }
        let mut out = TargetPolicies::default();
        if cmd != 'a' {
            let scope = super::dml::target_scope(target, &table.name);
            let mut quals = Vec::new();
            if reads {
                quals.extend(self.security_quals(table, &scope, 'r', &role)?);
            }
            quals.extend(self.security_quals(table, &scope, cmd, &role)?);
            out.quals = Some(and_all(quals));
        }
        if cmd != 'd' {
            out.checks = self.written_row_checks((table, target), cmd, &role, reads)?;
        }
        Ok(out)
    }

    /// The checks on a row written by command `cmd`: its policies' WITH CHECK and, when the
    /// statement reads the target, the SELECT policies.
    fn written_row_checks(&self, tables: (&TableDef, &TableDef), cmd: char, role: &str, reads: bool) -> SqlResult<Vec<RlsCheck>> {
        let mut out = self.with_checks(tables, cmd, role, false, CheckKind::NewRow)?;
        if reads {
            out.extend(self.with_checks(tables, 'r', role, true, CheckKind::NewRow)?);
        }
        Ok(out)
    }

    fn updated_row_checks(&self, tables: (&TableDef, &TableDef), role: &str, reads: bool) -> SqlResult<Vec<RlsCheck>> {
        self.written_row_checks(tables, 'w', role, reads)
    }

    /// The policies of ON CONFLICT DO UPDATE on `target`: what the conflicting row must pass
    /// (it is an error, not a skipped row, when it does not) and what its new version must.
    pub(crate) fn rls_upsert(&self, target: &TableDef, reads: bool) -> SqlResult<UpsertPolicies> {
        let root = self.rls_root.borrow().clone();
        let table = root.as_deref().filter(|r| r.oid != target.oid).unwrap_or(target);
        let Some(role) = self.rls_enabled(table)? else { return Ok(UpsertPolicies::default()) };
        let tables = (table, target);
        let mut existing = self.with_checks(tables, 'w', &role, true, CheckKind::Conflict)?;
        if reads {
            existing.extend(self.with_checks(tables, 'r', &role, true, CheckKind::Conflict)?);
        }
        Ok(UpsertPolicies { existing, updated: self.updated_row_checks(tables, &role, reads)? })
    }

    /// The policies of MERGE into `target`. There are none for MERGE itself: SELECT policies
    /// filter the target's rows, and each action checks the policies of its command.
    /// `returning`: the statement has a RETURNING list.
    pub(crate) fn rls_merge(&self, target: &TableDef, reads: bool, returning: bool) -> SqlResult<MergePolicies> {
        let Some(role) = self.rls_enabled(target)? else { return Ok(MergePolicies::default()) };
        let tables = (target, target);
        let scope = super::dml::target_scope(target, &target.name);
        Ok(MergePolicies {
            quals: if reads { Some(and_all(self.security_quals(target, &scope, 'r', &role)?)) } else { None },
            update_target: self.with_checks(tables, 'w', &role, true, CheckKind::MergeTarget)?,
            updated: self.updated_row_checks(tables, &role, reads)?,
            delete_target: self.with_checks(tables, 'd', &role, true, CheckKind::MergeTarget)?,
            inserted: self.written_row_checks(tables, 'a', &role, reads && returning)?,
        })
    }

    /// Whose policies apply, for a statement run on this one's behalf with a binder of its own.
    pub(crate) fn rls_user(&self) -> Option<RlsUser> {
        self.rls.borrow().clone()
    }

    /// Each INSERT bound from now on stores rows an UPDATE moves between partitions: the UPDATE
    /// policies check them (`reads`: with the SELECT ones).
    pub(crate) fn storing_moved_rows(&self, reads: bool) {
        self.rls_moved.set(Some(reads));
    }

    /// Runs `f` (a statement on partitioned `root` running on one of its partitions) with
    /// `root`'s policies applying to the partition as DML target.
    pub(crate) fn with_policy_root<T>(&self, root: &TableDef, f: impl FnOnce() -> T) -> T {
        let previous = self.rls_root.replace(Some(Arc::new(root.clone())));
        let r = f();
        *self.rls_root.borrow_mut() = previous;
        r
    }

    /// The partitioned table whose statement runs on its partition `table`, if that is so.
    pub(crate) fn partition_root(&self, table: &TableDef) -> Option<Arc<TableDef>> {
        let root = self.rls_root.borrow().clone();
        root.filter(|r| r.oid != table.oid && self.catalog.partition_of(table.oid).is_some())
    }

    /// [`Self::partition_root`] when RETURNING reads the rows in its layout. The columns of a view are
    /// expressions over the partition's own row.
    pub(crate) fn returning_root(&self, table: &TableDef) -> Option<Arc<TableDef>> {
        if self.through_view(table) { None } else { self.partition_root(table) }
    }

    /// Runs `f` and reports whether it read columns of DML target `table` (Postgres'
    /// `ACL_SELECT` in the target's required permissions).
    pub(crate) fn tracking_target_reads<T>(&self, table: Oid, f: impl FnOnce() -> SqlResult<T>) -> SqlResult<(T, bool)> {
        let (shown, _) = self.target_perm(table, 1);
        let previous = self.column_use.replace(Some(Vec::new()));
        let r = f();
        let used = self.column_use.replace(previous).unwrap_or_default();
        // RETURNING on a partition reads the partitioned table the statement names.
        let root = self.rls_root.borrow().as_ref().map(|r| r.oid);
        let reads = used.iter().any(|(rel, _, p)| *p == 'r' && (*rel == table || *rel == shown || Some(*rel) == root));
        if let Some(prev) = self.column_use.borrow_mut().as_mut() {
            prev.extend(used);
        }
        Ok((r?, reads))
    }
}

/// `QUAL_FOR_WCO`: a policy's WITH CHECK, else its USING (`using_only`: always USING).
fn wco_qual(p: &PolicyDef, using_only: bool) -> Option<&PolicyExpr> {
    if using_only { p.using.as_ref() } else { p.with_check.as_ref().or(p.using.as_ref()) }
}

fn and_all(mut v: Vec<Expr>) -> Expr {
    if v.len() == 1 { v.remove(0) } else { Expr::And(v) }
}
