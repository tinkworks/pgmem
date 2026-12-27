//! Useless outer joins (`remove_useless_joins`, analyzejoins.c): an outer join whose nullable
//! side is one table that gives each row at most one match, by a unique index on columns the ON
//! condition compares, changes nothing when nothing else in the query names that table. The
//! planner drops the table before it expands its partitions, so they are not locked.
//!
//! pgmem still runs the join. That is why a table may only be left out here when its rows cannot
//! show in the result: every doubt (a subquery, a `*`, a name that is not resolved) keeps it.

use super::super::steps::Operand;
use super::{Kind, Member, Node, Planner};
use pgmem_catalog::{Relation, TableDef};
use pgmem_ir::{self as ir, AnyAllRight, Expr, FrameBound, SelectItem, WindowSpec};
use pgmem_types::Type;
use std::collections::BTreeSet;

/// What a query names besides its FROM list.
pub(in super::super) struct Uses {
    /// Column references, as written.
    columns: Vec<Vec<String>>,
    /// The tables of `t.*` items.
    tables: Vec<String>,
}

impl Uses {
    /// None when it cannot tell: the query has a `*` or a subquery, whose references are not
    /// looked for, or an item of FROM that may refer to the ones before it.
    pub(in super::super) fn of(s: &ir::Select, order_by: &[ir::OrderByExpr]) -> Option<Uses> {
        if !s.from.iter().any(has_outer_join) || !s.from.iter().all(plain) {
            return None;
        }
        let mut uses = Uses { columns: Vec::new(), tables: Vec::new() };
        for item in &s.projection {
            match item {
                SelectItem::Expr { expr, .. } => uses.expr(expr)?,
                SelectItem::QualifiedWildcard(q) => uses.tables.push(q.base().to_owned()),
                SelectItem::Wildcard | SelectItem::FieldStar(_) => return None,
            }
        }
        let distinct = if let ir::Distinct::On(on) = &s.distinct { on.as_slice() } else { &[] };
        for e in distinct.iter().chain(&s.group_by).chain(&s.selection).chain(&s.having) {
            uses.expr(e)?;
        }
        for w in &s.windows {
            uses.window(&w.spec)?;
        }
        uses.ordering(order_by)?;
        Some(uses)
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
        let (mut calls, mut known) = (Vec::new(), true);
        e.walk(&mut |x| match x {
            Expr::Column(path) => self.columns.push(path.clone()),
            Expr::Function(f) => calls.push(f.clone()),
            x if is_subquery(x) => known = false,
            _ => {}
        });
        if !known {
            return None;
        }
        for f in calls {
            self.ordering(&f.order_by)?;
            self.ordering(&f.within_group)?;
            f.over.as_ref().map_or(Some(()), |w| self.window(w))?;
        }
        Some(())
    }
}

fn is_subquery(e: &Expr) -> bool {
    match e {
        Expr::Subquery(_) | Expr::Exists { .. } | Expr::InSubquery { .. } | Expr::ArraySubquery(_) => true,
        Expr::AnyAll { right, .. } => !matches!(right, AnyAllRight::Array(_)),
        _ => false,
    }
}

fn has_outer_join(t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Join { left, right, kind, .. } => {
            matches!(kind, ir::JoinKind::Left | ir::JoinKind::Right | ir::JoinKind::Full) || has_outer_join(left) || has_outer_join(right)
        }
        _ => false,
    }
}

/// Whether no item of `t` refers to another one but by the conditions of the joins, and every
/// column goes by the name its table gives it.
fn plain(t: &ir::TableRef) -> bool {
    match t {
        ir::TableRef::Table { .. } => true,
        ir::TableRef::Subquery { lateral, .. } => !lateral,
        ir::TableRef::Function { call, .. } => {
            let mut constant = true;
            call.args.iter().for_each(|a| a.walk(&mut |x| constant &= !matches!(x, Expr::Column(_)) && !is_subquery(x)));
            constant
        }
        ir::TableRef::Join { left, right, constraint, alias, .. } => {
            let mut known = alias.as_ref().is_none_or(|a| a.columns.is_empty());
            if let ir::JoinConstraint::On(e) = constraint {
                e.walk(&mut |x| known &= !is_subquery(x));
            }
            known && plain(left) && plain(right)
        }
    }
}

/// The joins of a tree, from the top.
fn joins<'n>(n: &'n Node, out: &mut Vec<&'n Node>) {
    if let Node::Join { left, right, .. } = n {
        out.push(n);
        joins(left, out);
        joins(right, out);
    }
}

impl Planner<'_> {
    /// The tables (as the query names them) whose joins the planner removes. Removing one can make
    /// another useless, so this goes on until none is.
    pub(super) fn removed(&self, nodes: &[Node], uses: &Uses) -> Vec<String> {
        let scope: Vec<&Node> = nodes.iter().collect();
        let mut used = BTreeSet::new();
        for t in &uses.tables {
            match scope.iter().find_map(|n| self.named(n, t)) {
                Some(n) => used.extend(super::node_leaves(n)),
                None => return Vec::new(),
            }
        }
        for path in &uses.columns {
            self.uses(&scope, path, &mut used);
        }
        let mut all = Vec::new();
        nodes.iter().for_each(|n| joins(n, &mut all));
        let mut gone = BTreeSet::new();
        // Each round removes a join or is the last.
        while let Some((i, leaf)) = (0..all.len()).find_map(|i| self.useless(&all, i, &used, &gone).map(|l| (i, l))) {
            gone.insert(leaf);
            all.remove(i);
        }
        gone.into_iter().map(|l| self.leaves[l].qualifier.clone()).collect()
    }

    /// Adds the tables a column reference of the query needs.
    fn uses(&self, scope: &[&Node], path: &[String], used: &mut BTreeSet<usize>) {
        if let Some(m) = self.resolve(scope, path) {
            m.leaves(used);
            return;
        }
        // A whole row, a system column, a composite's field, or no column of these tables.
        for part in path {
            used.extend((0..self.leaves.len()).filter(|l| self.leaves[*l].qualifier == *part));
            if let Some(n) = scope.iter().find_map(|n| self.named(n, part)) {
                used.extend(super::node_leaves(n));
            }
        }
    }

    /// The table that join `i` of `all` (those not removed) joins for nothing, if it does.
    fn useless(&self, all: &[&Node], i: usize, used: &BTreeSet<usize>, gone: &BTreeSet<usize>) -> Option<usize> {
        let Node::Join { kind: Kind::Left, right, on, using_eq, left, .. } = all[i] else { return None };
        let inner: Vec<usize> = super::node_leaves(right).difference(gone).copied().collect();
        let [leaf] = inner.as_slice() else { return None };
        let of = &self.leaves[*leaf];
        let alone = self.leaves.iter().filter(|l| l.qualifier == of.qualifier).count() == 1;
        if !of.table || !alone || used.contains(leaf) {
            return None;
        }
        // The conditions of the other joins.
        let mut elsewhere = BTreeSet::new();
        for (_, n) in all.iter().enumerate().filter(|(j, _)| *j != i) {
            let Node::Join { left, right, on, using_eq, .. } = n else { continue };
            let scope = [&**left, &**right];
            on.iter().for_each(|c| {
                c.walk(&mut |x| {
                    if let Expr::Column(path) = x {
                        self.uses(&scope, path, &mut elsewhere);
                    }
                });
            });
            for (a, b) in using_eq {
                a.leaves(&mut elsewhere);
                b.leaves(&mut elsewhere);
            }
        }
        if elsewhere.contains(leaf) {
            return None;
        }
        // The columns of the table that the join compares with one value.
        let scope = [&**left, &**right];
        let mut fixed: Vec<String> = Vec::new();
        for c in on {
            if let Some((a, b)) = self.equality(&scope, c) {
                fixed.extend(self.fixed(*leaf, &a, &b));
            } else {
                fixed.extend(self.fixed_by_constant(&scope, *leaf, c));
            }
        }
        for (a, b) in using_eq {
            fixed.extend(self.fixed(*leaf, a, b));
        }
        self.unique_by(*leaf, &fixed).then_some(*leaf)
    }

    /// The column of `leaf` that `a = b` compares, as it is, with a value of the other tables.
    fn fixed(&self, leaf: usize, a: &Member, b: &Member) -> Option<String> {
        let column = |m: &Member, other: &Member| {
            let mut others = BTreeSet::new();
            other.leaves(&mut others);
            match m {
                Member::Col(l, name) if *l == leaf && !others.contains(l) => Some(name.clone()),
                _ => None,
            }
        };
        if !self.one_family(a, b) {
            return None;
        }
        column(a, b).or_else(|| column(b, a))
    }

    /// The column of `leaf` that `c` compares, as it is, with a constant.
    fn fixed_by_constant(&self, scope: &[&Node], leaf: usize, c: &Expr) -> Option<String> {
        let (l, r) = match c {
            Expr::Binary { op, left, right } if op == "=" => (&**left, &**right),
            Expr::InList { expr, list, negated: false } if list.len() == 1 => (&**expr, &list[0]),
            _ => return None,
        };
        let (m, constant) = match (self.own_member(scope, l), self.own_member(scope, r)) {
            (Some(m), None) => (m, r),
            (None, Some(m)) => (m, l),
            _ => return None,
        };
        let (Member::Col(l, name), _) = m else { return None };
        if l != leaf {
            return None;
        }
        let table = self.leaves[leaf].def.as_ref()?;
        let col = &table.columns[table.column_index(&name)?];
        // `k = true` is `k`, which is no equality.
        let known = col.ty.base() != Type::Bool && matches!(self.fold.operand(col, constant), Ok(Operand::Value(_)));
        known.then_some(name)
    }

    /// Whether at most one row of `leaf` has given values in `columns`: they hold every key of a
    /// unique index the planner can use (`relation_has_unique_index_for`).
    fn unique_by(&self, leaf: usize, columns: &[String]) -> bool {
        let Some(table) = &self.leaves[leaf].def else { return false };
        table.usable_unique_indexes().any(|i| i.columns.iter().all(|c| columns.contains(&table.columns[*c].name)))
    }
}

/// The table `name` read as a whole by a unique index: not one whose inheritance children, which
/// no index of its own covers, are read too.
pub(super) fn indexed(catalog: &pgmem_catalog::Catalog, name: &ir::ObjectName, only: bool) -> Option<std::sync::Arc<TableDef>> {
    match catalog.find_relation(name) {
        Ok(Some(Relation::Table(t))) if only || catalog.is_partitioned(t.oid) || catalog.inherit_children(t.oid).is_empty() => Some(t),
        _ => None,
    }
}
