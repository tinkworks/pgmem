//! Session statements over per-session objects: prepared statements, cursors, LISTEN /
//! NOTIFY, DISCARD, EXPLAIN and the maintenance commands.

use super::{Notice, QueryResult, Session, SessionEnv, TxStatus};
use crate::bind::{self, Binder, Ctx, Level, Scope};
use crate::cast::{CoercionContext, cast_context};
use crate::eval::{EvalCtx, StatementState};
use crate::explain::{Plan, Show};
use crate::plan::OutCol;
use crate::portal::{Cursor, CursorInfo, PreparedStatement};
use crate::triggers::{Deferred, DeferredEvent};
use pgmem_catalog::{Catalog, ConstraintKind, Oid};
use pgmem_ir::{self as ir, Statement};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, Value, code};
use std::collections::BTreeSet;
use std::sync::Arc;

/// What the session-object catalog views and functions see (`pg_prepared_statements`,
/// `pg_cursors`, `pg_listening_channels()`).
#[derive(Clone, Debug, Default)]
pub struct SessionObjects {
    pub prepared: Vec<(String, Arc<PreparedStatement>)>,
    pub cursors: Vec<CursorInfo>,
    pub listening: Vec<String>,
}

/// A pending LISTEN (true) / UNLISTEN (false) of a channel; `None` = UNLISTEN *.
pub(super) type ListenOp = Option<(String, bool)>;

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

fn no_prepared(name: &str) -> SqlError {
    SqlError::new(code::INVALID_SQL_STATEMENT_NAME, format!("prepared statement \"{name}\" does not exist"))
}

fn no_cursor(name: &str) -> SqlError {
    SqlError::new(code::INVALID_CURSOR_NAME, format!("cursor \"{name}\" does not exist"))
}

fn exist(catalog: &pgmem_catalog::Catalog, relations: &[ir::ObjectName]) -> SqlResult<()> {
    match relations.iter().find_map(|t| catalog.find_relation(t).map(|r| r.is_none().then_some(t)).transpose()) {
        Some(missing) => Err(SqlError::undefined_table(&missing?.to_string())),
        None => Ok(()),
    }
}

/// Without SCROLL or NO SCROLL, Postgres allows backward fetches when the plan supports
/// them; a query without FROM (a bare Result node) does not.
fn default_scrollable(q: &ir::Query) -> bool {
    match &q.body {
        ir::SetExpr::Select(s) => !s.from.is_empty() && !s.has_group_by(),
        ir::SetExpr::Values(_) => true,
        _ => false,
    }
}

/// `pg_settings` (unqualified or in pg_catalog).
pub(super) fn is_pg_settings(name: &ir::ObjectName) -> bool {
    matches!(name.0.as_slice(), [n] | [_, n] if n == "pg_settings") && (name.0.len() == 1 || name.0[0] == "pg_catalog")
}

impl Session {
    /// `UPDATE pg_settings SET setting = v WHERE ...`: Postgres' rules on the view make it
    /// `SELECT set_config(name, v, false) FROM pg_settings WHERE ...` (rows whose name the
    /// UPDATE would change are left alone); the command tag is `UPDATE 0`.
    pub(super) fn update_pg_settings(&mut self, u: &ir::Update) -> SqlResult<QueryResult> {
        if !u.returning.is_empty() {
            return Err(SqlError::feature_not_supported("cannot perform UPDATE RETURNING on relation \"pg_settings\"")
                .with_hint("You need an unconditional ON UPDATE DO INSTEAD rule with a RETURNING clause."));
        }
        let target = |a: &ir::Assignment, c: &str| a.columns.len() == 1 && a.columns[0].len() == 1 && a.columns[0][0] == c;
        let Some(setting) = u.assignments.iter().rev().find(|a| target(a, "setting")).map(|a| a.value.clone()) else {
            return Ok(QueryResult { tag: "UPDATE 0".into(), ..Default::default() });
        };
        let Statement::Query(mut q) = pgmem_parse::parse_one("SELECT set_config(name, NULL, false) FROM pg_catalog.pg_settings")? else {
            return Err(SqlError::internal("pg_settings rule"));
        };
        let mut selection = u.selection.clone();
        for a in u.assignments.iter().filter(|a| target(a, "name")) {
            let same = ir::Expr::Binary {
                left: Box::new(ir::Expr::Column(vec!["name".into()])),
                op: "=".into(),
                right: Box::new(a.value.clone()),
            };
            selection = Some(match selection {
                Some(s) => ir::Expr::And(Box::new(s), Box::new(same)),
                None => same,
            });
        }
        if let ir::SetExpr::Select(s) = &mut q.body {
            if let Some(ir::SelectItem::Expr { expr: ir::Expr::Function(f), .. }) = s.projection.first_mut() {
                f.args[1] = setting;
            }
            s.selection = selection;
            if let (Some(alias), Some(ir::TableRef::Table { alias: a, .. })) = (&u.alias, s.from.first_mut()) {
                *a = Some(ir::TableAlias { name: alias.clone(), columns: Vec::new(), column_types: Vec::new() });
            }
        }
        let r = self.run_in_txn(&Statement::Query(q), &[], &[])?;
        Ok(QueryResult { tag: "UPDATE 0".into(), changed_settings: r.changed_settings, notices: r.notices, ..Default::default() })
    }
    /// The session objects snapshot builtins and catalog views read.
    pub(super) fn objects(&self) -> Arc<SessionObjects> {
        Arc::new(SessionObjects {
            prepared: self.prepared.iter().filter(|(n, _)| !n.is_empty()).map(|(n, p)| (n.clone(), Arc::clone(p))).collect(),
            cursors: self
                .cursors
                .values()
                .map(|c| CursorInfo { current: c.current_row_id(), ..c.info.clone() })
                .chain(self.protocol_portals.values().cloned())
                .collect(),
            listening: self.listening.iter().cloned().collect(),
        })
    }

    // ---- prepared statements -------------------------------------------------------------

    /// A prepared statement by name (the unnamed one is `""`).
    pub fn prepared(&self, name: &str) -> Option<Arc<PreparedStatement>> {
        self.prepared.get(name).map(|p| self.with_labels(p))
    }

    /// `p` with the enum values its constants had when it was prepared, by the names they have now.
    fn with_labels(&self, p: &Arc<PreparedStatement>) -> Arc<PreparedStatement> {
        if p.enums.is_empty() {
            return Arc::clone(p);
        }
        let (catalog, _) = self.next_catalog();
        match crate::enum_labels::with_labels_of(&catalog, &p.enums, &p.stmt, &p.param_types, self.format_context()) {
            Some(stmt) => Arc::new(PreparedStatement { stmt, ..PreparedStatement::clone(p) }),
            None => Arc::clone(p),
        }
    }

    /// The result columns of an open SQL cursor and whether it is BINARY (`Describe` of a portal
    /// named after a `DECLARE`d cursor, as psycopg's server-side cursors do).
    pub fn cursor_description(&self, name: &str) -> Option<(Vec<OutCol>, bool)> {
        self.cursors.get(name).map(|c| (c.columns.clone(), c.info.binary))
    }

    /// Protocol `Parse`: prepares `stmt` under `name` (the unnamed statement is replaced).
    pub fn prepare_protocol(&mut self, name: &str, text: &str, stmt: Statement, declared: &[Type]) -> SqlResult<Arc<PreparedStatement>> {
        if !name.is_empty() && self.prepared.contains_key(name) {
            return Err(SqlError::new(code::DUPLICATE_PREPARED_STATEMENT, format!("prepared statement \"{name}\" already exists")));
        }
        let (catalog, checked) = self.next_catalog();
        let desc = self.describe_in(&catalog, &stmt, declared)?;
        let p = Arc::new(PreparedStatement {
            enums: crate::enum_labels::enums_named(&catalog, &stmt),
            stmt,
            param_types: desc.param_types,
            columns: desc.columns,
            text: text.to_owned(),
            from_sql: false,
            prepare_time: self.clock.now_micros(),
            plans: std::sync::Arc::default(),
            checked: Arc::new(std::sync::Mutex::new(checked)),
        });
        self.prepared.insert(name.to_owned(), Arc::clone(&p));
        Ok(p)
    }

    /// The catalog the next statement will read, which another session's DDL may have changed
    /// since the transaction's last one, and what a statement analyzed with it depends on.
    pub(super) fn next_catalog(&self) -> (Arc<pgmem_catalog::Catalog>, crate::portal::CheckedAgainst) {
        let shared = match &self.txn {
            Some(t) => t.next_shared_catalog(),
            None => Some(Arc::clone(&self.db.current().catalog)),
        };
        let checked = crate::portal::CheckedAgainst {
            catalog: shared.as_ref().map(Arc::downgrade).unwrap_or_default(),
            search_path: self.settings.get("search_path").cloned(),
        };
        let own = || self.txn.as_ref().map_or_else(|| self.catalog_snapshot(), pgmem_storage::Txn::next_own_catalog);
        (shared.unwrap_or_else(own), checked)
    }

    /// `RevalidateCachedQuery` (plancache.c): a prepared query is analyzed again when the
    /// catalog or the search path is another than before, and fails when its result columns
    /// are no longer those the client was told.
    pub fn revalidate(&self, p: &PreparedStatement) -> SqlResult<()> {
        let query = matches!(
            p.stmt,
            Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_) | Statement::Merge(_)
        );
        let Some(before) = p.columns.as_ref().filter(|_| query && self.status != super::TxStatus::Failed) else { return Ok(()) };
        let (catalog, now) = self.next_catalog();
        if p.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner).is_same(&now) {
            return Ok(());
        }
        let after = self.describe_lenient(&catalog, &p.stmt, &p.param_types)?.columns.unwrap_or_default();
        let same = before.len() == after.len()
            && before.iter().zip(&after).all(|(a, b)| a.name == b.name && same_type(&a.ty, &b.ty) && a.typmod == b.typmod);
        if !same {
            return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, "cached plan must not change result type"));
        }
        *p.checked.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = now;
        Ok(())
    }

    /// Protocol `Bind`: a portal over prepared statement text `text`.
    pub fn open_portal(&mut self, name: &str, text: &str) {
        let info = CursorInfo {
            name: name.to_owned(),
            text: text.to_owned(),
            hold: false,
            binary: false,
            scroll: false,
            creation_time: self.clock.now_micros(),
            current: None,
            updatable: false,
            tables: Vec::new(),
        };
        self.protocol_portals.insert(name.to_owned(), info);
    }

    /// Protocol `Close` of a portal, or the unnamed portal's end at Sync.
    pub fn close_portal(&mut self, name: &str) {
        self.protocol_portals.remove(name);
    }

    /// Protocol `Close` of a statement (no error when it does not exist).
    pub fn close_prepared(&mut self, name: &str) {
        self.prepared.remove(name);
    }

    /// SQL `PREPARE`.
    pub(super) fn prepare_sql(&mut self, p: &ir::Prepare) -> SqlResult<QueryResult> {
        if !matches!(p.statement, Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_)) {
            return Err(SqlError::syntax("syntax error at or near \"AS\""));
        }
        if self.prepared.contains_key(&p.name) {
            return Err(SqlError::new(code::DUPLICATE_PREPARED_STATEMENT, format!("prepared statement \"{}\" already exists", p.name)));
        }
        let (catalog, checked) = self.next_catalog();
        let declared = {
            let _ctx = pgmem_types::context::enter(self.format_context());
            p.param_types.iter().map(|t| bind::resolve_type_name(&catalog, t).map(|(ty, _)| ty)).collect::<SqlResult<Vec<_>>>()?
        };
        let desc = self.describe_in(&catalog, &p.statement, &declared)?;
        let prepared = PreparedStatement {
            enums: crate::enum_labels::enums_named(&catalog, &p.statement),
            stmt: p.statement.clone(),
            param_types: desc.param_types,
            columns: desc.columns,
            text: p.text.clone(),
            from_sql: true,
            prepare_time: self.clock.now_micros(),
            plans: std::sync::Arc::default(),
            checked: Arc::new(std::sync::Mutex::new(checked)),
        };
        self.prepared.insert(p.name.clone(), Arc::new(prepared));
        Ok(tag("PREPARE"))
    }

    pub(super) fn deallocate(&mut self, name: Option<&str>) -> SqlResult<QueryResult> {
        match name {
            Some(n) => {
                self.prepared.remove(n).ok_or_else(|| no_prepared(n))?;
                Ok(tag("DEALLOCATE"))
            }
            None => {
                self.prepared.clear();
                Ok(tag("DEALLOCATE ALL"))
            }
        }
    }

    /// The plan an execution of `p` with `params` gets, as `choose_custom_plan` (plancache.c)
    /// picks it: with `plan_cache_mode = auto`, custom plans for the first five executions
    /// with parameters, then on the sixth a generic plan is planned (which opens every
    /// partition the parameters could reach) and compared by cost. pgmem has no cost model
    /// and keeps custom plans after that, as PostgreSQL does for tables without statistics
    /// (a generic plan scans every partition, a custom plan only those it keeps), except for
    /// a query of one table with `LIMIT` and no `ORDER BY`: the limit makes both plans cost
    /// about one row's fetch and the custom plan's planning charge (`cached_plan_cost`) makes
    /// the generic one cheaper, so PostgreSQL keeps it and locks every partition each time.
    /// The next statement run binds as the chosen plan locks; `force_generic_plan` is handled
    /// there.
    pub fn choose_plan(&mut self, p: &PreparedStatement, params: &[Value]) {
        let auto = self.env().setting("plan_cache_mode").is_none_or(|m| m.eq_ignore_ascii_case("auto"));
        if params.is_empty()
            || !auto
            || !matches!(p.stmt, Statement::Query(_) | Statement::Insert(_) | Statement::Update(_) | Statement::Delete(_))
        {
            return;
        }
        let mut plans = p.plans.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        if plans.0 >= 5 && !plans.1 {
            plans.1 = true;
            self.generic_plan = true;
        } else if plans.1 && keeps_generic_plan(&p.stmt) {
            self.generic_plan = true;
        }
        plans.0 = plans.0.saturating_add(1);
    }

    /// The prepared statement an EXECUTE names and the values of its arguments, with the plan
    /// chosen for them.
    fn prepared_with(&mut self, name: &str, args: &[ir::Expr]) -> SqlResult<(Arc<PreparedStatement>, Vec<Value>)> {
        let p = self.prepared(name).ok_or_else(|| no_prepared(name))?;
        if args.len() != p.param_types.len() {
            return Err(SqlError::syntax(format!("wrong number of parameters for prepared statement \"{name}\"")).with_detail(format!(
                "Expected {} parameters but got {}.",
                p.param_types.len(),
                args.len()
            )));
        }
        let values = self.eval_args(args, &p.param_types)?;
        self.revalidate(&p)?;
        self.choose_plan(&p, &values);
        Ok((p, values))
    }

    /// SQL `EXECUTE name (args)`: the arguments are coerced to the parameter types by
    /// assignment rules, then the statement runs with them.
    pub(super) fn execute_prepared(&mut self, name: &str, args: &[ir::Expr]) -> SqlResult<QueryResult> {
        let (p, values) = self.prepared_with(name, args)?;
        let r = self.run_in_txn(&p.stmt, &p.param_types, &values);
        self.generic_plan = false;
        let mut r = r?;
        if let Statement::Query(_) = p.stmt {
            r.tag = format!("SELECT {}", r.rows.len());
        }
        Ok(r)
    }

    /// `domain_in` / `domain_recv` for the values `Bind` supplies: those of a domain, decoded as its base
    /// type, get its type modifier and must satisfy its constraints, whether or not a row uses them. An error fails the
    /// transaction block.
    pub fn check_domain_params(&mut self, types: &[Type], values: &mut [Value]) -> SqlResult<()> {
        if self.status == super::TxStatus::Failed || !types.iter().any(Type::is_domain) {
            return Ok(());
        }
        let checked = self.domain_input(types, values);
        if checked.is_err() {
            self.abort_explicit_block();
        }
        checked
    }

    fn domain_input(&self, types: &[Type], values: &mut [Value]) -> SqlResult<()> {
        let (catalog, _) = self.next_catalog();
        let binder = Binder::new(&catalog, &[]);
        let env = self.env();
        let state = StatementState::default();
        // Outside a transaction block, the statement's own transaction starts when it runs.
        let own = self.txn.is_none().then(|| self.db.begin(self.default_isolation));
        let txn = self.txn.as_ref().or(own.as_ref()).ok_or_else(|| SqlError::internal("no transaction"))?;
        let ectx = EvalCtx::new(txn, &[], &env, &state);
        for (ty, value) in types.iter().zip(values).filter(|(ty, _)| ty.is_domain()) {
            let given = crate::plan::Expr::Const(std::mem::replace(value, Value::Null));
            let checked = bind::coerce_assignment(&binder, given, &ty.base(), ty, -1, "")?;
            *value = crate::eval::eval(&checked, &[], &ectx)?;
        }
        Ok(())
    }

    fn eval_args(&self, args: &[ir::Expr], types: &[Type]) -> SqlResult<Vec<Value>> {
        let env = self.env();
        let state = StatementState::default();
        let txn = self.txn.as_ref().ok_or_else(|| SqlError::internal("no transaction"))?;
        let catalog = Arc::new(txn.catalog().clone());
        let binder = Binder::new(&catalog, &[]);
        binder.set_rls(crate::rls::RlsUser::from_env(&catalog, &env));
        let top = Level::new(Scope::default());
        let ctx = Ctx::new(&top).with_clause(crate::bind::Clause::ExecuteParam);
        let ectx = EvalCtx::new(txn, &[], &env, &state);
        let mut values = Vec::with_capacity(args.len());
        for (i, (a, ty)) in args.iter().zip(types).enumerate() {
            let (e, from) = binder.bind_expr(a, &ctx)?;
            if from != Type::Unknown && cast_context(&from, ty).is_none_or(|c| c > CoercionContext::Assignment) {
                return Err(SqlError::datatype_mismatch(format!(
                    "parameter ${} of type {} cannot be coerced to the expected type {}",
                    i + 1,
                    from.name(),
                    ty.name()
                ))
                .with_hint("You will need to rewrite or cast the expression."));
            }
            // Not an explicit cast: a value too long for a domain is an error, not cut.
            let e = bind::coerce_assignment(&binder, e, &from, ty, -1, "")?;
            values.push(crate::eval::eval(&e, &[], &ectx)?);
        }
        Ok(values)
    }

    // ---- cursors -------------------------------------------------------------------------

    pub(super) fn declare_cursor(&mut self, d: &ir::DeclareCursor) -> SqlResult<QueryResult> {
        // Parse analysis (`transformDeclareCursorStmt`), before the execution-time checks.
        if d.query.with.as_ref().is_some_and(|w| w.ctes.iter().any(|c| matches!(c.query.body, ir::SetExpr::Dml(_)))) {
            return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, "DECLARE CURSOR must not contain data-modifying statements in WITH"));
        }
        if !d.hold && !self.in_block() {
            return Err(SqlError::new(code::NO_ACTIVE_SQL_TRANSACTION, "DECLARE CURSOR can only be used in transaction blocks"));
        }
        if self.cursors.contains_key(&d.name) {
            return Err(SqlError::new(code::DUPLICATE_CURSOR, format!("cursor \"{}\" already exists", d.name)));
        }
        // A locking cursor runs (and waits for its locks) at the first FETCH, as in Postgres;
        // DECLARE only checks the query.
        let deferred = !d.query.locking.is_empty() && !d.hold;
        let (r, row_ids) = if deferred {
            let columns = self.describe(&Statement::Query(Box::new(d.query.clone())), &[])?.columns.unwrap_or_default();
            (QueryResult { columns, ..Default::default() }, Vec::new())
        } else {
            self.cursor_rows(&d.query, None)?
        };
        let info = CursorInfo {
            name: d.name.clone(),
            text: d.text.clone(),
            hold: d.hold,
            binary: d.binary,
            scroll: d.scroll.unwrap_or_else(|| default_scrollable(&d.query)),
            creation_time: self.clock.now_micros(),
            current: None,
            updatable: deferred || !row_ids.is_empty(),
            tables: self.scanned_tables(&d.query),
        };
        let mut cursor = Cursor::new(info, r.columns, r.rows, self.setting_marks.len()).with_row_ids(row_ids);
        if deferred {
            // The query reads the snapshot DECLARE took, as in Postgres.
            let txn = self.txn.as_mut().ok_or_else(|| SqlError::internal("no transaction"))?;
            cursor = cursor.deferred(d.query.clone(), txn.snapshot()?);
        }
        self.cursors.insert(d.name.clone(), cursor);
        Ok(tag("DECLARE CURSOR"))
    }

    /// A cursor query's result and, for a plain SELECT from one table, each row's table OID
    /// and `ctid` (what `WHERE CURRENT OF` compares with).
    /// `snapshot`: what the query reads (a deferred cursor's, from DECLARE); None for a fresh one.
    fn cursor_rows(
        &mut self,
        q: &ir::Query,
        snapshot: Option<pgmem_storage::Snapshot>,
    ) -> SqlResult<(QueryResult, Vec<Option<crate::portal::RowIdentity>>)> {
        // A deferred cursor's query reads its DECLARE snapshot for the run (reruns
        // included), and the transaction's own reads come back on every exit.
        let enter = |s: &mut Self| {
            if let (Some(snap), Some(txn)) = (&snapshot, s.txn.as_mut()) {
                // The cursor snapshot guard does not nest: FETCH runs only at session level
                // (PL/pgSQL cursors aren't parsed), so no snapshot is already entered.
                debug_assert!(!txn.in_entered_snapshot(), "cursor snapshot guard nested (FETCH at session level only)");
                txn.enter_snapshot(snap.clone());
            }
        };
        let leave = |s: &mut Self| {
            // Only leave when `enter` did, so a fresh cursor cannot pop an outer snapshot.
            if let (Some(_), Some(txn)) = (&snapshot, s.txn.as_mut()) {
                txn.leave_snapshot();
            }
        };
        let plain = |q: &ir::Query| -> bool {
            let simple_scan = q.order_by.is_empty() && q.limit.is_none() && q.offset.is_none();
            (simple_scan || !q.locking.is_empty())
                && matches!(&q.body, ir::SetExpr::Select(s)
                if s.distinct == ir::Distinct::All && !s.has_group_by() && s.having.is_none()
                    && matches!(s.from.as_slice(), [ir::TableRef::Table { .. }]))
        };
        if plain(q) {
            let mut with_ids = q.clone();
            if let ir::SetExpr::Select(s) = &mut with_ids.body {
                for col in ["tableoid", "ctid"] {
                    s.projection.push(ir::SelectItem::Expr { expr: ir::Expr::Column(vec![col.to_owned()]), alias: None });
                }
            }
            // The row-identity variant may fail where the query itself does not (it adds
            // columns) and then falls back; a lock wait's outcome is the query's own and must
            // not run the wait again.
            enter(self);
            let attempt = self.run_in_txn(&Statement::Query(Box::new(with_ids)), &[], &[]);
            leave(self);
            if let Err(e) = &attempt
                && [code::DEADLOCK_DETECTED, code::LOCK_NOT_AVAILABLE, code::QUERY_CANCELED, code::SERIALIZATION_FAILURE].contains(&e.code)
            {
                return Err(e.clone());
            }
            if let Ok(mut r) = attempt {
                let ids = r
                    .rows
                    .iter_mut()
                    .map(|row| {
                        let ctid = row.pop();
                        match (row.pop(), ctid) {
                            (Some(Value::Oid(t)), Some(c)) => Some((t, c)),
                            _ => None,
                        }
                    })
                    .collect();
                r.columns.truncate(r.columns.len().saturating_sub(2));
                return Ok((r, ids));
            }
        }
        enter(self);
        let r = self.run_in_txn(&Statement::Query(Box::new(q.clone())), &[], &[]);
        leave(self);
        Ok((r?, Vec::new()))
    }

    /// The table a single-table SELECT names and, unless ONLY, its partitions and children.
    fn scanned_tables(&self, q: &ir::Query) -> Vec<u32> {
        let ir::SetExpr::Select(s) = &q.body else { return Vec::new() };
        let [ir::TableRef::Table { name, only, .. }] = s.from.as_slice() else { return Vec::new() };
        let Some(catalog) = self.txn.as_ref().map(pgmem_storage::Txn::catalog) else { return Vec::new() };
        let Ok(Some(pgmem_catalog::Relation::Table(t))) = catalog.find_relation(name) else { return Vec::new() };
        let mut out = vec![t.oid];
        if !only {
            out.extend(catalog.partition_descendants(t.oid).iter().chain(&catalog.inherit_descendants(t.oid)).map(|c| c.oid));
        }
        out
    }

    /// The columns a FETCH from `name` returns (Describe).
    pub(super) fn cursor_columns(&self, name: &str) -> SqlResult<Vec<OutCol>> {
        self.cursors.get(name).map(|c| c.columns.clone()).ok_or_else(|| no_cursor(name))
    }

    pub(super) fn fetch(&mut self, name: &str, direction: ir::FetchDirection, is_move: bool) -> SqlResult<QueryResult> {
        let pending = self.cursors.get_mut(name).ok_or_else(|| no_cursor(name))?.take_pending();
        if let Some((q, snapshot)) = pending {
            match self.cursor_rows(&q, Some(snapshot)) {
                Ok((r, ids)) => {
                    if let Some(c) = self.cursors.get_mut(name) {
                        c.fill(r.rows, ids);
                    }
                }
                Err(e) => {
                    // The query failed inside the transaction block: it is aborted, as after
                    // any failed statement.
                    if !self.implicit_block && !self.pipeline {
                        self.status = TxStatus::Failed;
                        if let Some(txn) = self.txn.as_mut() {
                            txn.release_locks_on_error();
                        }
                    }
                    return Err(e);
                }
            }
        }
        let cursor = self.cursors.get_mut(name).ok_or_else(|| no_cursor(name))?;
        let fetched = cursor.fetch(direction, is_move)?;
        if is_move {
            return Ok(tag(&format!("MOVE {}", fetched.count)));
        }
        Ok(QueryResult {
            columns: cursor.columns.clone(),
            returns_rows: true,
            rows: fetched.rows,
            tag: format!("FETCH {}", fetched.count),
            binary: cursor.info.binary,
            ..Default::default()
        })
    }

    pub(super) fn close_cursor(&mut self, name: Option<&str>) -> SqlResult<QueryResult> {
        match name {
            Some(n) => {
                self.cursors.remove(n).ok_or_else(|| no_cursor(n))?;
                Ok(tag("CLOSE CURSOR"))
            }
            None => {
                self.cursors.clear();
                Ok(tag("CLOSE CURSOR ALL"))
            }
        }
    }

    // ---- LISTEN / NOTIFY -----------------------------------------------------------------

    pub(super) fn listen(&mut self, op: ListenOp) -> QueryResult {
        let t = match &op {
            Some((_, true)) => "LISTEN",
            _ => "UNLISTEN",
        };
        self.pending_listen.push(op);
        if self.txn.is_none() {
            self.apply_listens();
        }
        tag(t)
    }

    fn apply_listens(&mut self) {
        for op in std::mem::take(&mut self.pending_listen) {
            match op {
                Some((ch, true)) => {
                    self.listening.insert(ch);
                }
                Some((ch, false)) => {
                    self.listening.remove(&ch);
                }
                None => self.listening.clear(),
            }
        }
        self.db.notifications().set_channels(self.backend_pid, &self.listening);
    }

    pub(super) fn notify(&mut self, channel: &str, payload: Option<&str>) -> SqlResult<QueryResult> {
        let payload = payload.unwrap_or("");
        crate::portal::check_notify(channel, payload)?;
        self.queue_notification(channel.to_owned(), payload.to_owned());
        if self.txn.is_none() {
            let pending = std::mem::take(&mut self.pending_notify);
            self.db.notifications().publish(self.backend_pid, &pending);
        }
        Ok(tag("NOTIFY"))
    }

    /// Queues a notification for commit; duplicates within a transaction are folded.
    pub(super) fn queue_notification(&mut self, channel: String, payload: String) {
        if !self.pending_notify.iter().any(|(c, p)| *c == channel && *p == payload) {
            self.pending_notify.push((channel, payload));
        }
    }

    /// Notifications delivered to this session since the last call.
    pub fn take_notifications(&self) -> Vec<pgmem_storage::Notification> {
        self.db.notifications().take(self.backend_pid)
    }

    /// Ends the current transaction: commits or rolls back the data, closes the cursors that
    /// do not survive it, and (on commit) applies LISTEN / UNLISTEN and sends notifications.
    /// A commit runs what the transaction owes ([`Self::run_owed`]) before this.
    pub(super) fn finish_txn(&mut self, mut txn: Txn, commit: bool) -> SqlResult<()> {
        txn.set_now(self.clock.now_micros());
        self.pending.clear();
        self.constraint_modes = super::ConstraintModes::default();
        let result = if commit {
            self.apply_on_commit(&mut txn);
            self.commit_rechecked(txn)
        } else {
            txn.rollback();
            Ok(())
        };
        let committed = commit && result.is_ok();
        self.db.advisory_release(self.backend_pid, true);
        self.cursors.retain(|_, c| c.info.hold && (committed || !c.in_txn));
        for c in self.cursors.values_mut() {
            c.in_txn = false;
        }
        if committed {
            self.apply_listens();
            let pending = std::mem::take(&mut self.pending_notify);
            if !pending.is_empty() {
                self.db.notifications().publish(self.backend_pid, &pending);
            }
        } else {
            self.pending_listen.clear();
            self.pending_notify.clear();
        }
        result
    }

    /// Temporary tables' ON COMMIT actions, run just before the commit.
    fn apply_on_commit(&mut self, txn: &mut Txn) {
        let entries = std::mem::take(&mut self.on_commit);
        for (oid, action) in entries {
            let Some(t) = txn.catalog().table_by_oid(oid).cloned() else { continue };
            match action {
                pgmem_ir::OnCommit::DeleteRows => {
                    txn.truncate(oid);
                    self.on_commit.push((oid, action));
                }
                pgmem_ir::OnCommit::Drop => {
                    let cat = txn.catalog_mut();
                    cat.drop_comments(oid);
                    cat.drop_table(&t.qualified());
                }
                pgmem_ir::OnCommit::PreserveRows => {}
            }
        }
    }

    /// Commits `txn`, re-checking its inserts against expression and partial unique indexes
    /// under the commit lock (#317). Details show what the current role may read.
    fn commit_rechecked(&self, txn: Txn) -> SqlResult<()> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let env = self.env();
        let state = StatementState::default();
        txn.commit_checked(|txn, table| crate::dml::commit_unique::recheck(txn, table, &env, &state))
    }

    /// Runs the deferred constraint checks and triggers before a commit, also those the triggers
    /// queue meanwhile (`AfterTriggerFireDeferred`); a failure rolls everything back. Notices
    /// go to `pending_notices`. The reported settings the triggers changed.
    pub(super) fn run_owed(&mut self) -> SqlResult<Vec<(String, String)>> {
        let mut reported = Vec::new();
        while !self.pending.is_empty() {
            let due = std::mem::take(&mut self.pending);
            reported.extend(self.run_deferred(due)?);
        }
        Ok(reported)
    }

    /// Runs `due` in order. The caller has set how long all of it together may wait
    /// ([`Txn::set_wait_limits`]).
    fn run_deferred(&mut self, due: Vec<Deferred>) -> SqlResult<Vec<(String, String)>> {
        let mut reported = Vec::new();
        let mut due = due.into_iter().peekable();
        while let Some(next) = due.next() {
            let mut checks = Vec::new();
            let mut events = Vec::new();
            // Runs of checks, and of triggers, share a statement.
            match next {
                check @ (Deferred::Check { .. } | Deferred::Referenced(_)) => {
                    checks.push(check);
                    while let Some(check) = due.next_if(|d| !matches!(d, Deferred::Trigger(_))) {
                        checks.push(check);
                    }
                }
                Deferred::Trigger(e) => {
                    events.push(e);
                    while let Some(Deferred::Trigger(e)) = due.next_if(|d| matches!(d, Deferred::Trigger(_))) {
                        events.push(e);
                    }
                }
            }
            // These need the open transaction (its types and catalog).
            let ctx = self.format_context();
            let mut env = self.env();
            let mut txn = self.txn.take().ok_or_else(|| SqlError::internal("no transaction"))?;
            let result = if events.is_empty() {
                self.check_constraints(&mut txn, checks).map(|()| None)
            } else {
                let _ctx = pgmem_types::context::enter(ctx);
                Arc::make_mut(&mut env.pending_tables).extend(events.iter().map(|e| e.table));
                let state = StatementState::default();
                let result = fire_events(&events, &mut txn, &env, &state);
                self.pending_notices.extend(state.notices.take());
                result.map(|()| Some(state))
            };
            self.txn = Some(txn);
            if let Some(state) = result? {
                reported.extend(self.absorb(&state));
            }
        }
        Ok(reported)
    }

    /// Runs deferred constraint checks.
    /// The caller has set how long all of them together may wait ([`Txn::set_wait_limits`]).
    fn check_constraints(&self, txn: &mut Txn, checks: Vec<Deferred>) -> SqlResult<()> {
        if checks.is_empty() {
            return Ok(());
        }
        let _ctx = pgmem_types::context::enter(self.format_context());
        let env = self.env();
        let state = StatementState::default();
        // READ COMMITTED deferred checks read the latest committed state; REPEATABLE READ and
        // SERIALIZABLE checks read the transaction snapshot (postgres-fidelity evidence).
        let entered = txn.isolation() == pgmem_storage::Isolation::ReadCommitted;
        if entered {
            let snapshot = txn.latest_snapshot();
            txn.enter_snapshot(snapshot);
        }
        // Details are limited to what the current role may read, as in the statement that
        // queued the check (which wrote nothing at this point).
        let snapshot = Arc::new(txn.catalog().clone());
        let result = crate::detail_privileges::as_reader(&snapshot, &env, || self.run_checks(txn, checks, &env, &state));
        if entered {
            txn.leave_snapshot();
        }
        // A check may have started over: a later cancel request is not for it.
        txn.end_restartable();
        result
    }

    fn run_checks(&self, txn: &mut Txn, checks: Vec<Deferred>, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
        for check in checks {
            let (oid, constraint, stored) = match check {
                Deferred::Check { table, constraint, stored } => (table, constraint, stored),
                Deferred::Referenced(gone) => {
                    crate::dml::check_referenced(&gone, txn)?;
                    continue;
                }
                Deferred::Trigger(_) => continue,
            };
            let catalog = txn.catalog().clone();
            let Some(def) = catalog.table_by_oid(oid).cloned() else { continue };
            let Some(con) = def.constraints.iter().find(|c| c.oid == constraint) else { continue };
            if !matches!(con.kind, ConstraintKind::ForeignKey { .. }) {
                let rules = Binder::new(&catalog, &[]).bind_row_rules(&def)?;
                crate::dml::check_deferred(&rules, &con.name, &stored, &EvalCtx::new(txn, &[], env, state))?;
                continue;
            }
            // The rows this transaction wrote lock their parents, waiting for a transaction
            // that deletes one.
            let mut rows: Vec<_> = txn.inserted(oid).into_iter().map(|(_, r)| r).collect();
            rows.iter_mut().for_each(|r| crate::dml::pad(r, &def));
            let ck = crate::dml::Checks { env, state };
            crate::dml::check_foreign_keys(&def, &rows.iter().map(|r| (None, r)).collect::<Vec<_>>(), txn, Some(constraint), ck)?;
        }
        Ok(())
    }

    /// `SET CONSTRAINTS {ALL | names} {DEFERRED | IMMEDIATE}`; IMMEDIATE runs the checks owed
    /// so far.
    pub(super) fn set_constraints(&mut self, names: &[ir::ObjectName], deferred: bool) -> SqlResult<QueryResult> {
        // Outside a block it warns, still checks the names, and has no lasting effect.
        let in_block = self.in_block();
        let catalog = self.catalog_snapshot();
        let mut chosen: Vec<Oid> = Vec::new();
        if names.is_empty() {
            self.constraint_modes.all = Some(deferred);
            self.constraint_modes.by_oid.clear();
        } else {
            let _ctx = pgmem_types::context::enter(self.format_context());
            for n in names {
                for (table, oid, name, deferrable) in constraints_named(&catalog, n)? {
                    if !deferrable {
                        if deferred {
                            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("constraint \"{name}\" is not deferrable")));
                        }
                        continue;
                    }
                    // A partition's foreign key, maybe of another name, follows its parent's.
                    let copies = crate::partition_fk::copies(&catalog, table, oid);
                    chosen.push(oid);
                    chosen.extend(copies.into_iter().map(|(_, c)| c.oid));
                }
            }
            for oid in &chosen {
                self.constraint_modes.by_oid.insert(*oid, deferred);
            }
        }
        if !in_block {
            self.constraint_modes = super::ConstraintModes::default();
            return Ok(QueryResult {
                tag: "SET CONSTRAINTS".into(),
                notices: vec![super::Notice {
                    severity: "WARNING",
                    code: code::NO_ACTIVE_SQL_TRANSACTION,
                    message: "SET CONSTRAINTS can only be used in transaction blocks".into(),
                }],
                ..Default::default()
            });
        }
        let mut result = tag("SET CONSTRAINTS");
        if !deferred && self.txn.is_some() {
            let is_due = |d: &Deferred| {
                names.is_empty()
                    || match d {
                        Deferred::Check { constraint, .. } => chosen.contains(constraint),
                        Deferred::Referenced(e) => chosen.contains(&e.constraint),
                        Deferred::Trigger(e) => chosen.contains(&e.constraint),
                    }
            };
            let (due, rest) = std::mem::take(&mut self.pending).into_iter().partition(is_due);
            self.pending = rest;
            let limits = self.wait_limits();
            if let Some(txn) = self.txn.as_mut() {
                txn.set_wait_limits(limits);
            }
            result.changed_settings = self.run_deferred(due)?;
            result.notices = std::mem::take(&mut self.pending_notices);
        }
        Ok(result)
    }

    /// ROLLBACK TO the savepoint at `depth`: forgets what was queued after it.
    pub(super) fn rollback_objects_to(&mut self, depth: usize, listens: usize, notifies: usize) {
        self.cursors.retain(|_, c| c.savepoint_depth <= depth || !c.in_txn);
        self.pending_listen.truncate(listens);
        self.pending_notify.truncate(notifies);
    }

    // ---- DISCARD, EXPLAIN, maintenance ---------------------------------------------------

    pub(super) fn discard(&mut self, kind: ir::DiscardKind) -> SqlResult<QueryResult> {
        use ir::DiscardKind as K;
        match kind {
            K::Plans => {
                // Each statement is analyzed again from its text: an enum label means what it does now.
                let (catalog, _) = self.next_catalog();
                for p in self.prepared.values_mut().filter(|p| !p.enums.is_empty()) {
                    let enums = crate::enum_labels::enums_named(&catalog, &p.stmt);
                    *p = Arc::new(PreparedStatement { enums, ..PreparedStatement::clone(p) });
                }
                Ok(tag("DISCARD PLANS"))
            }
            K::Sequences => {
                self.currval.clear();
                self.lastval = None;
                Ok(tag("DISCARD SEQUENCES"))
            }
            K::Temp => {
                self.discard_temp()?;
                Ok(tag("DISCARD TEMP"))
            }
            K::All => {
                if self.in_block() {
                    return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "DISCARD ALL cannot run inside a transaction block"));
                }
                self.cursors.clear();
                self.prepared.clear();
                self.pending_listen.push(None);
                self.apply_listens();
                self.reset(Some("session_authorization"))?;
                self.reset(None)?;
                self.currval.clear();
                self.lastval = None;
                self.discard_temp()?;
                Ok(tag("DISCARD ALL"))
            }
        }
    }

    /// Drops the session's temporary objects inside the current transaction.
    fn discard_temp(&mut self) -> SqlResult<()> {
        let Some(temp) = self.temp_schema.clone() else { return Ok(()) };
        let env = self.env();
        let Some(txn) = self.txn.as_mut() else { return Ok(()) };
        txn.begin_statement()?;
        txn.begin_restartable();
        if txn.catalog().schema(&temp).is_none() {
            return Ok(());
        }
        crate::temp_schema::lock_with_users(&temp, txn, &env)?;
        let before = txn.catalog().clone();
        crate::temp_schema::drop_with_users(&temp, txn, &env, &StatementState::default())?;
        crate::ddl_claims::claim_changes(&before, txn)
    }

    /// EXPLAIN: the statement is analyzed (and run, with ANALYZE) and its plan shown, where
    /// it is known (`explain`).
    pub(super) fn explain(&mut self, e: &ir::Explain, param_types: &[Type], params: &[Value]) -> SqlResult<QueryResult> {
        if e.timing == Some(true) && !e.analyze {
            return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, "EXPLAIN option TIMING requires ANALYZE"));
        }
        let plan = if e.analyze {
            let (prepared, types) = match &e.statement {
                Statement::Execute { .. } => (true, None),
                // (Its errors are the statement's to report.)
                stmt => (false, self.describe_lenient(&self.next_catalog().0, stmt, param_types).ok().map(|d| d.param_types)),
            };
            self.analyzing = Some(Analyzing { prepared, verbose: e.verbose, types, plan: None });
            let result = self.run_in_txn(&e.statement, param_types, params);
            let plan = self.analyzing.take().and_then(|a| a.plan);
            let rows = result?.rows.len();
            Some(plan.and_then(|p| p.returned(rows)).unwrap_or_else(|| Plan::unknown_with(rows)))
        } else {
            // Even without ANALYZE, EXPLAIN starts an executor and takes the first snapshot.
            if let Some(txn) = self.txn.as_mut() {
                txn.begin_statement()?;
            }
            match &e.statement {
                Statement::Execute { name, args } => {
                    let (p, values) = self.prepared_with(name, args)?;
                    // Only the plan is made: what runs next is not a generic plan because of it.
                    let generic = std::mem::take(&mut self.generic_plan)
                        || self.env().setting("plan_cache_mode").is_some_and(|m| m.eq_ignore_ascii_case("force_generic_plan"));
                    self.check_plan(&p.stmt, &p.param_types, if generic { &[] } else { &values })?;
                    self.plan_of(&p.stmt, &p.param_types, &values, (true, e.verbose))?
                }
                stmt => {
                    let types = self.describe_lenient(&self.next_catalog().0, stmt, param_types)?.param_types;
                    self.check_plan(stmt, &types, params)?;
                    self.plan_of(stmt, &types, params, (false, e.verbose))?
                }
            }
        };
        let plan = plan.unwrap_or_else(Plan::unknown);
        let ty = if e.format == ir::ExplainFormat::Json { Type::Json } else { Type::Text };
        let value = |s: String| if ty == Type::Json { Value::Json(s) } else { Value::Text(s) };
        let show =
            Show { costs: e.costs, timing: e.timing.unwrap_or(e.analyze), summary: e.summary.unwrap_or(e.analyze), analyze: e.analyze };
        let lines = plan.render(e.format, show);
        Ok(QueryResult {
            columns: vec![OutCol::new("QUERY PLAN", ty.clone())],
            returns_rows: true,
            tag: "EXPLAIN".into(),
            rows: lines.into_iter().map(|l| vec![value(l)]).collect(),
            ..Default::default()
        })
    }

    /// Fails as PostgreSQL's planner does on `stmt` with these parameters (none for a generic plan).
    fn check_plan(&mut self, stmt: &Statement, types: &[Type], params: &[Value]) -> SqlResult<()> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let (catalog, _) = self.next_catalog();
        let env = self.env();
        let state = StatementState::default();
        let Some(txn) = self.txn.as_ref() else { return Ok(()) };
        let binder = Binder::new(&catalog, types);
        binder.set_rls(crate::rls::RlsUser::from_env(&catalog, &env));
        let top = Level::new(Scope::default());
        let planned = crate::statement::plan_statement(stmt, &binder, &Ctx::new(&top), txn, params, &env, &state);
        // An immutable function of the user's may have raised some.
        self.pending_notices.extend(state.notices.take());
        planned.map(drop)
    }

    /// The plan of a statement run with `values`; `prepared`: it may be a generic plan.
    fn plan_of(&self, stmt: &Statement, types: &[Type], values: &[Value], (prepared, verbose): (bool, bool)) -> SqlResult<Option<Plan>> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let Some(txn) = self.txn.as_ref() else { return Ok(None) };
        plan_in(&self.next_catalog().0, (txn, &self.env()), stmt, (types, values), (prepared, verbose))
    }

    pub(super) fn cluster_refused_in_block(&self, table: &ir::ObjectName, index: Option<&str>) -> bool {
        let _ctx = pgmem_types::context::enter(self.format_context());
        crate::cluster::refused_in_block(&self.catalog_snapshot(), table, index)
    }

    /// VACUUM / ANALYZE / database-wide CLUSTER: checked, and noted in the statistics; `VACUUM (FULL)` and
    /// `CLUSTER` give each table new files.
    pub(super) fn maintenance(
        &mut self,
        tag_name: &str,
        tables: &[ir::ObjectName],
        in_block_ok: bool,
        (full, analyze, skip_locked): (bool, bool, bool),
    ) -> SqlResult<QueryResult> {
        // After its first statement a pipeline is an implicit transaction block (PostgreSQL 18; 16 has a message of
        // its own for it). The command would wait for the locks of that transaction.
        if !in_block_ok && (self.in_block() || (self.pipeline && self.pipeline_ran)) {
            return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, format!("{tag_name} cannot run inside a transaction block")));
        }
        self.check_relations(tables)?;
        // ANALYZE in a transaction block holds SHARE UPDATE EXCLUSIVE on each table and reads
        // its indexes.
        if tag_name == "ANALYZE" && self.txn.is_some() {
            let limits = self.wait_limits();
            let catalog = self.catalog_snapshot();
            let Some(txn) = self.txn.as_mut() else { return Ok(tag(tag_name)) };
            txn.set_wait_limits(limits);
            let mut waited = false;
            for t in tables {
                if let Ok(Some(pgmem_catalog::Relation::Table(def))) = catalog.find_relation(t) {
                    waited |= txn.lock_relation(def.oid, crate::lock_levels::SHARE_UPDATE_EXCLUSIVE)?;
                    for i in &def.indexes {
                        txn.lock_relation(i.oid, crate::lock_levels::ACCESS_SHARE)?;
                    }
                    crate::ddl_claims::await_relation_row(txn, def.oid)?;
                }
            }
            // One that was dropped or renamed meanwhile is not there any more.
            if waited {
                let (catalog, _) = self.next_catalog();
                let _ctx = pgmem_types::context::enter(self.format_context());
                exist(&catalog, tables)?;
            }
        }
        if matches!(tag_name, "VACUUM" | "ANALYZE") {
            let notices = self.note_maintenance(tables, (tag_name == "VACUUM", full, analyze, skip_locked))?;
            return Ok(QueryResult { notices, ..tag(tag_name) });
        }
        if tag_name == "CLUSTER" {
            return Ok(QueryResult { notices: self.cluster_marked()?, ..tag(tag_name) });
        }
        Ok(tag(tag_name))
    }

    /// What `VACUUM` and `ANALYZE` of `tables`, or of every table, leave in `pg_stat_all_tables`. Returns a
    /// warning for each table the role may not maintain, which is skipped.
    fn note_maintenance(
        &self,
        tables: &[ir::ObjectName],
        (vacuum, full, analyze, skip_locked): (bool, bool, bool, bool),
    ) -> SqlResult<Vec<Notice>> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let catalog = self.catalog_snapshot();
        // Each with whether the statement names it: a partition can be there twice, by its name and for its parent.
        let mut targets: Vec<(std::sync::Arc<pgmem_catalog::TableDef>, bool)> = Vec::new();
        for name in tables {
            if let Some(pgmem_catalog::Relation::Table(t)) = catalog.find_relation(name)? {
                let partitions = catalog.partition_descendants(t.oid);
                targets.push((t, true));
                targets.extend(partitions.into_iter().map(|p| (p, false)));
            }
        }
        if tables.is_empty() {
            targets.extend(catalog.tables().cloned().map(|t| (t, false)));
        }
        // `vacuum_is_permitted_for_relation`: each partition is checked for itself.
        let env = self.env();
        let role = crate::roles::current_role(&env);
        let mut notices = Vec::new();
        if !crate::roles::owns_database(&catalog, &env, &env.database) {
            targets.retain(|(t, _)| {
                let permitted = crate::roles::has_privilege(&catalog, &env, &role, &pgmem_catalog::GrantObject::Relation(t.oid), 'm');
                if !permitted {
                    let command = if vacuum { "vacuum" } else { "analyze" };
                    let message = format!("permission denied to {command} \"{}\", skipping it", t.name);
                    notices.push(Notice { severity: "WARNING", code: code::WARNING, message });
                }
                permitted
            });
        }
        let now = self.clock.now_micros();
        for (t, named) in &targets {
            // A partitioned table has no rows to vacuum.
            if vacuum && !catalog.is_partitioned(t.oid) {
                if !full {
                    self.db.stats().vacuumed(t.oid, now);
                } else if !self.copy_when_free(t, skip_locked, |_, _| true)? {
                    // Not analyzed either. Only an entry the statement names gets a warning (`vacuum_open_relation`).
                    if *named {
                        let message = format!("skipping vacuum of \"{}\" --- lock not available", t.name);
                        notices.push(Notice { severity: "WARNING", code: code::LOCK_NOT_AVAILABLE, message });
                    }
                    continue;
                }
            }
            if analyze {
                self.db.stats().analyzed(t.oid, now);
            }
        }
        Ok(notices)
    }

    /// `CLUSTER` without a table: copies every table that is marked as clustered on an index
    /// (`get_tables_to_cluster`). Returns a warning for each the role may not maintain, which is skipped.
    fn cluster_marked(&self) -> SqlResult<Vec<Notice>> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        let catalog = self.catalog_snapshot();
        let env = self.env();
        let role = crate::roles::current_role(&env);
        let marked = |t: &pgmem_catalog::TableDef| t.indexes.iter().any(|i| i.clustered);
        let mut notices = Vec::new();
        // `cluster_is_permitted_for_relation`
        let mut permitted = |catalog: &Catalog, t: &pgmem_catalog::TableDef| {
            let permitted = crate::roles::has_privilege(catalog, &env, &role, &pgmem_catalog::GrantObject::Relation(t.oid), 'm');
            if !permitted {
                let message = format!("permission denied to cluster \"{}\", skipping it", t.name);
                notices.push(Notice { severity: "WARNING", code: code::WARNING, message });
            }
            permitted
        };
        for t in catalog.tables().filter(|t| marked(t)) {
            if permitted(&catalog, t) {
                // Checked again under the lock.
                self.copy_when_free(t, false, |catalog, t| permitted(catalog, t) && marked(t))?;
            }
        }
        Ok(notices)
    }

    /// Copies `table` in a transaction of its own (`vacuum_rel`, `cluster_rel`), once no other uses it and if it
    /// is still there and `wanted`. False: `skip_locked`, and another transaction uses it.
    fn copy_when_free(
        &self,
        table: &pgmem_catalog::TableDef,
        skip_locked: bool,
        wanted: impl FnOnce(&Catalog, &pgmem_catalog::TableDef) -> bool,
    ) -> SqlResult<bool> {
        let mut txn = self.db.begin(pgmem_storage::Isolation::ReadCommitted);
        txn.set_backend_pid(self.backend_pid);
        txn.set_now(self.clock.now_micros());
        txn.set_wait_limits(self.wait_limits());
        txn.begin_statement()?;
        match txn.lock_table(table.oid, &table.name, crate::lock_levels::ACCESS_EXCLUSIVE, skip_locked) {
            Err(e) if skip_locked && e.code == code::LOCK_NOT_AVAILABLE => return Ok(false),
            locked => locked?,
        };
        txn.begin_statement()?;
        if let Some(t) = txn.catalog().table_by_oid(table.oid).cloned()
            && wanted(txn.catalog(), &t)
        {
            crate::scan_counts::copied(&mut txn, &t, true);
            txn.commit()?;
        }
        Ok(true)
    }

    /// `LOCK [TABLE] [ONLY] name [, ...] [IN mode MODE] [NOWAIT]`: each table with its
    /// partitions (not with ONLY), each view with the relations it reads.
    pub(super) fn lock_tables(&mut self, tables: &[(ir::ObjectName, bool)], mode: u8, nowait: bool) -> SqlResult<QueryResult> {
        if !self.in_block() {
            return Err(SqlError::new(code::NO_ACTIVE_SQL_TRANSACTION, "LOCK TABLE can only be used in transaction blocks"));
        }
        let _ctx = pgmem_types::context::enter(self.format_context());
        let catalog = self.catalog_snapshot();
        let limits = self.wait_limits();
        let Some(txn) = self.txn.as_mut() else { return Ok(tag("LOCK TABLE")) };
        txn.set_wait_limits(limits);
        for (name, only) in tables {
            for (oid, rel_name) in crate::lock_levels::lock_statement_targets(&catalog, name, *only)? {
                txn.lock_table(oid, &rel_name, mode, nowait)?;
            }
        }
        Ok(tag("LOCK TABLE"))
    }

    fn check_relations(&self, tables: &[ir::ObjectName]) -> SqlResult<()> {
        let _ctx = pgmem_types::context::enter(self.format_context());
        exist(&self.catalog_snapshot(), tables)
    }

    /// Whether the session is outside any transaction (notifications are delivered then).
    pub fn is_idle(&self) -> bool {
        self.txn.is_none() && self.status == TxStatus::Idle
    }

    /// Forgets this session's LISTEN registrations (at disconnect).
    pub(super) fn unregister_listener(&self) {
        self.db.notifications().remove(self.backend_pid);
        self.db.advisory_release(self.backend_pid, false);
        self.db.advisory_release(self.backend_pid, true);
    }
}

/// The channel set type the session keeps.
pub(super) type Channels = BTreeSet<String>;

/// A query PostgreSQL keeps the generic plan of from the sixth execution on, when its tables
/// have no statistics: one table (no join), `LIMIT`, no `ORDER BY`, no set operation.
fn keeps_generic_plan(stmt: &Statement) -> bool {
    let Statement::Query(q) = stmt else { return false };
    let ir::SetExpr::Select(s) = &q.body else { return false };
    q.limit.is_some() && q.order_by.is_empty() && s.from.len() == 1 && matches!(s.from[0], ir::TableRef::Table { .. })
}

/// Whether a client is told the same type for both: every anonymous record is `record`.
fn same_type(a: &Type, b: &Type) -> bool {
    let record = |t: &Type| match t {
        Type::Record => true,
        Type::Composite(oid) => pgmem_types::usertype::is_blessed(*oid),
        _ => false,
    };
    a == b || record(a) && record(b)
}

/// Fires deferred constraint triggers. Each starts on a fresh snapshot, at READ COMMITTED.
fn fire_events(events: &[Arc<DeferredEvent>], txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let catalog = Arc::new(txn.catalog().clone());
    let result = crate::detail_privileges::as_reader(&catalog, env, || {
        events.iter().try_for_each(|e| {
            txn.begin_statement()?;
            crate::triggers::fire_deferred(e, txn, env, state)
        })
    });
    txn.end_restartable();
    // The statements inside the triggers start over on their own; nothing can rerun the triggers.
    result.map_err(|e| if e.code == code::STATEMENT_RESTART { super::gave_up(None) } else { e })
}

/// The constraints `name` stands for in SET CONSTRAINTS (`AfterTriggerSetState`): those of that
/// name in its schema, or in the first schema of the search path that has one. For each its
/// table, OID, name and whether it is deferrable.
fn constraints_named(catalog: &pgmem_catalog::Catalog, name: &ir::ObjectName) -> SqlResult<Vec<(Oid, Oid, String, bool)>> {
    let base = name.base();
    let in_schema = |schema: &str| -> Vec<(Oid, Oid, String, bool)> {
        let tables = catalog.tables().filter(|t| t.schema == schema);
        let mut found: Vec<_> = tables
            .flat_map(|t| t.constraints.iter().filter(|c| c.name == base).map(|c| (t.oid, c.oid, c.name.clone(), c.deferrable)))
            .collect();
        let triggers = catalog.triggers().filter(|t| t.constraint != 0 && t.constraint_name == base);
        found.extend(
            triggers
                .filter(|t| catalog.table_by_oid(t.table).is_some_and(|r| r.schema == schema))
                .map(|t| (t.table, t.constraint, t.constraint_name.clone(), t.deferrable)),
        );
        found
    };
    let found = match name.schema() {
        Some(s) => {
            let temp = pgmem_types::context::search_path().temp_schema.filter(|_| s == "pg_temp");
            let s = temp.as_deref().unwrap_or(s);
            if !catalog.schema_exists(s) {
                return Err(SqlError::new(code::INVALID_SCHEMA_NAME, format!("schema \"{s}\" does not exist")));
            }
            in_schema(s)
        }
        None => catalog.resolved_search_path().iter().map(|s| in_schema(s)).find(|f| !f.is_empty()).unwrap_or_default(),
    };
    if found.is_empty() {
        return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{base}\" does not exist")));
    }
    Ok(found)
}

/// What EXPLAIN ANALYZE needs of the statement it runs.
pub(super) struct Analyzing {
    /// Whether that is an EXECUTE, whose plan may be a generic one.
    prepared: bool,
    verbose: bool,
    /// The types of the parameters, where they are not the prepared statement's.
    types: Option<Vec<Type>>,
    /// The plan, with what its nodes do, where it is known.
    plan: Option<Plan>,
}

impl Analyzing {
    /// Works out the plan of `stmt`, which is about to run on the snapshot of `txn`. An error is the
    /// statement's to report.
    pub(super) fn plan(&mut self, catalog: &Catalog, (txn, env): (&Txn, &SessionEnv), stmt: &Statement, types: &[Type], values: &[Value]) {
        let types = self.types.as_deref().unwrap_or(types);
        let plan = plan_in(catalog, (txn, env), stmt, (types, values), (self.prepared, self.verbose)).ok().flatten();
        let state = StatementState::default();
        self.plan = plan.and_then(|p| p.measured(catalog, stmt, types, &EvalCtx::new(txn, values, env, &state)).ok().flatten());
    }
}

/// The plan of `stmt` run with `values` of these `types` in `txn`.
fn plan_in(
    catalog: &Catalog,
    (txn, env): (&Txn, &SessionEnv),
    stmt: &Statement,
    (types, values): (&[Type], &[Value]),
    (prepared, verbose): (bool, bool),
) -> SqlResult<Option<Plan>> {
    let is = |setting: &str, value: &str| env.setting(setting).is_some_and(|v| v.eq_ignore_ascii_case(value));
    let state = StatementState::default();
    let run = |e: &ir::Expr| {
        let binder = Binder::new(catalog, types);
        let (bound, ty) = binder.bind_expr(e, &Ctx::new(&Level::new(Scope::default())))?;
        let value = crate::eval::eval(&bound, &[], &EvalCtx::new(txn, values, env, &state))?;
        Ok((value, ty))
    };
    let cx = crate::explain::Context {
        types,
        values,
        run: &run,
        generic: prepared && is("plan_cache_mode", "force_generic_plan"),
        pruning: !is("enable_partition_pruning", "off"),
        seqscan: !is("enable_seqscan", "off"),
        sort: !is("enable_sort", "off"),
        verbose,
    };
    crate::deparse::guarded(|| Plan::of(catalog, stmt, &cx))
}
