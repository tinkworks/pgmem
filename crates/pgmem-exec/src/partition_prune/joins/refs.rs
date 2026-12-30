//! What a query names of the tables in its FROM list, for `remove_useless_joins`: the references of
//! its own clauses, and those that go out of its subqueries and LATERAL items. A reference that may
//! be to one of the tables counts as one.

use super::super::Fold;
use pgmem_ir::{self as ir, AnyAllRight, Expr, FrameBound, SelectItem, WindowSpec};

/// What a query names besides the join conditions of its FROM list.
pub(in super::super) struct Uses {
    /// Column references, as written.
    pub(super) columns: Vec<Vec<String>>,
    /// The tables of `t.*` items.
    pub(super) tables: Vec<String>,
}

/// An item of a subquery's FROM list: its name and its columns (None: not known).
type Item = (String, Option<Vec<String>>);

/// Collects the references of a query.
struct Walk<'a> {
    fold: Fold<'a>,
    /// The names of the WITH queries in scope, which are no tables.
    ctes: Vec<String>,
    /// The FROM lists of the subqueries around the expression, outermost first.
    scopes: Vec<Vec<Item>>,
    /// In a subquery, whose own subqueries can name the tables outside.
    nested: bool,
    /// The tables and WITH queries that the subqueries read, by the names without a schema.
    read: Vec<String>,
    out: Uses,
}

/// Whether `name`, in a FROM list, is one of the WITH queries `ctes` and not a table or view.
pub(super) fn names_cte(ctes: &[String], name: &ir::ObjectName) -> bool {
    name.0.len() == 1 && ctes.iter().any(|c| c == name.base())
}

/// Whether a subquery reads one of the WITH queries `ctes` of the queries around it, at any depth.
/// Also true when it cannot tell, and when a WITH query of its own hides that one.
pub(super) fn reads_cte(fold: Fold, ctes: &[String], q: &ir::Query) -> bool {
    if ctes.is_empty() {
        return false;
    }
    let mut walk = Walk::new(fold, Vec::new());
    walk.query(q).is_none() || walk.read.iter().any(|name| ctes.contains(name))
}

impl Uses {
    /// None when it cannot tell: the query has a `*`, or a data-modifying WITH query in a subquery.
    /// `ctes`: the WITH queries it can name.
    pub(in super::super) fn of(s: &ir::Select, order_by: &[ir::OrderByExpr], ctes: &[String], fold: Fold) -> Option<Uses> {
        if !s.from.iter().any(has_outer_join) {
            return None;
        }
        let mut walk = Walk::new(fold, ctes.to_vec());
        s.from.iter().try_for_each(|t| walk.references(t))?;
        if s.projection.iter().any(|i| matches!(i, SelectItem::Wildcard)) {
            return None;
        }
        walk.clauses(s)?;
        walk.ordering(order_by)?;
        Some(walk.out)
    }
}

impl<'a> Walk<'a> {
    fn new(fold: Fold<'a>, ctes: Vec<String>) -> Self {
        let out = Uses { columns: Vec::new(), tables: Vec::new() };
        Walk { fold, ctes, scopes: Vec::new(), nested: false, read: Vec::new(), out }
    }

    /// Everything in `s` but its FROM list.
    fn clauses(&mut self, s: &ir::Select) -> Option<()> {
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. } | SelectItem::FieldStar(expr) => self.expr(expr)?,
                SelectItem::QualifiedWildcard(q) if !self.inner(q.base()) => self.out.tables.push(q.base().to_owned()),
                SelectItem::QualifiedWildcard(_) | SelectItem::Wildcard => {}
            }
        }
        let distinct = if let ir::Distinct::On(on) = &s.distinct { on.as_slice() } else { &[] };
        for e in distinct.iter().chain(&s.group_by).chain(&s.selection).chain(&s.having) {
            self.expr(e)?;
        }
        s.windows.iter().try_for_each(|w| self.window(&w.spec))
    }

    fn ordering(&mut self, order_by: &[ir::OrderByExpr]) -> Option<()> {
        order_by.iter().try_for_each(|o| self.expr(&o.expr))
    }

    fn window(&mut self, w: &WindowSpec) -> Option<()> {
        w.partition_by.iter().try_for_each(|e| self.expr(e))?;
        self.ordering(&w.order_by)?;
        for bound in w.frame.iter().flat_map(|f| [&f.start, &f.end]) {
            if let FrameBound::Preceding(e) | FrameBound::Following(e) = bound {
                self.expr(e)?;
            }
        }
        Some(())
    }

    fn expr(&mut self, e: &Expr) -> Option<()> {
        // `walk` does not go into a call's ORDER BY and OVER, nor into subqueries.
        let (mut calls, mut queries, mut paths) = (Vec::new(), Vec::new(), Vec::new());
        e.walk(&mut |x| match x {
            Expr::Column(path) => paths.push(path.clone()),
            Expr::Function(f) => calls.push(f.clone()),
            x => queries.extend(subquery(x).cloned()),
        });
        for path in paths {
            if !self.own(&path) {
                self.out.columns.push(path);
            }
        }
        for f in calls {
            self.ordering(&f.order_by)?;
            self.ordering(&f.within_group)?;
            f.over.as_ref().map_or(Some(()), |w| self.window(w))?;
        }
        queries.iter().try_for_each(|q| self.query(q))
    }

    /// Whether a subquery around has a FROM item called `name`.
    fn inner(&self, name: &str) -> bool {
        self.scopes.iter().flatten().any(|(q, _)| q == name)
    }

    /// Whether a column reference is certainly to a FROM item of a subquery around it. An item whose
    /// columns are not known hides nothing.
    fn own(&self, path: &[String]) -> bool {
        match path {
            [name] => self.scopes.iter().flatten().any(|(_, cols)| cols.as_ref().is_some_and(|c| c.contains(name))),
            [q, ..] => self.inner(q),
            [] => false,
        }
    }

    /// A subquery, with the FROM lists around it in scope.
    fn query(&mut self, q: &ir::Query) -> Option<()> {
        let ctes = self.ctes.len();
        let nested = std::mem::replace(&mut self.nested, true);
        if let Some(with) = &q.with {
            // Also the names of later ones: a table hidden by none is taken for unknown.
            self.ctes.extend(with.ctes.iter().map(|c| c.name.clone()));
            with.ctes.iter().try_for_each(|c| self.query(&c.query))?;
        }
        self.body(&q.body, &q.order_by)?;
        for e in q.limit.iter().chain(&q.offset) {
            self.expr(e)?;
        }
        self.ctes.truncate(ctes);
        self.nested = nested;
        Some(())
    }

    fn body(&mut self, body: &ir::SetExpr, order_by: &[ir::OrderByExpr]) -> Option<()> {
        match body {
            ir::SetExpr::Select(s) => {
                s.from.iter().try_for_each(|t| self.references(t))?;
                s.from.iter().try_for_each(|t| self.conditions(t))?;
                let mut items = Vec::new();
                s.from.iter().for_each(|t| self.items(t, &mut items));
                self.scopes.push(items);
                self.clauses(s)?;
                self.ordering(order_by)?;
                self.scopes.pop();
                Some(())
            }
            ir::SetExpr::Values(rows) => rows.iter().flatten().try_for_each(|e| self.expr(e)),
            ir::SetExpr::SetOp { left, right, .. } => {
                self.body(left, &[])?;
                self.body(right, &[])
            }
            ir::SetExpr::Query(q) => self.query(q),
            ir::SetExpr::Dml(_) => None,
        }
    }

    /// What an item of FROM names of the ones before it, or of the queries around, and what the
    /// subqueries in the join conditions of the query itself do.
    fn references(&mut self, t: &ir::TableRef) -> Option<()> {
        match t {
            ir::TableRef::Table { name, sample, .. } => {
                if let [name] = name.0.as_slice() {
                    self.read.push(name.clone());
                }
                sample.iter().flat_map(|s| std::iter::once(&s.percent).chain(&s.repeatable)).try_for_each(|e| self.expr(e))
            }
            ir::TableRef::Subquery { lateral: false, .. } if !self.nested => Some(()),
            ir::TableRef::Subquery { query, .. } => self.query(query),
            ir::TableRef::Function { call, .. } => call.args.iter().try_for_each(|a| self.expr(a)),
            ir::TableRef::Join { left, right, constraint, .. } => {
                // In a subquery, `conditions` walks them.
                if let ir::JoinConstraint::On(e) = constraint
                    && !self.nested
                {
                    let mut queries = Vec::new();
                    e.walk(&mut |x| queries.extend(subquery(x).cloned()));
                    queries.iter().try_for_each(|q| self.query(q))?;
                }
                self.references(left)?;
                self.references(right)
            }
        }
    }

    /// The join conditions of a subquery's FROM item. One sees the two sides of its join and the queries
    /// around, not the other items: a name only those have is one from outside.
    fn conditions(&mut self, t: &ir::TableRef) -> Option<()> {
        let ir::TableRef::Join { left, right, constraint, .. } = t else { return Some(()) };
        if let ir::JoinConstraint::On(e) = constraint {
            let mut sides = Vec::new();
            self.items(left, &mut sides);
            self.items(right, &mut sides);
            self.scopes.push(sides);
            self.expr(e)?;
            self.scopes.pop();
        }
        self.conditions(left)?;
        self.conditions(right)
    }

    fn items(&self, t: &ir::TableRef, out: &mut Vec<Item>) {
        match t {
            ir::TableRef::Table { name, alias, .. } => {
                let known = if names_cte(&self.ctes, name) { None } else { super::super::columns_of(self.fold.catalog, name) };
                let renamed = alias.as_ref().is_some_and(|a| !a.columns.is_empty());
                let stored = known.as_ref().and_then(|_| crate::stored_names::of_live_columns(self.fold.catalog, name, &[]));
                let cols = stored.or_else(|| known.map(|c| c.into_iter().map(|c| c.0).collect())).filter(|_| !renamed);
                out.push((alias.as_ref().map_or_else(|| name.base().to_owned(), |a| a.name.clone()), cols));
            }
            ir::TableRef::Subquery { alias, .. } | ir::TableRef::Function { alias, .. } => {
                out.extend(alias.as_ref().map(|a| (a.name.clone(), None)));
            }
            ir::TableRef::Join { left, right, alias, .. } => match alias {
                Some(a) => out.push((a.name.clone(), None)),
                None => {
                    self.items(left, out);
                    self.items(right, out);
                }
            },
        }
    }
}

/// The query of a subquery expression.
fn subquery(e: &Expr) -> Option<&ir::Query> {
    match e {
        Expr::Subquery(q) | Expr::ArraySubquery(q) => Some(q),
        Expr::Exists { query, .. } | Expr::InSubquery { query, .. } => Some(query),
        Expr::AnyAll { right: AnyAllRight::Subquery(q), .. } => Some(q),
        _ => None,
    }
}

pub(in super::super) fn is_subquery(e: &Expr) -> bool {
    subquery(e).is_some()
}

fn has_outer_join(t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Join { left, right, kind, .. } => {
            matches!(kind, ir::JoinKind::Left | ir::JoinKind::Right | ir::JoinKind::Full) || has_outer_join(left) || has_outer_join(right)
        }
        _ => false,
    }
}
