//! What goes with a dropped column (`findDependentObjects` / `reportDependentObjects`): ALTER
//! TABLE ... DROP COLUMN is refused while anything else depends on the column, or on the copies
//! inheritance children and partitions lose with it, and CASCADE drops the dependents too. One
//! error or notice covers the whole drop.

use crate::ddl::{cascade_notice, dependents_error, display_name, drop_fk};
use crate::session::Notice;
use pgmem_catalog::{Catalog, Constraint, ConstraintKind, Oid, PartitionKeyPart, QualName, TableDef};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::collections::HashMap;

/// A column: its table and slot.
pub(crate) type Column = (Oid, usize);

/// Before ALTER TABLE ... DROP COLUMN `name` of `table` (and, with `recurse`, of its children):
/// refuses the drop of a partition key column, or of one other objects depend on. With CASCADE
/// drops those objects, except the generated columns reading a dropped one: they go with it in
/// `ddl::alter_table_action`.
pub(crate) fn prepare(
    txn: &mut Txn,
    table: &TableDef,
    name: &str,
    recurse: bool,
    cascade: bool,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    let mut dropped = Dropped { cat: txn.catalog(), checked: true, recurse, parents: HashMap::new(), columns: Vec::new() };
    dropped.add(table.oid, name)?;
    let columns = dropped.columns;
    let found = Walk::run(txn.catalog(), &columns);
    let cat = txn.catalog();
    let reported: Vec<&Target> = found.iter().rev().filter(|t| t.reported(cat, &columns, &found)).collect();
    if !cascade && !reported.is_empty() {
        let lines: Vec<String> = reported.iter().map(|t| format!("{} depends on {}", t.node.describe(cat), t.on)).collect();
        return Err(match columns.as_slice() {
            [_] => dependents_error("column", &format!("{name} of table {}", display_name(cat, &table.qualified())), lines.join("\n")),
            _ => SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop desired object(s) because other objects depend on them")
                .with_detail(lines.join("\n"))
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."),
        });
    }
    let members: Vec<String> = reported.iter().map(|t| t.node.describe(cat)).collect();
    if !members.is_empty() {
        notices.push(cascade_notice(&members));
    }
    found.iter().for_each(|t| t.node.drop(txn));
    Ok(())
}

/// Before the CASCADE of another DROP takes column `name` of `table`: drops what depends on it and
/// returns the descriptions. `going` are the columns the same DROP takes anyway.
pub(crate) fn cascade(txn: &mut Txn, table: &QualName, name: &str, going: &[Column]) -> SqlResult<Vec<String>> {
    let Some(oid) = txn.catalog().table_q(table).map(|t| t.oid) else { return Ok(Vec::new()) };
    let mut dropped = Dropped { cat: txn.catalog(), checked: false, recurse: true, parents: HashMap::new(), columns: Vec::new() };
    dropped.add(oid, name)?;
    let mut columns = dropped.columns;
    let found = Walk::run(txn.catalog(), &columns);
    columns.extend(going);
    let cat = txn.catalog();
    let members = found.iter().rev().filter(|t| t.reported(cat, &columns, &found)).map(|t| t.node.describe(cat)).collect();
    found.iter().for_each(|t| t.node.drop(txn));
    Ok(members)
}

/// The columns a DROP COLUMN takes, children's before their parent's (`ATExecDropColumn`).
struct Dropped<'a> {
    cat: &'a Catalog,
    /// Whether to refuse what ALTER TABLE does.
    checked: bool,
    recurse: bool,
    /// How many parents a child still inherits the column from.
    parents: HashMap<Oid, i16>,
    columns: Vec<Column>,
}

impl Dropped<'_> {
    fn add(&mut self, oid: Oid, name: &str) -> SqlResult<()> {
        let Some(table) = self.cat.table_by_oid(oid) else { return Ok(()) };
        let Some(slot) = table.column_index(name) else { return Ok(()) };
        let partitions: Vec<Oid> = self.cat.partitions(oid).iter().map(|(p, _)| p.oid).collect();
        if self.checked {
            if in_partition_key(self.cat, table, slot) {
                return Err(SqlError::new(
                    code::INVALID_TABLE_DEFINITION,
                    format!("cannot drop column \"{name}\" because it is part of the partition key of relation \"{}\"", table.name),
                ));
            }
            if !self.recurse && !partitions.is_empty() {
                return Err(SqlError::new(
                    code::INVALID_TABLE_DEFINITION,
                    "cannot drop column from only the partitioned table when partitions exist",
                )
                .with_hint("Do not specify the ONLY keyword."));
            }
        }
        if self.recurse {
            for p in partitions {
                self.add(p, name)?;
            }
            for child in self.cat.inherit_children(oid) {
                let Some(slot) = self.cat.table_by_oid(child).and_then(|t| t.column_index(name)) else { continue };
                let inherited = self.cat.column_inheritance(child, slot);
                let parents = self.parents.entry(child).or_insert(inherited.count);
                if *parents == 1 && !inherited.local {
                    self.add(child, name)?;
                } else {
                    *parents -= 1;
                }
            }
        }
        self.columns.push((oid, slot));
        Ok(())
    }
}

/// `has_partition_attrs`: whether column `slot` is a key column of a partitioned table, or read
/// by a key expression.
fn in_partition_key(cat: &Catalog, table: &TableDef, slot: usize) -> bool {
    cat.partition_key(table.oid).is_some_and(|key| {
        key.parts.iter().any(|part| match part {
            PartitionKeyPart::Column(c) => *c == slot,
            PartitionKeyPart::Expr(e) => e.referenced_columns().contains(&table.columns[slot].name),
        })
    })
}

/// An object the drop of a column reaches.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Node {
    Column(Column),
    /// The default of a column.
    Default(Column),
    Sequence(Oid),
    Index(Oid),
    View(Oid),
    MatView(Oid),
    Policy(Oid),
    Trigger(Oid),
    ForeignKey {
        table: Oid,
        oid: Oid,
    },
}

struct Target {
    node: Node,
    /// What it depends on, as DETAIL names it.
    on: String,
}

struct Walk<'a> {
    cat: &'a Catalog,
    columns: &'a [Column],
    found: Vec<Target>,
}

impl Walk<'_> {
    /// Everything depending on `columns`, each object after its own dependents.
    fn run(cat: &Catalog, columns: &[Column]) -> Vec<Target> {
        let mut walk = Walk { cat, columns, found: Vec::new() };
        for c in columns {
            walk.dependents(Node::Column(*c));
        }
        walk.found
    }

    /// Visits the dependents of `node`, the newest first. The report is the reverse.
    fn dependents(&mut self, node: Node) {
        let mut direct = node.dependents(self.cat);
        direct.sort_by_key(|n| std::cmp::Reverse(n.order()));
        for n in direct {
            if matches!(n, Node::Column(c) if self.columns.contains(&c)) || self.found.iter().any(|t| t.node == n) {
                continue;
            }
            self.dependents(n);
            self.found.push(Target { node: n, on: node.describe(self.cat) });
        }
    }
}

impl Target {
    /// Whether the drop reports the object. One that goes with its column, its parent's copy or its
    /// owner anyway (an auto or internal dependency) is dropped silently.
    fn reported(&self, cat: &Catalog, dropped: &[Column], found: &[Target]) -> bool {
        let gone = |c: Column| dropped.contains(&c) || found.iter().any(|t| t.node == Node::Column(c));
        match self.node {
            Node::Sequence(_) | Node::Index(_) => false,
            Node::Column(c) => !dropped.contains(&c),
            Node::Default(c) => !gone(c),
            Node::Trigger(oid) => cat.triggers().any(|t| t.oid == oid && t.parent == 0),
            Node::ForeignKey { table, oid } => foreign_key(cat, table, oid).is_some_and(|(t, con)| {
                let ConstraintKind::ForeignKey { columns, .. } = &con.kind else { return false };
                let copy = cat.partition_of(table).is_some() && cat.table_constraint_inheritance(t.oid, con).count > 0;
                !copy && !columns.iter().any(|c| gone((table, *c)))
            }),
            Node::View(_) | Node::MatView(_) | Node::Policy(_) => true,
        }
    }
}

fn foreign_key(cat: &Catalog, table: Oid, oid: Oid) -> Option<(&TableDef, &Constraint)> {
    let t = cat.table_by_oid(table)?;
    Some((t, t.constraints.iter().find(|c| c.oid == oid)?))
}

/// The foreign keys for which `uses(referenced table, ref_columns, ref_index)` holds.
fn foreign_keys(cat: &Catalog, uses: impl Fn(&QualName, &[usize], Oid) -> bool) -> impl Iterator<Item = Node> {
    cat.tables().flat_map(move |t| {
        t.constraints
            .iter()
            .filter(|c| {
                matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, ref_columns, ref_index, .. }
                    if uses(ref_table, ref_columns, *ref_index))
            })
            .map(|c| Node::ForeignKey { table: t.oid, oid: c.oid })
            .collect::<Vec<_>>()
    })
}

impl Node {
    /// Creation order. A column or its default counts as old as its table.
    fn order(self) -> (Oid, usize) {
        match self {
            Node::Column((table, slot)) | Node::Default((table, slot)) => (table, slot + 1),
            Node::Sequence(oid)
            | Node::Index(oid)
            | Node::View(oid)
            | Node::MatView(oid)
            | Node::Policy(oid)
            | Node::Trigger(oid)
            | Node::ForeignKey { oid, .. } => (oid, 0),
        }
    }

    /// The object as DROP names it.
    fn describe(self, cat: &Catalog) -> String {
        let shown = |q: Option<QualName>| q.map(|q| display_name(cat, &q)).unwrap_or_default();
        let table = |oid: Oid| shown(cat.table_by_oid(oid).map(|t| t.qualified()));
        let column = |(t, slot): Column| {
            let name = cat.table_by_oid(t).and_then(|t| t.columns.get(slot)).map(|c| c.name.clone()).unwrap_or_default();
            format!("column {name} of table {}", table(t))
        };
        match self {
            Node::Column(c) => column(c),
            Node::Default(c) => format!("default value for {}", column(c)),
            Node::Sequence(oid) => {
                format!("sequence {}", shown(cat.sequences().find(|s| s.oid == oid).map(|s| QualName::new(&s.schema, &s.name))))
            }
            Node::Index(oid) => format!("index {}", shown(cat.index_by_oid(oid).map(|(t, i)| QualName::new(&t.schema, &i.name)))),
            Node::View(oid) => format!("view {}", shown(cat.views().find(|v| v.oid == oid).map(|v| QualName::new(&v.schema, &v.name)))),
            Node::MatView(oid) => format!("materialized view {}", table(oid)),
            Node::Policy(oid) => {
                cat.policies().find(|p| p.oid == oid).map(|p| format!("policy {} on table {}", p.name, table(p.table))).unwrap_or_default()
            }
            Node::Trigger(oid) => {
                cat.triggers().find(|t| t.oid == oid).map(|t| format!("trigger {} on table {}", t.name, table(t.table))).unwrap_or_default()
            }
            Node::ForeignKey { table: t, oid } => {
                foreign_key(cat, t, oid).map(|(_, con)| format!("constraint {} on table {}", con.name, table(t))).unwrap_or_default()
            }
        }
    }

    /// What depends on the object directly.
    fn dependents(self, cat: &Catalog) -> Vec<Node> {
        match self {
            Node::Column((oid, slot)) => cat.table_by_oid(oid).map(|t| column_dependents(cat, t, slot)).unwrap_or_default(),
            Node::Sequence(oid) => crate::deps::defaults_using_sequence(cat, oid)
                .into_iter()
                .filter_map(|(t, slot)| Some(Node::Default((cat.table_q(&t)?.oid, slot))))
                .chain(crate::deps::dependent_views(cat, oid).iter().map(|v| Node::View(v.oid)))
                .chain(crate::deps::dependent_matviews(cat, oid, None).into_iter().map(Node::MatView))
                .collect(),
            Node::Index(oid) => {
                // A foreign key on a partitioned table uses its partitions' indexes too.
                let mut tree = vec![oid];
                while let Some(parent) = tree.last().and_then(|i| cat.index_parent(*i)) {
                    tree.push(parent);
                }
                foreign_keys(cat, |_, _, index| tree.contains(&index)).collect()
            }
            Node::View(oid) | Node::MatView(oid) => crate::deps::dependent_views(cat, oid)
                .iter()
                .map(|v| Node::View(v.oid))
                .chain(crate::deps::dependent_matviews(cat, oid, None).into_iter().map(Node::MatView))
                .chain(cat.policies_reading(oid).iter().map(|p| Node::Policy(p.oid)))
                .collect(),
            Node::Default(_) | Node::Policy(_) | Node::Trigger(_) | Node::ForeignKey { .. } => Vec::new(),
        }
    }

    /// Drops the object. Generated columns go with the column they read, and owned sequences and
    /// indexes with theirs.
    fn drop(self, txn: &mut Txn) {
        match self {
            Node::Column(_) | Node::Sequence(_) | Node::Index(_) => {}
            Node::Default((table, slot)) => {
                if let Some(mut def) = txn.catalog().table_by_oid(table).map(|t| (**t).clone()) {
                    def.columns[slot].default = None;
                    let name = def.qualified();
                    txn.catalog_mut().replace_table(&name, def);
                }
            }
            Node::View(oid) => {
                let view = txn.catalog().views().find(|v| v.oid == oid).map(|v| QualName::new(&v.schema, &v.name));
                if let Some(name) = view {
                    txn.catalog_mut().drop_view(&name);
                }
            }
            Node::MatView(oid) => {
                if let Some(name) = txn.catalog().table_by_oid(oid).map(|t| t.qualified()) {
                    txn.catalog_mut().drop_table(&name);
                }
            }
            Node::Policy(oid) => {
                txn.catalog_mut().drop_policy(oid);
            }
            Node::Trigger(oid) => {
                txn.catalog_mut().drop_trigger(oid);
            }
            Node::ForeignKey { table, oid } => {
                if let Some((owner, name)) = foreign_key(txn.catalog(), table, oid).map(|(t, con)| (t.qualified(), con.name.clone())) {
                    drop_fk(txn, &owner, &name);
                }
            }
        }
    }
}

fn column_dependents(cat: &Catalog, table: &TableDef, slot: usize) -> Vec<Node> {
    let name = &table.columns[slot].name;
    let mut out: Vec<Node> = table
        .live_columns()
        .filter(|(s, c)| *s != slot && c.generated.as_ref().is_some_and(|g| g.referenced_columns().contains(name)))
        .map(|(s, _)| Node::Column((table.oid, s)))
        .collect();
    let owner = Some((table.name.clone(), name.clone()));
    out.extend(cat.owned_sequences(table).filter(|s| s.owned_by == owner).map(|s| Node::Sequence(s.oid)));
    out.extend(table.indexes.iter().filter(|i| crate::bind::ddl::index_uses(i, slot, name)).map(|i| Node::Index(i.oid)));
    out.extend(crate::rls::column_dependents(cat, table, name).iter().map(|p| Node::Policy(p.oid)));
    out.extend(crate::triggers::column_dependents(cat, table, name).iter().map(|t| Node::Trigger(t.oid)));
    out.extend(crate::deps::views_using_column(cat, table.oid, slot).iter().map(|v| Node::View(v.oid)));
    out.extend(crate::deps::dependent_matviews(cat, table.oid, Some(slot)).into_iter().map(Node::MatView));
    // A foreign key referencing a partitioned table references its partitions too.
    let referenced: Vec<(QualName, usize)> = std::iter::once(table.oid)
        .chain(cat.partition_ancestors(table.oid))
        .filter_map(|oid| cat.table_by_oid(oid))
        .filter_map(|t| Some((t.qualified(), t.column_index(name)?)))
        .collect();
    out.extend(foreign_keys(cat, |ref_table, ref_columns, _| referenced.iter().any(|(t, s)| t == ref_table && ref_columns.contains(s))));
    out
}
