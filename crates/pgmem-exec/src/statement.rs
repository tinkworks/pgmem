//! Running a query or DML statement inside a transaction, including statements whose WITH
//! holds data-modifying queries (`WITH d AS (DELETE ... RETURNING *) INSERT ... SELECT * FROM d`).
//!
//! As in Postgres, every WITH query runs exactly once, in order, and every part of the
//! statement reads the snapshot taken at its start: the main query does not see the rows the
//! WITH queries changed, only what they RETURNed.

use crate::bind::{self, Binder, CteBinding, Ctx};
use crate::eval::{EvalCtx, StatementState};
use crate::fold::{Part, WithPart};
use crate::plan::OutCol;
use crate::run::run_query;
use crate::session::{QueryResult, SessionEnv};
use pgmem_ir::{self as ir, Statement};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::rc::Rc;

/// The top-level WITH that has to run before the statement: any WITH of a DML statement, or a
/// query's WITH that contains a data-modifying query.
pub(crate) fn leading_with(stmt: &Statement) -> Option<&ir::With> {
    match stmt {
        Statement::Query(q) => q.with.as_ref().filter(|w| w.ctes.iter().any(|c| matches!(c.query.body, ir::SetExpr::Dml(_)))),
        Statement::Insert(i) => i.with.as_ref(),
        Statement::Update(u) => u.with.as_ref(),
        Statement::Delete(d) => d.with.as_ref(),
        Statement::Merge(m) => m.with.as_ref(),
        _ => None,
    }
}

fn with_of(stmt: &mut Statement) -> Option<&mut Option<ir::With>> {
    Some(match stmt {
        Statement::Query(q) => &mut q.with,
        Statement::Insert(i) => &mut i.with,
        Statement::Update(u) => &mut u.with,
        Statement::Delete(d) => &mut d.with,
        Statement::Merge(m) => &mut m.with,
        _ => return None,
    })
}

fn without_with(stmt: &Statement) -> Statement {
    let mut s = stmt.clone();
    if let Some(with) = with_of(&mut s) {
        *with = None;
    }
    s
}

/// Runs the WITH queries of `stmt` (see [`leading_with`]), then its body.
#[allow(clippy::too_many_arguments)]
pub(crate) fn exec_with(
    stmt: &Statement,
    with: &ir::With,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    txn.freeze_reads();
    let result = run_with(stmt, with, binder, ctx, txn, params, env, state);
    txn.thaw_reads();
    result
}

#[allow(clippy::too_many_arguments)]
fn run_with(
    stmt: &Statement,
    with: &ir::With,
    binder: &Binder,
    outer: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let mut ctx = outer.fresh(outer.clause);
    let body = without_with(stmt);
    // Data-modifying WITH queries nothing reads run after the main statement, last to first,
    // as Postgres runs them (`ExecPostprocessPlan` over `es_auxmodifytables`, built with
    // `lcons`): they see the statement's snapshot, and a row an earlier-run part already
    // changed is self-modified for them. Each keeps its own scope: the WITH names before it.
    let mut deferred: Vec<(&Statement, Ctx)> = Vec::new();
    let mut uses = Vec::new();
    // Plans the whole statement ahead of running it, which folds everything again: of the notices of
    // functions it calls, one set stays, that of the plan if it fails.
    let noticed = state.notices.borrow().len();
    let plan_ahead = |txn: &Txn, before: usize| {
        let folded = state.notices.borrow().len();
        let planned = plan_statement(stmt, binder, outer, txn, params, env, state);
        let mut notices = state.notices.borrow_mut();
        if planned.is_ok() {
            notices.truncate(before);
        } else {
            notices.drain(noticed..folded);
        }
        planned
    };
    for (i, cte) in with.ctes.iter().enumerate() {
        if with.ctes[..i].iter().any(|c| c.name == cte.name) {
            return Err(SqlError::new(code::DUPLICATE_ALIAS, format!("WITH query name \"{}\" specified more than once", cte.name)));
        }
        let binding = match &cte.query.body {
            ir::SetExpr::Dml(inner) if leading_with(inner).is_none() && !cte_is_read(&cte.name, &with.ctes[i + 1..], &body) => {
                deferred.push((inner, ctx.fresh(ctx.clause)));
                let cols = match inner.as_ref() {
                    Statement::Insert(ins) => bind::bind_insert(binder, ins, &ctx)?.returning_cols,
                    Statement::Update(u) => bind::bind_update(binder, u, &ctx)?.returning_cols,
                    Statement::Delete(d) => bind::bind_delete(binder, d, &ctx)?.returning_cols,
                    Statement::Merge(m) => bind::merge::bind_merge(binder, m, &ctx)?.returning_cols,
                    _ => Vec::new(),
                };
                dml_binding(cte, &cols, binder)?
            }
            ir::SetExpr::Dml(inner) => {
                if leading_with(inner).is_some() {
                    return Err(bind::dml_not_top_level());
                }
                let id = binder.fresh_id();
                let r = exec_statement(inner, binder, &ctx, txn, params, env, state)?;
                let mut columns: Vec<_> = r.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
                if r.returns_rows {
                    bind::rename_columns(&mut columns, &cte.columns, &cte.name)?;
                }
                state.ctes.borrow_mut().insert(id.0, Rc::new(r.rows));
                let collations = r.columns.iter().map(|c| c.collation).collect();
                CteBinding {
                    name: cte.name.clone(),
                    id,
                    columns,
                    collations,
                    no_returning: !r.returns_rows,
                    typmods: Vec::new(),
                    transition: false,
                }
            }
            _ => {
                let (plan, binding) = binder.bind_cte(cte, with.recursive, &ctx)?;
                let ectx = EvalCtx::new(txn, params, env, state);
                let before = state.notices.borrow().len();
                let (plan, binding) = match crate::fold::cte(plan, None, &ectx) {
                    Ok(plan) => (plan, binding),
                    // An error of a column nothing reads is none if the query is inlined.
                    Err(_) => {
                        let live = plan_ahead(txn, before)?.into_iter().nth(i).and_then(|u| u.live);
                        let (plan, binding) = binder.bind_cte(cte, with.recursive, &ctx)?;
                        (crate::fold::cte(plan, live, &ectx)?, binding)
                    }
                };
                // What reads a constant of a query that is inlined is folded with it.
                if crate::fold::has_constants(&plan, &ectx) {
                    if uses.is_empty() {
                        let folded = state.notices.borrow().len();
                        uses = plan_ahead(txn, folded)?;
                    }
                    if let Some(u) = uses.get_mut(i) {
                        state.cte_constants.borrow_mut().insert(plan.id.0, std::mem::take(&mut u.constants));
                    }
                }
                let rows = crate::run::materialize_cte(&plan, &ectx)?;
                state.ctes.borrow_mut().insert(plan.id.0, Rc::new(rows));
                binding
            }
        };
        ctx.ctes.push(binding);
    }
    let result = exec_statement(&body, binder, &ctx, txn, params, env, state)?;
    for (inner, scope) in deferred.iter().rev() {
        exec_statement(inner, binder, scope, txn, params, env, state)?;
    }
    Ok(result)
}

/// Plans a query or DML statement without running it, for the errors of PostgreSQL's planner: a
/// constant expression that fails, or ON CONFLICT columns without a unique index. Says for each
/// query of a [`leading_with`] how it is used.
pub(crate) fn plan_statement(
    stmt: &Statement,
    binder: &Binder,
    ctx: &Ctx,
    txn: &Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<crate::fold::WithUse>> {
    let mut ctx = ctx.fresh(ctx.clause);
    let mut parts = Vec::new();
    let copy;
    let body = match leading_with(stmt) {
        None => stmt,
        Some(with) => {
            for cte in &with.ctes {
                let (part, binding) = match &cte.query.body {
                    ir::SetExpr::Dml(inner) => {
                        let (part, cols) = bind_part(inner, binder, &ctx, env, state)?;
                        (WithPart::Modify(part), dml_binding(cte, &cols, binder)?)
                    }
                    _ => {
                        let (plan, binding) = binder.bind_cte(cte, with.recursive, &ctx)?;
                        (WithPart::Select(Box::new(plan)), binding)
                    }
                };
                parts.push(part);
                ctx.ctes.push(binding);
            }
            copy = without_with(stmt);
            &copy
        }
    };
    let (body, _) = bind_part(body, binder, &ctx, env, state)?;
    crate::fold::statement(parts, body, &EvalCtx::new(txn, params, env, state))
}

/// A statement without its WITH, bound to be planned, and the columns it returns.
fn bind_part(stmt: &Statement, binder: &Binder, ctx: &Ctx, env: &SessionEnv, state: &StatementState) -> SqlResult<(Part, Vec<OutCol>)> {
    // A statement on a table with rules is not planned as written.
    let ruled = !matches!(crate::rules::apply(stmt, binder, ctx, env, state), Ok(None));
    let (part, cols) = match stmt {
        Statement::Query(q) => {
            let q = binder.bind_query(q, ctx)?;
            (Part::Query(Box::new(q.rel)), q.columns)
        }
        Statement::Insert(i) => {
            let mut plan = bind::bind_insert(binder, i, ctx)?;
            let cols = std::mem::take(&mut plan.returning_cols);
            (Part::Insert(Box::new(plan)), cols)
        }
        Statement::Update(u) => {
            let mut plan = bind::bind_update(binder, u, ctx)?;
            let cols = std::mem::take(&mut plan.returning_cols);
            (Part::Update(Box::new(plan)), cols)
        }
        Statement::Delete(d) => {
            let mut plan = bind::bind_delete(binder, d, ctx)?;
            let cols = std::mem::take(&mut plan.returning_cols);
            (Part::Delete(Box::new(plan)), cols)
        }
        Statement::Merge(m) => {
            let mut plan = bind::merge::bind_merge(binder, m, ctx)?;
            let cols = std::mem::take(&mut plan.returning_cols);
            (Part::Merge(Box::new(plan)), cols)
        }
        _ => (Part::Nothing, Vec::new()),
    };
    Ok((if ruled { Part::Nothing } else { part }, cols))
}

/// What reads the data-modifying WITH query `cte`, which returns `cols`, sees of it.
fn dml_binding(cte: &ir::Cte, cols: &[OutCol], binder: &Binder) -> SqlResult<CteBinding> {
    let mut columns: Vec<_> = cols.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
    if !columns.is_empty() {
        bind::rename_columns(&mut columns, &cte.columns, &cte.name)?;
    }
    let collations = cols.iter().map(|c| c.collation).collect();
    Ok(CteBinding {
        name: cte.name.clone(),
        id: binder.fresh_id(),
        no_returning: columns.is_empty(),
        columns,
        collations,
        typmods: Vec::new(),
        transition: false,
    })
}

/// Whether WITH query `name` is read by a later WITH query or by the main statement: a
/// one-part relation of that name anywhere in them. Conservative: a table of the same name
/// counts as a read, which only keeps the query running first, as before.
fn cte_is_read(name: &str, later: &[ir::Cte], body: &Statement) -> bool {
    let needle = format!("{:?}", ir::ObjectName(vec![name.to_owned()]));
    later.iter().any(|c| format!("{:?}", c.query).contains(&needle)) || format!("{body:?}").contains(&needle)
}

/// The result columns of a statement with a leading WITH, binding without running it.
pub(crate) fn describe_with(stmt: &Statement, binder: &Binder, ctx: &Ctx) -> SqlResult<Option<Vec<OutCol>>> {
    let Some(with) = leading_with(stmt) else { return Ok(None) };
    describe_parts(with, &without_with(stmt), binder, ctx)
}

/// [`describe_with`] that binds `stmt` itself, not a copy of a part of it: the binder notes some
/// expressions and names by their address.
pub(crate) fn describe_in_place(stmt: &mut Statement, binder: &Binder, ctx: &Ctx) -> SqlResult<Option<Vec<OutCol>>> {
    if leading_with(stmt).is_none() {
        return Ok(None);
    }
    let Some(with) = with_of(stmt).and_then(Option::take) else { return Ok(None) };
    let columns = describe_parts(&with, stmt, binder, ctx);
    if let Some(place) = with_of(stmt) {
        *place = Some(with);
    }
    columns
}

fn describe_parts(with: &ir::With, body: &Statement, binder: &Binder, ctx: &Ctx) -> SqlResult<Option<Vec<OutCol>>> {
    let mut ctx = ctx.fresh(ctx.clause);
    for cte in &with.ctes {
        let binding = match &cte.query.body {
            ir::SetExpr::Dml(inner) => {
                let cols = match inner.as_ref() {
                    _ if leading_with(inner).is_some() => return Err(bind::dml_not_top_level()),
                    Statement::Insert(i) => bind::bind_insert(binder, i, &ctx)?.returning_cols,
                    Statement::Update(u) => bind::bind_update(binder, u, &ctx)?.returning_cols,
                    Statement::Delete(d) => bind::bind_delete(binder, d, &ctx)?.returning_cols,
                    Statement::Merge(m) => bind::merge::bind_merge(binder, m, &ctx)?.returning_cols,
                    _ => Vec::new(),
                };
                dml_binding(cte, &cols, binder)?
            }
            _ => binder.bind_cte(cte, with.recursive, &ctx)?.1,
        };
        ctx.ctes.push(binding);
    }
    let cols = match body {
        Statement::Query(q) => binder.bind_query(q, &ctx)?.columns,
        Statement::Insert(i) => bind::bind_insert(binder, i, &ctx)?.returning_cols,
        Statement::Update(u) => bind::bind_update(binder, u, &ctx)?.returning_cols,
        Statement::Delete(d) => bind::bind_delete(binder, d, &ctx)?.returning_cols,
        Statement::Merge(m) => bind::merge::bind_merge(binder, m, &ctx)?.returning_cols,
        _ => Vec::new(),
    };
    Ok(match body {
        Statement::Query(_) => Some(cols),
        _ if cols.is_empty() => None,
        _ => Some(cols),
    })
}

/// Binds and runs a query or DML statement (anything else goes to DDL execution), then fires its
/// AFTER triggers unless it is a part of another statement.
pub(crate) fn exec_statement(
    stmt: &Statement,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    crate::after_triggers::statement(txn, env, state, |txn| exec_part(stmt, binder, ctx, txn, params, env, state))
}

fn exec_part(
    stmt: &Statement,
    binder: &Binder,
    ctx: &Ctx,
    txn: &mut Txn,
    params: &[Value],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    if let Some(with) = leading_with(stmt) {
        return exec_with(stmt, with, binder, ctx, txn, params, env, state);
    }
    match stmt {
        Statement::Insert(i) => crate::transition::check_target(&i.table)?,
        Statement::Update(u) => crate::transition::check_target(&u.table)?,
        Statement::Delete(d) => crate::transition::check_target(&d.table)?,
        _ => {}
    }
    if let Some(r) = crate::rules::apply(stmt, binder, ctx, env, state)? {
        return Ok(r);
    }
    let types = binder.params.borrow().clone();
    if let Some(r) = crate::triggers::instead_of(stmt, &types, txn, params, env, state)? {
        return Ok(r);
    }
    Ok(match stmt {
        Statement::Query(q) => {
            let bound = binder.bind_query(q, ctx)?;
            let ectx = EvalCtx::new(txn, params, env, state);
            let rows = run_query(bound.rel, &ectx)?;
            QueryResult { tag: format!("SELECT {}", rows.len()), columns: bound.columns, returns_rows: true, rows, ..Default::default() }
        }
        Statement::Insert(i) if let Some(root) = crate::partition::partitioned_target(txn.catalog(), &i.table) => {
            crate::partition::exec_insert(i, &root, binder, ctx, txn, params, env, state)?
        }
        Statement::Update(u) if let Some(root) = crate::partition::partitioned_target(txn.catalog(), &u.table) => {
            crate::partition::exec_update(u, &root, binder, ctx, txn, params, env, state)?
        }
        Statement::Delete(d) if let Some(root) = crate::partition::partitioned_target(txn.catalog(), &d.table) => {
            crate::partition::exec_delete(d, &root, binder, ctx, txn, params, env, state)?
        }
        Statement::Update(u) if let Some(root) = crate::inherit::target(txn.catalog(), &u.table, u.only) => {
            crate::inherit::exec_update(u, &root, binder, ctx, txn, params, env, state)?
        }
        Statement::Delete(d) if let Some(root) = crate::inherit::target(txn.catalog(), &d.table, d.only) => {
            crate::inherit::exec_delete(d, &root, binder, ctx, txn, params, env, state)?
        }
        Statement::Insert(i) => {
            let mut plan = bind::bind_insert(binder, i, ctx)?;
            // COPY reads a field at a time, and its errors name the line.
            if state.copy_rows.borrow().is_none() {
                crate::fold::insert(&mut plan, &EvalCtx::new(txn, params, env, state))?;
            }
            let r = crate::dml::exec_insert(&plan, txn, params, env, state)?;
            dml_result(format!("INSERT 0 {}", r.count), plan.returning_cols, r)
        }
        Statement::Update(u) => {
            let mut plan = bind::bind_update(binder, u, ctx)?;
            crate::fold::update(&mut plan, &EvalCtx::new(txn, params, env, state))?;
            let r = crate::dml::exec_update(&plan, txn, params, env, state)?;
            dml_result(format!("UPDATE {}", r.count), plan.returning_cols, r)
        }
        Statement::Delete(d) => {
            let mut plan = bind::bind_delete(binder, d, ctx)?;
            crate::fold::delete(&mut plan, &EvalCtx::new(txn, params, env, state))?;
            let r = crate::dml::exec_delete(&plan, txn, params, env, state)?;
            dml_result(format!("DELETE {}", r.count), plan.returning_cols, r)
        }
        Statement::Merge(m) => {
            let mut plan = bind::merge::bind_merge(binder, m, ctx)?;
            crate::fold::merge(&mut plan, &EvalCtx::new(txn, params, env, state))?;
            let r = crate::dml::exec_merge(&plan, txn, params, env, state)?;
            dml_result(format!("MERGE {}", r.count), plan.returning_cols, r)
        }
        Statement::Call { name, args } => crate::functions::call(name, args, binder, txn, params, env, state)?,
        other => crate::ddl::execute_ddl(other, txn, binder, env, state)?,
    })
}

pub(crate) fn dml_result(tag: String, cols: Vec<OutCol>, r: crate::dml::DmlResult) -> QueryResult {
    let returns_rows = !cols.is_empty();
    QueryResult { tag, columns: cols, returns_rows, rows: r.rows, ..Default::default() }
}
