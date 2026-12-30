//! Table inheritance (`CREATE TABLE ... INHERITS`, `ALTER TABLE ... [NO] INHERIT`): each child's
//! parents (`pg_inherits`), and how often each column and constraint is inherited
//! (`attinhcount` / `attislocal`, `coninhcount` / `conislocal`, `connoinherit`). Partitions are
//! tracked separately (`partitions.rs`); what a partition inherits follows from its parent: every
//! column, and each constraint cloned from the parent's, comes from exactly one parent and is never
//! local (Postgres sets `attislocal` / `conislocal` false on CREATE ... PARTITION OF and ATTACH
//! PARTITION alike, and DETACH makes them local again).

use crate::map::unlike;
use crate::{Catalog, Constraint, ConstraintKind, Oid, TableDef};
use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

/// How a column or constraint came to a table: from `count` parents, and/or defined locally.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Inherited {
    pub count: i16,
    pub local: bool,
}

impl Default for Inherited {
    fn default() -> Inherited {
        Inherited { count: 0, local: true }
    }
}

impl Inherited {
    /// Inherited from one parent, not defined locally.
    pub const FROM_PARENT: Inherited = Inherited { count: 1, local: false };
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(crate) struct Inheritance {
    /// Each child's parents, in `inhseqno` order.
    parents: BTreeMap<Oid, Vec<Oid>>,
    /// Tables that have had inheritance children (`relhassubclass` stays set, as in Postgres).
    had_children: BTreeSet<Oid>,
    /// Columns by (table, slot); absent means local and not inherited.
    columns: BTreeMap<(Oid, usize), Inherited>,
    /// NOT NULL constraints by (table, slot).
    not_nulls: BTreeMap<(Oid, usize), Inherited>,
    /// CHECK constraints by constraint OID.
    constraints: BTreeMap<Oid, Inherited>,
    /// CHECK constraints declared `NO INHERIT`, by OID.
    no_inherit: BTreeSet<Oid>,
}

impl Inheritance {
    /// The children whose parents differ from `base`'s, with their parents.
    pub(crate) fn changed_parents<'a>(&'a self, base: &'a Inheritance) -> impl Iterator<Item = (&'a Oid, &'a Vec<Oid>)> {
        self.parents.iter().filter(|(child, parents)| base.parents.get(child) != Some(parents))
    }

    /// Replays `ours`' changes since `base` onto this state, entry by entry. False if both changed
    /// one entry differently.
    pub(crate) fn merge(&mut self, base: &Inheritance, ours: &Inheritance) -> bool {
        fn map<K: Ord + Clone, V: PartialEq + Clone>(base: &BTreeMap<K, V>, ours: &BTreeMap<K, V>, out: &mut BTreeMap<K, V>) -> bool {
            for k in base.keys().chain(ours.keys()) {
                let (b, o, c) = (base.get(k), ours.get(k), out.get(k));
                if o == b || o == c {
                    continue;
                }
                if c != b {
                    return false;
                }
                match o {
                    Some(o) => out.insert(k.clone(), o.clone()),
                    None => out.remove(k),
                };
            }
            true
        }
        fn set(base: &BTreeSet<Oid>, ours: &BTreeSet<Oid>, out: &mut BTreeSet<Oid>) {
            out.extend(ours.difference(base));
            base.difference(ours).for_each(|gone| {
                out.remove(gone);
            });
        }
        let Inheritance { parents, had_children, columns, not_nulls, constraints, no_inherit } = self;
        set(&base.had_children, &ours.had_children, had_children);
        set(&base.no_inherit, &ours.no_inherit, no_inherit);
        map(&base.parents, &ours.parents, parents)
            && map(&base.columns, &ours.columns, columns)
            && map(&base.not_nulls, &ours.not_nulls, not_nulls)
            && map(&base.constraints, &ours.constraints, constraints)
    }
}

/// Whether the partition's `c` can stand for the parent's foreign key `p`: the same columns (by
/// name), referenced table and columns, actions and deferrability.
fn same_foreign_key(parent: &TableDef, p: &Constraint, child: &TableDef, c: &Constraint) -> bool {
    let (
        ConstraintKind::ForeignKey { columns: pc, ref_table: pt, ref_columns: pr, on_delete: pd, on_update: pu, match_full: pm, .. },
        ConstraintKind::ForeignKey { columns: cc, ref_table: ct, ref_columns: cr, on_delete: cd, on_update: cu, match_full: cm, .. },
    ) = (&p.kind, &c.kind)
    else {
        return false;
    };
    let names = |t: &TableDef, cols: &[usize]| cols.iter().map(|i| t.columns.get(*i).map(|c| c.name.clone())).collect::<Vec<_>>();
    (p.deferrable, p.initially_deferred) == (c.deferrable, c.initially_deferred)
        && pt == ct
        && pr == cr
        && pd == cd
        && pu == cu
        && pm == cm
        && names(parent, pc) == names(child, cc)
}

fn set<K: Ord>(map: &mut BTreeMap<K, Inherited>, key: K, v: Inherited) {
    if v == Inherited::default() {
        map.remove(&key);
    } else {
        map.insert(key, v);
    }
}

impl Catalog {
    /// The parents of an inheritance child, in `inhseqno` order.
    pub fn inherit_parents(&self, child: Oid) -> &[Oid] {
        self.inheritance.parents.get(&child).map_or(&[], Vec::as_slice)
    }

    pub fn set_inherit_parents(&mut self, child: Oid, parents: Vec<Oid>) {
        self.inheritance.had_children.extend(parents.iter().copied());
        if parents.is_empty() {
            self.inheritance.parents.remove(&child);
        } else {
            self.inheritance.parents.insert(child, parents);
        }
    }

    /// Every (child, parent, inhseqno) link.
    pub fn inherit_links(&self) -> Vec<(Oid, Oid, i32)> {
        self.inheritance
            .parents
            .iter()
            .flat_map(|(c, ps)| ps.iter().enumerate().map(move |(i, p)| (*c, *p, i32::try_from(i + 1).unwrap_or(i32::MAX))))
            .collect()
    }

    /// The direct inheritance children of a table, in OID order.
    pub fn inherit_children(&self, parent: Oid) -> Vec<Oid> {
        self.inheritance.parents.iter().filter(|(_, ps)| ps.contains(&parent)).map(|(c, _)| *c).collect()
    }

    /// Every table below `parent` in the inheritance tree, each once, nearest first.
    pub fn inherit_descendants(&self, parent: Oid) -> Vec<Arc<TableDef>> {
        let mut seen = vec![parent];
        let mut out = Vec::new();
        let mut i = 0;
        while i < seen.len() {
            for c in self.inherit_children(seen[i]) {
                if !seen.contains(&c) {
                    seen.push(c);
                    if let Some(t) = self.table_by_oid(c) {
                        out.push(Arc::clone(t));
                    }
                }
            }
            i += 1;
        }
        out
    }

    /// Whether `ancestor` is `table` or above it in the inheritance tree.
    pub fn inherits_from(&self, table: Oid, ancestor: Oid) -> bool {
        table == ancestor || self.inherit_parents(table).iter().any(|p| self.inherits_from(*p, ancestor))
    }

    /// Records that a relation has a child, for `pg_class.relhassubclass`.
    pub(crate) fn set_had_children(&mut self, parent: Oid) {
        self.inheritance.had_children.insert(parent);
    }

    pub(crate) fn forget_had_children(&mut self, relation: Oid) {
        self.inheritance.had_children.remove(&relation);
    }

    /// `pg_class.relhassubclass` for regular inheritance and for partitioned indexes.
    pub fn had_inherit_children(&self, table: Oid) -> bool {
        self.inheritance.had_children.contains(&table)
    }

    /// The tables with inheritance children or partitions that had none in `before`.
    pub(crate) fn new_parents(&self, before: &Catalog) -> Vec<Oid> {
        let mut out: Vec<Oid> = self.inheritance.had_children.difference(&before.inheritance.had_children).copied().collect();
        let attached = unlike(&self.partition_bounds, &before.partition_bounds, |a, b| a.parent == b.parent);
        let parents: BTreeSet<Oid> = attached.map(|(_, p)| p.parent).collect();
        let had = |t: &Oid| before.partition_bounds.values().any(|p| p.parent == *t);
        out.extend(parents.into_iter().filter(|t| !had(t)));
        out
    }

    /// A partition and its parent table.
    fn partition_and_parent(&self, table: Oid) -> Option<(&TableDef, &TableDef)> {
        let parent = self.partition_of(table)?.parent;
        Some((self.table_by_oid(table)?, self.table_by_oid(parent)?))
    }

    pub fn column_inheritance(&self, table: Oid, slot: usize) -> Inherited {
        if let Some((child, parent)) = self.partition_and_parent(table) {
            let inherited = child.columns.get(slot).is_some_and(|c| !c.dropped && parent.column_index(&c.name).is_some());
            return if inherited { Inherited::FROM_PARENT } else { Inherited::default() };
        }
        self.inheritance.columns.get(&(table, slot)).copied().unwrap_or_default()
    }

    pub fn set_column_inheritance(&mut self, table: Oid, slot: usize, v: Inherited) {
        set(&mut self.inheritance.columns, (table, slot), v);
    }

    pub fn not_null_inheritance(&self, table: Oid, slot: usize) -> Inherited {
        if let Some(v) = self.inheritance.not_nulls.get(&(table, slot)) {
            return *v;
        }
        if let Some((child, parent)) = self.partition_and_parent(table) {
            let inherited = child
                .columns
                .get(slot)
                .filter(|c| !c.dropped && c.not_null)
                .and_then(|c| parent.column(&c.name))
                .is_some_and(|p| p.not_null);
            return if inherited { Inherited::FROM_PARENT } else { Inherited::default() };
        }
        Inherited::default()
    }

    pub fn set_not_null_inheritance(&mut self, table: Oid, slot: usize, v: Inherited) {
        set(&mut self.inheritance.not_nulls, (table, slot), v);
    }

    /// Records an explicit NOT NULL state even when it equals the default (`local`, count 0),
    /// distinguishing a local copy from an entryless partition column whose state is derived
    /// from its parent.
    pub fn set_not_null_inheritance_explicit(&mut self, table: Oid, slot: usize, v: Inherited) {
        self.inheritance.not_nulls.insert((table, slot), v);
    }

    /// A partition column's stored NOT NULL inheritance override, when one was recorded
    /// (a local copy merged with the parent's constraint, or a local copy after the parent's
    /// constraint was dropped).
    pub fn stored_not_null_inheritance(&self, table: Oid, slot: usize) -> Option<Inherited> {
        self.inheritance.not_nulls.get(&(table, slot)).copied()
    }

    pub fn constraint_inheritance(&self, constraint: Oid) -> Inherited {
        self.inheritance.constraints.get(&constraint).copied().unwrap_or_default()
    }

    /// [`Catalog::constraint_inheritance`] of one of `table`'s constraints, for partitions too: a
    /// partition's CHECK, foreign key, and index-backed constraints cloned from its parent's are
    /// inherited.
    pub fn table_constraint_inheritance(&self, table: Oid, con: &Constraint) -> Inherited {
        let Some((child, parent)) = self.partition_and_parent(table) else { return self.constraint_inheritance(con.oid) };
        let inherited = match &con.kind {
            ConstraintKind::Check { .. } => {
                parent.constraints.iter().any(|p| p.name == con.name && matches!(p.kind, ConstraintKind::Check { .. }))
            }
            ConstraintKind::ForeignKey { .. } => self.foreign_key_parent(con.oid).is_some(),
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } | ConstraintKind::Exclude { .. } => {
                child.indexes.iter().find(|i| i.name == con.name).is_some_and(|i| self.index_parent(i.oid).is_some())
            }
        };
        if inherited { Inherited::FROM_PARENT } else { Inherited::default() }
    }

    /// The name of `parent_con`'s inherited copy on partition `child`, if `child` is a direct
    /// partition of `parent` that still has one. A foreign key matches through its parent link and
    /// a key constraint through its attached index: either may have another name there.
    pub fn partition_constraint_name(&self, parent: &TableDef, parent_con: &Constraint, child: &TableDef) -> Option<String> {
        if self.partition_of(child.oid).is_none_or(|of| of.parent != parent.oid) {
            return None;
        }
        let con = match &parent_con.kind {
            ConstraintKind::Check { .. } => {
                child.constraints.iter().find(|c| c.name == parent_con.name && matches!(c.kind, ConstraintKind::Check { .. }))
            }
            ConstraintKind::ForeignKey { .. } => child.constraints.iter().find(|c| self.foreign_key_parent(c.oid) == Some(parent_con.oid)),
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } | ConstraintKind::Exclude { .. } => {
                let parent_idx = parent.indexes.iter().find(|i| i.name == parent_con.name)?.oid;
                let child_idx = child.indexes.iter().find(|i| self.index_parent(i.oid) == Some(parent_idx))?;
                child.constraints.iter().find(|c| c.name == child_idx.name)
            }
        }?;
        Some(con.name.clone())
    }

    /// The foreign key of partition `child` that can stand for `parent_con` of `parent`
    /// (`tryAttachPartitionForeignKey`): the same definition, and not the copy of another one.
    pub fn attachable_foreign_key<'a>(&self, parent: &TableDef, parent_con: &Constraint, child: &'a TableDef) -> Option<&'a Constraint> {
        child.constraints.iter().find(|c| self.foreign_key_parent(c.oid).is_none() && same_foreign_key(parent, parent_con, child, c))
    }

    pub fn set_constraint_inheritance(&mut self, constraint: Oid, v: Inherited) {
        set(&mut self.inheritance.constraints, constraint, v);
    }

    /// `pg_constraint.connoinherit` of a CHECK constraint.
    pub fn is_no_inherit(&self, constraint: Oid) -> bool {
        self.inheritance.no_inherit.contains(&constraint)
    }

    pub fn set_no_inherit(&mut self, constraint: Oid, on: bool) {
        if on {
            self.inheritance.no_inherit.insert(constraint);
        } else {
            self.inheritance.no_inherit.remove(&constraint);
        }
    }

    /// Forgets a dropped table's inheritance state.
    pub(crate) fn drop_inheritance(&mut self, table: &TableDef) {
        let inh = &mut self.inheritance;
        inh.parents.remove(&table.oid);
        for ps in inh.parents.values_mut() {
            ps.retain(|p| *p != table.oid);
        }
        inh.parents.retain(|_, ps| !ps.is_empty());
        inh.had_children.remove(&table.oid);
        inh.columns.retain(|(t, _), _| *t != table.oid);
        inh.not_nulls.retain(|(t, _), _| *t != table.oid);
        for c in &table.constraints {
            inh.constraints.remove(&c.oid);
            inh.no_inherit.remove(&c.oid);
        }
    }
}
