//! What goes with a dropped column (`findDependentObjects` / `reportDependentObjects`): ALTER
//! TABLE ... DROP COLUMN is refused while anything else depends on the column, or on the copies
//! inheritance children and partitions lose with it, and CASCADE drops the dependents too. One
//! error or notice covers the whole drop.

use crate::catalog_views::{Dependent, rowtype_oid_of};
use crate::ddl::{cascade_notice, display_name, drop_fk};
use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Constraint, ConstraintKind, Oid, PartitionKeyPart, QualName, TableDef};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::collections::HashMap;

/// A column: its table and slot.
pub(crate) type Column = (Oid, usize);

/// Before ALTER TABLE ... DROP COLUMN `name` of `table` (and, with `recurse`, of its children):
/// refuses the drop of a partition key column, or of one other objects depend on. With CASCADE
/// drops those objects.
pub(crate) fn prepare(
    txn: &mut Txn,
    table: &TableDef,
    name: &str,
    recurse: bool,
    cascade: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let cat = txn.catalog();
    let mut dropped = Dropped { cat, checked: true, recurse, parents: HashMap::new(), columns: Vec::new() };
    dropped.add(table.oid, name)?;
    let users = dropped.users(env);
    if users.is_empty() {
        return Ok(());
    }
    if !cascade {
        let what = format!("column {name} of table {}", display_name(cat, &table.qualified()));
        let mut e = crate::functions::still_used(&what, &users);
        if dropped.columns.len() > 1 {
            "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
        }
        return Err(e);
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    state.notices.borrow_mut().push(cascade_notice(&users.into_iter().map(|u| u.label).collect::<Vec<_>>()));
    Ok(())
}

/// The columns `DROP COLUMN name` takes, as OIDs and column numbers, or none if nothing depends on them. Refuses nothing.
pub(crate) fn used_columns(cat: &Catalog, table: &TableDef, name: &str, recurse: bool) -> Vec<(Oid, i32)> {
    let mut dropped = Dropped { cat, checked: false, recurse, parents: HashMap::new(), columns: Vec::new() };
    // Unchecked, it refuses nothing.
    let _ = dropped.add(table.oid, name);
    if crate::relation_drop::may_columns_be_used(cat, &dropped.columns) { dropped.roots() } else { Vec::new() }
}

/// Drops the default written for a column, also one an identity hides: `ALTER ... DROP DEFAULT` refuses that.
pub(crate) fn drop_default(txn: &mut Txn, table: &QualName, column: &str) {
    if let Some(mut def) = txn.catalog().table_q(table).map(|t| (**t).clone())
        && let Some(slot) = def.column_index(column)
    {
        def.columns[slot].drop_written_default();
        txn.catalog_mut().replace_table(table, def);
    }
}

/// Whether anything but a function depends on one of `columns`.
pub(crate) fn are_used(cat: &Catalog, columns: &[Column]) -> bool {
    !Walk::run(cat, columns, &[]).is_empty()
}

/// Before the CASCADE of another DROP takes column `name` of `table`: drops what depends on it and
/// returns the descriptions. `going` are the columns the same DROP takes anyway, `dropping` the
/// relations and types it names.
pub(crate) fn cascade(
    txn: &mut Txn,
    table: &QualName,
    name: &str,
    going: &[Column],
    dropping: &[QualName],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    let cat = txn.catalog();
    let Some(oid) = cat.table_q(table).map(|t| t.oid) else { return Ok(Vec::new()) };
    let (found, columns) = of_column(cat, oid, name, going, dropping);
    drop_found(txn, &found, &columns, dropping, env, state)
}

/// The DETAIL lines for what [`cascade`] would drop, and the views among it.
pub(crate) fn lines(cat: &Catalog, table: Oid, name: &str, going: &[Column], dropping: &[QualName]) -> (Vec<String>, Vec<QualName>) {
    let (found, columns) = of_column(cat, table, name, going, dropping);
    (found_lines(cat, &found, &columns, dropping), listed(cat, &found, &[]))
}

/// `node`, which goes because it depends on `on`, after everything depending on it, those in
/// `seen` aside, which gets the ones found here.
fn of_object(cat: &Catalog, node: Node, on: &str, dropping: &[QualName], seen: &mut Vec<Node>) -> Vec<Target> {
    let mut walk = Walk { cat, columns: &[], dropping, found: Vec::new() };
    if !seen.contains(&node) {
        walk.dependents(node);
        walk.found.push(Target { node, on: on.to_owned() });
    }
    walk.found.retain(|t| !seen.contains(&t.node));
    seen.extend(walk.found.iter().map(|t| t.node));
    walk.found
}

/// The DETAIL lines for `node`, which depends on `on`, and its own dependents.
pub(crate) fn object_lines(cat: &Catalog, node: Node, on: &str, dropping: &[QualName], seen: &mut Vec<Node>) -> Vec<String> {
    found_lines(cat, &of_object(cat, node, on, dropping, seen), &[], dropping)
}

/// The names of the views in `nodes`.
pub(crate) fn views(cat: &Catalog, nodes: &[Node]) -> Vec<QualName> {
    nodes.iter().filter_map(|n| n.view(cat)).collect()
}

/// Drops `node` and what depends on it; returns the descriptions.
pub(crate) fn drop_object(
    txn: &mut Txn,
    node: Node,
    dropping: &[QualName],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    if !node.exists(txn.catalog()) {
        return Ok(Vec::new());
    }
    let found = of_object(txn.catalog(), node, "", dropping, &mut Vec::new());
    drop_found(txn, &found, &[], dropping, env, state)
}

/// Adds the objects [`lines`] lists to `out`, as OID and column number, a view with the users of
/// its row type unless `out` has it.
pub(crate) fn listed_objects(cat: &Catalog, table: Oid, name: &str, going: &[Column], dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    let (found, columns) = of_column(cat, table, name, going, dropping);
    list_objects(cat, &found, &columns, dropping, out);
}

/// Adds the objects [`object_lines`] lists for `node` to `out`, as [`listed_objects`] does.
pub(crate) fn listed_with(cat: &Catalog, node: Node, dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    list_objects(cat, &of_object(cat, node, "", dropping, &mut Vec::new()), &[], dropping, out);
}

fn list_objects(cat: &Catalog, found: &[Target], columns: &[Column], dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    for t in found.iter().filter(|t| t.reported(cat, columns, found)) {
        let object = match t.node {
            Node::Column((table, slot)) => (table, i32::try_from(slot + 1).unwrap_or(0)),
            Node::Default((table, slot)) => (crate::catalog_views::attrdef_oid(table, slot + 1), 0),
            Node::Sequence(oid) | Node::Index(oid) | Node::Policy(oid) | Node::Rule(oid) | Node::Trigger(oid) => (oid, 0),
            Node::ForeignKey { oid, .. } => (oid, 0),
            Node::View(oid) | Node::MatView(oid) => (oid, 0),
        };
        if out.contains(&object) {
            continue;
        }
        out.push(object);
        if let Node::View(oid) | Node::MatView(oid) = t.node {
            crate::typeddl::listed_objects(cat, rowtype_oid_of(oid), dropping, out);
        }
    }
}

/// What depends on column `name` of `table` and its children's copies, and the columns that go.
fn of_column(cat: &Catalog, table: Oid, name: &str, going: &[Column], dropping: &[QualName]) -> (Vec<Target>, Vec<Column>) {
    let mut dropped = Dropped { cat, checked: false, recurse: true, parents: HashMap::new(), columns: Vec::new() };
    // Unchecked, it refuses nothing.
    let _ = dropped.add(table, name);
    let mut columns = dropped.columns;
    let found = Walk::run(cat, &columns, dropping);
    columns.extend(going);
    (found, columns)
}

/// `dropping` and the views in `found`: the users of a row type that are part of these are not
/// listed on their own.
fn listed(cat: &Catalog, found: &[Target], dropping: &[QualName]) -> Vec<QualName> {
    dropping.iter().cloned().chain(found.iter().filter_map(|t| t.node.view(cat))).collect()
}

/// The DETAIL lines for `found`, each view followed by the users of its row type.
fn found_lines(cat: &Catalog, found: &[Target], columns: &[Column], dropping: &[QualName]) -> Vec<String> {
    let listed = listed(cat, found, dropping);
    let mut lines = Vec::new();
    for t in found.iter().rev().filter(|t| t.reported(cat, columns, found)) {
        lines.push(format!("{} depends on {}", t.node.describe(cat), t.on));
        if let (Node::View(oid) | Node::MatView(oid), Some(name)) = (t.node, t.node.view(cat)) {
            lines.extend(crate::rowtype_deps::drop_lines(cat, oid, &name.name, &listed));
        }
    }
    lines
}

/// Drops `found` and the users of the views' row types; returns the descriptions.
fn drop_found(
    txn: &mut Txn,
    found: &[Target],
    columns: &[Column],
    dropping: &[QualName],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    let cat = txn.catalog();
    let listed = listed(cat, found, dropping);
    let shown: Vec<(Node, Option<String>)> =
        found.iter().rev().map(|t| (t.node, t.reported(cat, columns, found).then(|| t.node.describe(cat)))).collect();
    let mut members = Vec::new();
    for (node, description) in shown {
        // The users of a row type may have taken it along.
        if !node.exists(txn.catalog()) {
            continue;
        }
        members.extend(description);
        // `listed` has the view itself, which can use its own row type.
        if let Node::View(oid) | Node::MatView(oid) = node {
            crate::typeddl::drop_dependents(txn, rowtype_oid_of(oid), &listed, &mut members, env, state)?;
        }
        node.drop(txn);
    }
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
    /// What depends on the columns.
    fn users(&self, env: &SessionEnv) -> Vec<Dependent> {
        crate::relation_drop::column_users(self.cat, env, &self.columns, &self.roots())
    }

    /// The columns as OIDs and column numbers.
    fn roots(&self) -> Vec<(Oid, i32)> {
        self.columns.iter().map(|(t, slot)| (*t, i32::try_from(slot + 1).unwrap_or(0))).collect()
    }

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
pub(crate) fn in_partition_key(cat: &Catalog, table: &TableDef, slot: usize) -> bool {
    cat.partition_key(table.oid).is_some_and(|key| {
        key.parts.iter().any(|part| match part {
            PartitionKeyPart::Column(c) => *c == slot,
            PartitionKeyPart::Expr(e) => e.referenced_columns().contains(&table.columns[slot].name),
        })
    })
}

/// An object the drop of a column reaches.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Node {
    Column(Column),
    /// The default of a column.
    Default(Column),
    Sequence(Oid),
    Index(Oid),
    View(Oid),
    MatView(Oid),
    Policy(Oid),
    Rule(Oid),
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
    /// Relations the same statement drops itself.
    dropping: &'a [QualName],
    found: Vec<Target>,
}

impl Walk<'_> {
    /// Everything depending on `columns` that is not part of `dropping`, each object after its own
    /// dependents.
    fn run(cat: &Catalog, columns: &[Column], dropping: &[QualName]) -> Vec<Target> {
        let mut walk = Walk { cat, columns, dropping, found: Vec::new() };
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
            if matches!(n, Node::Column(c) if self.columns.contains(&c))
                || self.found.iter().any(|t| t.node == n)
                || n.relation(self.cat).is_some_and(|r| self.dropping.contains(&r))
            {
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
            // One on a view that goes too is part of it.
            Node::Rule(oid) => cat.rule_by_oid(oid).is_some_and(|r| !found.iter().any(|t| t.node == Node::View(r.table))),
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
    pub(crate) fn order(self) -> (Oid, usize) {
        match self {
            Node::Column((table, slot)) | Node::Default((table, slot)) => (table, slot + 1),
            Node::Sequence(oid)
            | Node::Index(oid)
            | Node::View(oid)
            | Node::MatView(oid)
            | Node::Policy(oid)
            | Node::Rule(oid)
            | Node::Trigger(oid)
            | Node::ForeignKey { oid, .. } => (oid, 0),
        }
    }

    /// The view or materialized view it is.
    fn view(self, cat: &Catalog) -> Option<QualName> {
        match self {
            Node::View(oid) => cat.views().find(|v| v.oid == oid).map(|v| QualName::new(&v.schema, &v.name)),
            Node::MatView(oid) => cat.table_by_oid(oid).map(|t| t.qualified()),
            _ => None,
        }
    }

    /// The relation it is or belongs to.
    pub(crate) fn relation(self, cat: &Catalog) -> Option<QualName> {
        let table = match self {
            Node::View(_) | Node::MatView(_) => return self.view(cat),
            Node::Column((table, _)) | Node::Default((table, _)) | Node::ForeignKey { table, .. } => table,
            Node::Policy(oid) => cat.policies().find(|p| p.oid == oid)?.table,
            Node::Rule(oid) => cat.rule_by_oid(oid)?.table,
            Node::Trigger(oid) => cat.triggers().find(|t| t.oid == oid)?.table,
            Node::Sequence(_) | Node::Index(_) => return None,
        };
        cat.relation_by_oid(table).map(|r| QualName::new(r.schema(), r.name()))
    }

    pub(crate) fn exists(self, cat: &Catalog) -> bool {
        let column = |(table, slot): Column| cat.table_by_oid(table).and_then(|t| t.columns.get(slot)).filter(|c| !c.dropped);
        match self {
            Node::Column(c) => column(c).is_some(),
            Node::Default(c) => column(c).is_some_and(|c| c.written_default().is_some()),
            Node::Sequence(_) | Node::Index(_) => true,
            Node::View(_) | Node::MatView(_) => self.view(cat).is_some(),
            Node::Policy(oid) => cat.policies().any(|p| p.oid == oid),
            Node::Rule(oid) => cat.rule_by_oid(oid).is_some(),
            Node::Trigger(oid) => cat.triggers().any(|t| t.oid == oid),
            Node::ForeignKey { table, oid } => foreign_key(cat, table, oid).is_some(),
        }
    }

    /// The object as DROP names it.
    pub(crate) fn describe(self, cat: &Catalog) -> String {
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
            Node::View(_) => format!("view {}", shown(self.view(cat))),
            Node::MatView(oid) => format!("materialized view {}", table(oid)),
            Node::Policy(oid) => {
                cat.policies().find(|p| p.oid == oid).map(|p| format!("policy {} on table {}", p.name, table(p.table))).unwrap_or_default()
            }
            Node::Rule(oid) => cat.rule_by_oid(oid).map(|r| crate::rules::describe(cat, r)).unwrap_or_default(),
            Node::Trigger(oid) => {
                let name = cat.triggers().find(|t| t.oid == oid).map(|t| t.name.clone()).unwrap_or_default();
                format!("trigger {name} on table {}", shown(self.relation(cat)))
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
                .chain(cat.policies_reading(oid).iter().map(|p| Node::Policy(p.oid)))
                .chain(cat.rules_reading(oid).iter().map(|r| Node::Rule(r.oid)))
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
                .chain(cat.rules_reading(oid).iter().map(|r| Node::Rule(r.oid)))
                .collect(),
            Node::Default(_) | Node::Policy(_) | Node::Rule(_) | Node::Trigger(_) | Node::ForeignKey { .. } => Vec::new(),
        }
    }

    /// Drops the object. Generated columns go with the column they read, and owned sequences and
    /// indexes with theirs.
    fn drop(self, txn: &mut Txn) {
        match self {
            Node::Column(_) | Node::Sequence(_) | Node::Index(_) => {}
            Node::Default((table, slot)) => {
                if let Some(t) = txn.catalog().table_by_oid(table).cloned() {
                    drop_default(txn, &t.qualified(), &t.columns[slot].name);
                }
            }
            Node::View(oid) => {
                if let Some(name) = Node::View(oid).view(txn.catalog()) {
                    txn.catalog_mut().drop_view(&name);
                }
            }
            Node::MatView(oid) => {
                if let Some(name) = Node::MatView(oid).view(txn.catalog()) {
                    txn.catalog_mut().drop_table(&name);
                }
            }
            Node::Policy(oid) => {
                txn.catalog_mut().drop_policy(oid);
            }
            Node::Rule(oid) => {
                txn.catalog_mut().drop_rule(oid);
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
    out.extend(crate::rules::column_dependents(cat, table.oid, slot).iter().map(|r| Node::Rule(r.oid)));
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
