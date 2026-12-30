//! The columns of a subquery or view in a query with outer joins, and which of them tell
//! its rows apart: `is_simple_subquery` (prepjointree.c), whose table's unique indexes then count, and
//! `query_is_distinct_for` (analyzejoins.c) for the others, which PostgreSQL does not even plan when
//! their join is useless.

use super::super::Fold;
use super::is_subquery;
use crate::bind::{Binder, Ctx, Level, Scope};
use crate::stored_names;
use pgmem_catalog::{Relation, TableDef, ViewDef};
use pgmem_ir::{self as ir, Expr, Literal, SelectItem};
use pgmem_types::Type;
use std::sync::Arc;

/// Views and subqueries below others that are looked into.
const MAX_DEPTH: usize = 16;

/// (name as the query sees it, name in the table, type, modifier, collation)
pub(super) type Col = (String, String, Type, i32, u32);

pub(super) struct Shape {
    /// The columns that are one of a table, or of a subquery that is planned by itself.
    pub(super) cols: Vec<Col>,
    /// The names of the other ones.
    pub(super) computed: Vec<String>,
    /// Sets of columns that at most one row has given values in (an empty set: there is one row).
    pub(super) unique: Vec<Vec<String>>,
    /// The names of all columns, in order.
    names: Vec<String>,
    /// A subquery that is planned by itself: its rows are told apart by what it groups by.
    alone: bool,
    /// Its rows are those of a subquery planned by itself. A constant that one of its columns is
    /// compared with is a condition on them then, and does not tell them apart.
    pub(super) grouped: bool,
}

/// The sets of columns a unique index of the table covers.
pub(super) fn unique_sets(table: &TableDef) -> Vec<Vec<String>> {
    table.usable_unique_indexes().map(|i| i.columns.iter().map(|c| table.columns[*c].name.clone()).collect()).collect()
}

/// The shape of a subquery, which names no WITH query of the queries around it (`refs::reads_cte`): it
/// is bound without them, and a table or view of that name would be taken for one.
pub(super) fn of_query(fold: Fold, q: &ir::Query, depth: usize) -> Option<Shape> {
    if depth > MAX_DEPTH || q.with.is_some() || !q.locking.is_empty() {
        return None;
    }
    let binder = Binder::new(fold.catalog, fold.types);
    let level = Level::new(Scope::default());
    // One that names a table outside does not bind.
    let columns = binder.bind_query(q, &Ctx::new(&level)).ok()?.columns;
    let names: Vec<String> = columns.iter().map(|c| c.name.clone()).collect();
    if (1..names.len()).any(|i| names[..i].contains(&names[i])) {
        return None;
    }
    if let Some(unique) = distinct_for(fold, &q.body, &names) {
        let collation = |c: &crate::plan::OutCol| crate::bind::ddl::column_collation_oid(&c.ty, c.collation);
        let cols = columns.iter().map(|c| (c.name.clone(), c.name.clone(), c.ty.clone(), c.typmod, collation(c))).collect();
        return Some(Shape { cols, computed: Vec::new(), unique, names, alone: true, grouped: true });
    }
    let ir::SetExpr::Select(s) = &q.body else { return None };
    if !q.order_by.is_empty() || q.limit.is_some() || q.offset.is_some() || !simple(fold, s) {
        return None;
    }
    let [from] = s.from.as_slice() else { return None };
    let (qualifier, inner) = of_item(fold, from, depth)?;
    pulled_up(s, &qualifier, inner, names)
}

/// The shape of a view, whose columns have names of their own.
pub(super) fn of_view(fold: Fold, view: &ViewDef, depth: usize) -> Option<Shape> {
    let shape = pgmem_types::context::with_search_path(&view.search_path, || of_query(fold, &view.query, depth + 1))?;
    // PostgreSQL does not pull up a security barrier.
    let barrier = view.reloptions.iter().any(|o| o == "security_barrier=true");
    if shape.names.len() != view.columns.len() || (barrier && !shape.alone) {
        return None;
    }
    let own = shape.names;
    let name = |n: String| own.iter().position(|o| *o == n).map_or(n, |i| view.columns[i].clone());
    Some(Shape {
        cols: shape.cols.into_iter().map(|(seen, _, ty, typmod, c)| (name(seen.clone()), name(seen), ty, typmod, c)).collect(),
        computed: shape.computed.into_iter().map(name).collect(),
        unique: shape.unique.into_iter().map(|set| set.into_iter().map(name).collect()).collect(),
        names: view.columns.clone(),
        alone: shape.alone,
        grouped: shape.grouped,
    })
}

/// The one item of a simple subquery's FROM list: its name and shape.
fn of_item(fold: Fold, t: &ir::TableRef, depth: usize) -> Option<(String, Shape)> {
    let (alias, shape) = match t {
        ir::TableRef::Table { name, alias, only, .. } => {
            let shape = match super::removal::indexed(fold.catalog, name, *only) {
                Some(t) => of_table(&t, name),
                None => of_view(fold, &*view(fold, name)?, depth)?,
            };
            let alias =
                alias.clone().unwrap_or(ir::TableAlias { name: name.base().to_owned(), columns: Vec::new(), column_types: Vec::new() });
            (alias, shape)
        }
        ir::TableRef::Subquery { query, alias: Some(alias), lateral: false } => (alias.clone(), of_query(fold, query, depth + 1)?),
        _ => return None,
    };
    // Other names of some columns.
    if !alias.columns.is_empty() {
        return None;
    }
    Some((alias.name, shape))
}

/// The table that a query names as `name`. A stored query calls its columns what they were called then.
fn of_table(t: &TableDef, name: &ir::ObjectName) -> Shape {
    let collation = |c: &pgmem_catalog::ColumnDef| crate::bind::ddl::column_collation_oid(&c.ty, c.collation);
    let stored = stored_names::of_item(name, &[]);
    let seen = |slot: usize, own: &str| stored.as_ref().map_or_else(|| own.to_owned(), |names| stored_names::name_in(names, slot));
    let cols: Vec<Col> =
        t.live_columns().map(|(slot, c)| (seen(slot, &c.name), c.name.clone(), c.ty.clone(), c.typmod, collation(c))).collect();
    let names = cols.iter().map(|c| c.0.clone()).collect();
    Shape { cols, computed: Vec::new(), unique: unique_sets(t), names, alone: false, grouped: false }
}

pub(super) fn view(fold: Fold, name: &ir::ObjectName) -> Option<Arc<ViewDef>> {
    match fold.catalog.find_relation(name) {
        Ok(Some(Relation::View(v))) => Some(v),
        _ => None,
    }
}

/// The shape of the simple subquery `s` over the item `inner` read as `qualifier`. `names`: those of its
/// columns.
fn pulled_up(s: &ir::Select, qualifier: &str, inner: Shape, names: Vec<String>) -> Option<Shape> {
    let mut sources: Vec<Option<Col>> = Vec::new();
    for item in &s.projection {
        match item {
            SelectItem::Expr { expr: Expr::Column(path), .. } => {
                let column = match path.as_slice() {
                    [name] => Some(name),
                    [q, name] if q == qualifier => Some(name),
                    _ => None,
                };
                sources.push(column.and_then(|n| inner.cols.iter().find(|c| c.0 == *n).cloned()));
            }
            SelectItem::Expr { .. } => sources.push(None),
            // Its columns would have to be told from the computed ones.
            SelectItem::Wildcard | SelectItem::QualifiedWildcard(_) if inner.computed.is_empty() => {
                sources.extend(inner.cols.iter().cloned().map(Some));
            }
            _ => return None,
        }
    }
    if sources.len() != names.len() {
        return None;
    }
    let shown = |column: &String| sources.iter().position(|s| s.as_ref().is_some_and(|c| c.1 == *column)).map(|i| names[i].clone());
    let unique = inner.unique.iter().filter_map(|set| set.iter().map(shown).collect()).collect();
    let (mut cols, mut computed) = (Vec::new(), Vec::new());
    for (source, name) in sources.iter().zip(&names) {
        match source {
            Some((_, _, ty, typmod, collation)) => cols.push((name.clone(), name.clone(), ty.clone(), *typmod, *collation)),
            None => computed.push(name.clone()),
        }
    }
    Some(Shape { cols, computed, unique, names, alone: false, grouped: inner.grouped })
}

/// Whether PostgreSQL pulls the subquery up into the query around it, as one table with conditions.
fn simple(fold: Fold, s: &ir::Select) -> bool {
    let mut plain = matches!(s.distinct, ir::Distinct::All) && s.group_by.is_empty() && s.grouping_sets.is_none();
    plain &= s.having.is_none() && s.windows.is_empty();
    let items = s.projection.iter().filter_map(|i| if let SelectItem::Expr { expr, .. } = i { Some(expr) } else { None });
    for e in items.chain(&s.selection) {
        e.walk(&mut |x| {
            plain &= match x {
                Expr::Function(f) => f.over.is_none() && !aggregate(fold, f) && !returns_set(fold, f) && !volatile(fold, f),
                x => !is_subquery(x),
            };
        });
    }
    plain
}

/// `query_is_distinct_for`: the sets of columns (of those called `names`) whose values tell the rows
/// of a query apart, whatever its table's; None if it has none.
fn distinct_for(fold: Fold, body: &ir::SetExpr, names: &[String]) -> Option<Vec<Vec<String>>> {
    let s = match body {
        ir::SetExpr::SetOp { all: false, .. } => return Some(vec![names.to_vec()]),
        ir::SetExpr::Select(s) => s,
        _ => return None,
    };
    let exprs: Vec<Option<&Expr>> =
        s.projection.iter().map(|i| if let SelectItem::Expr { expr, .. } = i { Some(expr) } else { None }).collect();
    let (mut sets, mut aggregates) = (false, false);
    for e in exprs.iter().flatten() {
        e.walk(&mut |x| {
            if let Expr::Function(f) = x {
                sets |= returns_set(fold, f);
                aggregates |= f.over.is_none() && aggregate(fold, f);
            }
        });
    }
    if sets || s.grouping_sets.is_some() {
        return None;
    }
    let mut unique = Vec::new();
    match &s.distinct {
        ir::Distinct::Distinct => unique.push(names.to_vec()),
        ir::Distinct::On(on) => unique.extend(outputs_of(on, &exprs, names)),
        ir::Distinct::All => {}
    }
    if !s.group_by.is_empty() {
        unique.extend(outputs_of(&s.group_by, &exprs, names));
        // Not one table's rows, even when no set of columns tells them apart.
        return Some(unique);
    }
    if aggregates || s.having.is_some() {
        unique.push(Vec::new());
    }
    (!unique.is_empty() || !matches!(s.distinct, ir::Distinct::All)).then_some(unique)
}

/// The output columns that `items` of a GROUP BY or DISTINCT ON are; None if one is none.
fn outputs_of(items: &[Expr], exprs: &[Option<&Expr>], names: &[String]) -> Option<Vec<String>> {
    // With a `*`, the columns are not where the items are.
    if exprs.len() != names.len() || exprs.iter().any(Option::is_none) {
        return None;
    }
    let output = |e: &Expr| {
        let i = match e {
            Expr::Literal(Literal::Integer(n)) => n.parse::<usize>().ok()?.checked_sub(1)?,
            // `a` and `t.a` may be the same column, or not.
            e => exprs.iter().position(|x| *x == Some(e))?,
        };
        names.get(i).cloned()
    };
    items.iter().map(output).collect()
}

fn aggregate(fold: Fold, f: &ir::FunctionCall) -> bool {
    f.star
        || f.distinct
        || crate::catalog_views::builtin_procs().iter().any(|p| p.name == f.name.base() && p.is_aggregate())
        || user(fold, f).any(|u| u.aggregate.is_some())
}

fn returns_set(fold: Fold, f: &ir::FunctionCall) -> bool {
    crate::catalog_views::builtin_procs().iter().any(|p| p.name == f.name.base() && p.returns_set())
        || user(fold, f).any(|u| u.returns_set())
}

fn volatile(fold: Fold, f: &ir::FunctionCall) -> bool {
    crate::catalog_views::builtin_function_volatile(f.name.base()) || user(fold, f).any(|u| u.volatility == 'v')
}

fn user<'c>(fold: Fold<'c>, f: &ir::FunctionCall) -> impl Iterator<Item = &'c Arc<pgmem_catalog::FunctionDef>> {
    let name = f.name.base().to_owned();
    fold.catalog.functions().filter(move |u| u.name == name)
}
