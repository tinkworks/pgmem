//! Useless outer joins (`remove_useless_joins`, analyzejoins.c): an outer join whose nullable
//! side is one table or subquery (`shape`) that gives each row at most one match, by a unique index on
//! columns the ON condition compares, or as it groups its rows, changes nothing when nothing else in
//! the query names that table (`refs`). The planner drops it before it expands partitions, so they
//! are not locked.
//!
//! pgmem still runs the join. That is why a table may only be left out here when its rows cannot
//! show in the result: every doubt (a `*`, a name that is not resolved) keeps it.

use super::super::steps::Operand;
use super::{Kind, Member, Node, Planner, Uses};
use pgmem_catalog::{ColumnDef, Relation, TableDef};
use pgmem_ir::{self as ir, AnyAllRight, Expr};
use pgmem_types::Type;
use std::collections::BTreeSet;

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
        if let [name] = path {
            used.extend((0..self.leaves.len()).filter(|l| self.leaves[*l].computed.contains(name)));
            scope.iter().for_each(|n| self.opaque(n, used));
        }
        // A whole row, a system column, a composite's field, or no column of these tables.
        for part in path {
            used.extend((0..self.leaves.len()).filter(|l| self.leaves[*l].qualifier == *part));
            if let Some(n) = scope.iter().find_map(|n| self.named(n, part)) {
                used.extend(super::node_leaves(n));
            }
        }
    }

    /// Adds the tables below a join with names of its own for columns that are not known.
    fn opaque(&self, n: &Node, used: &mut BTreeSet<usize>) {
        let Node::Join { renamed, left, right, .. } = n else { return };
        if !renamed.is_empty() && self.outputs(n).is_none() {
            used.extend(super::node_leaves(n));
        } else {
            self.opaque(left, used);
            self.opaque(right, used);
        }
    }

    /// The table that join `i` of `all` (those not removed) joins for nothing, if it does.
    fn useless(&self, all: &[&Node], i: usize, used: &BTreeSet<usize>, gone: &BTreeSet<usize>) -> Option<usize> {
        let Node::Join { kind: Kind::Left, right, on, using_eq, left, .. } = all[i] else { return None };
        let inner: Vec<usize> = super::node_leaves(right).difference(gone).copied().collect();
        let [leaf] = inner.as_slice() else { return None };
        let of = &self.leaves[*leaf];
        let alone = self.leaves.iter().filter(|l| l.qualifier == of.qualifier).count() == 1;
        if of.unique.is_empty() || !alone || used.contains(leaf) {
            return None;
        }
        // PostgreSQL makes such a condition a join of the nullable side, which then is no single table.
        if on.iter().any(|c| self.semi_join(&[&**left, &**right], right, c)) {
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
            } else if !of.grouped {
                fixed.extend(self.fixed_by_constant(&scope, *leaf, c));
            }
        }
        for (a, b) in using_eq {
            fixed.extend(self.fixed(*leaf, a, b));
        }
        fixed.retain(|c| !of.constant.contains(c));
        self.unique_by(*leaf, &fixed).then_some(*leaf)
    }

    /// Whether `c`, of the ON condition of an outer join with the nullable side `right`, becomes a
    /// semi-join of that side (`convert_ANY_sublink_to_join`, subselect.c): `x IN (SELECT ...)`, or
    /// `ANY` with any operator, where `x` names tables of that side only. A name that is not resolved
    /// does not rule it out.
    fn semi_join(&self, scope: &[&Node], right: &Node, c: &Expr) -> bool {
        let x = match c {
            Expr::InSubquery { expr, negated: false, .. } => expr,
            Expr::AnyAll { left, right: AnyAllRight::Subquery(_), all: false, .. } => left,
            _ => return false,
        };
        let side = super::node_leaves(right);
        let (mut inside, mut outside) = (false, false);
        x.walk(&mut |x| {
            let Expr::Column(path) = x else { return };
            let mut named = BTreeSet::new();
            self.uses(scope, path, &mut named);
            inside |= !named.is_disjoint(&side);
            outside |= self.resolve(scope, path).is_some() && !named.is_subset(&side);
        });
        inside && !outside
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
        let Member::Col(l, name) = m else { return None };
        if l != leaf {
            return None;
        }
        let (_, _, ty, collation) = self.leaves[leaf].cols.iter().find(|c| c.1 == name)?;
        let mut col = ColumnDef::new(name.clone(), ty.clone());
        col.collation = Some(*collation).filter(|c| *c != crate::bind::ddl::column_collation_oid(ty, None));
        // `k = true` is `k`, which is no equality.
        let known = col.ty.base() != Type::Bool && matches!(self.fold.operand(&col, constant), Ok(Operand::Value(_)));
        known.then_some(name)
    }

    /// Whether at most one row of `leaf` has given values in `columns`: they hold every key of a
    /// unique index the planner can use (`relation_has_unique_index_for`), or of what a subquery
    /// groups by.
    fn unique_by(&self, leaf: usize, columns: &[String]) -> bool {
        self.leaves[leaf].unique.iter().any(|set| set.iter().all(|c| columns.contains(c)))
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
