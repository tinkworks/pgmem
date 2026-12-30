//! Query (SELECT / VALUES / set operation / WITH) lowering.

use crate::expr::{lower_expr, lower_exprs};
use crate::in_clause;
use crate::{ident, object_name, unsupported};
use pgmem_ir::{
    Cte, Distinct, Expr, FrameBound, FrameExclude, FrameUnits, FunctionCall, GroupItem, JoinConstraint, JoinKind, LockClause, LockStrength,
    NamedWindow, OrderByExpr, Query, Select, SelectItem, SetExpr, SetOperator, TableAlias, TableRef, TableSample, WindowFrame, WindowSpec,
    With,
};
use pgmem_types::{SqlError, SqlResult, code};
use sqlparser::ast as sq;
use sqlparser::ast::Spanned;
use sqlparser::tokenizer::Location;

pub(crate) fn lower_query(q: sq::Query) -> SqlResult<Query> {
    let _depth = crate::depth::Deeper::enter(1)?;
    if !q.pipe_operators.is_empty() || q.settings.is_some() || q.format_clause.is_some() || q.for_clause.is_some() {
        return Err(unsupported("this query syntax"));
    }
    let starts = ClauseStarts::of(&q);
    let with = q.with.map(lower_with).transpose()?;
    let body = lower_set_expr(*q.body)?;
    let order_by = match q.order_by {
        None => Vec::new(),
        Some(ob) => match ob.kind {
            sq::OrderByKind::Expressions(items) => {
                in_clause("ORDER BY", || items.into_iter().map(lower_order_by_expr).collect::<SqlResult<Vec<_>>>())?
            }
            sq::OrderByKind::All(_) => return Err(unsupported("ORDER BY ALL")),
        },
    };
    let (mut limit, mut offset) = (None, None);
    match q.limit_clause {
        None => {}
        Some(sq::LimitClause::LimitOffset { limit: l, offset: o, limit_by }) => {
            if !limit_by.is_empty() {
                return Err(unsupported("LIMIT BY"));
            }
            limit = l.map(|l| in_clause("LIMIT", || lower_limit(l))).transpose()?.flatten();
            offset = o.map(|o| in_clause("OFFSET", || lower_expr(o.value))).transpose()?;
        }
        Some(sq::LimitClause::OffsetCommaLimit { .. }) => return Err(SqlError::syntax("LIMIT #,# syntax is not supported")),
    }
    let mut with_ties = false;
    if let Some(fetch) = q.fetch {
        if fetch.percent {
            return Err(unsupported("FETCH ... PERCENT"));
        }
        with_ties = fetch.with_ties;
        limit = Some(match fetch.quantity {
            Some(e) => lower_expr(e)?,
            None => Expr::Literal(pgmem_ir::Literal::Integer("1".into())),
        });
    }
    // `FOR NO KEY UPDATE` / `FOR KEY SHARE` arrive as a marker clause before the clause they
    // set the strength of (see `lock_marker`).
    let mut locking = Vec::new();
    let mut pending: Option<LockStrength> = None;
    for l in q.locks {
        let of = l.of.iter().map(object_name).collect::<SqlResult<Vec<_>>>()?;
        for (written, name) in l.of.iter().zip(&of) {
            crate::note_name(pgmem_types::ErrorRef::LockTarget, written, name);
        }
        match of.first().map(|n| n.base()) {
            Some(crate::NO_KEY_UPDATE_MARKER) => {
                pending = Some(LockStrength::NoKeyUpdate);
                continue;
            }
            Some(crate::KEY_SHARE_MARKER) => {
                pending = Some(LockStrength::KeyShare);
                continue;
            }
            _ => {}
        }
        let strength = pending.take().unwrap_or(match l.lock_type {
            sq::LockType::Update => LockStrength::Update,
            sq::LockType::Share => LockStrength::Share,
        });
        locking.push(LockClause {
            strength,
            of,
            nowait: matches!(l.nonblock, Some(sq::NonBlock::Nowait)),
            skip_locked: matches!(l.nonblock, Some(sq::NonBlock::SkipLocked)),
        });
    }
    let q = Query { with, body, order_by, limit, offset, with_ties, locking };
    let q = match q.body {
        SetExpr::Query(inner) => with_options(*inner, Query { body: SetExpr::Values(Vec::new()), ..q }, &starts)?,
        _ => q,
    };
    if with_ties && q.order_by.is_empty() {
        return Err(SqlError::syntax("WITH TIES cannot be specified without ORDER BY clause"));
    }
    Ok(q)
}

/// Where the clauses around a query's body start.
struct ClauseStarts {
    with: Option<Location>,
    order_by: Option<Location>,
    limit: Option<Location>,
    offset: Option<Location>,
}

impl ClauseStarts {
    fn of(q: &sq::Query) -> ClauseStarts {
        let before = |e: &sq::Expr| crate::token_before(e.span().start);
        let (limit, offset) = match &q.limit_clause {
            Some(sq::LimitClause::LimitOffset { limit, offset, .. }) => {
                (limit.as_ref().and_then(before), offset.as_ref().and_then(|o| before(&o.value)))
            }
            _ => (None, None),
        };
        let fetch = q.fetch.as_ref().and_then(|f| f.quantity.as_ref()).and_then(before).and_then(crate::token_before);
        let order_by = q.order_by.as_ref().and_then(|o| match &o.kind {
            sq::OrderByKind::Expressions(items) => items.first().map(|i| i.expr.span().start),
            sq::OrderByKind::All(_) => None,
        });
        ClauseStarts { with: q.with.as_ref().map(|w| w.with_token.0.span.start), order_by, limit: limit.or(fetch), offset }
    }
}

/// `insertSelectOptions`: the clauses after a parenthesized query (`outer`, whose body is ignored)
/// are its own, `(SELECT a FROM t) ORDER BY a`, unless it has them already.
fn with_options(mut inner: Query, outer: Query, starts: &ClauseStarts) -> SqlResult<Query> {
    let repeated = |clause: &str, at: Option<Location>| {
        let e = SqlError::syntax(format!("multiple {clause} clauses not allowed"));
        Err(match at.and_then(crate::position_in_parsed) {
            Some(p) => e.with_position(p),
            None => e,
        })
    };
    if !outer.order_by.is_empty() {
        if !inner.order_by.is_empty() {
            return repeated("ORDER BY", starts.order_by);
        }
        inner.order_by = outer.order_by;
    }
    inner.locking.extend(outer.locking);
    if outer.offset.is_some() {
        if inner.offset.is_some() {
            return repeated("OFFSET", starts.offset);
        }
        inner.offset = outer.offset;
    }
    if outer.limit.is_some() {
        if inner.limit.is_some() {
            return repeated("LIMIT", starts.limit);
        }
        inner.limit = outer.limit;
        inner.with_ties = outer.with_ties;
    }
    if outer.with.is_some() {
        if inner.with.is_some() {
            return repeated("WITH", starts.with);
        }
        inner.with = outer.with;
    }
    Ok(inner)
}

/// `LIMIT ALL` and `LIMIT NULL` both mean "no limit".
fn lower_limit(e: sq::Expr) -> SqlResult<Option<Expr>> {
    if let sq::Expr::Identifier(i) = &e
        && i.quote_style.is_none()
        && i.value.eq_ignore_ascii_case("all")
    {
        return Ok(None);
    }
    Ok(Some(lower_expr(e)?))
}

fn lower_with(w: sq::With) -> SqlResult<With> {
    let ctes = w
        .cte_tables
        .into_iter()
        .map(|cte| {
            let mut c = Cte {
                name: ident(&cte.alias.name),
                columns: cte.alias.columns.iter().map(|c| ident(&c.name)).collect(),
                query: Box::new(lower_query(*cte.query)?),
                materialized: cte.materialized.map(|m| matches!(m, sq::CteAsMaterialized::Materialized)),
            };
            crate::note_ref(pgmem_types::ErrorRef::Cte(c.name.clone()), cte.alias.name.span.start);
            crate::search_cycle::apply(&mut c)?;
            Ok(c)
        })
        .collect::<SqlResult<Vec<_>>>()?;
    Ok(With { recursive: w.recursive, ctes })
}

fn lower_set_expr(body: sq::SetExpr) -> SqlResult<SetExpr> {
    let _depth = crate::depth::Deeper::enter(1)?;
    Ok(match body {
        sq::SetExpr::Select(s) => SetExpr::Select(Box::new(lower_select(*s)?)),
        sq::SetExpr::Query(q) => SetExpr::Query(Box::new(lower_query(*q)?)),
        sq::SetExpr::Values(v) => {
            let starts: Vec<Vec<_>> = if crate::collecting() {
                v.rows.iter().map(|row| row.content.iter().map(crate::expr::expr_start).collect()).collect()
            } else {
                Vec::new()
            };
            let rows: Vec<Vec<Expr>> = v
                .rows
                .into_iter()
                .map(|row| in_clause("VALUES", || crate::expr::values_items(lower_exprs(row.content)?)))
                .collect::<SqlResult<_>>()?;
            if crate::collecting() {
                let hash = pgmem_types::node_hash(&rows);
                for (n, row) in starts.into_iter().enumerate() {
                    for (i, at) in row.into_iter().enumerate() {
                        crate::note_part("value", &(hash, n, i), Some(at));
                    }
                }
            }
            SetExpr::Values(rows)
        }
        sq::SetExpr::Insert(st) | sq::SetExpr::Update(st) | sq::SetExpr::Delete(st) | sq::SetExpr::Merge(st) => {
            SetExpr::Dml(Box::new(crate::lower_statement(st)?))
        }
        sq::SetExpr::SetOperation { left, op, set_quantifier, right } => SetExpr::SetOp {
            op: match op {
                sq::SetOperator::Union => SetOperator::Union,
                sq::SetOperator::Intersect => SetOperator::Intersect,
                sq::SetOperator::Except | sq::SetOperator::Minus => SetOperator::Except,
            },
            all: match set_quantifier {
                sq::SetQuantifier::All => true,
                sq::SetQuantifier::Distinct | sq::SetQuantifier::None => false,
                _ => return Err(unsupported("set operation BY NAME")),
            },
            left: Box::new(lower_set_expr(*left)?),
            right: Box::new(lower_set_expr(*right)?),
        },
        sq::SetExpr::Table(t) => {
            let name = t.table_name.ok_or_else(|| SqlError::syntax("TABLE requires a name"))?;
            let mut parts = Vec::new();
            if let Some(s) = t.schema_name {
                parts.push(ident(&s));
            }
            parts.push(ident(&name));
            SetExpr::Select(Box::new(Select {
                distinct: Distinct::All,
                projection: vec![SelectItem::Wildcard],
                from: vec![TableRef::Table { name: pgmem_ir::ObjectName(parts), alias: None, only: false, sample: None }],
                selection: None,
                group_by: Vec::new(),
                grouping_sets: None,
                group_items: Vec::new(),
                having: None,
                windows: Vec::new(),
            }))
        }
    })
}

fn lower_select(s: sq::Select) -> SqlResult<Select> {
    if s.top.is_some() || s.into.is_some() || !s.lateral_views.is_empty() || s.qualify.is_some() || !s.connect_by.is_empty() {
        return Err(unsupported("this SELECT syntax"));
    }
    let distinct = match s.distinct {
        None | Some(sq::Distinct::All) => Distinct::All,
        Some(sq::Distinct::Distinct) => Distinct::Distinct,
        Some(sq::Distinct::On(exprs)) => Distinct::On(lower_exprs(exprs)?),
    };
    let starts: Vec<_> = if crate::collecting() { s.projection.iter().map(select_item_start).collect() } else { Vec::new() };
    let projection = s.projection.into_iter().map(lower_select_item).collect::<SqlResult<Vec<_>>>()?;
    let from = s.from.into_iter().map(lower_table_with_joins).collect::<SqlResult<Vec<_>>>()?;
    let selection = s.selection.map(|e| in_clause("WHERE", || lower_expr(e))).transpose()?;
    let (group_by, grouping_sets, group_items) = match s.group_by {
        sq::GroupByExpr::Expressions(exprs, modifiers) => {
            if !modifiers.is_empty() {
                return Err(unsupported("GROUP BY modifiers"));
            }
            in_clause("GROUP BY", || lower_group_by(exprs))?
        }
        sq::GroupByExpr::All(_) => return Err(unsupported("GROUP BY ALL")),
    };
    let having = s.having.map(|e| in_clause("HAVING", || lower_expr(e))).transpose()?;
    let windows = s
        .named_window
        .into_iter()
        .map(|w| {
            let spec = match w.1 {
                sq::NamedWindowExpr::WindowSpec(spec) => lower_window_spec(spec)?,
                sq::NamedWindowExpr::NamedWindow(n) => WindowSpec { base: Some(ident(&n)), ..Default::default() },
            };
            Ok(NamedWindow { name: ident(&w.0), spec })
        })
        .collect::<SqlResult<Vec<_>>>()?;
    let select = Select { distinct, projection, from, selection, group_by, grouping_sets, group_items, having, windows };
    if crate::collecting() {
        let hash = pgmem_types::node_hash(&select);
        for (i, at) in starts.into_iter().enumerate() {
            crate::note_part("output", &(hash, i), at);
        }
    }
    Ok(select)
}

/// Where a select-list item starts.
fn select_item_start(item: &sq::SelectItem) -> Option<sqlparser::tokenizer::Location> {
    match item {
        sq::SelectItem::UnnamedExpr(e) | sq::SelectItem::ExprWithAlias { expr: e, .. } => Some(crate::expr::expr_start(e)),
        sq::SelectItem::Wildcard(w) => Some(w.wildcard_token.0.span.start),
        sq::SelectItem::QualifiedWildcard(sq::SelectItemQualifiedWildcardKind::ObjectName(n), _) => crate::name_start(n),
        _ => None,
    }
}

/// A GROUP BY list: plain expressions, or (with GROUPING SETS / ROLLUP / CUBE) the distinct
/// grouping expressions and the expanded sets over them, in Postgres' order
/// (`expand_grouping_sets`): the cross product of the items' sets, ROLLUP from longest to
/// empty, CUBE as every subset. Then the list as written.
fn lower_group_by(exprs: Vec<sq::Expr>) -> SqlResult<(Vec<Expr>, Option<pgmem_ir::GroupingSets>, Vec<GroupItem>)> {
    let grouped = |e: &sq::Expr| match e {
        sq::Expr::Rollup(_) | sq::Expr::Cube(_) | sq::Expr::GroupingSets(_) => true,
        // `()`: one group, whether or not there are rows.
        sq::Expr::Tuple(list) => list.is_empty(),
        _ => false,
    };
    if !exprs.iter().any(grouped) {
        return Ok((lower_exprs(exprs)?, None, Vec::new()));
    }
    let mut items: Vec<GroupItem> = Vec::new();
    let mut distinct: Vec<Expr> = Vec::new();
    let mut sets: Vec<Vec<usize>> = vec![Vec::new()];
    for item in exprs {
        let (item_sets, written) = group_item_sets(item, &mut distinct)?;
        match written {
            // A list outside the grouping sets is its expressions, each of them once.
            // `()` adds nothing to other items.
            GroupItem::Keys(keys) => {
                for key in keys.into_iter().map(|k| GroupItem::Keys(vec![k])) {
                    if !items.contains(&key) {
                        items.push(key);
                    }
                }
            }
            other => items.push(other),
        }
        sets = sets
            .iter()
            .flat_map(|prefix| {
                item_sets.iter().map(move |s| {
                    let mut out = prefix.clone();
                    out.extend(s.iter().filter(|i| !prefix.contains(i)));
                    out
                })
            })
            .collect();
    }
    if items.is_empty() {
        items.push(GroupItem::Keys(Vec::new()));
    }
    Ok((distinct, Some(sets), items))
}

/// The index of `e` among the distinct grouping expressions.
fn group_index(e: sq::Expr, distinct: &mut Vec<Expr>) -> SqlResult<usize> {
    let e = lower_expr(e)?;
    Ok(match distinct.iter().position(|d| *d == e) {
        Some(i) => i,
        None => {
            distinct.push(e);
            distinct.len() - 1
        }
    })
}

/// A parenthesized element of ROLLUP / CUBE / GROUPING SETS: its expressions' indexes.
fn group_list(list: Vec<sq::Expr>, distinct: &mut Vec<Expr>) -> SqlResult<Vec<Vec<usize>>> {
    let mut sets: Vec<Vec<usize>> = vec![Vec::new()];
    for e in list {
        let (item, _) = group_item_sets(e, distinct)?;
        sets = sets
            .iter()
            .flat_map(|p| {
                item.iter().map(move |s| {
                    let mut out = p.clone();
                    out.extend(s.iter().filter(|i| !p.contains(i)));
                    out
                })
            })
            .collect();
    }
    Ok(sets)
}

/// The sets a GROUP BY item stands for, and the item itself.
fn group_item_sets(item: sq::Expr, distinct: &mut Vec<Expr>) -> SqlResult<(Vec<Vec<usize>>, GroupItem)> {
    let flat = |lists: Vec<Vec<sq::Expr>>, distinct: &mut Vec<Expr>| -> SqlResult<Vec<Vec<usize>>> {
        lists.into_iter().map(|l| l.into_iter().map(|e| group_index(e, distinct)).collect()).collect()
    };
    let keys = |list: &Vec<usize>| {
        let mut once: Vec<usize> = Vec::new();
        list.iter().for_each(|k| {
            if !once.contains(k) {
                once.push(*k)
            }
        });
        GroupItem::Keys(once)
    };
    Ok(match item {
        sq::Expr::Rollup(lists) => {
            let parts = flat(lists, distinct)?;
            let written = GroupItem::Rollup(parts.iter().map(keys).collect());
            ((0..=parts.len()).rev().map(|n| parts[..n].concat()).collect(), written)
        }
        sq::Expr::Cube(lists) => {
            let parts = flat(lists, distinct)?;
            let written = GroupItem::Cube(parts.iter().map(keys).collect());
            let n = parts.len();
            let sets = (0..1u64 << n)
                .rev()
                .map(|mask| (0..n).filter(|i| mask & (1 << (n - 1 - i)) != 0).flat_map(|i| parts[i].clone()).collect())
                .collect();
            (sets, written)
        }
        sq::Expr::GroupingSets(lists) => {
            let mut out = Vec::new();
            for l in lists {
                out.extend(group_list(l, distinct)?);
            }
            let written = GroupItem::Sets(out.iter().map(keys).collect());
            (out, written)
        }
        sq::Expr::Tuple(list) => {
            let sets = group_list(list, distinct)?;
            let written = keys(&sets.concat());
            (sets, written)
        }
        e => {
            let e = match e {
                sq::Expr::Nested(inner) if !matches!(*inner, sq::Expr::Tuple(_)) => *inner,
                e => e,
            };
            let key = group_index(e, distinct)?;
            (vec![vec![key]], GroupItem::Keys(vec![key]))
        }
    })
}

fn lower_select_item(item: sq::SelectItem) -> SqlResult<SelectItem> {
    Ok(match item {
        sq::SelectItem::UnnamedExpr(e) => match lower_expr(e)? {
            // `(x).*`, rewritten before parsing (see `rewrite_unsupported`).
            Expr::Function(f) if f.name.base() == crate::FIELD_STAR_MARKER && f.args.len() == 1 => {
                SelectItem::FieldStar(f.args.into_iter().next().unwrap_or(Expr::Literal(pgmem_ir::Literal::Null)))
            }
            expr => SelectItem::Expr { expr, alias: None },
        },
        sq::SelectItem::ExprWithAlias { expr, alias } => SelectItem::Expr { expr: lower_expr(expr)?, alias: Some(ident(&alias)) },
        sq::SelectItem::Wildcard(w) => {
            crate::note_ref(pgmem_types::ErrorRef::Ungrouped("*".into()), w.wildcard_token.0.span.start);
            SelectItem::Wildcard
        }
        sq::SelectItem::QualifiedWildcard(sq::SelectItemQualifiedWildcardKind::ObjectName(n), _) => {
            let name = object_name(&n)?;
            if crate::collecting()
                && let Some(at) = crate::name_start(&n)
            {
                crate::note_column(&[name.to_string(), "*".into()], at);
            }
            SelectItem::QualifiedWildcard(name)
        }
        _ => return Err(unsupported("this select-list item")),
    })
}

pub(crate) fn lower_table_with_joins(t: sq::TableWithJoins) -> SqlResult<TableRef> {
    let mut left = lower_table_factor(t.relation)?;
    for join in t.joins {
        // `a JOIN b` needs ON/USING (sqlparser accepts it bare).
        if matches!(
            join.join_operator,
            sq::JoinOperator::Join(sq::JoinConstraint::None)
                | sq::JoinOperator::Inner(sq::JoinConstraint::None)
                | sq::JoinOperator::Left(sq::JoinConstraint::None)
                | sq::JoinOperator::LeftOuter(sq::JoinConstraint::None)
                | sq::JoinOperator::Right(sq::JoinConstraint::None)
                | sq::JoinOperator::RightOuter(sq::JoinConstraint::None)
                | sq::JoinOperator::FullOuter(sq::JoinConstraint::None)
        ) {
            use sqlparser::ast::Spanned;
            return Err(crate::syntax_error_at(join.relation.span().end));
        }
        let right = lower_table_factor(join.relation)?;
        let (kind, constraint) = match join.join_operator {
            sq::JoinOperator::Join(c) | sq::JoinOperator::Inner(c) => (JoinKind::Inner, c),
            sq::JoinOperator::Left(c) | sq::JoinOperator::LeftOuter(c) => (JoinKind::Left, c),
            sq::JoinOperator::Right(c) | sq::JoinOperator::RightOuter(c) => (JoinKind::Right, c),
            sq::JoinOperator::FullOuter(c) => (JoinKind::Full, c),
            sq::JoinOperator::CrossJoin(c) => (JoinKind::Cross, c),
            _ => return Err(unsupported("this join type")),
        };
        let mut using_alias = None;
        let constraint = match constraint {
            sq::JoinConstraint::On(e) => JoinConstraint::On(in_clause("JOIN conditions", || lower_expr(e))?),
            sq::JoinConstraint::Using(cols) => {
                JoinConstraint::Using(cols.iter().map(|c| object_name(c).map(|n| n.base().to_owned())).collect::<SqlResult<Vec<_>>>()?)
            }
            sq::JoinConstraint::Natural => JoinConstraint::Natural,
            sq::JoinConstraint::None => JoinConstraint::None,
            sq::JoinConstraint::UsingAlias(cols, alias) => {
                using_alias = Some(ident(&alias));
                JoinConstraint::Using(cols.iter().map(|c| object_name(c).map(|n| n.base().to_owned())).collect::<SqlResult<Vec<_>>>()?)
            }
        };
        left = TableRef::Join { left: Box::new(left), right: Box::new(right), kind, constraint, using_alias, alias: None };
    }
    Ok(left)
}

fn lower_alias(a: Option<sq::TableAlias>) -> Option<TableAlias> {
    let a = a?;
    let column_types = if a.columns.iter().all(|c| c.data_type.is_some()) && !a.columns.is_empty() {
        a.columns.iter().filter_map(|c| c.data_type.as_ref()).filter_map(|t| crate::expr::lower_type(t).ok()).collect()
    } else {
        Vec::new()
    };
    Some(TableAlias { name: ident(&a.name), columns: a.columns.iter().map(|c| ident(&c.name)).collect(), column_types })
}

/// The arguments of a function in `FROM`; `t.*` is the whole row of `t`.
fn lower_table_function_args(args: Vec<sq::FunctionArg>) -> SqlResult<Vec<Expr>> {
    args.into_iter()
        .map(|a| match a {
            sq::FunctionArg::Unnamed(sq::FunctionArgExpr::Expr(e)) => in_clause("functions in FROM", || lower_expr(e)),
            sq::FunctionArg::Unnamed(sq::FunctionArgExpr::QualifiedWildcard(n)) => crate::expr::whole_row(&n),
            _ => Err(unsupported("this table function argument")),
        })
        .collect()
}

pub(crate) fn lower_table_factor(f: sq::TableFactor) -> SqlResult<TableRef> {
    Ok(match f {
        sq::TableFactor::Table { name: written, alias, args, with_ordinality, inheritance, sample, .. } => {
            let name = object_name(&written)?;
            let only = matches!(inheritance, Some(sq::TableInheritance::Only { .. }));
            match args {
                None => {
                    crate::note_name(pgmem_types::ErrorRef::Relation, &written, &name);
                    let sample = sample.map(|s| match s {
                        sq::TableSampleKind::BeforeTableAlias(s) | sq::TableSampleKind::AfterTableAlias(s) => {
                            lower_sample(*s).map(Box::new)
                        }
                    });
                    TableRef::Table { name, alias: lower_alias(alias), only, sample: sample.transpose()? }
                }
                Some(args) => {
                    let mut call = FunctionCall::new(name.base(), Vec::new());
                    call.name = name;
                    crate::note_function(&written, &call.name);
                    call.args = lower_table_function_args(args.args)?;
                    crate::expr::note_keyed_call(&written, &call);
                    TableRef::Function { call, alias: lower_alias(alias), lateral: false, with_ordinality, columns: None }
                }
            }
        }
        sq::TableFactor::Derived { lateral, subquery, alias, .. } => {
            TableRef::Subquery { query: Box::new(lower_query(*subquery)?), alias: lower_alias(alias), lateral }
        }
        sq::TableFactor::Function { lateral, name, args, with_ordinality, alias } => {
            let written = name;
            let name = object_name(&written)?;
            let mut call = FunctionCall::new(name.base(), Vec::new());
            call.name = name;
            crate::note_function(&written, &call.name);
            call.args = lower_table_function_args(args)?;
            crate::expr::note_keyed_call(&written, &call);
            TableRef::Function { call, alias: lower_alias(alias), lateral, with_ordinality, columns: None }
        }
        sq::TableFactor::UNNEST { alias, array_exprs, with_ordinality, with_offset, .. } => {
            if with_offset {
                return Err(unsupported("UNNEST WITH OFFSET"));
            }
            let call = FunctionCall::new("unnest", lower_exprs(array_exprs)?);
            TableRef::Function { call, alias: lower_alias(alias), lateral: false, with_ordinality, columns: None }
        }
        sq::TableFactor::TableFunction { expr, alias } => match lower_expr(expr)? {
            Expr::Function(call) => {
                TableRef::Function { call: *call, alias: lower_alias(alias), lateral: false, with_ordinality: false, columns: None }
            }
            _ => return Err(unsupported("this table function")),
        },
        sq::TableFactor::NestedJoin { table_with_joins, alias } => {
            let inner = lower_table_with_joins(*table_with_joins)?;
            match (inner, lower_alias(alias)) {
                (TableRef::Join { left, right, kind, constraint, using_alias, .. }, Some(a)) => {
                    TableRef::Join { left, right, kind, constraint, using_alias, alias: Some(a) }
                }
                (inner, None) => inner,
                (_, Some(_)) => return Err(unsupported("aliased parenthesized FROM item")),
            }
        }
        _ => return Err(unsupported("this FROM item")),
    })
}

/// `TABLESAMPLE method (percent) [REPEATABLE (seed)]`.
fn lower_sample(s: sq::TableSample) -> SqlResult<TableSample> {
    let method = match s.name {
        Some(sq::TableSampleMethod::Bernoulli) => "bernoulli",
        Some(sq::TableSampleMethod::System) => "system",
        Some(sq::TableSampleMethod::Block) => {
            return Err(SqlError::new(code::UNDEFINED_OBJECT, "tablesample method block does not exist"));
        }
        Some(sq::TableSampleMethod::Row) | None => return Err(unsupported("this TABLESAMPLE syntax")),
    };
    let percent = match s.quantity {
        Some(q) if q.parenthesized && q.unit.is_none() && s.bucket.is_none() && s.offset.is_none() => lower_expr(q.value)?,
        _ => return Err(unsupported("this TABLESAMPLE syntax")),
    };
    let repeatable = s.seed.map(|seed| lower_expr(sq::Expr::Value(seed.value))).transpose()?;
    Ok(TableSample { method: method.to_owned(), percent, repeatable })
}

/// Whether `USING op` sorts in descending order, and the operator when it is not that of `DESC` or
/// `ASC`.
fn sort_operator(op: &sq::ObjectName) -> SqlResult<(bool, Option<String>)> {
    let name = op.0.last().map(ToString::to_string).unwrap_or_default();
    match name.as_str() {
        "<" => Ok((false, None)),
        ">" => Ok((true, None)),
        "~<~" | "*<" => Ok((false, Some(name))),
        "~>~" | "*>" => Ok((true, Some(name))),
        _ => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("operator {name} is not a valid ordering operator"))
            .with_hint("Ordering operators must be \"<\" or \">\" members of btree operator families.")),
    }
}

pub(crate) fn lower_order_by_expr(o: sq::OrderByExpr) -> SqlResult<OrderByExpr> {
    if o.with_fill.is_some() {
        return Err(unsupported("WITH FILL"));
    }
    let (desc, using) = match &o.options.sort {
        Some(sq::OrderBySort::Using(op)) => sort_operator(op)?,
        sort => (matches!(sort, Some(sq::OrderBySort::Desc)), None),
    };
    Ok(OrderByExpr { expr: lower_expr(o.expr)?, desc, using, nulls_first: o.options.nulls_first })
}

pub(crate) fn lower_window_spec(spec: sq::WindowSpec) -> SqlResult<WindowSpec> {
    let frame = spec
        .window_frame
        .map(|f| {
            let units = match f.units {
                sq::WindowFrameUnits::Rows => FrameUnits::Rows,
                sq::WindowFrameUnits::Range => FrameUnits::Range,
                sq::WindowFrameUnits::Groups => FrameUnits::Groups,
            };
            let bound = |b: sq::WindowFrameBound| -> SqlResult<FrameBound> {
                Ok(match b {
                    sq::WindowFrameBound::CurrentRow => FrameBound::CurrentRow,
                    sq::WindowFrameBound::Preceding(None) => FrameBound::UnboundedPreceding,
                    sq::WindowFrameBound::Preceding(Some(e)) => FrameBound::Preceding(Box::new(lower_expr(*e)?)),
                    sq::WindowFrameBound::Following(None) => FrameBound::UnboundedFollowing,
                    sq::WindowFrameBound::Following(Some(e)) => FrameBound::Following(Box::new(lower_expr(*e)?)),
                })
            };
            let start = bound(f.start_bound)?;
            let end = match f.end_bound {
                Some(e) => bound(e)?,
                None => FrameBound::CurrentRow,
            };
            // The frame-bound combinations Postgres' grammar rejects (42P20).
            let invalid = match (&start, &end) {
                (FrameBound::UnboundedFollowing, _) => Some("frame start cannot be UNBOUNDED FOLLOWING"),
                (_, FrameBound::UnboundedPreceding) => Some("frame end cannot be UNBOUNDED PRECEDING"),
                (FrameBound::CurrentRow, FrameBound::Preceding(_)) => Some("frame starting from current row cannot have preceding rows"),
                (FrameBound::Following(_), FrameBound::CurrentRow) => Some("frame starting from following row cannot end with current row"),
                (FrameBound::Following(_), FrameBound::Preceding(_)) => {
                    Some("frame starting from following row cannot have preceding rows")
                }
                _ => None,
            };
            if let Some(msg) = invalid {
                return Err(SqlError::new(code::WINDOWING_ERROR, msg));
            }
            Ok(WindowFrame { units, start, end, exclude: FrameExclude::NoOthers })
        })
        .transpose()?;
    let mut frame = frame;
    let mut partition_by = lower_exprs(spec.partition_by)?;
    // The frame's EXCLUDE clause, carried as a marker in PARTITION BY (see `rewrite_unsupported`).
    if let Some(i) = partition_by.iter().position(|e| matches!(e, Expr::Function(f) if f.name.base() == crate::FRAME_EXCLUDE_MARKER)) {
        let Expr::Function(f) = partition_by.remove(i) else { unreachable!() };
        let kind = match f.args.first() {
            Some(Expr::Literal(pgmem_ir::Literal::String(k))) => k.clone(),
            _ => String::new(),
        };
        let fr = frame.as_mut().ok_or_else(|| SqlError::syntax("syntax error at or near \"EXCLUDE\""))?;
        fr.exclude = match kind.as_str() {
            "current row" => FrameExclude::CurrentRow,
            "group" => FrameExclude::Group,
            "ties" => FrameExclude::Ties,
            _ => FrameExclude::NoOthers,
        };
    }
    // `(w ...)`: errors about the window it refers to point at the parenthesis.
    let at = spec.window_name.as_ref().and_then(|n| crate::token_before(n.span.start));
    let lowered = WindowSpec {
        base: spec.window_name.as_ref().map(ident),
        partition_by,
        order_by: spec.order_by.into_iter().map(lower_order_by_expr).collect::<SqlResult<Vec<_>>>()?,
        frame,
    };
    crate::note_part("window", &lowered, at);
    Ok(lowered)
}
