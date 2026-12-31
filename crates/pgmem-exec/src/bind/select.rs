//! Query binding: WITH, SELECT, VALUES, set operations, FROM, ORDER BY, LIMIT.

use super::collate::Collation;
use super::describe::{Computed, Described, Doubt};
use super::expr::{common_of, contains_agg, contains_window, output_name};
use super::rls::LockedItems;
use super::{Binder, Clause, CteBinding, Ctx, Level, Scope, ScopeCol, collate};
use crate::cast::CoercionContext;
use crate::catalog_views::FromRelation;
use crate::collation::{self, Linguistic};
use crate::partition_prune::PruneHint;
use crate::plan::{AggCall, CtePlan, Expr, JoinKind, OutCol, Rel, SetOpKind, SortKey, WinCall};
use pgmem_catalog::Relation;
use pgmem_ir as ir;
use pgmem_types::{ErrorRef, SqlError, SqlResult, Type, Value, code};

/// A bound query: its plan and result columns.
#[derive(Clone, Debug)]
pub struct BoundQuery {
    pub rel: Rel,
    pub columns: Vec<OutCol>,
    /// The literals and parameters of the columns whose type is still unknown, by column: only the
    /// query of an INSERT ([`Clause::InsertSource`]) and the operands of a set operation
    /// ([`Clause::SetOperand`]) have them.
    pub untyped: Vec<(usize, Expr)>,
}

impl BoundQuery {
    fn new(rel: Rel, columns: Vec<OutCol>) -> BoundQuery {
        BoundQuery { rel, columns, untyped: Vec::new() }
    }
}

impl Binder<'_> {
    pub fn bind_query(&self, q: &ir::Query, ctx: &Ctx) -> SqlResult<BoundQuery> {
        let inherited_lock = self.take_lock_next();
        let clause = if keeps_untyped(ctx.clause) { ctx.clause } else { Clause::Other };
        let mut ctx = ctx.fresh(clause);
        let mut cte_plans = Vec::new();
        if let Some(with) = &q.with {
            for (i, cte) in with.ctes.iter().enumerate() {
                if with.ctes[..i].iter().any(|c| c.name == cte.name) {
                    return Err(SqlError::new(code::DUPLICATE_ALIAS, format!("WITH query name \"{}\" specified more than once", cte.name)));
                }
                let plan = self.bind_cte(cte, with.recursive, &ctx)?;
                cte_plans.push(plan.0);
                ctx.ctes.push(plan.1);
            }
        }
        if let Some(l) = q.locking.first()
            && !matches!(q.body, ir::SetExpr::Select(_))
        {
            return Err(lock_misuse(l, "UNION/INTERSECT/EXCEPT"));
        }
        let mut lock_targets = 0;
        let mut bound = match &q.body {
            ir::SetExpr::Select(s) => {
                let (b, n) = self.bind_select_locking(s, &q.order_by, &q.locking, inherited_lock, &ctx)?;
                lock_targets = n;
                b
            }
            body => {
                let mut b = self.bind_set_expr(body, &ctx)?;
                if !q.order_by.is_empty() {
                    b = self.order_by_outputs(b, &q.order_by, matches!(body, ir::SetExpr::SetOp { .. }), &ctx)?;
                }
                b
            }
        };
        if q.limit.is_some() || q.offset.is_some() {
            let as_int8 = |e: &ir::Expr, clause: Clause| -> SqlResult<Expr> {
                let (x, t) = self.bind_expr(e, &ctx.with_clause(clause))?;
                if contains_column(&x) {
                    let message = format!("argument of {} must not contain variables", clause.name());
                    return Err(SqlError::new(code::INVALID_COLUMN_REFERENCE, message));
                }
                super::coerce(self, x, &t, &Type::Int8, CoercionContext::Assignment)
            };
            let limit = q.limit.as_ref().map(|l| as_int8(l, Clause::Limit)).transpose()?;
            let offset = q.offset.as_ref().map(|o| as_int8(o, Clause::Offset)).transpose()?;
            if lock_targets > 0 {
                bound.rel = lock_rows(bound.rel, &q.locking, lock_targets, bound.columns.len(), limit, offset);
                lock_targets = 0;
            } else {
                bound.rel = if q.with_ties {
                    limit_with_ties(bound.rel, limit, offset)
                } else {
                    Rel::Limit { input: Box::new(bound.rel), limit, offset, ties: None }
                };
            }
        }
        if lock_targets > 0 {
            bound.rel = lock_rows(bound.rel, &q.locking, lock_targets, bound.columns.len(), None, None);
        }
        if !cte_plans.is_empty() {
            bound.rel = Rel::With { ctes: cte_plans, body: Box::new(bound.rel) };
        }
        Ok(bound)
    }

    pub(crate) fn bind_cte(&self, cte: &ir::Cte, recursive: bool, ctx: &Ctx) -> SqlResult<(CtePlan, CteBinding)> {
        let id = self.fresh_id();
        let self_ref = recursive && query_references(&cte.query, &cte.name);
        if self_ref {
            // WITH RECURSIVE name AS (non_recursive UNION [ALL] recursive)
            let ir::SetExpr::SetOp { op: ir::SetOperator::Union, all, left, right } = &cte.query.body else {
                return Err(SqlError::new(
                    code::INVALID_RECURSION,
                    format!("recursive query \"{}\" does not have the form non-recursive-term UNION [ALL] recursive-term", cte.name),
                ));
            };
            if in_set(left, &cte.name) {
                return Err(SqlError::new(
                    code::INVALID_RECURSION,
                    format!("recursive reference to query \"{}\" must not appear within its non-recursive term", cte.name),
                ));
            }
            let base_level = Level::new(Scope::default());
            let base = self.bind_set_expr(left, &ctx.from_item(&[&base_level]))?;
            let mut columns: Vec<(String, Type)> = base.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
            rename_columns(&mut columns, &cte.columns, &cte.name)?;
            let step_level = Level::new(Scope::default());
            let mut inner_ctx = ctx.from_item(&[&step_level]);
            // The modifiers are those of the non-recursive term, until the recursive one, whose rows need not
            // fit them, is bound. The columns are a UNION's: no table's.
            let mut binding = CteBinding::new(&cte.name, id, columns.clone(), &base.columns);
            binding.described.iter_mut().for_each(|d| *d = d.without_origin().as_parsed());
            inner_ctx.ctes.push(binding.clone());
            let step = self.bind_set_expr(right, &inner_ctx.with_clause(Clause::SetOperand))?;
            if has_aggregate(&step.rel) {
                return Err(SqlError::new(
                    code::INVALID_RECURSION,
                    "aggregate functions are not allowed in a recursive query's recursive term",
                ));
            }
            if step.columns.len() != columns.len() {
                return Err(super::at_output(SqlError::syntax("each UNION query must have the same number of columns"), right, 0));
            }
            for (n, (c, s)) in columns.iter().zip(&step.columns).enumerate() {
                let common = common_of(&[c.1.clone(), s.ty.clone()], "UNION").map_err(|e| super::at_output(e, right, n))?;
                if common != c.1 {
                    let e = SqlError::datatype_mismatch(format!(
                        "recursive query \"{}\" column {} has type {} in non-recursive term but type {} overall",
                        cte.name,
                        n + 1,
                        c.1.name(),
                        common.name()
                    ))
                    .with_hint("Cast the output of the non-recursive term to the correct type.");
                    return Err(super::at_output(e, left, n));
                }
            }
            let described = |(b, s): (&OutCol, &OutCol)| Described::common(&b.ty, [b, s].map(|c| (&c.ty, c.described()))).as_parsed();
            binding.described = base.columns.iter().zip(&step.columns).map(described).collect();
            let step_rel = coerce_columns(
                self,
                step.rel,
                &step.untyped,
                &step.columns.iter().map(|c| c.ty.clone()).collect::<Vec<_>>(),
                &columns.iter().map(|c| c.1.clone()).collect::<Vec<_>>(),
            )?;
            return Ok((CtePlan { id, plan: base.rel, materialized: cte.materialized, recursive: Some((step_rel, *all)) }, binding));
        }
        if let ir::SetExpr::Dml(_) = cte.query.body {
            return Err(dml_not_top_level());
        }
        let level = Level::new(Scope::default());
        let bound = self.bind_query(&cte.query, &ctx.from_item(&[&level]))?;
        let mut columns: Vec<(String, Type)> = bound.columns.iter().map(|c| (c.name.clone(), c.ty.clone())).collect();
        rename_columns(&mut columns, &cte.columns, &cte.name)?;
        let binding = CteBinding::new(&cte.name, id, columns, &bound.columns);
        Ok((CtePlan { id, plan: bound.rel, materialized: cte.materialized, recursive: None }, binding))
    }

    /// Binds a set-expression operand (SELECT, VALUES, nested set op, parenthesized query).
    pub fn bind_set_expr(&self, body: &ir::SetExpr, ctx: &Ctx) -> SqlResult<BoundQuery> {
        match body {
            ir::SetExpr::Select(s) => self.bind_select(s, &[], ctx),
            ir::SetExpr::Query(q) => self.bind_query(q, ctx),
            ir::SetExpr::Dml(_) => Err(dml_not_top_level()),
            ir::SetExpr::Values(rows) => self.bind_values(rows, ctx),
            ir::SetExpr::SetOp { op, all, left, right } => {
                let octx = ctx.with_clause(Clause::SetOperand);
                let l = self.bind_set_expr(left, &octx)?;
                let r = self.bind_set_expr(right, &octx)?;
                let name = match op {
                    ir::SetOperator::Union => "UNION",
                    ir::SetOperator::Intersect => "INTERSECT",
                    ir::SetOperator::Except => "EXCEPT",
                };
                if l.columns.len() != r.columns.len() {
                    let e = SqlError::syntax(format!("each {name} query must have the same number of columns"));
                    return Err(super::at_output(e, right, 0));
                }
                let mut types = Vec::new();
                for (n, (a, b)) in l.columns.iter().zip(&r.columns).enumerate() {
                    let t = common_of(&[a.ty.clone(), b.ty.clone()], name).map_err(|e| super::at_output(e, right, n))?;
                    for (side, from) in [(left, &a.ty), (right, &b.ty)] {
                        self.check_output_constant(side, n, from, |x, unknown| {
                            super::coerce(self, x, unknown, &t, CoercionContext::Implicit)
                        })?;
                    }
                    types.push(t);
                }
                let lrel = coerce_columns(self, l.rel, &l.untyped, &l.columns.iter().map(|c| c.ty.clone()).collect::<Vec<_>>(), &types)?;
                let rrel = coerce_columns(self, r.rel, &r.untyped, &r.columns.iter().map(|c| c.ty.clone()).collect::<Vec<_>>(), &types)?;
                let column = |((l, r), t): ((&OutCol, &OutCol), &Type)| {
                    let mut col = OutCol::new(l.name.clone(), t.clone());
                    col.collation = collate::common([collate::of_out_col(l), collate::of_out_col(r)]);
                    let described = Described::common(t, [l, r].map(|c| (&c.ty, c.described())));
                    let appended = *all && *op == ir::SetOperator::Union;
                    col.describe(if appended { described.as_parsed() } else { described });
                    col
                };
                let columns = l.columns.iter().zip(&r.columns).zip(&types).map(column).collect();
                let kind = match op {
                    ir::SetOperator::Union => SetOpKind::Union,
                    ir::SetOperator::Intersect => SetOpKind::Intersect,
                    ir::SetOperator::Except => SetOpKind::Except,
                };
                Ok(BoundQuery::new(Rel::SetOp { op: kind, all: *all, left: Box::new(lrel), right: Box::new(rrel) }, columns))
            }
        }
    }

    /// Fails as `convert` does on output column `column` of the query `body`, when that is a
    /// string constant without a type (`from`) yet: Postgres converts it while it analyzes the
    /// statement, whether or not a row needs it, and points at it.
    pub(super) fn check_output_constant(
        &self,
        body: &ir::SetExpr,
        column: usize,
        from: &Type,
        convert: impl FnOnce(Expr, &Type) -> SqlResult<Expr>,
    ) -> SqlResult<()> {
        if *from != Type::Unknown {
            return Ok(());
        }
        let Some(ir::Expr::Literal(ir::Literal::String(s))) = super::output_expr(body, column) else { return Ok(()) };
        match convert(Expr::Const(Value::Text(s.clone())), from) {
            Err(e) if matches!(e.subject(), Some(ErrorRef::Literal(_))) => Err(super::at_output(e.without_position(), body, column)),
            _ => Ok(()),
        }
    }

    fn bind_values(&self, rows: &[Vec<ir::Expr>], ctx: &Ctx) -> SqlResult<BoundQuery> {
        let expanded = self.expand_rows(rows, ctx)?;
        let rows = expanded.as_deref().unwrap_or(rows);
        let width = rows.first().map_or(0, Vec::len);
        let vctx = ctx.with_clause(Clause::Values);
        let mut bound_rows = Vec::with_capacity(rows.len());
        let mut collations = vec![collate::Collation::None; width];
        let mut described = vec![Vec::with_capacity(rows.len()); width];
        for (n, row) in rows.iter().enumerate() {
            if row.len() != width {
                return Err(super::at_value(SqlError::syntax("VALUES lists must all be the same length"), rows, n, 0));
            }
            let mut bound = Vec::with_capacity(width);
            for ((e, merged), described) in row.iter().zip(&mut collations).zip(&mut described) {
                let (value, collation) = self.bind_with_collation(e, &vctx)?;
                *merged = merged.merge(collation);
                described.push((value.1.clone(), self.described.get()));
                bound.push(value);
            }
            bound_rows.push(bound);
        }
        let mut types = Vec::with_capacity(width);
        for col in 0..width {
            let col_types: Vec<Type> = bound_rows.iter().map(|r| r[col].1.clone()).collect();
            types.push(super::expr::common_of_idx(&col_types, "VALUES").map_err(|(e, n)| super::at_value(e, rows, n, col))?);
        }
        let out_rows = bound_rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .zip(&types)
                    .map(|((e, et), t)| super::coerce(self, e, &et, t, CoercionContext::Implicit))
                    .collect::<SqlResult<Vec<_>>>()
            })
            .collect::<SqlResult<Vec<_>>>()?;
        let column = |(i, (t, c)): (usize, (&Type, &collate::Collation))| {
            let mut col = OutCol::new(format!("column{}", i + 1), t.clone());
            col.collation = c.of_output();
            col.describe(Described::common(t, described[i].iter().map(|(ty, d)| (ty, *d))));
            col
        };
        let columns = types.iter().zip(&collations).enumerate().map(column).collect();
        Ok(BoundQuery::new(Rel::Values { rows: out_rows }, columns))
    }

    /// ORDER BY over a set operation / VALUES: only output columns (by name or position).
    fn order_by_outputs(&self, b: BoundQuery, order_by: &[ir::OrderByExpr], set_op: bool, ctx: &Ctx) -> SqlResult<BoundQuery> {
        // A view's definition qualifies the columns of a VALUES list.
        let item = (!set_op).then(|| "*VALUES*".to_owned());
        let column = |c: &OutCol| ScopeCol { collation: c.collation, ..ScopeCol::new(item.clone(), c.name.clone(), c.ty.clone()) };
        let scope = Scope::from_cols(b.columns.iter().map(column).collect());
        let level = Level::sharing(scope, ctx.current());
        let octx = ctx.nested_same_level(&level).with_clause(Clause::OrderBy);
        let mut keys = Vec::new();
        for o in order_by {
            let expr = match ordinal(&o.expr) {
                Some(n) if n >= 1 && n <= b.columns.len() => {
                    let c = &b.columns[n - 1];
                    collation::keyed(Expr::Col(n - 1), Linguistic::of(collate::of_out_col(c), &c.ty))
                }
                Some(n) => {
                    return Err(super::at_expr_in_clause(
                        SqlError::new(code::INVALID_COLUMN_REFERENCE, format!("ORDER BY position {n} is not in select list")),
                        "ORDER BY",
                        &o.expr,
                    ));
                }
                None if set_op && !matches!(&o.expr, ir::Expr::Column(p) if p.len() == 1) => {
                    let e = SqlError::new(code::FEATURE_NOT_SUPPORTED, "invalid UNION/INTERSECT/EXCEPT ORDER BY clause")
                        .with_detail("Only result column names can be used, not expressions or functions.")
                        .with_hint("Add the expression/function to every SELECT, or move the UNION into a FROM clause.");
                    return Err(super::at_expr_in_clause(e, "ORDER BY", &o.expr));
                }
                None => self.bind_sort_expr(&o.expr, &octx)?,
            };
            keys.push(SortKey { expr, desc: o.desc, nulls_first: o.nulls_first.unwrap_or(o.desc) });
        }
        Ok(BoundQuery::new(Rel::Sort { input: Box::new(b.rel), keys }, b.columns))
    }

    fn bind_select(&self, s: &ir::Select, order_by: &[ir::OrderByExpr], ctx: &Ctx) -> SqlResult<BoundQuery> {
        Ok(self.bind_select_locking(s, order_by, &[], None, ctx)?.0)
    }

    /// The GROUP BY items of a query with these select-list expressions and output columns, and `scope`
    /// from its FROM: each with the output column it names, by name or number.
    fn bind_group_by(
        &self,
        group_by: &[ir::Expr],
        exprs: &[Expr],
        columns: &[OutCol],
        scope: &Scope,
        sctx: &Ctx,
    ) -> SqlResult<Vec<(Expr, Option<usize>)>> {
        let gctx = sctx.with_clause(Clause::GroupBy);
        let mut group = Vec::new();
        for g in group_by {
            let (e, output) = match ordinal(g) {
                Some(n) if n >= 1 && n <= exprs.len() => (exprs[n - 1].clone(), Some(n - 1)),
                Some(n) => {
                    return Err(super::at_expr_in_clause(
                        SqlError::new(code::INVALID_COLUMN_REFERENCE, format!("GROUP BY position {n} is not in select list")),
                        "GROUP BY",
                        g,
                    ));
                }
                // A bare name that isn't an input column names an output column, before the columns of outer queries.
                None if let Some(i) = bare_name(g)
                    .filter(|n| !scope.cols.iter().any(|c| c.name == *n))
                    .and_then(|n| columns.iter().position(|c| c.name == n)) =>
                {
                    (exprs[i].clone(), Some(i))
                }
                None => (self.bind_expr(g, &gctx)?.0, None),
            };
            // An enclosing query's aggregate is a constant here.
            if contains_agg(&e) && !only_outer_aggs(&e) {
                return Err(SqlError::new(code::GROUPING_ERROR, "aggregate functions are not allowed in GROUP BY"));
            }
            if contains_window(&e) {
                return Err(SqlError::new(code::WINDOWING_ERROR, "window functions are not allowed in GROUP BY"));
            }
            group.push((e, output));
        }
        Ok(group)
    }

    /// The ORDER BY keys of a query with these select-list expressions and output columns; `octx` is the
    /// context they are bound in.
    fn bind_order_by<'q>(
        &self,
        order_by: &'q [ir::OrderByExpr],
        exprs: &[Expr],
        columns: &[OutCol],
        octx: &Ctx,
    ) -> SqlResult<Vec<OrderKey<'q>>> {
        let mut order_keys: Vec<OrderKey<'q>> = Vec::new();
        for o in order_by {
            let e = match ordinal(&o.expr) {
                Some(n) if n >= 1 && n <= exprs.len() => OrderTarget::Output(n - 1),
                Some(n) => {
                    return Err(super::at_expr_in_clause(
                        SqlError::new(code::INVALID_COLUMN_REFERENCE, format!("ORDER BY position {n} is not in select list")),
                        "ORDER BY",
                        &o.expr,
                    ));
                }
                None => match bare_name(&o.expr)
                    .map(|n| columns.iter().enumerate().filter(|(_, c)| c.name == n).map(|(i, _)| i).collect::<Vec<_>>())
                {
                    Some(matches) if matches.len() == 1 => OrderTarget::Output(matches[0]),
                    Some(matches) if matches.len() > 1 && !matches.iter().all(|&m| exprs[m] == exprs[matches[0]]) => {
                        return Err(SqlError::new(
                            code::AMBIGUOUS_COLUMN,
                            format!("ORDER BY \"{}\" is ambiguous", bare_name(&o.expr).unwrap_or_default()),
                        ));
                    }
                    Some(matches) if !matches.is_empty() => OrderTarget::Output(matches[0]),
                    _ => {
                        let ((e, t), collation) = self.bind_with_collation(&o.expr, octx)?;
                        OrderTarget::Expr(e, t, collation)
                    }
                },
            };
            let (expr, ty, collation, output) = match e {
                OrderTarget::Output(i) => (exprs[i].clone(), columns[i].ty.clone(), collate::of_out_col(&columns[i]), Some(i)),
                OrderTarget::Expr(e, t, collation) => (e, t, collation, None),
            };
            let nulls_first = o.nulls_first.unwrap_or(o.desc);
            order_keys.push(OrderKey { expr, ty, collation, output, desc: o.desc, nulls_first, written: &o.expr });
        }
        Ok(order_keys)
    }

    /// The DISTINCT ON expressions of a query with these select-list expressions and output columns;
    /// `octx` is the context its ORDER BY is bound in.
    fn bind_distinct_on(&self, distinct: &ir::Distinct, exprs: &[Expr], columns: &[OutCol], octx: &Ctx) -> SqlResult<Option<Vec<OnKey>>> {
        let ir::Distinct::On(items) = distinct else {
            return Ok(None);
        };
        let mut on = Vec::new();
        for i in items {
            let output = match ordinal(i) {
                Some(n) if n >= 1 && n <= exprs.len() => Some(n - 1),
                _ => bare_name(i).and_then(|n| columns.iter().position(|c| c.name == n)),
            };
            let (expr, collation) = match output {
                Some(p) => (exprs[p].clone(), collate::of_out_col(&columns[p])),
                None => {
                    let ((e, _), collation) = self.bind_with_collation(i, octx)?;
                    (e, collation)
                }
            };
            on.push(OnKey { expr, collation, output });
        }
        Ok(Some(on))
    }

    /// The rows of `rel` that a query's WHERE clause keeps.
    fn bind_where(&self, rel: Rel, selection: Option<&ir::Expr>, sctx: &Ctx) -> SqlResult<Rel> {
        let Some(w) = selection else { return Ok(rel) };
        let pred = self.bind_predicate(w, "WHERE", &sctx.with_clause(Clause::Where))?;
        Ok(Rel::Filter { input: Box::new(rel), pred })
    }

    /// What restricts the tables of a query's FROM list, whose partitions are locked accordingly.
    fn prune_hints(&self, s: &ir::Select, order_by: &[ir::OrderByExpr]) -> Vec<PruneHint> {
        let types = self.params.borrow();
        if self.marks_rows() {
            return PruneHint::for_from(self.catalog, &s.from, s.selection.as_ref(), self.bound_params(), &types);
        }
        PruneHint::for_select(self.catalog, s, order_by, self.bound_params(), &types)
    }

    /// A SELECT, with its FOR UPDATE / SHARE clauses: the rows of each locked table's
    /// `(tableoid, ctid)` follow the visible columns (their number is returned).
    fn bind_select_locking(
        &self,
        s: &ir::Select,
        order_by: &[ir::OrderByExpr],
        locking: &[ir::LockClause],
        inherited_lock: Option<LockedItems>,
        ctx: &Ctx,
    ) -> SqlResult<(BoundQuery, usize)> {
        // FROM (the tables FOR UPDATE / SHARE applies to take ROW SHARE locks; the locking
        // clause, or one reaching this query from an enclosing one, adds the UPDATE policies of
        // the relations it locks).
        let lock_mode = if locking.is_empty() { inherited_lock } else { Some(LockedItems::of(locking)) };
        let _marks = self.marking_rows(lock_mode.is_some());
        let hints = self.prune_hints(s, order_by);
        let mark_item = self.mark_item.take();
        let from = || if mark_item { self.quietly(|| self.bind_from(&s.from, ctx)) } else { self.bind_from(&s.from, ctx) };
        let bind_from = || self.with_prune(hints, || self.with_lock_mode(lock_mode, from));
        let (mut rel, mut scope) = if locking.is_empty() {
            bind_from()?
        } else {
            let targets = locking.iter().flat_map(|l| l.of.iter().map(|n| n.base().to_owned())).collect();
            self.with_row_share(Some(targets), bind_from)?
        };
        if mark_item {
            scope.cols.iter_mut().for_each(|c| c.marked = true);
        }
        check_no_transition_locked(&s.from, locking, ctx)?;
        let lock_junk = lock_targets(&scope, locking)?;
        if let Some(l) = locking.first() {
            let what = if !matches!(s.distinct, ir::Distinct::All) {
                Some("DISTINCT clause")
            } else if s.has_group_by() {
                Some("GROUP BY clause")
            } else if s.having.is_some() {
                Some("HAVING clause")
            } else {
                None
            };
            if let Some(what) = what {
                return Err(lock_misuse(l, what));
            }
        }
        if s.grouping_sets.is_some() {
            // Any column may be NULL for a set without it (`PlaceHolderVar`).
            scope.cols.iter_mut().for_each(|c| c.computed = None);
        }
        let level = Level::sharing(scope, ctx.current());
        let mut sctx = ctx.nested_same_level(&level);
        sctx.windows = &s.windows;
        self.note_window_reads(&sctx);
        // Select list, before WHERE: a parameter gets its type from its first use.
        let mut untyped_outputs = Vec::new();
        let list_ctx = sctx.with_clause(Clause::SelectList);
        let mut exprs = Vec::new();
        let mut columns: Vec<OutCol> = Vec::new();
        // The collations of `exprs`, which tell a `COLLATE` clause from a column's own.
        let mut list_collations: Vec<Collation> = Vec::new();
        if s.has_group_by() {
            *level.group_items.borrow_mut() = self.describe_group_items(s, &level.scope, &sctx);
        }
        for item in &s.projection {
            match item {
                ir::SelectItem::Wildcard => {
                    if level.scope.star.is_empty() && s.from.is_empty() {
                        return Err(SqlError::syntax("SELECT * with no tables specified is not valid"));
                    }
                    for &i in &level.scope.star {
                        let c = &level.scope.cols[i];
                        self.note_read(c);
                        exprs.push(self.column_expr(&level.scope, i, 0)?);
                        columns.push(OutCol::of_scope(c));
                    }
                }
                ir::SelectItem::QualifiedWildcard(q) => {
                    for (e, column) in self.bind_qualified_star(q, &level.scope)? {
                        exprs.push(e);
                        columns.push(column);
                    }
                }
                ir::SelectItem::FieldStar(expr) => {
                    for (fe, name, ty, described) in self.bind_field_star(expr, &list_ctx)? {
                        exprs.push(fe);
                        let mut col = OutCol::new(name, ty);
                        col.describe(described);
                        columns.push(col);
                    }
                }
                ir::SelectItem::Expr { expr, alias } => {
                    let name = || alias.clone().unwrap_or_else(|| output_name(expr));
                    level.reads_groups.set(s.has_group_by() && !is_group_item(&s.group_by, expr, exprs.len(), name, &level.scope));
                    let bound = self.bind_with_collation(expr, &list_ctx);
                    level.reads_groups.set(false);
                    let ((e, t), collation) = bound?;
                    let described = self.described.get();
                    // An untyped literal in the select list becomes text, as in Postgres (a set
                    // operation operand leaves it to the set operation, an INSERT to its columns).
                    let keep = match ctx.clause {
                        Clause::SetOperand => true,
                        Clause::InsertSource => matches!(e, Expr::Const(_) | Expr::Param(_)),
                        _ => false,
                    };
                    let (e, t) = if t == Type::Unknown && !keep {
                        if matches!(e, Expr::Param(_)) {
                            // Text only after WHERE, which may read it as another type.
                            untyped_outputs.push(e.clone());
                            (e, Type::Text)
                        } else {
                            (super::coerce(self, e, &t, &Type::Text, CoercionContext::Implicit)?, Type::Text)
                        }
                    } else {
                        (e, t)
                    };
                    let mut col = OutCol::new(name(), t);
                    col.collation = collation.of_output();
                    col.describe(described);
                    exprs.push(e);
                    columns.push(col);
                    list_collations.push(collation);
                }
            }
            list_collations.extend(columns.iter().skip(list_collations.len()).map(collate::of_out_col));
        }
        for (c, e) in columns.iter_mut().zip(&exprs) {
            c.computed = Computed::of(e, &level.scope.cols);
        }
        self.hash_names(&level.scope, &columns);
        rel = self.bind_where(rel, s.selection.as_ref(), &sctx)?;
        for param in untyped_outputs {
            super::coerce(self, param, &Type::Unknown, &Type::Text, CoercionContext::Implicit)?;
        }
        check_named_windows(&s.windows)?;
        // GROUP BY
        let group = self.bind_group_by(&s.group_by, &exprs, &columns, &level.scope, &sctx)?;
        // HAVING
        let having = s.having.as_ref().map(|h| self.bind_predicate(h, "HAVING", &sctx.with_clause(Clause::Having))).transpose()?;
        // ORDER BY (bound against the input scope, or naming output columns).
        let octx = sctx.with_clause(Clause::OrderBy);
        let mut order_keys = self.bind_order_by(order_by, &exprs, &columns, &octx)?;
        let mut distinct_on = self.bind_distinct_on(&s.distinct, &exprs, &columns, &octx)?;
        share_repeats(&exprs, &list_collations, &mut order_keys, distinct_on.as_deref_mut());
        let untyped = if keeps_untyped(ctx.clause) {
            self.text_keys(&exprs, &mut columns, |i| {
                matches!(s.distinct, ir::Distinct::Distinct)
                    || group.iter().any(|(e, output)| output.map_or(*e == exprs[i], |o| o == i))
                    || order_keys.iter().any(|k| k.output == Some(i))
                    || distinct_on.iter().flatten().any(|k| k.output == Some(i))
            })?
        } else {
            Vec::new()
        };

        // Aggregation.
        let mut all_aggs: Vec<AggCall> = Vec::new();
        let mut collect = |e: &Expr| collect_aggs(e, &mut all_aggs);
        exprs.iter().for_each(&mut collect);
        order_keys.iter().for_each(|k| collect(&k.expr));
        if let Some(h) = &having {
            collect(h);
        }
        if let Some(d) = &distinct_on {
            d.iter().for_each(|k| collect(&k.expr));
        }
        // An aggregate of this level inside a subquery (`(SELECT sum(t.x))`) groups it too.
        let grouped = s.has_group_by() || !all_aggs.is_empty() || having.is_some() || level.sublink_aggs.get();
        if grouped && let Some(l) = locking.first() {
            return Err(lock_misuse(l, "aggregate functions"));
        }
        if grouped {
            let keys = GroupKeys::new(group, &exprs, s.grouping_sets.clone());
            let pk_tables = if keys.sets.is_some() { Vec::new() } else { functional_dependencies(&keys.exprs, &level.scope, self.catalog) };
            let mut grouping = Grouping {
                group: keys.exprs,
                list: exprs.clone(),
                own: keys.own,
                aggs: all_aggs,
                scope: &level.scope,
                pk_tables,
                sets: keys.sets,
            };
            if level.sublink_aggs.get() {
                // The arguments of GROUPING() are checked before any ungrouped column.
                let on = distinct_on.iter().flatten().map(|k| &k.expr);
                for e in exprs.iter().chain(order_keys.iter().map(|k| &k.expr)).chain(&having).chain(on) {
                    grouping.check_groupings(e)?;
                }
            }
            exprs = exprs.into_iter().enumerate().map(|(i, e)| grouping.rewrite_output(i, e)).collect::<SqlResult<Vec<_>>>()?;
            order_keys = order_keys.into_iter().map(|k| k.try_map(|e| grouping.rewrite_item(e))).collect::<SqlResult<Vec<_>>>()?;
            let having = having.map(|h| grouping.rewrite(h)).transpose()?;
            let distinct_rw = distinct_on
                .map(|d| d.into_iter().map(|k| k.try_map(|e| grouping.rewrite_item(e))).collect::<SqlResult<Vec<_>>>())
                .transpose()?;
            rel = Rel::Aggregate {
                input: Box::new(rel),
                group: grouping.group.clone(),
                aggs: grouping.aggs.clone(),
                sets: grouping.sets.clone(),
            };
            // Aggregate results follow the group keys (whose number is final only now), and
            // GROUPING() reads the set index, which follows the aggregates.
            let keys = grouping.group.len();
            let set_col = keys + grouping.aggs.len();
            let fix = |e: Expr| {
                super::sublink::rewrite_expr(e, 0, &mut |x, k| {
                    Ok(match x {
                        // (One with arguments left is an enclosing query's.)
                        Expr::Grouping { col: usize::MAX, values, args, .. } if k == 0 && args.is_empty() => {
                            Some(Expr::Grouping { args: Vec::new(), levels_up: 0, at: Vec::new(), col: set_col, values: values.clone() })
                        }
                        Expr::Outer { depth, idx: SET_MARK } if *depth == k => Some(Expr::Outer { depth: k, idx: set_col }),
                        Expr::Col(i) if k == 0 && *i >= AGG_MARK => Some(Expr::Col(keys + i - AGG_MARK)),
                        Expr::Outer { depth, idx } if *depth == k && *idx >= AGG_MARK => {
                            Some(Expr::Outer { depth: k, idx: keys + idx - AGG_MARK })
                        }
                        _ => None,
                    })
                })
            };
            exprs = exprs.into_iter().map(&fix).collect::<SqlResult<Vec<_>>>()?;
            order_keys = order_keys.into_iter().map(|k| k.try_map(fix)).collect::<SqlResult<Vec<_>>>()?;
            let having = having.map(&fix).transpose()?;
            let distinct_rw = distinct_rw.map(|d| d.into_iter().map(|k| k.try_map(fix)).collect::<SqlResult<Vec<_>>>()).transpose()?;
            if let Some(h) = having {
                rel = Rel::Filter { input: Box::new(rel), pred: h };
            }
            let bound = self.finish_select(
                rel,
                exprs,
                columns,
                list_collations,
                order_keys,
                distinct_rw,
                &s.distinct,
                set_col + usize::from(grouping.sets.is_some()),
                Vec::new(),
            )?;
            return Ok((BoundQuery { untyped, ..bound }, 0));
        }
        let width = level.scope.width();
        let targets = lock_junk.len() / 2;
        let bound = self.finish_select(rel, exprs, columns, list_collations, order_keys, distinct_on, &s.distinct, width, lock_junk)?;
        Ok((BoundQuery { untyped, ..bound }, targets))
    }

    /// Makes the untyped columns that are sort, group or DISTINCT keys text, as Postgres does
    /// (`addTargetToSortList`), and returns the others.
    fn text_keys(&self, exprs: &[Expr], columns: &mut [OutCol], is_key: impl Fn(usize) -> bool) -> SqlResult<Vec<(usize, Expr)>> {
        let mut untyped = Vec::new();
        for (i, (e, c)) in exprs.iter().zip(columns).enumerate().filter(|(_, (_, c))| c.ty == Type::Unknown) {
            if is_key(i) {
                super::coerce(self, e.clone(), &c.ty, &Type::Text, CoercionContext::Implicit)?;
                c.ty = Type::Text;
            } else {
                untyped.push((i, e.clone()));
            }
        }
        Ok(untyped)
    }

    /// Window functions, projection, ORDER BY, DISTINCT and junk-column removal.
    #[allow(clippy::too_many_arguments)]
    fn finish_select(
        &self,
        mut rel: Rel,
        mut exprs: Vec<Expr>,
        columns: Vec<OutCol>,
        mut collations: Vec<Collation>,
        mut order_keys: Vec<OrderKey>,
        mut distinct_on: Option<Vec<OnKey>>,
        distinct: &ir::Distinct,
        input_width: usize,
        lock_junk: Vec<Expr>,
    ) -> SqlResult<BoundQuery> {
        if !lock_junk.is_empty() && exprs.iter().chain(order_keys.iter().map(|k| &k.expr)).any(|e| matches!(e, Expr::WindowCall(_))) {
            return Err(SqlError::feature_not_supported("FOR UPDATE is not allowed with window functions"));
        }
        // Window functions over the (possibly aggregated) input.
        let mut wins: Vec<WinCall> = Vec::new();
        exprs.iter().for_each(|e| collect_windows(e, &mut wins));
        order_keys.iter().for_each(|k| collect_windows(&k.expr, &mut wins));
        if !wins.is_empty() {
            let replace = |e: Expr| -> SqlResult<Expr> {
                e.transform(&mut |x| {
                    Ok(match x {
                        Expr::WindowCall(w) => {
                            Expr::Col(input_width + wins.iter().position(|c| super::sublink::same_window(c, &w)).unwrap_or(0))
                        }
                        other => other,
                    })
                })
            };
            exprs = exprs.into_iter().map(&replace).collect::<SqlResult<Vec<_>>>()?;
            order_keys = order_keys.into_iter().map(|k| k.try_map(replace)).collect::<SqlResult<Vec<_>>>()?;
            distinct_on = distinct_on.map(|d| d.into_iter().map(|k| k.try_map(replace)).collect::<SqlResult<Vec<_>>>()).transpose()?;
            rel = Rel::Window { input: Box::new(rel), width: input_width, calls: wins.clone() };
        }
        // Set-returning functions in the select list, innermost first: each level is a
        // ProjectSet appending one column per function.
        let mut width = input_width + wins.len();
        loop {
            let mut calls: Vec<Expr> = Vec::new();
            for e in exprs.iter().chain(order_keys.iter().map(|k| &k.expr)) {
                collect_innermost_srfs(e, &mut calls);
            }
            if calls.is_empty() {
                break;
            }
            let base = width;
            let replace = |e: Expr| -> SqlResult<Expr> {
                e.transform(&mut |x| {
                    Ok(match x {
                        call @ Expr::SrfCall { .. } => match calls.iter().position(|c| super::sublink::same_srf(c, &call)) {
                            Some(i) => Expr::Col(base + i),
                            None => call,
                        },
                        other => other,
                    })
                })
            };
            exprs = exprs.into_iter().map(&replace).collect::<SqlResult<Vec<_>>>()?;
            order_keys = order_keys.into_iter().map(|k| k.try_map(replace)).collect::<SqlResult<Vec<_>>>()?;
            distinct_on = distinct_on.map(|d| d.into_iter().map(|k| k.try_map(replace)).collect::<SqlResult<Vec<_>>>()).transpose()?;
            width += calls.len();
            let srfs = calls
                .into_iter()
                .filter_map(|c| match c {
                    Expr::SrfCall { srf, args, cols } => Some((srf, args, cols)),
                    _ => None,
                })
                .collect();
            rel = Rel::ProjectSet { input: Box::new(rel), width: base, srfs };
        }
        let visible = exprs.len();
        let is_distinct = !matches!(distinct, ir::Distinct::All);
        // The projected column that is a sort or DISTINCT ON key which names none.
        let find = |exprs: &[Expr], collations: &[Collation], e: &Expr, c: Collation| {
            exprs.iter().zip(collations).position(|(x, xc)| same_expr((x, *xc), (e, c)))
        };
        // Sort keys refer to projected columns; expressions not in the list become junk.
        let mut keys = Vec::new();
        let mut order_collations = Vec::new();
        for OrderKey { expr: e, ty, collation, output, desc, nulls_first, written } in order_keys {
            order_collations.push(Linguistic::of(collation, &ty));
            let pos = match output.or_else(|| find(&exprs, &collations, &e, collation)) {
                Some(p) => p,
                None => {
                    if is_distinct && distinct_on.is_none() {
                        let e = SqlError::new(
                            code::INVALID_COLUMN_REFERENCE,
                            "for SELECT DISTINCT, ORDER BY expressions must appear in select list",
                        );
                        return Err(super::at_expr_in_clause(e, "ORDER BY", written));
                    }
                    exprs.push(e);
                    collations.push(collation);
                    exprs.len() - 1
                }
            };
            keys.push(SortKey { expr: Expr::Col(pos), desc, nulls_first });
        }
        let distinct_cols = distinct_on.map(|items| {
            items
                .into_iter()
                .map(|OnKey { expr: e, collation, output }| {
                    let pos = match output.or_else(|| find(&exprs, &collations, &e, collation)) {
                        Some(p) => p,
                        None => {
                            exprs.push(e);
                            collations.push(collation);
                            exprs.len() - 1
                        }
                    };
                    Expr::Col(pos)
                })
                .collect::<Vec<_>>()
        });
        if let Some(on) = &distinct_cols {
            check_distinct_on(&keys, on, distinct)?;
        }
        // Locked tables' row identities stay after the visible columns (for LockRows).
        let lock_cols: Vec<usize> = lock_junk
            .into_iter()
            .map(|e| {
                exprs.push(e);
                exprs.len() - 1
            })
            .collect();
        rel = Rel::Project { input: Box::new(rel), exprs: exprs.clone() };
        for (k, order) in keys.iter_mut().zip(order_collations) {
            if let Some(order) = order {
                k.expr = order.wrap(k.expr.clone());
            }
        }
        if !keys.is_empty() {
            rel = Rel::Sort { input: Box::new(rel), keys };
        }
        match (distinct, distinct_cols) {
            (_, Some(on)) => rel = Rel::Distinct { input: Box::new(rel), on: Some(on) },
            (ir::Distinct::Distinct, None) => {
                rel = if exprs.len() > visible {
                    Rel::Distinct { input: Box::new(rel), on: Some((0..visible).map(Expr::Col).collect()) }
                } else {
                    Rel::Distinct { input: Box::new(rel), on: None }
                };
            }
            _ => {}
        }
        if exprs.len() > visible || !lock_cols.is_empty() {
            let keep = (0..visible).chain(lock_cols.iter().copied()).map(Expr::Col).collect();
            rel = Rel::Project { input: Box::new(rel), exprs: keep };
        }
        Ok(BoundQuery::new(rel, columns))
    }

    /// Binds a FROM list into a plan (cross joins between items) and its scope.
    pub fn bind_from(&self, items: &[ir::TableRef], ctx: &Ctx) -> SqlResult<(Rel, Scope)> {
        if items.is_empty() {
            return Ok((Rel::Values { rows: vec![vec![]] }, Scope::default()));
        }
        let mut acc: Option<(Rel, Scope)> = None;
        for item in items {
            let left_scope = acc.as_ref().map(|(_, s)| s.clone()).unwrap_or_default();
            let (rel, scope, lateral) = self.bind_table_ref(item, ctx, &left_scope)?;
            acc = Some(match acc {
                None => (rel, scope),
                Some((lrel, lscope)) => {
                    check_duplicate_aliases(&lscope, &scope)?;
                    let (lw, rw) = (lscope.width(), scope.width());
                    let joined = join_scopes(lscope, scope, &[], JoinKind::Inner)?;
                    (
                        Rel::Join {
                            kind: JoinKind::Inner,
                            left: Box::new(lrel),
                            right: Box::new(rel),
                            on: None,
                            lateral,
                            left_width: lw,
                            right_width: rw,
                        },
                        joined,
                    )
                }
            });
        }
        acc.ok_or_else(|| SqlError::internal("empty FROM"))
    }

    /// Binds one FROM item. `left` is the scope of items to its left (visible to LATERAL
    /// items as the immediately enclosing level). Returns whether the item is lateral.
    fn bind_table_ref(&self, item: &ir::TableRef, ctx: &Ctx, left: &Scope) -> SqlResult<(Rel, Scope, bool)> {
        match item {
            ir::TableRef::Table { name, alias, only, .. } => {
                let (rel, scope) = self.bind_relation(name, alias.as_ref(), *only, ctx).map_err(|e| {
                    super::about(e, &[code::UNDEFINED_TABLE, code::WRONG_OBJECT_TYPE], || ErrorRef::Relation(name.0.join(".")))
                })?;
                Ok((rel, scope, false))
            }
            ir::TableRef::Subquery { query, alias, lateral } => {
                let left_level = Level::new(left.clone());
                let level = Level::new(Scope::default());
                let lateral = *lateral && !left.cols.is_empty();
                let qualifier = alias.as_ref().map_or("", |a| a.name.as_str());
                let bound = if lateral {
                    self.locking_into(qualifier, || self.bind_query(query, &ctx.from_item(&[&left_level, &level])))?
                } else {
                    self.locking_into(qualifier, || self.bind_query(query, &ctx.from_item(&[&level])))
                        .map_err(|e| sibling_reference(e, left))?
                };
                let alias_name = alias.as_ref().map(|a| a.name.clone());
                let mut cols: Vec<ScopeCol> = bound.columns.iter().map(|c| ScopeCol::of_output(alias_name.clone(), c)).collect();
                // A lateral item that references anything outside itself is re-evaluated per
                // left row (which also keeps outer-reference depths consistent).
                let correlated = lateral && level.correlated.get();
                let pulled_up = self.is_pulled_up(query, &bound.rel);
                if correlated || !pulled_up {
                    cols.iter_mut().for_each(|c| c.doubt = c.described().not_pulled_up().doubt);
                }
                if !pulled_up {
                    cols.iter_mut().for_each(|c| c.computed = None);
                }
                if let Some(a) = alias {
                    apply_column_aliases(&mut cols, &a.columns, &a.name)?;
                }
                Ok((bound.rel, Scope::from_cols(cols), correlated))
            }
            ir::TableRef::Function { call, alias, with_ordinality, columns, .. } => {
                let bound = match columns {
                    Some(names) => {
                        // The names of the alias are among them, for the attributes there were.
                        let item = alias.as_ref().map(|a| ir::TableAlias { columns: Vec::new(), ..a.clone() });
                        let (rel, mut scope, correlated) = self.bind_function_scan(call, item.as_ref(), *with_ordinality, ctx, left)?;
                        mark_aliased(&mut scope.cols, alias.as_ref());
                        (rel, crate::stored_names::name_function(scope, names), correlated)
                    }
                    None => self.bind_function_scan(call, alias.as_ref(), *with_ordinality, ctx, left)?,
                };
                if let Some(items) = self.function_items.borrow_mut().as_mut() {
                    items.insert(super::function_item_key(call), bound.1.cols.clone());
                }
                Ok(bound)
            }
            ir::TableRef::Join { left: l, right: r, kind, constraint, using_alias, alias } => {
                let (rel, scope) = self.bind_join(l, r, *kind, constraint, using_alias.as_deref(), ctx, left)?;
                match alias {
                    None => Ok((rel, scope, false)),
                    // An aliased join exposes only its output columns, under the alias.
                    Some(a) => {
                        let mut cols: Vec<ScopeCol> = scope
                            .star
                            .iter()
                            .map(|&i| {
                                let c = &scope.cols[i];
                                let mut n = ScopeCol::new(Some(a.name.clone()), c.name.clone(), c.ty.clone());
                                (n.typmod, n.doubt) = (c.typmod, c.doubt);
                                n.computed.clone_from(&c.computed);
                                n.collation = c.collation;
                                n.table_oid = c.table_oid;
                                n.attnum = c.attnum;
                                n.perm = c.perm;
                                n.simplified = c.simplified;
                                n.attribute = c.attribute;
                                n.source = c.source;
                                n.generated.clone_from(&c.generated);
                                n
                            })
                            .collect();
                        apply_column_aliases(&mut cols, &a.columns, &a.name)?;
                        let mut shown = carry_merged(&scope, &mut cols)?;
                        if self.locks_rows() {
                            carry_lock_targets(&scope, &mut cols, &mut shown);
                        }
                        let mut exprs: Vec<Expr> = shown.into_iter().map(Expr::Col).collect();
                        // The join's output has no `tableoid`: a virtual column that reads it is computed below.
                        for (n, &i) in scope.star.iter().enumerate() {
                            if cols[n].generated.as_ref().is_some_and(|g| g.referenced_columns().iter().any(|c| c == "tableoid")) {
                                exprs[n] = self.column_expr(&scope, i, 0)?;
                                cols[n].generated = None;
                            }
                        }
                        Ok((Rel::Project { input: Box::new(rel), exprs }, Scope::from_cols(cols), false))
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn bind_join(
        &self,
        l: &ir::TableRef,
        r: &ir::TableRef,
        kind: ir::JoinKind,
        constraint: &ir::JoinConstraint,
        using_alias: Option<&str>,
        ctx: &Ctx,
        left: &Scope,
    ) -> SqlResult<(Rel, Scope)> {
        let (lrel, lscope, _) = self.bind_table_ref(l, ctx, left)?;
        let (rrel, rscope, lateral) = self.bind_table_ref(r, ctx, &lscope)?;
        check_duplicate_aliases(&lscope, &rscope)?;
        let kind = match kind {
            ir::JoinKind::Inner | ir::JoinKind::Cross => JoinKind::Inner,
            ir::JoinKind::Left => JoinKind::Left,
            ir::JoinKind::Right => JoinKind::Right,
            ir::JoinKind::Full => JoinKind::Full,
        };
        if lateral && matches!(kind, JoinKind::Right | JoinKind::Full) {
            return Err(SqlError::syntax("invalid reference to FROM-clause entry for table")
                .with_hint("The combining JOIN type must be INNER or LEFT for a LATERAL reference."));
        }
        let (lw, rw) = (lscope.width(), rscope.width());
        let using: Vec<String> = match constraint {
            ir::JoinConstraint::Using(cols) => cols.clone(),
            ir::JoinConstraint::Natural => {
                // In the order of the left input, as `transformFromClauseItem` takes them.
                let rnames: Vec<&String> = rscope.star.iter().map(|i| &rscope.cols[*i].name).collect();
                lscope.star.iter().map(|i| lscope.cols[*i].name.clone()).filter(|n| rnames.contains(&n)).collect()
            }
            _ => Vec::new(),
        };
        // All names are looked up before any types are compared, as in `transformFromClauseItem`.
        let mut found = Vec::new();
        for (n, name) in using.iter().enumerate() {
            if using[..n].contains(name) {
                let message = format!("column name \"{name}\" appears more than once in USING clause");
                return Err(SqlError::new(code::DUPLICATE_COLUMN, message));
            }
            found.push((common_col(&lscope, name, "left")?, common_col(&rscope, name, "right")?));
        }
        // USING columns: (left index, right index, left type, right type, merged type).
        let mut pairs = Vec::new();
        for (li, ri) in found {
            let (lt, rt) = (lscope.cols[li].ty.clone(), rscope.cols[ri].ty.clone());
            self.note_read(&lscope.cols[li]);
            self.note_read(&rscope.cols[ri]);
            let common = super::expr::common_of(&[lt.clone(), rt.clone()], "JOIN/USING")?;
            pairs.push((li, ri, lt, rt, common));
        }
        let mut scope = join_scopes(lscope.clone(), rscope.clone(), &using, kind)?;
        let on = match constraint {
            ir::JoinConstraint::On(e) => {
                let level = Level::sharing(scope.clone(), ctx.current());
                let jctx = ctx.nested_same_level(&level).with_clause(Clause::JoinOn);
                Some(self.bind_predicate(e, "JOIN/ON", &jctx)?)
            }
            ir::JoinConstraint::Using(_) | ir::JoinConstraint::Natural => {
                let mut conds = Vec::new();
                for (li, ri, lt, rt, _) in &pairs {
                    let lcol = self.column_expr(&scope, *li, 0)?;
                    let rcol = self.column_expr(&scope, lw + *ri, 0)?;
                    conds.push(self.apply_binary("=", lcol, lt.clone(), rcol, rt.clone())?.0);
                }
                if conds.is_empty() { None } else { Some(Expr::And(conds)) }
            }
            ir::JoinConstraint::None => {
                if matches!(kind, JoinKind::Left | JoinKind::Right | JoinKind::Full) {
                    return Err(SqlError::syntax("syntax error at or near \"WHERE\"").with_detail("OUTER JOIN requires a join condition"));
                }
                None
            }
        };
        let mut rel = Rel::Join { kind, left: Box::new(lrel), right: Box::new(rrel), on, lateral, left_width: lw, right_width: rw };
        if let Some(exprs) = self.merge_using(&mut scope, lw, kind, &using, &pairs, using_alias)? {
            rel = Rel::Project { input: Box::new(rel), exprs };
        }
        Ok((rel, scope))
    }

    /// The merged column of each USING column (`buildMergedJoinVar`): one side's own when that side already
    /// has the common type and modifier, else an expression, COALESCE(l, r) for FULL JOIN or a cast. One that
    /// a USING alias names is a column of its own too. `pairs` has the columns' (left index, right index,
    /// left type, right type, common type). Returns the join's output if it has columns the sides don't.
    fn merge_using(
        &self,
        scope: &mut Scope,
        lw: usize,
        kind: JoinKind,
        using: &[String],
        pairs: &[(usize, usize, Type, Type, Type)],
        using_alias: Option<&str>,
    ) -> SqlResult<Option<Vec<Expr>>> {
        let mut exprs: Vec<Expr> = (0..scope.width()).map(Expr::Col).collect();
        let width = exprs.len();
        for (n, (li, ri, lt, rt, common)) in pairs.iter().enumerate() {
            let (li, ri) = (*li, lw + ri);
            let sides = [scope.cols[li].described(), scope.cols[ri].described()];
            // A modifier pgmem doesn't know is not taken to differ: the column would lose its table and its
            // primary key. One that only the planner finds is not there yet.
            let stored = sides.map(|d| d.as_parsed().found());
            let unknown = stored.contains(&None);
            let typmods = stored.map(|typmod| typmod.unwrap_or(-1));
            let same = lt == rt && (unknown || typmods[0] == typmods[1]);
            let as_is = |ty: &Type, typmod: i32| ty == common && (same || typmod < 0);
            let right = match kind {
                JoinKind::Right => true,
                JoinKind::Inner => !as_is(lt, typmods[0]) && as_is(rt, typmods[1]),
                _ => false,
            };
            let (keep, ty, typmod) = if right { (ri, rt, typmods[1]) } else { (li, lt, typmods[0]) };
            if kind != JoinKind::Full && using_alias.is_none() && as_is(ty, typmod) {
                scope.cols[li].hidden_unqualified = right;
                scope.cols[ri].hidden_unqualified = !right;
                scope.star[n] = keep;
                continue;
            }
            let side = |i: usize, ty: &Type, typmod: i32| {
                let e = self.column_expr(scope, i, 0)?;
                if ty == common && !same && typmod >= 0 {
                    return Ok(super::expr::without_typmod(e, ty));
                }
                super::coerce(self, e, ty, common, CoercionContext::Implicit)
            };
            let merged = if kind == JoinKind::Full {
                Expr::Coalesce(vec![side(li, lt, typmods[0])?, side(ri, rt, typmods[1])?])
            } else {
                side(keep, ty, typmod)?
            };
            let mut col = ScopeCol::new(using_alias.map(str::to_owned), using[n].clone(), common.clone());
            if lt == rt {
                let described = Described::common(lt, sides.map(|d| (lt, d)));
                (col.typmod, col.doubt) = (described.typmod, described.doubt);
            }
            col.collation = scope.cols[keep].collation;
            col.merged = Some(Box::new(merged.clone()));
            scope.cols[li].hidden_unqualified = true;
            scope.cols[ri].hidden_unqualified = true;
            scope.cols.push(col);
            exprs.push(merged);
            // `join_scopes` puts the USING columns first, in their order.
            scope.star[n] = exprs.len() - 1;
        }
        Ok((exprs.len() > width).then_some(exprs))
    }

    fn bind_function_scan(
        &self,
        call: &ir::FunctionCall,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
        ctx: &Ctx,
        left: &Scope,
    ) -> SqlResult<(Rel, Scope, bool)> {
        let name = call.name.base();
        let left_level = Level::new(left.clone());
        let own_level = Level::new(Scope::default());
        let fctx = if left.cols.is_empty() { ctx.from_item(&[&own_level]) } else { ctx.from_item(&[&left_level, &own_level]) }
            .with_clause(Clause::FromFunction);
        // Another schema has only user functions, besides information_schema._pg_expandarray.
        let builtin = !matches!(call.name.0.as_slice(), [.., s, _] if s != "pg_catalog");
        let record_function = crate::funcs::json::record_function(name).filter(|_| builtin);
        let bound = match record_function {
            Some(crate::funcs::json::RecordFn::JsonTable) => self.bind_json_table_args(&call.args, &fctx, !left.cols.is_empty())?,
            _ => call.args.iter().map(|a| self.bind_expr(a, &fctx)).collect::<SqlResult<Vec<_>>>()?,
        };
        let bound = super::expr::without_void_params(bound);
        let types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        if let Some(kind) = record_function {
            let correlated = !left.cols.is_empty() && own_level.correlated.get();
            let (rel, scope) = self.bind_json_record_scan(kind, name, bound, alias, ordinality)?;
            return Ok((rel, scope, correlated));
        }
        let (out_cols, targets, srf): (Vec<(String, Type)>, Vec<Type>, crate::plan::SrfFn) = if name == crate::funcs::array::EXPAND_ARRAY
            && matches!(call.name.0.as_slice(), [s, _] if s == "information_schema")
            && let Some((outs, targets)) = crate::funcs::array::expand_array_types(&types)
        {
            let names = crate::funcs::array::EXPAND_ARRAY_COLUMNS.iter().map(|n| (*n).to_owned());
            (names.zip(outs).collect(), targets, crate::funcs::array::expand_array)
        } else if builtin
            && !crate::functions::precedes_text_search(name, &self.catalog.find_functions(&call.name), &types, call.variadic)
            && let Some((outs, targets, f)) = crate::funcs::array::resolve_srf(name, &types)?
        {
            let names: Vec<String> = match crate::funcs::array::srf_column_names(crate::funcs::array::srf_record_name(name, &types)) {
                Some(cols) => cols.iter().map(|c| (*c).to_owned()).collect(),
                None if outs.len() == 1 => vec![name.to_owned()],
                None => (0..outs.len()).map(|_| name.to_owned()).collect(),
            };
            (names.into_iter().zip(outs).collect(), targets, f)
        } else if builtin && let Some((cols, f)) = crate::funcs::json::resolve_srf(name, &types) {
            (cols.into_iter().map(|(n, t)| (n.to_owned(), t)).collect(), vec![crate::funcs::json::srf_arg_type(name)], f)
        } else if builtin && let Some((cols, targets, f)) = crate::funcs::json::resolve_path_srf(name, &types) {
            (cols.into_iter().map(|(n, t)| (n.to_owned(), t)).collect(), targets, f)
        } else if let Some((def, uargs)) = self.user_call_args(call, bound.clone(), &fctx)?
            && def.returns_set()
        {
            let alias_name = alias.map_or_else(|| name.to_owned(), |a| a.name.clone());
            let srf = crate::functions::USER_SRF;
            if let Some(t) = crate::functions::single_result(&def.ret)
                && let Some(oid) = expanded_type(t)
            {
                let rows = Rel::FuncScan { srf, args: uargs, json_defaults: Vec::new(), ordinality };
                let (rel, scope) = attribute_columns(rows, oid, t, alias_name, alias, ordinality)?;
                return Ok((rel, scope, !left.cols.is_empty() && own_level.correlated.get()));
            }
            let mut cols: Vec<ScopeCol> = crate::functions::result_columns(&def, name)
                .into_iter()
                .map(|(n, t)| ScopeCol::new(Some(alias_name.clone()), n, t))
                .collect();
            if ordinality {
                cols.push(ScopeCol::new(Some(alias_name.clone()), "ordinality", Type::Int8));
            }
            if let Some(a) = alias {
                if a.columns.is_empty() && cols.len() == 1 + usize::from(ordinality) {
                    cols[0].name = a.name.clone();
                }
                apply_column_aliases(&mut cols, &a.columns, &a.name)?;
            }
            if let [c] = cols.as_mut_slice() {
                c.whole_item = true;
            }
            let correlated = !left.cols.is_empty() && own_level.correlated.get();
            return Ok((Rel::FuncScan { srf, args: uargs, json_defaults: Vec::new(), ordinality }, Scope::from_cols(cols), correlated));
        } else {
            let (rel, scope) = self.bind_scalar_function_scan(call, alias, ordinality, &fctx)?;
            let correlated = !left.cols.is_empty() && own_level.correlated.get();
            return Ok((rel, scope, correlated));
        };
        let args = bound
            .into_iter()
            .zip(&targets)
            .map(|((e, et), t)| super::coerce(self, e, &et, t, CoercionContext::Implicit))
            .collect::<SqlResult<Vec<_>>>()?;
        let alias_name = alias.map_or_else(|| name.to_owned(), |a| a.name.clone());
        let correlated = !left.cols.is_empty() && own_level.correlated.get();
        let rel = Rel::FuncScan { srf: crate::plan::Srf { name: "srf", f: srf }, args, json_defaults: Vec::new(), ordinality };
        // A function returning one composite column (unnest of a row type array) yields the
        // type's fields as columns.
        if let [(_, t)] = out_cols.as_slice()
            && let Some(oid) = expanded_type(t)
        {
            let (rel, scope) = attribute_columns(rel, oid, t, alias_name, alias, ordinality)?;
            return Ok((rel, scope, correlated));
        }
        let mut cols: Vec<ScopeCol> = out_cols.into_iter().map(|(n, t)| ScopeCol::new(Some(alias_name.clone()), n, t)).collect();
        if ordinality {
            cols.push(ScopeCol::new(Some(alias_name.clone()), "ordinality", Type::Int8));
        } else if let [c] = cols.as_mut_slice() {
            c.whole_item = true;
        }
        if let Some(a) = alias {
            // For single-column functions the alias also names the column.
            if a.columns.is_empty() && cols.len() == 1 + usize::from(ordinality) {
                cols[0].name = a.name.clone();
            }
            apply_column_aliases(&mut cols, &a.columns, &a.name)?;
        }
        Ok((rel, Scope::from_cols(cols), correlated))
    }

    /// A scalar function in `FROM` yields one row: of one column, or of the fields of its
    /// composite result.
    fn bind_scalar_function_scan(
        &self,
        call: &ir::FunctionCall,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
        fctx: &Ctx,
    ) -> SqlResult<(Rel, Scope)> {
        let name = call.name.base();
        let written = ir::Expr::Function(Box::new(call.clone()));
        let (e, t) = self.bind_expr(&written, fctx)?;
        let described = self.described.get().as_parsed();
        let alias_name = alias.map_or_else(|| name.to_owned(), |a| a.name.clone());
        if let Some(oid) = expanded_type(&t) {
            let mut row = vec![e];
            if ordinality {
                row.push(Expr::Const(Value::Int8(1)));
            }
            return attribute_columns(Rel::Values { rows: vec![row] }, oid, &t, alias_name, alias, ordinality);
        }
        let outs = self.out_columns(&e);
        let fields: Vec<(String, Type)> = if outs.len() > 1 {
            let name = |i: usize, n: &Option<String>| n.clone().unwrap_or_else(|| format!("column{}", i + 1));
            outs.iter().enumerate().map(|(i, (n, ty))| (name(i, n), ty.clone())).collect()
        } else {
            Vec::new()
        };
        // One OUT parameter names the column, unless it has no name itself.
        let out_name = outs.into_iter().next().and_then(|(n, _)| n);
        let named = out_name.is_some();
        // With ordinality, or several OUT parameters, the whole item is a record.
        let composite = (!ordinality && !fields.is_empty() && t != Type::Record).then(|| t.clone());
        let mut cols: Vec<ScopeCol> = if fields.is_empty() {
            let mut col = ScopeCol::new(Some(alias_name.clone()), out_name.unwrap_or_else(|| name.to_owned()), t);
            (col.typmod, col.doubt) = (described.typmod, described.doubt);
            vec![col]
        } else {
            fields.iter().map(|(n, ty)| ScopeCol::new(Some(alias_name.clone()), n.clone(), ty.clone())).collect()
        };
        if let Some(a) = alias
            && a.columns.is_empty()
            && fields.is_empty()
            && !named
        {
            cols[0].name = a.name.clone();
        }
        cols[0].whole_item = !ordinality && fields.is_empty();
        let mut row = vec![e];
        if ordinality {
            cols.push(ScopeCol::new(Some(alias_name), "ordinality", Type::Int8));
            row.push(Expr::Const(Value::Int8(1)));
        }
        if let Some(a) = alias {
            apply_column_aliases(&mut cols, &a.columns, &a.name)?;
        }
        let mut rel = Rel::Values { rows: vec![row] };
        if !fields.is_empty() {
            let mut exprs: Vec<Expr> = (0..fields.len()).map(|idx| Expr::Field { expr: Box::new(Expr::Col(0)), idx }).collect();
            if ordinality {
                exprs.push(Expr::Col(1));
            }
            if let Some(t) = composite {
                exprs.push(row_or_nulls(&t, fields.len()));
                cols.push(ScopeCol::whole_item(cols[0].qualifier.clone().unwrap_or_default(), t));
            }
            rel = Rel::Project { input: Box::new(rel), exprs };
        }
        Ok((rel, Scope::from_cols(cols)))
    }

    /// The scope columns of every function item of `q`, for the printer of view definitions.
    pub(crate) fn function_items(self, q: &ir::Query) -> super::FunctionItems {
        self.function_items_in(q, &Ctx::new(&Level::new(Scope::default())))
    }

    /// [`Self::function_items`] of a query that binds in `ctx`.
    pub(crate) fn function_items_in(&self, q: &ir::Query, ctx: &Ctx) -> super::FunctionItems {
        *self.function_items.borrow_mut() = Some(super::FunctionItems::new());
        // What was bound before an error counts: the printer has no use for the error.
        let _ = self.bind_query(q, ctx);
        self.function_items.take().unwrap_or_default()
    }

    /// The scope columns of `item`, a function in FROM, outside a whole query. `outer` holds the scopes of the enclosing
    /// queries, outermost first, and `left` the items before it.
    pub(crate) fn function_item_columns(&self, item: &ir::TableRef, outer: Vec<Scope>, left: &Scope) -> SqlResult<Vec<ScopeCol>> {
        let levels: Vec<Level> = outer.into_iter().chain([Scope::default()]).map(Level::new).collect();
        let ctx = Ctx { levels: levels.iter().collect(), ctes: Vec::new(), clause: Clause::Other, windows: &[], hidden: Vec::new() };
        let (_, scope, _) = self.bind_table_ref(item, &ctx, left)?;
        Ok(scope.cols)
    }

    /// The OUT parameters (name, type) of the user function `e` calls.
    fn out_columns(&self, e: &Expr) -> Vec<(Option<String>, Type)> {
        let Expr::Call { func, args } = e else { return Vec::new() };
        if let Some(fields) = crate::funcs::catalog::record_fields(func.name) {
            return fields.into_iter().map(|(n, t)| (Some(n.to_owned()), t)).collect();
        }
        let def = match args.first() {
            Some(Expr::Const(Value::Oid(oid))) if func.name == super::expr::USER_FUNCTION => self.catalog.function_by_oid(*oid),
            _ => None,
        };
        let Some(def) = def else { return Vec::new() };
        def.args
            .iter()
            .filter(|a| matches!(a.mode, pgmem_catalog::ArgMode::Out | pgmem_catalog::ArgMode::InOut))
            .map(|a| (a.name.clone(), a.ty.clone()))
            .collect()
    }

    /// `json(b)_populate_record(set)` / `json(b)_to_record(set)`: output columns come from the
    /// base argument's composite type or from the column definition list.
    fn bind_json_record_scan(
        &self,
        kind: crate::funcs::json::RecordFn,
        name: &str,
        mut bound: Vec<(Expr, Type)>,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
    ) -> SqlResult<(Rel, Scope)> {
        use crate::funcs::json::RecordFn;
        let doc_type = if name.starts_with("jsonb") { Type::Jsonb } else { Type::Json };
        let arg_types: Vec<Type> = bound.iter().map(|(_, t)| t.clone()).collect();
        let wrong = || crate::funcs::no_function(name, &arg_types);
        let mut attributes_of = None;
        let (fields, doc, base) = match kind {
            RecordFn::Populate { .. } => {
                if bound.len() != 2 {
                    return Err(wrong());
                }
                let (doc, dt) = bound.pop().ok_or_else(wrong)?;
                let (base, bt) = bound.pop().ok_or_else(wrong)?;
                let Type::Composite(oid) = bt else {
                    return Err(SqlError::datatype_mismatch(format!("first argument of {name} must be a row type")));
                };
                attributes_of = Some(oid);
                (crate::usertypes::composite_fields(oid), super::coerce(self, doc, &dt, &doc_type, CoercionContext::Implicit)?, Some(base))
            }
            RecordFn::ToRecord { .. } | RecordFn::JsonTable => {
                // The DEFAULT expressions of its columns follow the arguments of a JSON_TABLE.
                let defaults = if kind == RecordFn::JsonTable { bound.split_off(bound.len().min(5)) } else { Vec::new() };
                let expected = if kind == RecordFn::JsonTable { 5 } else { 1 };
                if bound.len() != expected {
                    return Err(wrong());
                }
                let defs = alias
                    .filter(|a| !a.column_types.is_empty())
                    .ok_or_else(|| SqlError::syntax("a column definition list is required for functions returning \"record\""))?;
                let mut fields = Vec::new();
                for (n, t) in defs.columns.iter().zip(&defs.column_types) {
                    let (ty, typmod) = super::resolve_type_name(self.catalog, t)?;
                    fields.push(pgmem_types::usertype::Field { id: 0, name: n.clone(), ty, typmod, collation: None, ndims: 0 });
                }
                if kind == RecordFn::JsonTable {
                    // (ctx, path, vars, spec, on_error) + the descriptor.
                    let targets = [Type::Jsonb, Type::JsonPath, Type::Jsonb, Type::Text, Type::Int4];
                    let mut args = Vec::new();
                    for ((e, t), target) in std::mem::take(&mut bound).into_iter().zip(targets) {
                        args.push(super::coerce(self, e, &t, &target, CoercionContext::Explicit)?);
                    }
                    let json_defaults = self.bind_json_table_defaults(defaults, &fields)?;
                    let desc = pgmem_types::usertype::bless(fields.clone());
                    args.push(Expr::Const(Value::Record(desc, Vec::new())));
                    let (mut rel, scope) = self.record_scan_result(kind, name, fields, args, alias, ordinality)?;
                    if let Rel::FuncScan { json_defaults: held, .. } = &mut rel {
                        *held = json_defaults;
                    }
                    return Ok((rel, scope));
                }
                let (doc, dt) = bound.pop().ok_or_else(wrong)?;
                (fields, super::coerce(self, doc, &dt, &doc_type, CoercionContext::Implicit)?, None)
            }
        };
        let desc = pgmem_types::usertype::bless(fields.clone());
        let mut args = vec![doc, Expr::Const(Value::Record(desc, Vec::new()))];
        args.extend(base);
        let numbers: Vec<u32> = fields.iter().map(|f| f.id).collect();
        let (rel, mut scope) = self.record_scan_result(kind, name, fields, args, alias, ordinality)?;
        if let Some(ty) = attributes_of {
            scope.cols.iter_mut().zip(numbers).for_each(|(c, id)| c.attribute = Some((ty, id)));
        }
        Ok((rel, scope))
    }

    /// The `DEFAULT` expressions of a `JSON_TABLE`'s columns, `fields`, converted to the type of theirs: pairs, from
    /// the groups of three arguments that the parser wrote (position, ON EMPTY's, ON ERROR's).
    fn bind_json_table_defaults(&self, args: Vec<(Expr, Type)>, fields: &[pgmem_types::usertype::Field]) -> SqlResult<Vec<Expr>> {
        let mut out = Vec::new();
        let mut args = args.into_iter();
        while let Some((position, _)) = args.next() {
            let Expr::Const(position) = position else { return Err(SqlError::internal("a JSON_TABLE's DEFAULT without its column")) };
            let field = position.as_i64().and_then(|i| usize::try_from(i).ok()).and_then(|i| fields.get(i));
            let field = field.ok_or_else(|| SqlError::internal("a JSON_TABLE's DEFAULT without its column"))?;
            for (e, t) in args.by_ref().take(2) {
                out.push(super::expr::coerce_json_default(self, e, &t, &field.ty, field.typmod)?);
            }
        }
        crate::funcs::sqljson::mark_domains(out)
    }

    fn record_scan_result(
        &self,
        kind: crate::funcs::json::RecordFn,
        name: &str,
        fields: Vec<pgmem_types::usertype::Field>,
        args: Vec<Expr>,
        alias: Option<&ir::TableAlias>,
        ordinality: bool,
    ) -> SqlResult<(Rel, Scope)> {
        let qualifier = alias.map_or_else(|| name.to_owned(), |a| a.name.clone());
        let mut cols: Vec<ScopeCol> = fields
            .iter()
            .map(|f| {
                let mut c = ScopeCol::new(Some(qualifier.clone()), f.name.clone(), f.ty.clone());
                c.typmod = f.typmod;
                c.collation = f.collation;
                c
            })
            .collect();
        if ordinality {
            cols.push(ScopeCol::new(Some(qualifier.clone()), "ordinality", Type::Int8));
        }
        if let Some(a) = alias
            && a.column_types.is_empty()
        {
            apply_column_aliases(&mut cols, &a.columns, &a.name)?;
        }
        let srf = crate::plan::Srf { name: "srf", f: crate::funcs::json::record_srf(kind) };
        Ok((Rel::FuncScan { srf, args, json_defaults: Vec::new(), ordinality }, Scope::from_cols(cols)))
    }

    /// A named relation in FROM: CTE, table, view, or virtual catalog table.
    fn bind_relation(&self, name: &ir::ObjectName, alias: Option<&ir::TableAlias>, only: bool, ctx: &Ctx) -> SqlResult<(Rel, Scope)> {
        let qualifier = alias.map_or_else(|| name.base().to_owned(), |a| a.name.clone());
        // Only this relation's partition locks use its hint; a view's query binds its own.
        let hint = self.take_prune(&qualifier);
        if name.0.len() == 1
            && let Some(cte) = ctx.ctes.iter().rev().find(|c| c.name == name.base())
        {
            self.hash_name(&cte.name);
            if cte.no_returning {
                return Err(SqlError::feature_not_supported(format!("WITH query \"{}\" does not have a RETURNING clause", cte.name)));
            }
            let column = |(i, (n, t)): (usize, &(String, Type))| {
                let mut col = ScopeCol::new(Some(qualifier.clone()), n.clone(), t.clone());
                col.collation = cte.collations[i];
                let described = cte.described[i];
                (col.typmod, col.doubt, col.source) = (described.typmod, described.doubt, described.origin);
                col
            };
            let mut cols: Vec<ScopeCol> = cte.columns.iter().enumerate().map(column).collect();
            if cte.transition {
                self.transition_read.replace(Some(cte.name.clone()));
            }
            if let Some(a) = alias {
                apply_column_aliases(&mut cols, &a.columns, &a.name)?;
            }
            return Ok((Rel::CteScan { id: cte.id }, Scope::from_cols(cols)));
        }
        let rel = match crate::catalog_views::from_relation(self.catalog, name)? {
            Some(FromRelation::System(schema)) => return self.bind_virtual(schema, name.base(), &qualifier, alias),
            Some(FromRelation::User(r)) => Some(r),
            None => None,
        };
        match rel {
            Some(Relation::Table(def)) if def.matview.as_ref().is_some_and(|m| !m.populated) => Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("materialized view \"{}\" has not been populated", def.name),
            )
            .with_hint("Use the REFRESH MATERIALIZED VIEW command.")),
            Some(Relation::Table(def)) => {
                let mode = self.read_lock_mode(&qualifier);
                self.lock_table_pruned(&def, mode, only, hint.as_ref())?;
                if !only {
                    self.lock_inherit_children(&def, mode)?;
                }
                let mut cols = Vec::new();
                let mut slots = Vec::new();
                let mut missing = Vec::new();
                for (i, c) in def.columns.iter().enumerate() {
                    if c.dropped {
                        continue;
                    }
                    let mut sc = ScopeCol::new(Some(qualifier.clone()), c.name.clone(), c.ty.clone());
                    sc.table_oid = def.oid;
                    sc.attnum = i16::try_from(i + 1).unwrap_or(i16::MAX);
                    sc.typmod = c.typmod;
                    sc.doubt = Described::stored(c).doubt;
                    sc.collation = c.collation;
                    sc.perm = Some((def.oid, sc.attnum));
                    if c.generated_kind == pgmem_ir::GeneratedKind::Virtual {
                        sc.generated.clone_from(&c.generated);
                    }
                    cols.push(sc);
                    slots.push(i);
                    missing.push(c.missing.clone());
                }
                cols.extend(super::system_scope_cols(&qualifier).into_iter().map(|mut c| {
                    c.perm = Some((def.oid, c.attnum));
                    c
                }));
                let locked = self.take_locked(&qualifier);
                let scan = self.rls_scan(
                    &def,
                    Rel::Scan { table: def.oid, slots: slots.clone(), missing, system: true, inherit: !only },
                    &cols,
                    locked,
                )?;
                match crate::stored_names::of_item(name, alias.map_or(&[], |a| &a.columns)) {
                    Some(names) => {
                        cols.iter_mut().zip(&slots).for_each(|(c, slot)| c.name = crate::stored_names::name_in(&names, *slot));
                    }
                    None => alias.map_or(Ok(()), |a| apply_column_aliases(&mut cols, &a.columns, &a.name))?,
                }
                mark_aliased(&mut cols, alias);
                Ok((scan, Scope::from_cols(cols)))
            }
            Some(Relation::View(view)) => {
                let mode = self.read_lock_mode(&qualifier);
                self.lock(view.oid, mode)?;
                let top = Level::new(Scope::default());
                let vctx = Ctx::new(&top);
                // The view's query runs with its owner's privileges (and policies), or the
                // caller's when the view is `security_invoker`.
                let run = || {
                    self.as_view_owner(&view, || {
                        view.context.enter(|| self.locking_into(&qualifier, || self.bind_query(&view.query, &vctx)))
                    })
                };
                let attributes = self.attributes.take();
                // What it calls is the caller's to run then, but still not named by the query that reads it.
                let own = crate::views::security_invoker(&view) && self.constants_read.borrow().is_none();
                let bound = if own { run() } else { self.quietly(run) }?;
                self.attributes.replace(attributes);
                let barrier = crate::views::security_barrier(&view);
                let pulled_up = !barrier && self.is_pulled_up(&view.query, &bound.rel);
                let mut cols: Vec<ScopeCol> = bound
                    .columns
                    .iter()
                    .zip(view.columns.iter().zip(&view.column_types))
                    .enumerate()
                    .map(|(i, (c, (n, (_, typmod))))| {
                        let mut sc = ScopeCol::new(Some(qualifier.clone()), n.clone(), c.ty.clone());
                        sc.perm = Some((view.oid, i16::try_from(i + 1).unwrap_or(i16::MAX)));
                        sc.typmod = *typmod;
                        let described = if pulled_up { c.described() } else { c.described().not_pulled_up() };
                        sc.doubt = if *typmod < 0 { described.doubt } else { Doubt::None };
                        sc.computed = c.computed.clone().filter(|_| pulled_up);
                        sc.collation = c.collation;
                        sc
                    })
                    .collect();
                match crate::stored_names::of_item(name, alias.map_or(&[], |a| &a.columns)) {
                    Some(names) => crate::stored_names::name_row(&mut cols, &names),
                    None => alias.map_or(Ok(()), |a| apply_column_aliases(&mut cols, &a.columns, &a.name))?,
                }
                mark_aliased(&mut cols, alias);
                let rel = if barrier { Rel::Barrier { input: Box::new(bound.rel) } } else { bound.rel };
                Ok((rel, Scope::from_cols(cols)))
            }
            Some(Relation::Sequence(seq)) => {
                self.lock(seq.oid, self.read_lock_mode(&qualifier))?;
                // SELECT * FROM seq: last_value, log_cnt, is_called.
                let cols = vec![
                    ScopeCol::new(Some(qualifier.clone()), "last_value", Type::Int8),
                    ScopeCol::new(Some(qualifier.clone()), "log_cnt", Type::Int8),
                    ScopeCol::new(Some(qualifier), "is_called", Type::Bool),
                ];
                let field = |name: &'static str, f: crate::plan::ScalarFn| Expr::Call {
                    func: crate::plan::Func { name, f, strict: true, immutable: Some(false) },
                    args: vec![Expr::Const(Value::Oid(seq.oid))],
                };
                let row = vec![
                    field("last_value", crate::funcs::misc::sequence_last_value),
                    field("log_cnt", crate::funcs::misc::sequence_log_count),
                    field("is_called", crate::funcs::misc::sequence_is_called),
                ];
                let mut cols = cols;
                if let Some(a) = alias {
                    apply_column_aliases(&mut cols, &a.columns, &a.name)?;
                }
                Ok((Rel::Values { rows: vec![row] }, Scope::from_cols(cols)))
            }
            Some(Relation::Index { .. }) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is an index", name.base()))),
            None => Err(self.catalog.missing_relation(name)),
        }
    }

    /// What else tells two copies of a subquery apart: its range table and output names.
    fn hash_names(&self, scope: &Scope, columns: &[OutCol]) {
        for c in &scope.cols {
            self.hash_name(&(&c.qualifier, &c.name));
        }
        columns.iter().for_each(|c| self.hash_name(&c.name));
    }

    fn bind_virtual(&self, schema: &str, name: &str, qualifier: &str, alias: Option<&ir::TableAlias>) -> SqlResult<(Rel, Scope)> {
        let view = crate::catalog_views::lookup(schema, name).ok_or_else(|| SqlError::undefined_table(&format!("{schema}.{name}")))?;
        if let Some(def) = crate::catalog_views::system_relation(Some(schema), name) {
            self.lock(def.oid, self.read_lock_mode(qualifier))?;
        }
        // The text columns of the catalog tables are declared COLLATE "C".
        let stored = crate::catalog_views::system_relation(Some(schema), name).is_some_and(|d| d.kind == 'r');
        let column = |(n, t): (String, Type)| ScopeCol {
            collation: (stored && super::ddl::collatable(&t)).then_some(super::ddl::C_COLLATION),
            ..ScopeCol::new(Some(qualifier.to_owned()), n, t)
        };
        let mut cols: Vec<ScopeCol> = view.columns.into_iter().map(column).collect();
        if let Some(def) = crate::catalog_views::system_relation(Some(schema), name) {
            for (c, simplified) in cols.iter_mut().zip(crate::catalog_views::simplified_columns(def.spec)) {
                c.simplified = simplified;
            }
        }
        if let Some(a) = alias {
            apply_column_aliases(&mut cols, &a.columns, &a.name)?;
        }
        Ok((Rel::Virtual { rows: view.rows }, Scope::from_cols(cols)))
    }
}

/// A named window can only refer to one before it.
fn check_named_windows(windows: &[ir::NamedWindow]) -> SqlResult<()> {
    windows.iter().enumerate().try_for_each(|(i, w)| super::expr::check_window_base(&w.spec, &windows[..i]))
}

/// Whether two bound expressions with their collations are the same expression: `a` and
/// `a COLLATE "x"` are bound alike.
fn same_expr((a, a_collation): (&Expr, Collation), (b, b_collation): (&Expr, Collation)) -> bool {
    let explicit = |c| if let Collation::Explicit(oid) = c { Some(oid) } else { None };
    explicit(a_collation) == explicit(b_collation) && a == b
}

enum OrderTarget {
    Output(usize),
    Expr(Expr, Type, Collation),
}

/// An ORDER BY item of a SELECT, bound.
struct OrderKey<'q> {
    expr: Expr,
    ty: Type,
    collation: Collation,
    /// The output column it names, by name or number. (An equal expression earlier in the
    /// select list is another column: `SELECT random(), random() ORDER BY 2`.)
    output: Option<usize>,
    desc: bool,
    nulls_first: bool,
    written: &'q ir::Expr,
}

impl OrderKey<'_> {
    fn try_map(self, f: impl FnOnce(Expr) -> SqlResult<Expr>) -> SqlResult<Self> {
        Ok(OrderKey { expr: f(self.expr)?, ..self })
    }
}

/// A DISTINCT ON item, bound.
struct OnKey {
    expr: Expr,
    collation: Collation,
    /// The output column it names, as in [`OrderKey`].
    output: Option<usize>,
}

impl OnKey {
    fn try_map(self, f: impl FnOnce(Expr) -> SqlResult<Expr>) -> SqlResult<Self> {
        Ok(OnKey { expr: f(self.expr)?, ..self })
    }
}

/// DISTINCT ON keys must lead the ORDER BY (`transformDistinctOnClause`): once it has another
/// key, neither a later one nor its absence can account for a DISTINCT ON key. `keys` and `on`
/// are projected columns; a sort key repeated later in the list adds nothing.
fn check_distinct_on(keys: &[SortKey], on: &[Expr], distinct: &ir::Distinct) -> SqlResult<()> {
    let lead = keys.iter().position(|k| !on.contains(&k.expr)).unwrap_or(keys.len());
    let (lead, rest) = keys.split_at(lead);
    if rest.is_empty() {
        return Ok(());
    }
    let missing = |d: &Expr| lead.iter().all(|k| k.expr != *d);
    // Postgres reports the first misplaced sort key, then the first item that is not one.
    let late = rest.iter().filter(|k| missing(&k.expr)).find_map(|k| on.iter().position(|d| *d == k.expr));
    let Some(i) = late.or_else(|| on.iter().position(missing)) else {
        return Ok(());
    };
    let e = SqlError::new(code::INVALID_COLUMN_REFERENCE, "SELECT DISTINCT ON expressions must match initial ORDER BY expressions");
    Err(match distinct {
        ir::Distinct::On(items) => super::at_expr(e, &items[i]),
        _ => e,
    })
}

/// Makes an `ORDER BY` or `DISTINCT ON` expression that repeats a select-list one, or each
/// other, that very expression: Postgres computes them once, volatile subqueries included.
/// One that names no output column is the first equal one.
fn share_repeats(exprs: &[Expr], collations: &[Collation], order_keys: &mut [OrderKey], distinct_on: Option<&mut [OnKey]>) {
    let mut known: Vec<(Expr, Collation)> = exprs.iter().cloned().zip(collations.iter().copied()).collect();
    let order = order_keys.iter_mut().map(|k| (&mut k.expr, k.collation, &mut k.output));
    let on = distinct_on.into_iter().flatten().map(|k| (&mut k.expr, k.collation, &mut k.output));
    for (e, collation, output) in order.chain(on) {
        match known.iter().position(|(x, c)| same_expr((x, *c), (e, collation))) {
            Some(i) => {
                *e = known[i].0.clone();
                *output = output.or((i < exprs.len()).then_some(i));
            }
            None => known.push((e.clone(), collation)),
        }
    }
}

/// The composite type whose attributes are the columns of a function in FROM that returns `t`.
fn expanded_type(t: &Type) -> Option<pgmem_catalog::Oid> {
    match t.base() {
        Type::Composite(oid) if !pgmem_types::usertype::is_blessed(oid) && !crate::usertypes::composite_fields(oid).is_empty() => Some(oid),
        _ => None,
    }
}

/// The attributes of a function item's result as its columns. `rows` has the result, of the type `t` over the
/// composite type `oid`, and with `ordinality` its number.
fn attribute_columns(
    rows: Rel,
    oid: pgmem_catalog::Oid,
    t: &Type,
    alias_name: String,
    alias: Option<&ir::TableAlias>,
    ordinality: bool,
) -> SqlResult<(Rel, Scope)> {
    let mut cols: Vec<ScopeCol> =
        crate::usertypes::composite_fields(oid).iter().map(|f| ScopeCol::of_attribute(&alias_name, oid, f)).collect();
    let width = cols.len();
    let mut exprs: Vec<Expr> = (0..width).map(|idx| Expr::Field { expr: Box::new(Expr::Col(0)), idx }).collect();
    if ordinality {
        cols.push(ScopeCol::new(Some(alias_name.clone()), "ordinality", Type::Int8));
        exprs.push(Expr::Col(1));
    }
    if let Some(a) = alias {
        apply_column_aliases(&mut cols, &a.columns, &a.name)?;
    }
    // With ordinality, the whole item is a record.
    if !ordinality {
        cols.push(ScopeCol::whole_item(alias_name, t.clone()));
        exprs.push(row_or_nulls(t, width));
    }
    Ok((Rel::Project { input: Box::new(rows), exprs }, Scope::from_cols(cols)))
}

/// The composite result (column 0) of a function item as the item's whole row: a row of NULLs
/// where the function gave NULL, as in Postgres, which forms it from the item's columns.
fn row_or_nulls(t: &Type, width: usize) -> Expr {
    let Type::Composite(oid) = t.base() else { return Expr::Col(0) };
    Expr::Coalesce(vec![Expr::Col(0), Expr::Const(Value::Record(oid, vec![Value::Null; width]))])
}

pub(super) fn ordinal(e: &ir::Expr) -> Option<usize> {
    match e {
        ir::Expr::Literal(ir::Literal::Integer(s)) => s.parse().ok(),
        _ => None,
    }
}

pub(super) fn bare_name(e: &ir::Expr) -> Option<String> {
    match e {
        ir::Expr::Column(parts) if parts.len() == 1 => Some(parts[0].clone()),
        _ => None,
    }
}

/// Whether GROUP BY names the select-list item `expr`, output column `at`: as it is written, by position or by `name`.
/// One written otherwise is found once both are bound ([`Binder::describe_group_items`]).
fn is_group_item(group_by: &[ir::Expr], expr: &ir::Expr, at: usize, name: impl Fn() -> String, scope: &Scope) -> bool {
    group_by.iter().any(|g| {
        g == expr || ordinal(g) == Some(at + 1) || bare_name(g).is_some_and(|n| n == name() && !scope.cols.iter().any(|c| c.name == n))
    })
}

fn contains_column(e: &Expr) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if matches!(x, Expr::Col(_)) {
            found = true;
        }
    });
    found
}

/// Places a WITH TIES limit right above the query's sort (below the projection that drops
/// hidden ORDER BY columns), comparing rows on the sort keys.
fn limit_with_ties(rel: Rel, limit: Option<Expr>, offset: Option<Expr>) -> Rel {
    fn keys_of(rel: &Rel) -> Option<Vec<SortKey>> {
        match rel {
            Rel::Sort { keys, .. } => Some(keys.clone()),
            Rel::Distinct { input, .. } => keys_of(input),
            _ => None,
        }
    }
    match rel {
        Rel::Project { input, exprs } if keys_of(&input).is_some() && exprs.iter().all(|e| matches!(e, Expr::Col(_))) => {
            let ties = keys_of(&input);
            Rel::Project { input: Box::new(Rel::Limit { input, limit, offset, ties }), exprs }
        }
        rel => {
            let ties = keys_of(&rel);
            Rel::Limit { input: Box::new(rel), limit, offset, ties }
        }
    }
}

/// Select-list SRF calls whose arguments contain no other SRF call (deduplicated).
fn collect_innermost_srfs(e: &Expr, out: &mut Vec<Expr>) {
    e.walk(&mut |x| {
        if let Expr::SrfCall { args, .. } = x {
            let mut nested = false;
            for a in args {
                a.walk(&mut |y| nested |= matches!(y, Expr::SrfCall { .. }));
            }
            if !nested && !out.iter().any(|c| super::sublink::same_srf(c, x)) {
                out.push(x.clone());
            }
        }
    });
}

/// A non-LATERAL subquery naming a FROM item to its left: Postgres says the entry exists but
/// can't be referenced from there.
fn sibling_reference(e: SqlError, left: &Scope) -> SqlError {
    let named = (e.code == code::UNDEFINED_TABLE).then(|| e.message.clone()).and_then(|m| {
        m.strip_prefix("missing FROM-clause entry for table \"")
            .and_then(|r| r.strip_suffix('"'))
            .filter(|q| left.has_qualifier(q))
            .map(str::to_owned)
    });
    match named {
        Some(q) => SqlError::new(code::UNDEFINED_TABLE, format!("invalid reference to FROM-clause entry for table \"{q}\""))
            .with_hint(format!("There is an entry for table \"{q}\", but it cannot be referenced from this part of the query.")),
        None => e,
    }
}

/// The column `name` among those that `*` shows, which are all that `USING` can name: no system column.
fn find_col(scope: &Scope, name: &str) -> Option<usize> {
    scope.star.iter().copied().find(|i| scope.cols[*i].name == name)
}

/// The column `name` of one side of a `USING` or `NATURAL` join.
fn common_col(scope: &Scope, name: &str, side: &str) -> SqlResult<usize> {
    let found = find_col(scope, name).ok_or_else(|| {
        SqlError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" specified in USING clause does not exist in {side} table"))
    })?;
    if scope.star.iter().filter(|i| scope.cols[**i].name == name).count() > 1 {
        let message = format!("common column name \"{name}\" appears more than once in {side} table");
        return Err(SqlError::new(code::AMBIGUOUS_COLUMN, message));
    }
    Ok(found)
}

fn check_duplicate_aliases(l: &Scope, r: &Scope) -> SqlResult<()> {
    let lq: std::collections::HashSet<&str> = l.cols.iter().filter_map(|c| c.qualifier.as_deref()).collect();
    if let Some(dup) = r.cols.iter().filter_map(|c| c.qualifier.as_deref()).find(|q| lq.contains(q)) {
        return Err(SqlError::new(code::DUPLICATE_ALIAS, format!("table name \"{dup}\" specified more than once")));
    }
    Ok(())
}

/// Combines two scopes for a join. USING columns appear once in `*` (first), and unqualified
/// references resolve to the left copy (the right copy for RIGHT JOIN).
fn join_scopes(l: Scope, r: Scope, using: &[String], kind: JoinKind) -> SqlResult<Scope> {
    let lw = l.width();
    let mut cols = l.cols.clone();
    cols.extend(r.cols.iter().cloned());
    for c in &mut cols[lw..] {
        if let Some(e) = c.merged.take() {
            c.merged = Some(Box::new(map_columns(*e, &mut |i| Ok(Expr::Col(lw + i)))?));
        }
    }
    for (i, c) in cols.iter_mut().enumerate() {
        c.nullable |=
            if i < lw { matches!(kind, JoinKind::Right | JoinKind::Full) } else { matches!(kind, JoinKind::Left | JoinKind::Full) };
        if c.nullable {
            // NULL in a row that the join adds (`PlaceHolderVar`).
            c.computed = None;
        }
    }
    let mut star = Vec::new();
    let mut merged_l = Vec::new();
    let mut merged_r = Vec::new();
    for name in using {
        let li = find_col(&l, name);
        let ri = find_col(&r, name);
        if let (Some(li), Some(ri)) = (li, ri) {
            let (keep, hide) = if kind == JoinKind::Right { (lw + ri, li) } else { (li, lw + ri) };
            cols[hide].hidden_unqualified = true;
            star.push(keep);
            merged_l.push(li);
            merged_r.push(lw + ri);
        }
    }
    star.extend(l.star.iter().copied().filter(|i| !merged_l.contains(i)));
    star.extend(r.star.iter().map(|i| i + lw).filter(|i| !merged_r.contains(i)));
    Ok(Scope { cols, star })
}

/// Gives `cols`, the columns an aliased join shows of `scope`, the expressions of its merged columns. The
/// columns those read and the join doesn't show are added as dropped ones, which no name or `*` finds.
/// Returns the position in `scope` of each column.
fn carry_merged(scope: &Scope, cols: &mut Vec<ScopeCol>) -> SqlResult<Vec<usize>> {
    let mut shown = scope.star.clone();
    let mut n = 0;
    while n < shown.len() {
        if let Some(merged) = &scope.cols[shown[n]].merged {
            let renumbered = map_columns((**merged).clone(), &mut |i| {
                let at = shown.iter().position(|&s| s == i).unwrap_or_else(|| {
                    let qualifier = cols.first().and_then(|c| c.qualifier.clone());
                    cols.push(ScopeCol {
                        qualifier,
                        dropped: true,
                        system: false,
                        whole_item: false,
                        merged: None,
                        ..scope.cols[i].clone()
                    });
                    shown.push(i);
                    shown.len() - 1
                });
                Ok(Expr::Col(at))
            })?;
            cols[n].merged = Some(Box::new(renumbered));
        }
        n += 1;
    }
    Ok(shown)
}

/// Adds to `cols`, the columns an aliased join shows of `scope`, those that tell the rows of the tables inside it
/// apart, for [`lock_targets`]: a locking clause reaches these tables, though nothing else in the query can name
/// them. `shown` has the position in `scope` of each column.
fn carry_lock_targets(scope: &Scope, cols: &mut Vec<ScopeCol>, shown: &mut Vec<usize>) {
    for (i, c) in scope.cols.iter().enumerate() {
        if c.system && matches!(c.name.as_str(), "ctid" | "tableoid") {
            let inside_join = c.lock_name().map(str::to_owned);
            cols.push(ScopeCol { qualifier: None, dropped: true, inside_join, ..c.clone() });
            shown.push(i);
        }
    }
}

/// `e` with each column it reads replaced by what `f` makes of it. For an expression without subqueries.
fn map_columns(e: Expr, f: &mut dyn FnMut(usize) -> SqlResult<Expr>) -> SqlResult<Expr> {
    match e {
        Expr::Col(i) => f(i),
        other => map_children(other, &mut |c| map_columns(c, f)),
    }
}

/// Notes in the columns of a FROM item whether its `alias` lists column names ([`ScopeCol::aliased`]).
pub(super) fn mark_aliased(cols: &mut [ScopeCol], alias: Option<&ir::TableAlias>) {
    let aliased = alias.is_some_and(|a| !a.columns.is_empty());
    cols.iter_mut().for_each(|c| c.aliased = aliased);
}

pub(super) fn apply_column_aliases(cols: &mut [ScopeCol], aliases: &[String], table: &str) -> SqlResult<()> {
    let live: Vec<usize> = cols.iter().enumerate().filter(|(_, c)| !c.dropped && !c.system).map(|(i, _)| i).collect();
    if aliases.len() > live.len() {
        return Err(SqlError::new(
            code::INVALID_COLUMN_REFERENCE,
            format!("table \"{table}\" has {} columns available but {} columns specified", live.len(), aliases.len()),
        ));
    }
    for (a, &i) in aliases.iter().zip(&live) {
        cols[i].name = a.clone();
    }
    for c in cols.iter_mut() {
        c.qualifier = Some(table.to_owned());
        c.aliased = !aliases.is_empty();
    }
    Ok(())
}

pub(crate) fn rename_columns(columns: &mut [(String, Type)], names: &[String], cte: &str) -> SqlResult<()> {
    if names.len() > columns.len() {
        return Err(SqlError::new(
            code::INVALID_COLUMN_REFERENCE,
            format!("WITH query \"{cte}\" has {} columns available but {} columns specified", columns.len(), names.len()),
        )
        .about(ErrorRef::Cte(cte.to_owned())));
    }
    for (c, n) in columns.iter_mut().zip(names) {
        c.0 = n.clone();
    }
    Ok(())
}

/// Whether a query bound for `clause` leaves the untyped literals and parameters in its select list
/// to what encloses it.
fn keeps_untyped(clause: Clause) -> bool {
    matches!(clause, Clause::InsertSource | Clause::SetOperand)
}

/// Whether the strings and rows without a type of their own that `rel`, with columns of the types `from`,
/// returns are valid as the types `to`.
pub(crate) fn check_constants(b: &Binder, rel: &Rel, from: &[Type], to: &[Type]) -> SqlResult<()> {
    let row = |exprs: &[Expr]| {
        let untyped = exprs.iter().zip(from.iter().zip(to)).filter(|(_, (f, _))| matches!(f, Type::Unknown | Type::Record));
        for (e, (f, t)) in untyped {
            super::coerce(b, e.clone(), f, t, CoercionContext::Assignment)?;
        }
        Ok(())
    };
    match rel {
        Rel::Project { exprs, .. } => row(exprs),
        Rel::Values { rows } => rows.iter().try_for_each(|r| row(r)),
        Rel::Sort { input, .. } | Rel::Limit { input, .. } | Rel::Distinct { input, .. } => check_constants(b, input, from, to),
        Rel::SetOp { left, right, .. } => {
            check_constants(b, left, from, to)?;
            check_constants(b, right, from, to)
        }
        _ => Ok(()),
    }
}

/// Wraps a plan in a projection that casts columns to the target types where they differ.
/// `untyped` are the literals and parameters behind its columns of unknown type ([`BoundQuery::untyped`]).
fn coerce_columns(b: &Binder, rel: Rel, untyped: &[(usize, Expr)], from: &[Type], to: &[Type]) -> SqlResult<Rel> {
    if from == to {
        return Ok(rel);
    }
    for (n, e) in untyped {
        b.note_constant(e, &to[*n]);
        if matches!(e, Expr::Param(_)) {
            super::coerce(b, e.clone(), &Type::Unknown, &to[*n], CoercionContext::Implicit)?;
        }
    }
    if b.checks_constants {
        check_constants(b, &rel, from, to)?;
        for (n, e) in untyped {
            super::coerce(b, e.clone(), &Type::Unknown, &to[*n], CoercionContext::Assignment)?;
        }
    }
    // VALUES rows can be coerced in place (so literals are parsed into the right type).
    if let Rel::Values { rows } = rel {
        let rows = rows
            .into_iter()
            .map(|r| {
                r.into_iter()
                    .zip(from.iter().zip(to))
                    .map(|(e, (f, t))| super::coerce(b, e, f, t, CoercionContext::Implicit))
                    .collect::<SqlResult<Vec<_>>>()
            })
            .collect::<SqlResult<Vec<_>>>()?;
        return Ok(Rel::Values { rows });
    }
    let exprs = from
        .iter()
        .zip(to)
        .enumerate()
        .map(|(i, (f, t))| super::coerce(b, Expr::Col(i), f, t, CoercionContext::Implicit))
        .collect::<SqlResult<Vec<_>>>()?;
    Ok(Rel::Project { input: Box::new(rel), exprs })
}

/// Whether every aggregate call in `e` belongs to an enclosing query.
fn only_outer_aggs(e: &Expr) -> bool {
    let mut only = true;
    e.walk(&mut |x| only &= !matches!(x, Expr::AggCall(a) if a.levels_up == 0));
    only
}

fn collect_aggs(e: &Expr, out: &mut Vec<AggCall>) {
    e.walk(&mut |x| match x {
        // An enclosing query's aggregate is that query's to compute.
        Expr::AggCall(a) if a.levels_up > 0 => {}
        Expr::AggCall(a) if !out.iter().any(|x| super::sublink::same_agg(x, a)) => out.push((**a).clone()),
        // A window call's arguments may hold the query's aggregates.
        Expr::WindowCall(w) => {
            let agg_args = w.agg.iter().flat_map(|a| a.args.iter());
            for inner in w.args.iter().chain(&w.partition_by).chain(w.order_by.iter().map(|k| &k.expr)).chain(agg_args) {
                collect_aggs(inner, out);
            }
        }
        _ => {}
    });
}

fn collect_windows(e: &Expr, out: &mut Vec<WinCall>) {
    e.walk(&mut |x| {
        if let Expr::WindowCall(w) = x
            && !out.iter().any(|c| super::sublink::same_window(c, w))
        {
            out.push((**w).clone());
        }
    });
}

/// Tables whose primary key is fully covered by plain-column GROUP BY keys: their other
/// columns are functionally dependent and may appear ungrouped (Postgres' rule).
fn functional_dependencies(group: &[Expr], scope: &Scope, catalog: &pgmem_catalog::Catalog) -> Vec<pgmem_catalog::Oid> {
    let grouped_cols: Vec<usize> = group.iter().filter_map(|g| if let Expr::Col(i) = g { Some(*i) } else { None }).collect();
    let mut out = Vec::new();
    for t in catalog.tables() {
        let Some(pk) = t.primary_key() else { continue };
        // Every qualifier instance of this table in scope is considered separately.
        let quals: std::collections::BTreeSet<Option<String>> =
            scope.cols.iter().filter(|c| c.table_oid == t.oid).map(|c| c.qualifier.clone()).collect();
        for q in quals {
            let covered = pk.iter().all(|pkcol| {
                scope.cols.iter().enumerate().any(|(i, c)| {
                    c.table_oid == t.oid
                        && c.qualifier == q
                        && usize::from(c.attnum.unsigned_abs()) == pkcol + 1
                        && grouped_cols.contains(&i)
                })
            });
            if covered {
                out.push(t.oid);
            }
        }
    }
    out
}

/// While rewriting a grouped query: aggregate `i`'s result column is `AGG_MARK + i` until the
/// number of group keys is final (a functionally dependent column adds one).
const AGG_MARK: usize = usize::MAX / 2;
/// Likewise the grouping-set index column, read by a subquery's GROUPING().
const SET_MARK: usize = usize::MAX - 1;

/// The keys of a grouped query. As in Postgres, a GROUP BY item is an entry of the target list:
/// the output column it names, else the first equal one, else one of its own.
struct GroupKeys {
    exprs: Vec<Expr>,
    /// For each output column, the key that is that column.
    own: Vec<Option<usize>>,
    sets: Option<Vec<Vec<usize>>>,
}

impl GroupKeys {
    /// `items` are the GROUP BY items with the output column each names, `list` the select list,
    /// and `sets` holds positions in `items`.
    fn new(items: Vec<(Expr, Option<usize>)>, list: &[Expr], sets: Option<Vec<Vec<usize>>>) -> Self {
        let mut keys = GroupKeys { exprs: Vec::new(), own: vec![None; list.len()], sets: None };
        // Keys that are no output column.
        let mut unlisted: Vec<usize> = Vec::new();
        let mut key_of = Vec::with_capacity(items.len());
        let one_set = sets.as_ref().is_none_or(|s| s.len() == 1);
        for (e, named) in items {
            let output = named.or_else(|| list.iter().position(|x| *x == e));
            let equal = keys.exprs.iter().position(|x| *x == e);
            let known = match output {
                Some(i) => keys.own[i],
                None => unlisted.iter().copied().find(|&k| keys.exprs[k] == e),
            };
            // With one grouping set, equal keys are one unless each calls a volatile function.
            let known = known.or_else(|| equal.filter(|_| one_set && !super::sublink::calls_volatile(&e)));
            let key = known.unwrap_or_else(|| {
                // Equal keys share their subqueries, which run once.
                let e = equal.map_or(e, |k| keys.exprs[k].clone());
                keys.exprs.push(e);
                keys.exprs.len() - 1
            });
            match output {
                Some(i) => keys.own[i] = Some(key),
                None => unlisted.push(key),
            }
            key_of.push(key);
        }
        keys.sets = sets.map(|sets| {
            let distinct = |set: Vec<usize>| {
                let mut out: Vec<usize> = Vec::with_capacity(set.len());
                for k in set.into_iter().map(|i| key_of[i]) {
                    if !out.contains(&k) {
                        out.push(k);
                    }
                }
                out
            };
            sets.into_iter().map(distinct).collect()
        });
        keys
    }
}

/// Rewrites grouped-query expressions to reference the Aggregate's output.
struct Grouping<'s> {
    group: Vec<Expr>,
    /// The select list as written, and the key that is each of its columns ([`GroupKeys::own`]).
    list: Vec<Expr>,
    own: Vec<Option<usize>>,
    aggs: Vec<AggCall>,
    scope: &'s Scope,
    pk_tables: Vec<pgmem_catalog::Oid>,
    sets: Option<Vec<Vec<usize>>>,
}

impl Grouping<'_> {
    /// Output column `i`, whose expression is `e`: its own key when it is one. (An equal column
    /// can be another key, which other grouping sets hold.)
    fn rewrite_output(&mut self, i: usize, e: Expr) -> SqlResult<Expr> {
        match self.own[i] {
            Some(k) => Ok(Expr::Col(k)),
            None => self.rewrite(e),
        }
    }

    /// An item of ORDER BY, DISTINCT ON or a window's clauses: the first equal output column or,
    /// if there is none, the key equal to it.
    fn rewrite_item(&mut self, e: Expr) -> SqlResult<Expr> {
        if let Some(i) = self.list.iter().position(|x| *x == e) {
            return self.rewrite_output(i, e);
        }
        match self.equal_key(&e) {
            Some(k) => Ok(Expr::Col(k)),
            None => self.rewrite(e),
        }
    }

    /// The key equal to `e`: of several, the first in the select list.
    fn equal_key(&self, e: &Expr) -> Option<usize> {
        let mut listed = self.own.iter().flatten().copied();
        listed.find(|&k| self.group[k] == *e).or_else(|| self.group.iter().position(|g| g == e))
    }

    fn rewrite(&mut self, e: Expr) -> SqlResult<Expr> {
        if let Some(i) = self.equal_key(&e) {
            // What depends on no input row is computed again, so it is not NULL in the grouping
            // sets without the key. (The key's copy, to share its subqueries.)
            if self.sets.is_some() && !super::sublink::varies_by_row(&e) {
                return Ok(self.group[i].clone());
            }
            return Ok(Expr::Col(i));
        }
        match e {
            // GROUPING() of an enclosing query.
            g @ Expr::Grouping { .. } if matches!(&g, Expr::Grouping { levels_up, .. } if *levels_up > 0) => Ok(g),
            Expr::Grouping { args, at, .. } => {
                let values = self.grouping_values(&args, &at)?;
                Ok(Expr::Grouping { args: Vec::new(), levels_up: 0, at: Vec::new(), col: usize::MAX, values })
            }
            // An enclosing query's aggregate: a constant here.
            agg @ Expr::AggCall(_) if matches!(&agg, Expr::AggCall(a) if a.levels_up > 0) => Ok(agg),
            Expr::AggCall(a) => Ok(Expr::Col(AGG_MARK + self.agg_index(*a))),
            Expr::Col(i) => match (self.key_column(i), &self.scope.cols[i].merged) {
                (Some(p), _) => Ok(Expr::Col(p)),
                (None, Some(merged)) => self.rewrite((**merged).clone()),
                (None, None) => Err(SqlError::new(
                    code::GROUPING_ERROR,
                    format!("column \"{}\" must appear in the GROUP BY clause or be used in an aggregate function", self.col_name(i)),
                )
                .about(self.written_as(i))),
            },
            // A subquery sees the grouped row: its references to this level must be group keys,
            // and the aggregates of this level it holds are computed here.
            Expr::Row { whole: Some(w), fields, .. } if self.ungrouped_row(&fields, 0) => Err(self.ungrouped_item(&w, false)),
            Expr::Subquery { id, names, plan, kind, correlated } => {
                let kind = match kind {
                    crate::plan::SubqueryKind::Quantified { probe, cmp, all } => {
                        crate::plan::SubqueryKind::Quantified { probe: Box::new(self.rewrite(*probe)?), cmp, all }
                    }
                    k => k,
                };
                let plan = super::sublink::rewrite_rel(*plan, 1, &mut |x, k| self.sublink(x, k))?;
                Ok(Expr::Subquery { id, names, plan: Box::new(plan), kind, correlated })
            }
            Expr::WindowCall(mut w) => {
                w.args = w.args.into_iter().map(|a| self.rewrite(a)).collect::<SqlResult<Vec<_>>>()?;
                w.partition_by = w.partition_by.into_iter().map(|a| self.rewrite_item(a)).collect::<SqlResult<Vec<_>>>()?;
                w.order_by =
                    w.order_by.into_iter().map(|k| Ok(SortKey { expr: self.rewrite_item(k.expr)?, ..k })).collect::<SqlResult<Vec<_>>>()?;
                if let Some(agg) = w.agg.take() {
                    let mut agg = agg;
                    agg.args = agg.args.into_iter().map(|a| self.rewrite(a)).collect::<SqlResult<Vec<_>>>()?;
                    w.agg = Some(agg);
                }
                Ok(Expr::WindowCall(w))
            }
            other => map_children(other, &mut |c| self.rewrite(c)),
        }
    }

    /// GROUPING(args)'s value for each grouping set: bit n (from the right, for the last
    /// argument) is set when that argument is not grouped by the set.
    fn grouping_values(&self, args: &[Expr], at: &[Option<pgmem_types::ErrorRef>]) -> SqlResult<Vec<i32>> {
        let mut idx = Vec::with_capacity(args.len());
        for (i, a) in args.iter().enumerate() {
            idx.push(self.group.iter().position(|g| g == a).ok_or_else(|| not_a_key(at.get(i)))?);
        }
        let sets = self.sets.clone().unwrap_or_else(|| vec![(0..self.group.len()).collect()]);
        Ok(sets.iter().map(|set| idx.iter().fold(0i32, |acc, i| (acc << 1) | i32::from(!set.contains(i)))).collect())
    }

    /// [`Grouping::grouping_values`] for a GROUPING() of this query `k` levels below it: in a
    /// subquery Postgres only takes columns, not other expressions that are keys
    /// (`finalize_grouping_exprs`).
    fn sublink_grouping(&self, args: &[Expr], at: &[Option<pgmem_types::ErrorRef>], k: usize) -> SqlResult<Vec<i32>> {
        if k > 0
            && let Some(i) = args.iter().position(|a| !matches!(a, Expr::Col(_)))
        {
            return Err(not_a_key(at.get(i)));
        }
        self.grouping_values(args, at)
    }

    /// Checks the arguments of every GROUPING() of this query in `e`, subqueries included.
    fn check_groupings(&self, e: &Expr) -> SqlResult<()> {
        super::sublink::rewrite_expr(e.clone(), 0, &mut |x, k| {
            if let Expr::Grouping { args, levels_up, at, .. } = x
                && *levels_up == k
            {
                self.sublink_grouping(args, at, k)?;
            }
            Ok(None)
        })
        .map(drop)
    }

    fn agg_index(&mut self, a: AggCall) -> usize {
        match self.aggs.iter().position(|x| super::sublink::same_agg(x, &a)) {
            Some(p) => p,
            None => {
                self.aggs.push(a);
                self.aggs.len() - 1
            }
        }
    }

    /// The group-key position of input column `i`: a GROUP BY key, or a column functionally
    /// dependent on a grouped primary key (carried as an extra key).
    fn key_column(&mut self, i: usize) -> Option<usize> {
        if let Some(p) = self.equal_key(&Expr::Col(i)) {
            return Some(p);
        }
        if self.depends_on_key(i) {
            self.group.push(Expr::Col(i));
            return Some(self.group.len() - 1);
        }
        None
    }

    /// Whether column `i` is one of a table whose primary key is grouped (its system columns
    /// carry no table of their own in the scope).
    fn depends_on_key(&self, i: usize) -> bool {
        let c = &self.scope.cols[i];
        let table = if c.system {
            self.scope.cols.iter().find(|x| x.table_oid != 0 && x.qualifier == c.qualifier).map_or(0, |x| x.table_oid)
        } else {
            c.table_oid
        };
        table != 0 && self.pk_tables.contains(&table)
    }

    /// Whether `fields`, of a whole-row reference `k` query levels below this query, are this
    /// query's and not functionally dependent on its keys. (Grouping by every column does not
    /// make the row a key.)
    fn ungrouped_row(&self, fields: &[Expr], k: usize) -> bool {
        let own = fields.iter().find_map(|f| match f {
            Expr::Col(i) if k == 0 => Some(*i),
            Expr::Outer { depth, idx } if *depth == k => Some(*idx),
            _ => None,
        });
        own.is_some_and(|i| !self.depends_on_key(i))
    }

    /// The error for a whole-row reference that is not grouped.
    fn ungrouped_item(&self, whole: &crate::plan::WholeRow, in_subquery: bool) -> SqlError {
        use pgmem_types::ErrorRef;
        let name = format!("{}.*", whole.item);
        let message = if in_subquery {
            format!("subquery uses ungrouped column \"{name}\" from outer query")
        } else {
            format!("column \"{name}\" must appear in the GROUP BY clause or be used in an aggregate function")
        };
        SqlError::new(code::GROUPING_ERROR, message)
            .about(ErrorRef::AnyOf(vec![ErrorRef::Ungrouped(whole.item.clone()), ErrorRef::Ungrouped(name)]))
    }

    /// How the text can name column `i` of the scope: bare or qualified.
    fn written_as(&self, i: usize) -> ErrorRef {
        let c = &self.scope.cols[i];
        let mut names = vec![ErrorRef::Ungrouped(c.name.clone())];
        if let Some(q) = &c.qualifier {
            names.push(ErrorRef::Ungrouped(format!("{q}.{}", c.name)));
            names.push(ErrorRef::Ungrouped(format!("{q}.*")));
        }
        names.push(ErrorRef::Ungrouped("*".into()));
        ErrorRef::AnyOf(names)
    }

    fn col_name(&self, i: usize) -> String {
        let c = &self.scope.cols[i];
        let qual = c.qualifier.as_deref().map(|q| format!("{q}.")).unwrap_or_default();
        format!("{qual}{}", c.name)
    }

    /// A node of a subquery plan `k` levels below this query: references to this level read
    /// the grouped row (Postgres' check_ungrouped_columns for sublinks).
    fn sublink(&mut self, e: &Expr, k: usize) -> SqlResult<Option<Expr>> {
        Ok(match e {
            Expr::Outer { depth, idx } if *depth == k => match (self.key_column(*idx), &self.scope.cols[*idx].merged) {
                (Some(p), _) => Some(Expr::Outer { depth: k, idx: p }),
                (None, Some(merged)) => Some(map_columns((**merged).clone(), &mut |idx| {
                    let column = Expr::Outer { depth: k, idx };
                    Ok(self.sublink(&column, k)?.unwrap_or(column))
                })?),
                (None, None) => {
                    return Err(SqlError::new(
                        code::GROUPING_ERROR,
                        format!("subquery uses ungrouped column \"{}\" from outer query", self.col_name(*idx)),
                    )
                    .about(self.written_as(*idx)));
                }
            },
            Expr::Row { whole: Some(w), fields, .. } if fields.iter().any(|f| matches!(f, Expr::Outer { depth, .. } if *depth == k)) => {
                // The row as this query's own expressions write it, which may be a group key.
                let own = super::sublink::rebase_exprs(vec![e.clone()], k)?;
                if let Some(p) = own.iter().find_map(|e| self.equal_key(e)) {
                    return Ok(Some(Expr::Outer { depth: k, idx: p }));
                }
                if self.ungrouped_row(fields, k) {
                    return Err(self.ungrouped_item(w, true));
                }
                None
            }
            Expr::AggCall(a) if a.levels_up == k => {
                let own = AggCall { levels_up: 0, ..(**a).clone() };
                Some(Expr::Outer { depth: k, idx: AGG_MARK + self.agg_index(own) })
            }
            // GROUPING() of this level: its value for the grouped row's set.
            Expr::Grouping { args, levels_up, at, .. } if *levels_up == k => {
                let values = self.sublink_grouping(args, at, k)?;
                Some(match self.sets {
                    Some(_) => Expr::Grouping {
                        args: vec![Expr::Outer { depth: k, idx: SET_MARK }],
                        levels_up: 0,
                        at: Vec::new(),
                        col: crate::plan::GROUPING_SET_ARG,
                        values,
                    },
                    None => Expr::Const(Value::Int4(values.first().copied().unwrap_or(0))),
                })
            }
            _ => None,
        })
    }
}

/// The error for a GROUPING() argument, written at `at`, that is not a group key.
fn not_a_key(at: Option<&Option<pgmem_types::ErrorRef>>) -> SqlError {
    let e = SqlError::new(code::GROUPING_ERROR, "arguments to GROUPING must be grouping expressions of the associated query level");
    match at {
        Some(Some(at)) => e.about(at.clone()),
        _ => e,
    }
}

/// Applies `f` to each direct child expression.
pub(super) fn map_children(e: Expr, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>) -> SqlResult<Expr> {
    let b = |x: Box<Expr>, f: &mut dyn FnMut(Expr) -> SqlResult<Expr>| -> SqlResult<Box<Expr>> { Ok(Box::new(f(*x)?)) };
    Ok(match e {
        leaf @ (Expr::Const(_)
        | Expr::Col(_)
        | Expr::Outer { .. }
        | Expr::Param(_)
        | Expr::Element
        | Expr::AggCall(_)
        | Expr::WindowCall(_)) => leaf,
        Expr::Call { func, args } => Expr::Call { func, args: args.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()? },
        Expr::Cast { expr, to, typmod, explicit, total } => Expr::Cast { expr: b(expr, f)?, to, typmod, explicit, total },
        Expr::And(v) => Expr::And(v.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?),
        Expr::Or(v) => Expr::Or(v.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?),
        Expr::Not(x) => Expr::Not(b(x, f)?),
        Expr::IsNull { expr, negated } => Expr::IsNull { expr: b(expr, f)?, negated },
        Expr::IsDistinct { left, right, negated } => Expr::IsDistinct { left: b(left, f)?, right: b(right, f)?, negated },
        Expr::Case { operand, whens, else_result } => Expr::Case {
            operand: operand.map(|o| b(o, f)).transpose()?,
            whens: whens.into_iter().map(|(w, t)| Ok((f(w)?, f(t)?))).collect::<SqlResult<Vec<_>>>()?,
            else_result: else_result.map(|x| b(x, f)).transpose()?,
        },
        Expr::Coalesce(v) => Expr::Coalesce(v.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?),
        // An enclosing query's GROUPING() has its arguments in that query's terms.
        g @ Expr::Grouping { .. } if matches!(&g, Expr::Grouping { levels_up, .. } if *levels_up > 0) => g,
        Expr::Grouping { args, levels_up, at, col, values } => {
            Expr::Grouping { args: args.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, levels_up, at, col, values }
        }
        Expr::MinMax { args, greatest } => Expr::MinMax { args: args.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, greatest },
        Expr::NullIf(x, y) => Expr::NullIf(b(x, f)?, b(y, f)?),
        Expr::InList { probe, list, cmp, negated } => {
            Expr::InList { probe: b(probe, f)?, list: list.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, cmp, negated }
        }
        Expr::AnyAll { left, array, cmp, all } => Expr::AnyAll { left: b(left, f)?, array: b(array, f)?, cmp, all },
        Expr::Subquery { id, names, plan, kind, correlated } => {
            let kind = match kind {
                crate::plan::SubqueryKind::Quantified { probe, cmp, all } => {
                    crate::plan::SubqueryKind::Quantified { probe: b(probe, f)?, cmp, all }
                }
                k => k,
            };
            Expr::Subquery { id, names, plan, kind, correlated }
        }
        Expr::Array { items, stacked } => Expr::Array { items: items.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, stacked },
        Expr::SrfCall { srf, args, cols } => {
            Expr::SrfCall { srf, args: args.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, cols }
        }
        Expr::Subscript { expr, subs, slice } => Expr::Subscript {
            expr: b(expr, f)?,
            subs: subs
                .into_iter()
                .map(|s| {
                    Ok(crate::plan::SubscriptPart {
                        lower: s.lower.map(&mut *f).transpose()?,
                        upper: s.upper.map(&mut *f).transpose()?,
                        range: s.range,
                    })
                })
                .collect::<SqlResult<Vec<_>>>()?,
            slice,
        },
        Expr::Row { fields, types, type_oid, whole } => {
            let whole = whole.map(|w| w.try_map(f)).transpose()?;
            Expr::Row { fields: fields.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()?, types, type_oid, whole }
        }
        Expr::Field { expr, idx } => Expr::Field { expr: b(expr, f)?, idx },
        Expr::Store { expr, steps, value } => Expr::Store {
            expr: b(expr, f)?,
            steps: steps.into_iter().map(|s| s.try_map(f)).collect::<SqlResult<_>>()?,
            value: b(value, f)?,
        },
        Expr::CoerceToDomain(mut d) => {
            d.expr = f(d.expr)?;
            Expr::CoerceToDomain(d)
        }
        Expr::ArrayCoerce(mut a) => {
            a.expr = f(a.expr)?;
            Expr::ArrayCoerce(a)
        }
        Expr::JsonDefaults { call, defaults } => {
            Expr::JsonDefaults { call: b(call, f)?, defaults: defaults.into_iter().map(&mut *f).collect::<SqlResult<Vec<_>>>()? }
        }
    })
}

/// True if the plan aggregates at its own level (not inside a FROM subquery's plan).
fn has_aggregate(rel: &Rel) -> bool {
    match rel {
        Rel::Aggregate { .. } => true,
        Rel::Project { input, .. }
        | Rel::Filter { input, .. }
        | Rel::Sort { input, .. }
        | Rel::Limit { input, .. }
        | Rel::Distinct { input, .. }
        | Rel::Window { input, .. } => has_aggregate(input),
        _ => false,
    }
}

/// True if a query references `name` (a recursive CTE's self-reference) in a FROM clause.
fn query_references(q: &ir::Query, name: &str) -> bool {
    in_set(&q.body, name)
}

fn in_set(s: &ir::SetExpr, name: &str) -> bool {
    fn in_ref(t: &ir::TableRef, name: &str) -> bool {
        match t {
            ir::TableRef::Table { name: n, .. } => n.0.len() == 1 && n.base() == name,
            ir::TableRef::Subquery { query, .. } => query_references(query, name),
            ir::TableRef::Join { left, right, .. } => in_ref(left, name) || in_ref(right, name),
            ir::TableRef::Function { .. } => false,
        }
    }
    match s {
        ir::SetExpr::Select(sel) => sel.from.iter().any(|t| in_ref(t, name)),
        ir::SetExpr::Values(_) => false,
        ir::SetExpr::SetOp { left, right, .. } => in_set(left, name) || in_set(right, name),
        ir::SetExpr::Query(q) => query_references(q, name),
        ir::SetExpr::Dml(_) => false,
    }
}

/// LockRows over a SELECT whose rows carry `targets` (tableoid, ctid) pairs after `visible`
/// columns; LIMIT / OFFSET count the rows that were locked (SKIP LOCKED ones do not count).
fn lock_rows(input: Rel, locking: &[ir::LockClause], targets: usize, visible: usize, limit: Option<Expr>, offset: Option<Expr>) -> Rel {
    use pgmem_storage::locks::RowLockMode;
    let strongest = locking.iter().map(|l| l.strength).max_by_key(|s| match s {
        ir::LockStrength::KeyShare => 0,
        ir::LockStrength::Share => 1,
        ir::LockStrength::NoKeyUpdate => 2,
        ir::LockStrength::Update => 3,
    });
    let mode = match strongest {
        Some(ir::LockStrength::KeyShare) => RowLockMode::KeyShare,
        Some(ir::LockStrength::Share) => RowLockMode::Share,
        Some(ir::LockStrength::NoKeyUpdate) => RowLockMode::NoKeyUpdate,
        _ => RowLockMode::Update,
    };
    let wait = if locking.iter().any(|l| l.nowait) {
        pgmem_storage::LockWait::NoWait
    } else if locking.iter().any(|l| l.skip_locked) {
        pgmem_storage::LockWait::SkipLocked
    } else {
        pgmem_storage::LockWait::Block
    };
    Rel::LockRows {
        input: Box::new(input),
        targets: (0..targets).map(|i| (visible + 2 * i, visible + 2 * i + 1)).collect(),
        mode,
        wait,
        limit,
        offset,
        visible,
    }
}

fn lock_strength_name(l: &ir::LockClause) -> &'static str {
    match l.strength {
        ir::LockStrength::Update => "FOR UPDATE",
        ir::LockStrength::NoKeyUpdate => "FOR NO KEY UPDATE",
        ir::LockStrength::Share => "FOR SHARE",
        ir::LockStrength::KeyShare => "FOR KEY SHARE",
    }
}

fn lock_misuse(l: &ir::LockClause, what: &str) -> SqlError {
    SqlError::feature_not_supported(format!("{} is not allowed with {what}", lock_strength_name(l)))
}

/// Refuses a locking clause that names a transition table; one that names none passes over them.
fn check_no_transition_locked(from: &[ir::TableRef], locking: &[ir::LockClause], ctx: &Ctx) -> SqlResult<()> {
    fn table<'a>(t: &'a ir::TableRef, called: &str) -> Option<&'a ir::ObjectName> {
        match t {
            ir::TableRef::Table { name, alias, .. } => {
                (alias.as_ref().map_or_else(|| name.base(), |a| a.name.as_str()) == called).then_some(name)
            }
            ir::TableRef::Join { left, right, .. } => table(left, called).or_else(|| table(right, called)),
            ir::TableRef::Subquery { .. } | ir::TableRef::Function { .. } => None,
        }
    }
    for l in locking {
        let mut names = l.of.iter().filter_map(|n| from.iter().find_map(|t| table(t, n.base())));
        if names.any(|n| n.0.len() == 1 && ctx.ctes.iter().rev().find(|c| c.name == n.base()).is_some_and(|c| c.transition)) {
            return Err(SqlError::feature_not_supported(format!("{} cannot be applied to a named tuplestore", lock_strength_name(l))));
        }
    }
    Ok(())
}

/// The `tableoid` and `ctid` columns of each table a locking clause applies to (all tables
/// in FROM, or those named in OF), as pairs. A table inside an aliased join can have the name of
/// another one: OF means the first (`transformLockingClause`).
fn lock_targets(scope: &Scope, locking: &[ir::LockClause]) -> SqlResult<Vec<Expr>> {
    let Some(first) = locking.first() else { return Ok(Vec::new()) };
    let system = |name: &'static str| scope.cols.iter().enumerate().filter(move |(_, c)| c.system && c.name == name);
    // Each table has both columns, so the n-th of one kind goes with the n-th of the other.
    let tables: Vec<(Option<&str>, usize, usize)> =
        system("tableoid").zip(system("ctid")).map(|((oid, c), (ctid, _))| (c.lock_name(), oid, ctid)).collect();
    let mut named = Vec::new();
    for n in locking.iter().flat_map(|l| l.of.iter().map(|n| n.base())) {
        let Some(i) = tables.iter().position(|(name, ..)| *name == Some(n)) else {
            return Err(SqlError::new(
                code::UNDEFINED_TABLE,
                format!("relation \"{n}\" in {} clause not found in FROM clause", lock_strength_name(first)),
            )
            .about(ErrorRef::LockTarget(n.to_owned())));
        };
        named.push(i);
    }
    let locked = tables.iter().enumerate().filter(|(i, _)| named.is_empty() || named.contains(i));
    Ok(locked.flat_map(|(_, (_, oid, ctid))| [Expr::Col(*oid), Expr::Col(*ctid)]).collect())
}

/// A data-modifying WITH query below the statement's own WITH.
pub(crate) fn dml_not_top_level() -> SqlError {
    SqlError::feature_not_supported("WITH clause containing a data-modifying statement must be at the top level")
}

#[allow(dead_code)]
fn unused(_: Value) {}
