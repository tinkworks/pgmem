//! Declarative partitioning (`pg_partitioned_table`, `relpartbound`, `pg_inherits`): the
//! partition key of partitioned tables and the bound of each partition, by table OID.

use crate::{Catalog, Constraint, ConstraintKind, Oid, TableDef};
use pgmem_ir::Expr;
use pgmem_types::Value;
use std::sync::Arc;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PartitionStrategy {
    Range,
    List,
    Hash,
}

impl PartitionStrategy {
    /// `pg_partitioned_table.partstrat`.
    pub fn code(self) -> char {
        match self {
            PartitionStrategy::Range => 'r',
            PartitionStrategy::List => 'l',
            PartitionStrategy::Hash => 'h',
        }
    }

    pub fn keyword(self) -> &'static str {
        match self {
            PartitionStrategy::Range => "RANGE",
            PartitionStrategy::List => "LIST",
            PartitionStrategy::Hash => "HASH",
        }
    }
}

/// One element of a partition key: a column (physical slot) or an expression over the row.
#[derive(Clone, Debug, PartialEq)]
pub enum PartitionKeyPart {
    Column(usize),
    Expr(Expr),
}

#[derive(Clone, Debug, PartialEq)]
pub struct PartitionKey {
    pub strategy: PartitionStrategy,
    pub parts: Vec<PartitionKeyPart>,
    /// The user functions its expressions called when it was created.
    pub functions: Vec<Oid>,
}

/// A range bound datum.
#[derive(Clone, Debug, PartialEq)]
pub enum RangeDatum {
    MinValue,
    MaxValue,
    Value(Value),
}

#[derive(Clone, Debug, PartialEq)]
pub enum PartitionBound {
    Default,
    /// `FOR VALUES IN (...)` (NULL allowed).
    List(Vec<Value>),
    Range {
        from: Vec<RangeDatum>,
        to: Vec<RangeDatum>,
    },
    Hash {
        modulus: u32,
        remainder: u32,
    },
}

#[derive(Clone, Debug, PartialEq)]
pub struct PartitionOf {
    pub parent: Oid,
    pub bound: PartitionBound,
}

impl Catalog {
    pub fn partition_key(&self, table: Oid) -> Option<&PartitionKey> {
        self.partition_keys.get(&table)
    }

    pub fn set_partition_key(&mut self, table: Oid, key: Option<PartitionKey>) {
        match key {
            Some(k) => {
                self.partition_keys.insert(table, k);
            }
            None => {
                self.partition_keys.remove(&table);
            }
        }
    }

    pub fn partition_of(&self, table: Oid) -> Option<&PartitionOf> {
        self.partition_bounds.get(&table)
    }

    pub fn set_partition_of(&mut self, table: Oid, of: Option<PartitionOf>) {
        match of {
            Some(p) => {
                self.partition_bounds.insert(table, p);
            }
            None => {
                self.partition_bounds.remove(&table);
            }
        }
    }

    /// The direct partitions of a partitioned table, in creation (OID) order.
    pub fn partitions(&self, parent: Oid) -> Vec<(Arc<TableDef>, &PartitionOf)> {
        let mut out: Vec<(Arc<TableDef>, &PartitionOf)> = self
            .partition_bounds
            .iter()
            .filter(|(_, p)| p.parent == parent)
            .filter_map(|(oid, p)| self.table_by_oid(*oid).map(|t| (Arc::clone(t), p)))
            .collect();
        out.sort_by_key(|(t, _)| t.oid);
        out
    }

    /// Every partition below `parent`, depth first (sub-partitioned ones included).
    pub fn partition_descendants(&self, parent: Oid) -> Vec<Arc<TableDef>> {
        let mut out = Vec::new();
        for (t, _) in self.partitions(parent) {
            let oid = t.oid;
            out.push(t);
            out.extend(self.partition_descendants(oid));
        }
        out
    }

    /// The leaf partitions below a partitioned table (the tables holding its rows).
    pub fn partition_leaves(&self, parent: Oid) -> Vec<Arc<TableDef>> {
        self.partition_descendants(parent).into_iter().filter(|t| !self.partition_keys.contains_key(&t.oid)).collect()
    }

    /// The ancestors of a partition, nearest first.
    pub fn partition_ancestors(&self, table: Oid) -> Vec<Oid> {
        let mut out = Vec::new();
        let mut cur = table;
        while let Some(p) = self.partition_bounds.get(&cur) {
            out.push(p.parent);
            cur = p.parent;
        }
        out
    }

    pub fn is_partitioned(&self, table: Oid) -> bool {
        self.partition_keys.contains_key(&table)
    }
}

/// Partition indexes: the parent index each partition's index is attached to
/// (`ALTER INDEX ... ATTACH PARTITION`, or the copy made for a partition), and validity.
impl Catalog {
    /// The index this partition index is attached to.
    pub fn index_parent(&self, index: Oid) -> Option<Oid> {
        self.index_parents.get(&index).copied()
    }

    pub fn set_index_parent(&mut self, index: Oid, parent: Option<Oid>) {
        match parent {
            Some(p) => {
                self.set_had_children(p);
                self.index_parents.insert(index, p);
            }
            None => {
                self.index_parents.remove(&index);
            }
        }
    }

    /// The parent's foreign key that this partition's foreign key belongs to.
    pub fn foreign_key_parent(&self, constraint: Oid) -> Option<Oid> {
        self.constraint_parents.get(&constraint).copied()
    }

    pub fn set_foreign_key_parent(&mut self, constraint: Oid, parent: Option<Oid>) {
        match parent {
            Some(p) => {
                self.constraint_parents.insert(constraint, p);
            }
            None => {
                self.constraint_parents.remove(&constraint);
            }
        }
    }

    /// `pg_constraint.conparentid` of `table`'s constraint: for a partition's foreign key the
    /// one it was cloned from, for a key constraint the one its index's parent enforces.
    pub fn constraint_parent(&self, table: &TableDef, con: &Constraint) -> Option<Oid> {
        match con.kind {
            ConstraintKind::Check { .. } => None,
            ConstraintKind::ForeignKey { .. } => self.foreign_key_parent(con.oid),
            ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. } | ConstraintKind::Exclude { .. } => {
                let index = self.index_parent(table.indexes.iter().find(|i| i.name == con.name)?.oid)?;
                let parent = self.table_by_oid(self.partition_of(table.oid)?.parent)?;
                let name = &parent.indexes.iter().find(|i| i.oid == index)?.name;
                parent.constraints.iter().find(|c| c.name == *name).map(|c| c.oid)
            }
        }
    }

    /// The indexes attached to `parent`, in OID order.
    pub fn index_children(&self, parent: Oid) -> Vec<Oid> {
        self.index_parents.iter().filter(|(_, p)| **p == parent).map(|(c, _)| *c).collect()
    }

    /// The table and definition of the index with this OID.
    pub fn index_by_oid(&self, oid: Oid) -> Option<(Arc<TableDef>, crate::IndexDef)> {
        let table = self.tables.by_part_oid(oid)?;
        table.indexes.iter().find(|i| i.oid == oid).map(|i| (Arc::clone(table), i.clone()))
    }

    /// `pg_index.indisvalid`.
    pub fn index_valid(&self, index: Oid) -> bool {
        self.index_by_oid(index).is_none_or(|(_, i)| i.valid)
    }

    /// Sets the index's validity (`indisvalid`); a valid index is ready too.
    pub fn set_index_valid(&mut self, index: Oid, valid: bool) {
        self.update_index(index, |i| {
            i.valid = valid;
            i.ready |= valid;
        });
    }

    /// Applies `f` to the index with this OID, wherever it lives.
    pub fn update_index(&mut self, index: Oid, f: impl FnOnce(&mut crate::IndexDef)) {
        let Some(mut table) = self.tables.by_part_oid(index).map(|t| (**t).clone()) else { return };
        if let Some(i) = table.indexes.iter_mut().find(|i| i.oid == index) {
            f(i);
        }
        self.tables.insert(table.qualified(), Arc::new(table));
    }

    /// Forgets a dropped index's links and validity.
    pub fn forget_index(&mut self, index: Oid) {
        self.index_parents.remove(&index);
        self.index_parents.retain(|_, p| *p != index);
        self.forget_had_children(index);
    }
}
