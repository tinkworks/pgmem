//! Objects reading one attribute of a composite type, as `(value).attribute`: they depend on
//! that attribute, so `ALTER TYPE ... DROP ATTRIBUTE` needs CASCADE for them and takes them
//! along with it, and `RENAME ATTRIBUTE` keeps them reading it.

use crate::bind::{
    AttributeUses, Binder, Clause, Ctx, FunctionItems, Level, Scope, ScopeCol, expr_key, field_star, function_item_key, name_key,
    output_name, resolve_type_name,
};
use crate::column_drop::Node;
use crate::eval::StatementState;
use crate::policy_refs::RuleBody;
use crate::rowtype_deps::FieldChange;
use crate::session::SessionEnv;
use crate::stored_exprs::{self, Change, Rewriter, Stored};
use pgmem_catalog::{Catalog, ConstraintKind, FunctionDef, Oid, PartitionKeyPart, QualName, Relation, TableDef, TypeDef, TypeDefKind};
use pgmem_ir::{self as ir, Leaf, SelectItem};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type};
use std::cell::RefCell;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

/// An object depending on an attribute of a composite type, or on a type its expressions name.
#[derive(Clone, Debug)]
pub(crate) enum FieldUser {
    /// A CHECK constraint of a table.
    Check { table: QualName, name: String, oid: Oid },
    /// An index with an expression or predicate reading the attribute.
    Index { table: QualName, name: String, oid: Oid },
    /// A generated column computed from the attribute.
    Generated { table: QualName, column: String, table_oid: Oid },
    /// A view, materialized view, policy, rule, trigger or column default.
    Object(Node),
    /// Extended statistics on an expression reading it.
    Statistics { name: QualName, oid: Oid },
    /// A table partitioned by it.
    Partitioned { table: QualName, oid: Oid },
    /// A CHECK constraint of a domain over the composite type.
    DomainCheck { domain: QualName, name: String, oid: Oid },
}

impl FieldUser {
    /// How `pg_depend` reporting names the object (one [`column_drop`](crate::column_drop)
    /// does not describe).
    pub(crate) fn describe(&self, cat: &Catalog) -> String {
        let shown = |name: &QualName| crate::ddl::display_name(cat, name);
        match self {
            FieldUser::Object(node) => node.describe(cat),
            FieldUser::Statistics { name, .. } => format!("statistics object {}", crate::statistics::display_name(cat, name)),
            FieldUser::Partitioned { table, .. } => format!("table {}", shown(table)),
            FieldUser::Check { table, name, .. } => format!("constraint {name} on table {}", shown(table)),
            FieldUser::Index { table, name, .. } => format!("index {}", shown(&QualName::new(&table.schema, name))),
            FieldUser::Generated { table, column, .. } => format!("column {column} of table {}", shown(table)),
            FieldUser::DomainCheck { name, .. } => format!("constraint {name}"),
        }
    }

    /// The DETAIL lines for the object, which depends on `on`: its own dependents follow it,
    /// except those in `seen`, which gets the ones listed here.
    fn lines(&self, cat: &Catalog, on: &str, seen: &mut Vec<Node>) -> Vec<String> {
        if let FieldUser::Object(node) = self {
            return crate::column_drop::object_lines(cat, *node, on, &[], seen);
        }
        let mut lines = vec![format!("{} depends on {on}", self.describe(cat))];
        if let FieldUser::Partitioned { oid, .. } = self {
            let mut readers: Vec<Oid> = seen.iter().map(|n| n.order().0).collect();
            let known = readers.len();
            lines.extend(crate::readers::more_user_lines(cat, *oid, &[], &mut readers));
            seen.extend(readers[known..].iter().filter_map(|r| reader_node(cat, *r)));
        }
        lines
    }

    /// Its OID and column number, a column default's those of its `pg_attrdef` row.
    pub(crate) fn object(&self, cat: &Catalog) -> (Oid, i32) {
        let column = |table: Oid, slot: usize| (table, i32::try_from(slot + 1).unwrap_or(0));
        match self {
            FieldUser::Check { oid, .. }
            | FieldUser::Index { oid, .. }
            | FieldUser::Statistics { oid, .. }
            | FieldUser::Partitioned { oid, .. }
            | FieldUser::DomainCheck { oid, .. } => (*oid, 0),
            FieldUser::Generated { table_oid, column: name, .. } => {
                column(*table_oid, cat.table_by_oid(*table_oid).and_then(|t| t.column_index(name)).unwrap_or_default())
            }
            FieldUser::Object(Node::Default((table, slot))) => (crate::catalog_views::attrdef_oid(*table, slot + 1), 0),
            FieldUser::Object(node) => (node.order().0, 0),
        }
    }

    /// The table or view the object is part of.
    pub(crate) fn table(&self, cat: &Catalog) -> Option<Oid> {
        match self {
            FieldUser::Check { table, .. } | FieldUser::Index { table, .. } => cat.table_q(table).map(|t| t.oid),
            FieldUser::Generated { table_oid, .. } => Some(*table_oid),
            FieldUser::Object(Node::Default((table, _))) => Some(*table),
            FieldUser::Object(Node::Policy(oid)) => cat.policies().find(|p| p.oid == *oid).map(|p| p.table),
            FieldUser::Object(Node::Rule(oid)) => cat.rule_by_oid(*oid).map(|r| r.table),
            FieldUser::Object(Node::Trigger(oid)) => cat.triggers().find(|t| t.oid == *oid).map(|t| t.table),
            FieldUser::Statistics { oid, .. } => cat.statistics().find(|s| s.oid == *oid).map(|s| s.table),
            FieldUser::Object(_) | FieldUser::Partitioned { .. } | FieldUser::DomainCheck { .. } => None,
        }
    }

    /// The table or domain the object is part of.
    pub(crate) fn owner(&self, cat: &Catalog) -> Option<QualName> {
        if let FieldUser::DomainCheck { domain, .. } = self {
            return Some(domain.clone());
        }
        cat.table_by_oid(self.table(cat)?).map(|t| t.qualified())
    }

    /// Whether the drop of `column` takes the object along without reporting it.
    pub(crate) fn goes_with(&self, cat: &Catalog, column: crate::column_drop::Column) -> bool {
        let (table, slot) = column;
        if self.table(cat) != Some(table) {
            return false;
        }
        let Some(t) = cat.table_by_oid(table) else { return false };
        let name = &t.columns[slot].name;
        match self {
            FieldUser::Check { oid, .. } => t.constraints.iter().any(|c| c.oid == *oid && crate::bind::ddl::constraint_uses(c, slot, name)),
            FieldUser::Index { oid, .. } => t.indexes.iter().any(|i| i.oid == *oid && crate::bind::ddl::index_uses(i, slot, name)),
            FieldUser::Statistics { oid, .. } => cat
                .statistics()
                .any(|s| s.oid == *oid && (s.columns.contains(&slot) || s.exprs.iter().any(|e| e.referenced_columns().contains(name)))),
            _ => false,
        }
    }

    /// The relation or domain that takes the object along when it is dropped.
    pub(crate) fn container(&self, cat: &Catalog) -> Option<QualName> {
        match self {
            FieldUser::Object(node) => node.relation(cat),
            FieldUser::Partitioned { table, .. } => Some(table.clone()),
            _ => self.owner(cat),
        }
    }

    pub(crate) fn exists(&self, cat: &Catalog) -> bool {
        match self {
            FieldUser::Object(node) => node.exists(cat),
            FieldUser::Check { table, oid, .. } => cat.table_q(table).is_some_and(|t| t.constraints.iter().any(|c| c.oid == *oid)),
            FieldUser::Index { oid, .. } => cat.index_by_oid(*oid).is_some(),
            FieldUser::Generated { table_oid, column, .. } => {
                cat.table_by_oid(*table_oid).is_some_and(|t| t.column_index(column).is_some())
            }
            FieldUser::Statistics { oid, .. } => cat.statistics_by_oid(*oid).is_some(),
            FieldUser::Partitioned { oid, .. } => cat.table_by_oid(*oid).is_some(),
            FieldUser::DomainCheck { domain, oid, .. } => cat
                .type_by_name(&domain.schema, &domain.name)
                .is_some_and(|t| matches!(&t.kind, TypeDefKind::Domain { checks, .. } if checks.iter().any(|c| c.oid == *oid))),
        }
    }

    /// Creation order, the order the dependencies were recorded in.
    pub(crate) fn order(&self) -> Oid {
        match self {
            FieldUser::Check { oid, .. }
            | FieldUser::Index { oid, .. }
            | FieldUser::Statistics { oid, .. }
            | FieldUser::Partitioned { oid, .. }
            | FieldUser::DomainCheck { oid, .. } => *oid,
            FieldUser::Object(node) => node.order().0,
            FieldUser::Generated { table_oid, .. } => *table_oid,
        }
    }
}

/// The view, materialized view, policy or rule `oid` is.
fn reader_node(cat: &Catalog, oid: Oid) -> Option<Node> {
    if cat.policies().any(|p| p.oid == oid) {
        return Some(Node::Policy(oid));
    }
    if cat.rule_by_oid(oid).is_some() {
        return Some(Node::Rule(oid));
    }
    match cat.relation_by_oid(oid)? {
        Relation::View(_) => Some(Node::View(oid)),
        Relation::Table(t) if t.matview.is_some() => Some(Node::MatView(oid)),
        _ => None,
    }
}

/// Gives fields of composite types (type, old name, new name) their new names where stored
/// expressions read them. The name alone does not say whose field it is, so each expression that has it is bound again.
struct Rename<'a> {
    catalog: &'a Catalog,
    fields: &'a [(Oid, String, String)],
    /// Whether to change also what reads them as a column of a function in FROM. It knows the number of the attribute
    /// ([`ir::ItemColumns`]), so a rename leaves it alone: this is to find what reads them.
    items: bool,
}

impl Rewriter for Rename<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        self.rewrite(stored, &[], bind);
    }

    fn body(&self, s: &mut ir::Statement, params: &[Type], bind: impl Fn(&Binder, &ir::Statement) -> SqlResult<()>) {
        self.rewrite(s, params, bind);
    }
}

impl Rename<'_> {
    /// Rewrites `stored`, which `bind` binds with parameters of the types `params`.
    fn rewrite<S: Stored>(&self, stored: &mut S, params: &[Type], bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let mut holds = false;
        let is_old = |name: &String| self.fields.iter().any(|(_, from, _)| from == name);
        stored.leaves(&mut |leaf| {
            holds |= match leaf {
                Leaf::Field(f) | Leaf::ColumnName(f) | Leaf::String(f) => is_old(f),
                Leaf::SetTarget(path) => path.iter().any(is_old),
                Leaf::FromFunction(_, _, Some(columns)) => self.items && self.fields.iter().any(|(ty, ..)| *ty == columns.ty),
                _ => false,
            }
        });
        if !holds {
            return;
        }
        let b = Binder::new(self.catalog, params);
        *b.field_reads.borrow_mut() = Some(HashMap::new());
        *b.attribute_uses.borrow_mut() = self.items.then(AttributeUses::default);
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b, stored));
        let reads = b.field_reads.take().unwrap_or_default();
        let of_items = b.attribute_uses.take().unwrap_or_default().of_items;
        let of_item = |ty: Oid, id: u32| {
            let is_field = |from: &String| crate::usertypes::composite_fields(ty).iter().any(|f| f.id == id && f.name == *from);
            of_items.contains(&(ty, id)) && self.fields.iter().any(|(t, from, _)| *t == ty && is_field(from))
        };
        // An output column named after the field keeps its name.
        let names = output_names(stored);
        let mut renamed = false;
        stored.leaves(&mut |leaf| {
            let mut rename = |f: &mut String| {
                let Some(read) = reads.get(&name_key(f)) else { return };
                if let Some((.., to)) = self.fields.iter().find(|(ty, from, _)| ty == read && from == f) {
                    to.clone_into(f);
                    renamed = true;
                }
            };
            match leaf {
                // A string: a field after a subscript of a SET target.
                Leaf::Field(f) | Leaf::ColumnName(f) | Leaf::String(f) => rename(f),
                Leaf::SetTarget(path) => path.iter_mut().for_each(rename),
                Leaf::FromFunction(_, _, Some(columns)) => {
                    let ty = columns.ty;
                    columns.attributes.retain(|(id, _)| !of_item(ty, *id));
                }
                _ => {}
            }
        });
        if renamed {
            keep_output_names(stored, &names);
        }
    }
}

/// The names the select-list items of `stored` without an alias get, in the order of its leaves.
pub(crate) fn output_names<S: Stored>(stored: &mut S) -> Vec<String> {
    let mut names = Vec::new();
    stored.leaves(&mut |leaf| {
        if let Leaf::Projection(items) = leaf {
            names.extend(items.iter().filter_map(|i| match i {
                SelectItem::Expr { expr, alias: None } => Some(output_name(expr)),
                _ => None,
            }));
        }
    });
    names
}

/// Gives the select-list items [`output_names`] listed an alias where their name is another now.
pub(crate) fn keep_output_names<S: Stored>(stored: &mut S, names: &[String]) {
    let mut names = names.iter();
    stored.leaves(&mut |leaf| {
        let Leaf::Projection(items) = leaf else { return };
        for i in items {
            if let SelectItem::Expr { expr, alias: alias @ None } = i
                && let Some(name) = names.next()
                && output_name(expr) != *name
            {
                *alias = Some(name.clone());
            }
        }
    });
}

/// The objects reading attribute `field` of composite type `ty`: those a rename would change. [`readers`] has
/// functions and domains too.
pub(crate) fn users(cat: &Catalog, ty: Oid, field: &str) -> Vec<FieldUser> {
    changed_objects(cat, read_by(cat, ty, field))
}

fn read_by(cat: &Catalog, ty: Oid, field: &str) -> Vec<Change> {
    stored_exprs::changes(cat, &Rename { catalog: cat, fields: &[(ty, field.to_owned(), String::new())], items: true })
}

/// Everything that reads attribute `field` of composite type `ty`.
pub(crate) fn readers(cat: &Catalog, ty: Oid, field: &str) -> Users {
    Users::of(cat, read_by(cat, ty, field))
}

/// The error of a change of the type of `column`, the attribute of that name of composite or row type `ty`, if a view,
/// rule, policy or SQL-standard body reads it as an attribute.
pub(crate) fn check_retyped(cat: &Catalog, ty: Oid, column: &str) -> SqlResult<()> {
    let found = readers(cat, ty, column);
    let used = |by: &str, user: String| {
        Err(SqlError::feature_not_supported(format!("cannot alter type of a column used {by}"))
            .with_detail(format!("{user} depends on column \"{column}\"")))
    };
    let shown = |oid: Oid| cat.relation_by_oid(oid).map(|r| crate::rules::describe_relation(cat, &r)).unwrap_or_default();
    for user in &found.users {
        let FieldUser::Object(node) = user else { continue };
        match node {
            Node::View(oid) | Node::MatView(oid) => return used("by a view or rule", format!("rule _RETURN on {}", shown(*oid))),
            Node::Rule(_) => return used("by a view or rule", user.describe(cat)),
            Node::Policy(_) => return used("in a policy definition", user.describe(cat)),
            _ => {}
        }
    }
    match found.functions.first().and_then(|f| cat.function_by_oid(*f)) {
        Some(f) if f.sql_body.is_some() => {
            used("by a function or procedure", format!("function {}", crate::functions::qualified_signature(cat, f)))
        }
        _ => Ok(()),
    }
}

/// The objects `changes` are to, the parts of tables and domains on their own, in creation order.
fn changed_objects(cat: &Catalog, changes: Vec<Change>) -> Vec<FieldUser> {
    let mut out = Vec::new();
    for change in changes {
        match change {
            Change::Table(old, new) => table_users(&old, &new, &mut out),
            Change::PartitionKey(t, _) => out.push(FieldUser::Partitioned { table: t.qualified(), oid: t.oid }),
            Change::View(v, _) => out.push(FieldUser::Object(Node::View(v.oid))),
            Change::Policy(p) => out.push(FieldUser::Object(Node::Policy(p.oid))),
            Change::Rule(r) => out.push(FieldUser::Object(Node::Rule(r.oid))),
            Change::Trigger(t) => out.push(FieldUser::Object(Node::Trigger(t.oid))),
            Change::Statistics(s) => out.push(FieldUser::Statistics { name: QualName::new(&s.schema, &s.name), oid: s.oid }),
            Change::Type(old, new) => {
                if let (TypeDefKind::Domain { checks: before, .. }, TypeDefKind::Domain { checks: after, .. }) = (&old.kind, &new.kind) {
                    let domain = || QualName::new(&old.schema, &old.name);
                    let changed = before.iter().zip(after).filter(|(b, a)| b != a);
                    out.extend(changed.map(|(c, _)| FieldUser::DomainCheck { domain: domain(), name: c.name.clone(), oid: c.oid }));
                }
            }
            Change::Function(_) => {}
        }
    }
    drop_parts_of_going(cat, &mut out);
    out.sort_by_key(FieldUser::order);
    out
}

/// Marks the calls of a function in stored expressions. The name alone does not say which overload a
/// call is of, so each expression that has it is bound again.
struct Calls<'a> {
    catalog: &'a Catalog,
    function: &'a FunctionDef,
}

impl Rewriter for Calls<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let mut holds = false;
        stored.leaves(&mut |leaf| holds |= matches!(leaf, Leaf::Function(name, ..) if name.base() == self.function.name));
        if !holds {
            return;
        }
        let b = Binder::new(self.catalog, &[]);
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b, stored));
        let names = b.function_names();
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, ..) = leaf
                && names.iter().any(|(n, oid)| *n == name.0 && *oid == self.function.oid)
            {
                name.0 = vec![String::new()];
            }
        });
    }
}

/// Collects what expressions need the attributes of composite types for.
struct Attributes<'a> {
    catalog: &'a Catalog,
    /// Whether an expression without a field can have a composite value.
    composites: bool,
    uses: RefCell<AttributeUses>,
}

impl Rewriter for Attributes<'_> {
    fn apply<S: Stored>(&self, stored: &mut S, bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        let mut may_use = self.composites;
        stored.leaves(&mut |leaf| {
            may_use |= matches!(leaf, Leaf::Field(_) | Leaf::SetTarget(_) | Leaf::Row(..) | Leaf::Type(_) | Leaf::FromFunction(..));
        });
        if may_use {
            self.collect(&[], |b| bind(b, stored));
        }
    }

    fn body(&self, s: &mut ir::Statement, params: &[Type], bind: impl Fn(&Binder, &ir::Statement) -> SqlResult<()>) {
        self.collect(params, |b| bind(b, s));
    }
}

impl Attributes<'_> {
    fn collect(&self, params: &[Type], bind: impl Fn(&Binder) -> SqlResult<()>) {
        let b = Binder::new(self.catalog, params);
        *b.attribute_uses.borrow_mut() = Some(AttributeUses::default());
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b));
        let found = b.attribute_uses.take().unwrap_or_default();
        let mut uses = self.uses.borrow_mut();
        uses.read.extend(found.read);
        uses.written.extend(found.written);
    }
}

/// What the definitions in `defs`, which are of `catalog`, need the attributes of composite and row types for.
pub(crate) fn attribute_uses(defs: &Catalog, catalog: &Catalog) -> AttributeUses {
    let composites = catalog.types().any(|t| matches!(t.kind, TypeDefKind::Composite { .. }));
    let found = Attributes { catalog, composites, uses: RefCell::default() };
    stored_exprs::changes_of(defs, catalog, &found);
    found.uses.into_inner()
}

/// What the stored expressions that use a function or an attribute belong to.
pub(crate) struct Users {
    pub users: Vec<FieldUser>,
    /// The domains whose default does.
    pub domains: Vec<Arc<TypeDef>>,
    /// The functions with an argument default, or for an attribute a SQL-standard body, that does.
    pub functions: Vec<Oid>,
}

impl Users {
    fn of(cat: &Catalog, changes: Vec<Change>) -> Users {
        let (mut domains, mut functions) = (Vec::new(), Vec::new());
        for change in &changes {
            match change {
                Change::Function(def) => functions.push(def.oid),
                Change::Type(old, new) => {
                    if let (TypeDefKind::Domain { default: before, .. }, TypeDefKind::Domain { default: after, .. }) =
                        (&old.kind, &new.kind)
                        && before != after
                    {
                        domains.push(Arc::clone(old));
                    }
                }
                _ => {}
            }
        }
        Users { users: changed_objects(cat, changes), domains, functions }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.users.is_empty() && self.domains.is_empty() && self.functions.is_empty()
    }
}

/// The objects whose stored expressions call `f` itself, not another function of its name. An
/// index goes with its constraint and with its parent's index.
pub(crate) fn callers(cat: &Catalog, f: &FunctionDef) -> Users {
    let mut found = Users::of(cat, stored_exprs::changes(cat, &Calls { catalog: cat, function: f }));
    found.users.retain(|u| match u {
        FieldUser::Index { table, name, oid } => {
            cat.index_parent(*oid).is_none() && !cat.table_q(table).is_some_and(|t| t.index_constraint(name).is_some())
        }
        _ => true,
    });
    found
}

/// The parts of tables and domains whose expressions `names` finds something in, with what it
/// returned: CHECK and exclusion constraints, indexes, generated columns, partition keys,
/// statistics, policies and domain constraints. A partition's index goes with its parent.
pub(crate) fn expression_users<T: Ord>(cat: &Catalog, names: impl Fn(&ir::Expr) -> Option<T>) -> Vec<(FieldUser, T)> {
    let mut out = Vec::new();
    for t in cat.tables() {
        let table = || t.qualified();
        for c in &t.constraints {
            let found = match &c.kind {
                ConstraintKind::Check { expr } => names(expr),
                ConstraintKind::Exclude { elements, predicate, .. } => {
                    elements.iter().map(|(e, _)| e).chain(predicate).filter_map(&names).min()
                }
                _ => None,
            };
            out.extend(found.map(|f| (FieldUser::Check { table: table(), name: c.name.clone(), oid: c.oid }, f)));
        }
        // The index of a constraint goes with it.
        for i in t.indexes.iter().filter(|i| t.index_constraint(&i.name).is_none() && cat.index_parent(i.oid).is_none()) {
            let found = i.exprs.iter().chain(&i.predicate).filter_map(&names).min();
            out.extend(found.map(|f| (FieldUser::Index { table: table(), name: i.name.clone(), oid: i.oid }, f)));
        }
        for (_, c) in t.live_columns() {
            let found = c.generated.as_ref().and_then(&names);
            out.extend(found.map(|f| (FieldUser::Generated { table: table(), column: c.name.clone(), table_oid: t.oid }, f)));
        }
        if let Some(key) = cat.partition_key(t.oid) {
            let exprs = key.parts.iter().filter_map(|p| if let PartitionKeyPart::Expr(e) = p { Some(e) } else { None });
            out.extend(exprs.filter_map(&names).min().map(|f| (FieldUser::Partitioned { table: table(), oid: t.oid }, f)));
        }
    }
    for s in cat.statistics() {
        let found = s.exprs.iter().filter_map(&names).min();
        out.extend(found.map(|f| (FieldUser::Statistics { name: QualName::new(&s.schema, &s.name), oid: s.oid }, f)));
    }
    for p in cat.policies() {
        let found = p.exprs().filter_map(|x| names(&x.expr)).min();
        out.extend(found.map(|f| (FieldUser::Object(Node::Policy(p.oid)), f)));
    }
    for t in cat.types() {
        let TypeDefKind::Domain { checks, .. } = &t.kind else { continue };
        for c in checks {
            let domain = QualName::new(&t.schema, &t.name);
            out.extend(names(&c.expr).map(|f| (FieldUser::DomainCheck { domain, name: c.name.clone(), oid: c.oid }, f)));
        }
    }
    out
}

/// Leaves out what goes with a table that is itself in `users` (partitioned by the attribute), its
/// partitions and their parts, and the rules on a view in it, which Postgres does not report either.
fn drop_parts_of_going(cat: &Catalog, users: &mut Vec<FieldUser>) {
    let mut going: Vec<Oid> = users
        .iter()
        .filter_map(|u| if let FieldUser::Partitioned { oid, .. } | FieldUser::Object(Node::View(oid)) = u { Some(*oid) } else { None })
        .collect();
    let mut partitions = Vec::new();
    let mut n = 0;
    while let Some(parent) = going.get(n).copied() {
        n += 1;
        for (t, _) in cat.partitions(parent) {
            partitions.push(t.oid);
            if !going.contains(&t.oid) {
                going.push(t.oid);
            }
        }
    }
    users.retain(|u| match u {
        FieldUser::Partitioned { oid, .. } => !partitions.contains(oid),
        _ => u.table(cat).is_none_or(|t| !going.contains(&t)),
    });
}

/// The parts of a table that differ between `old` and `new`.
fn table_users(old: &TableDef, new: &TableDef, out: &mut Vec<FieldUser>) {
    let table = || old.qualified();
    if old.matview != new.matview {
        out.push(FieldUser::Object(Node::MatView(old.oid)));
    }
    for (c, _) in old.constraints.iter().zip(&new.constraints).filter(|(b, a)| b != a) {
        out.push(FieldUser::Check { table: table(), name: c.name.clone(), oid: c.oid });
    }
    for (i, _) in old.indexes.iter().zip(&new.indexes).filter(|(b, a)| b != a) {
        out.push(FieldUser::Index { table: table(), name: i.name.clone(), oid: i.oid });
    }
    for (slot, (c, now)) in old.columns.iter().zip(&new.columns).enumerate() {
        if c.generated != now.generated {
            out.push(FieldUser::Generated { table: table(), column: c.name.clone(), table_oid: old.oid });
        }
        if c.default != now.default || c.own_default != now.own_default {
            out.push(FieldUser::Object(Node::Default((old.oid, slot))));
        }
    }
}

/// `DROP object_type IF EXISTS name CASCADE`.
fn drop_cascade(object_type: ir::ObjectType, name: QualName) -> ir::Drop {
    ir::Drop {
        concurrently: false,
        arrays: Vec::new(),
        object_type,
        names: vec![ir::ObjectName(vec![name.schema, name.name])],
        if_exists: true,
        cascade: true,
    }
}

/// Drops table `name` and what depends on it, whose descriptions `dropped` gets.
pub(crate) fn drop_table(
    txn: &mut Txn,
    name: QualName,
    oid: Oid,
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    crate::readers::drop_users(txn, oid, &[], dropped, env, state)?;
    crate::ddl::drop_objects(&drop_cascade(ir::ObjectType::Table, name), txn, env, state).map(drop)
}

/// The DETAIL lines for `users`, which depend on `on`. What reads several of them is listed with
/// the last.
pub(crate) fn lines(cat: &Catalog, users: &[FieldUser], on: &str) -> Vec<String> {
    let mut seen = Vec::new();
    let groups: Vec<_> = users.iter().rev().map(|u| u.lines(cat, on, &mut seen)).collect();
    groups.into_iter().rev().flatten().collect()
}

/// Adds the objects [`lines`] lists to `out`, as OID and column number.
pub(crate) fn listed_objects(cat: &Catalog, users: &[FieldUser], out: &mut Vec<(Oid, i32)>) {
    for u in users {
        match u {
            FieldUser::Object(node) => crate::column_drop::listed_with(cat, *node, &[], out),
            _ => out.push(u.object(cat)),
        }
        if let FieldUser::Partitioned { oid, .. } = u {
            crate::readers::listed_objects(cat, *oid, &[], out);
        }
    }
}

/// Drops `users`; returns the descriptions of what went, in the order of [`lines`].
pub(crate) fn drop_all(txn: &mut Txn, users: Vec<FieldUser>, env: &SessionEnv, state: &StatementState) -> SqlResult<Vec<String>> {
    let groups = users.into_iter().rev().map(|u| drop_user(txn, u, &[], env, state)).collect::<SqlResult<Vec<_>>>()?;
    Ok(groups.into_iter().rev().flatten().collect())
}

/// Drops one of the objects `users` found (`DROP ... CASCADE` of it); returns the descriptions
/// of what went: the object and its own dependents, those in `dropping` aside.
pub(crate) fn drop_user(
    txn: &mut Txn,
    user: FieldUser,
    dropping: &[QualName],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    let mut dropped = Vec::new();
    if !matches!(user, FieldUser::Object(_)) {
        dropped.push(user.describe(txn.catalog()));
    }
    match user {
        FieldUser::Check { table, name, .. } => {
            let action = ir::AlterTableAction::DropConstraint { name, if_exists: true, cascade: true };
            crate::ddl::drop_dependent(txn, &table, &action, env, state)?;
        }
        FieldUser::Generated { table, column, .. } => {
            dropped.extend(crate::column_drop::cascade(txn, &table, &column, &[], dropping, env, state)?);
            let action = ir::AlterTableAction::DropColumn { name: column, if_exists: true, cascade: true };
            crate::ddl::drop_dependent(txn, &table, &action, env, state)?;
        }
        FieldUser::Index { table, name, .. } => {
            crate::ddl::drop_objects(&drop_cascade(ir::ObjectType::Index, QualName::new(&table.schema, &name)), txn, env, state)?;
        }
        FieldUser::Object(node) => dropped.extend(crate::column_drop::drop_object(txn, node, dropping, env, state)?),
        FieldUser::Statistics { oid, .. } => {
            txn.catalog_mut().drop_statistics(oid);
        }
        FieldUser::Partitioned { table, oid } => drop_table(txn, table, oid, &mut dropped, env, state)?,
        FieldUser::DomainCheck { domain, oid, .. } => {
            if let Some(t) = txn.catalog().type_by_name(&domain.schema, &domain.name).cloned() {
                let mut t = (*t).clone();
                if let TypeDefKind::Domain { checks, .. } = &mut t.kind {
                    checks.retain(|c| c.oid != oid);
                }
                txn.catalog_mut().replace_type(&domain, t);
                txn.catalog_mut().drop_comments(oid);
            }
        }
    }
    Ok(dropped)
}

/// Keeps the expressions reading attribute `from` of composite type `ty` pointing at it
/// after the rename to `to` (Postgres stores attribute numbers).
pub(crate) fn rename(txn: &mut Txn, ty: Oid, from: &str, to: &str) {
    let catalog = txn.catalog().clone();
    let changes =
        stored_exprs::changes(&catalog, &Rename { catalog: &catalog, fields: &[(ty, from.to_owned(), to.to_owned())], items: false });
    stored_exprs::store(txn, changes);
}

/// The fields of a composite type, or of a table's row type, by the number a rename keeps.
type Numbered = Vec<(u64, String)>;

/// A field of a composite type or of a table's row type that got another name.
pub(crate) struct FieldRename {
    ty: Oid,
    number: u64,
    to: String,
}

fn numbered_attributes(kind: &TypeDefKind) -> Numbered {
    let TypeDefKind::Composite { fields, .. } = kind else { return Vec::new() };
    fields.iter().map(|f| (f.id.into(), f.name.clone())).collect()
}

fn numbered_columns(t: &TableDef) -> Numbered {
    t.live_columns().map(|(slot, c)| (slot as u64, c.name.clone())).collect()
}

/// The composite and row types whose fields differ, with those they have in `before` and in `now`. Every DDL
/// statement asks, so this looks only at what differs.
fn fields_unlike(before: &Catalog, now: &Catalog) -> Vec<(Oid, Numbered, Numbered)> {
    let types = before.types_unlike(now).filter_map(|b| Some((b, now.type_by_oid(b.oid)?))).filter(|(b, n)| b.kind != n.kind);
    let tables = before.tables_unlike(now).filter_map(|b| Some((b, now.table_by_oid(b.oid)?))).filter(|(b, n)| b.columns != n.columns);
    let types = types.map(|(b, n)| (b.oid, numbered_attributes(&b.kind), numbered_attributes(&n.kind)));
    let tables = tables.map(|(b, n)| (crate::catalog_views::rowtype_oid_of(b.oid), numbered_columns(b), numbered_columns(n)));
    types.chain(tables).collect()
}

/// The fields of composite and row types that have another name in `now` than in `before`.
pub(crate) fn fields_renamed(before: &Catalog, now: &Catalog) -> Vec<FieldRename> {
    let mut out = Vec::new();
    for (ty, had, has) in fields_unlike(before, now) {
        let renamed = has.into_iter().filter(|(number, to)| had.iter().any(|(n, from)| n == number && from != to));
        out.extend(renamed.map(|(number, to)| FieldRename { ty, number, to }));
    }
    out
}

/// Gives the fields their new names in `catalog`, all at once, in the types and tables that have them and in the
/// expressions that read them as fields. What reads a column of the table itself is left alone: the locks on the
/// table keep others from defining that meanwhile. None if a new name is another field's.
pub(crate) fn rename_fields(catalog: &mut Catalog, renamed: &[FieldRename]) -> Option<()> {
    let mut names: Vec<(Oid, String, String)> = Vec::new();
    for ty in renamed.iter().map(|r| r.ty).collect::<BTreeSet<Oid>>() {
        let fields = match (catalog.type_by_oid(ty), row_type_table(catalog, ty)) {
            (Some(def), _) => numbered_attributes(&def.kind),
            (None, Some(table)) => numbered_columns(table),
            (None, None) => continue,
        };
        let mut seen = BTreeSet::new();
        for (number, from) in &fields {
            let to = renamed.iter().find(|r| r.ty == ty && r.number == *number).map_or(from, |r| &r.to);
            if !seen.insert(to) {
                return None;
            }
            if from != to {
                names.push((ty, from.clone(), to.clone()));
            }
        }
    }
    if names.is_empty() {
        return Some(());
    }
    let _guard = crate::rebind::enter_types_of(catalog);
    let changes = stored_exprs::changes(catalog, &Rename { catalog, fields: &names, items: false });
    stored_exprs::store_in(catalog, changes);
    // Old names are unique in their type, so they tell the fields apart, also when names are swapped.
    let new_name = |ty: Oid, name: &mut String| {
        if let Some((.., to)) = names.iter().find(|(t, from, _)| *t == ty && from == name) {
            to.clone_into(name);
        }
    };
    for ty in names.iter().map(|(ty, ..)| *ty).collect::<BTreeSet<Oid>>() {
        if let Some(def) = catalog.type_by_oid(ty) {
            let mut def = TypeDef::clone(def);
            if let TypeDefKind::Composite { fields, .. } = &mut def.kind {
                fields.iter_mut().for_each(|f| new_name(ty, &mut f.name));
            }
            catalog.replace_type(&QualName::new(&def.schema, &def.name), def);
        } else if let Some(table) = row_type_table(catalog, ty) {
            let mut def = TableDef::clone(table);
            def.columns.iter_mut().filter(|c| !c.dropped).for_each(|c| new_name(ty, &mut c.name));
            catalog.replace_table(&def.qualified(), def);
        }
    }
    Some(())
}

/// The table whose row type `ty` is.
fn row_type_table(catalog: &Catalog, ty: Oid) -> Option<&Arc<TableDef>> {
    crate::catalog_views::rowtype_relid(ty).and_then(|(oid, _)| catalog.table_by_oid(oid))
}

/// [`fields_renamed`] with their old and new names, without those whose old or new name another field has in either.
fn renamed_fields(before: &Catalog, now: &Catalog) -> Vec<(Oid, String, String)> {
    let mut out = Vec::new();
    for (ty, had, has) in fields_unlike(before, now) {
        let named = |fields: &Numbered, name: &str| fields.iter().any(|(_, n)| n == name);
        for (number, from) in &had {
            let Some((_, to)) = has.iter().find(|(n, _)| n == number) else { continue };
            if from != to && !named(&has, from) && !named(&had, to) {
                out.push((ty, from.clone(), to.clone()));
            }
        }
    }
    out
}

/// `before` with the functions that read attributes `after` has renamed as the rename leaves them. None if it renamed none
/// that a function reads.
pub(crate) fn with_field_names_of(before: &Catalog, after: &Catalog) -> Option<Catalog> {
    let fields = renamed_fields(before, after);
    if fields.is_empty() {
        return None;
    }
    let mut changes = stored_exprs::changes(before, &Rename { catalog: before, fields: &fields, items: false });
    changes.retain(|c| matches!(c, Change::Function(_)));
    let mut out = before.clone();
    stored_exprs::store_in(&mut out, changes);
    Some(out)
}

/// Fits the row constructors stored as values of composite type `ty` to an attribute that was
/// added or dropped.
struct FitRows<'a> {
    catalog: &'a Catalog,
    ty: Oid,
    change: FieldChange,
}

impl FitRows<'_> {
    /// Fits `e`, a value converted to `ty`, when it is a row constructor of the type, and the
    /// ones among the fields of a row constructor of another type.
    fn fit(&self, e: &mut ir::Expr, ty: &Type) {
        if let ir::Expr::Row(items) = e {
            self.fit_items(items, ty);
        }
    }

    fn fit_items(&self, items: &mut Vec<ir::Expr>, ty: &Type) {
        // The type of a value of a domain, whatever number of domains there are.
        let Type::Composite(oid) = ty.base() else { return };
        if oid != self.ty {
            if let Some(TypeDefKind::Composite { fields, .. }) = self.catalog.type_by_oid(oid).map(|t| &t.kind) {
                items.iter_mut().zip(fields).for_each(|(e, f)| self.fit(e, &f.ty));
            }
            return;
        }
        match self.change {
            FieldChange::Append => items.push(added_field()),
            FieldChange::Remove(i) if i < items.len() => {
                items.remove(i);
            }
            FieldChange::Remove(_) => {}
        }
    }
}

impl Rewriter for FitRows<'_> {
    fn value(&self, stored: &mut ir::Expr, ty: &Type) {
        self.fit(stored, ty);
    }

    fn apply<S: Stored>(&self, stored: &mut S, _bind: impl Fn(&Binder, &S) -> SqlResult<()>) {
        stored.leaves(&mut |leaf| {
            let Leaf::Row(ty, items) = leaf else { return };
            // Stored type names have their schema.
            if ty.schema.is_some()
                && let Ok((ty, _)) = resolve_type_name(self.catalog, ty)
            {
                self.fit_items(items, &ty);
            }
        });
    }
}

/// The value of a field that a stored row constructor's type got later: `NULL::unknown`, which
/// PostgreSQL prints as a bare `NULL`.
fn added_field() -> ir::Expr {
    ir::Expr::Cast { expr: Box::new(ir::Expr::Literal(ir::Literal::Null)), ty: ir::TypeName::simple("unknown") }
}

pub(crate) fn is_added_field(e: &ir::Expr) -> bool {
    matches!(e, ir::Expr::Cast { expr, ty } if ty.name == "unknown" && **expr == ir::Expr::Literal(ir::Literal::Null))
}

/// After an attribute of composite type `ty` was added or dropped: fits the stored values of the
/// type to it, in tables and in expressions.
pub(crate) fn fit_values(txn: &mut Txn, ty: Oid, change: FieldChange) -> SqlResult<()> {
    crate::rowtype_deps::rewrite_stored(txn, ty, change)?;
    let catalog = txn.catalog().clone();
    let changes = stored_exprs::changes(&catalog, &FitRows { catalog: &catalog, ty, change });
    stored_exprs::store(txn, changes);
    Ok(())
}

/// Replaces every `(expr).*` in the select lists of `q`, a view's query being stored, with the
/// fields it stands for now, and notes what the columns of functions with a composite result are called, as Postgres does.
/// A row compared with a subquery loses its casts to a composite type ([`split_compared`]).
pub(crate) fn expand_stars(catalog: &Catalog, q: &mut ir::Query) {
    expand_stars_in(catalog, q, |q| Binder::new(catalog, &[]).function_items(q));
}

/// [`expand_stars`] in the query of a `CREATE TABLE AS`, which may read the transition tables of a trigger function.
pub(crate) fn expand_statement_stars(catalog: &Catalog, q: &mut ir::Query) {
    expand_stars_in(catalog, q, |q| {
        let b = Binder::new(catalog, &[]);
        b.function_items_in(q, &b.statement_ctx(&Level::new(Scope::default())))
    });
}

/// [`expand_stars`] in the subqueries of `e`, a policy's expression on a table with the columns of `scope`.
pub(crate) fn expand_policy_stars(catalog: &Catalog, scope: &Scope, e: &mut ir::Expr) {
    expand_stars_in(catalog, e, |e| {
        let b = Binder::new(catalog, &[]);
        *b.function_items.borrow_mut() = Some(FunctionItems::new());
        let level = Level::new(scope.clone());
        // The expression was analyzed before.
        let _ = b.bind_predicate(e, "POLICY", &Ctx::new(&level).with_clause(Clause::Policy));
        b.function_items.take().unwrap_or_default()
    });
}

/// [`expand_stars`] in the actions of a rule on `table`, and in their RETURNING lists.
pub(crate) fn expand_rule_stars(catalog: &Catalog, table: &TableDef, body: &mut RuleBody) {
    expand_stars_in(catalog, body, |body| {
        let keys = crate::rules::action_keys(&mut body.actions);
        let b = Binder::new(catalog, &[]);
        *b.function_items.borrow_mut() = Some(FunctionItems::new());
        // The rule was bound before.
        let _ = crate::rules::bind_body_noting(&b, table, body, &keys);
        b.function_items.take().unwrap_or_default()
    });
}

/// [`expand_stars`] in statement `s` of a SQL-standard function body, whose parameters have the types `params`.
pub(crate) fn expand_body_stars(catalog: &Catalog, s: &mut ir::Statement, params: &[Type]) {
    expand_stars_in(catalog, s, |s| {
        let b = Binder::new(catalog, params);
        *b.function_items.borrow_mut() = Some(FunctionItems::new());
        // The statement was analyzed before.
        let _ = crate::functions::bind_statement(&b, s, crate::bind::Purpose::Read);
        b.function_items.take().unwrap_or_default()
    });
}

/// Replaces `row`, which is cast to a composite type and compared with a subquery, with its `fields` under the casts
/// that they get from it: the stored query does not mention the type, as in PostgreSQL (`transformSubLink` keeps
/// the fields only). Two columns of a FROM item that share a name cannot be told apart, nor one
/// called `*` from the row: the row stays. An item `(expr).*` is replaced with the fields it stands for, from `notes`.
fn split_compared(catalog: &Catalog, row: &mut ir::Expr, fields: &[ScopeCol], notes: &FunctionItems) {
    let cast = |field: &ScopeCol| match field.ty {
        Type::Unknown => Some(None),
        _ => crate::usertypes::type_name_of(catalog, &field.ty).map(|ty| Some(ir::TypeName { of_field: Some(field.typmod), ..ty })),
    };
    let Some(casts) = fields.iter().map(cast).collect::<Option<Vec<_>>>() else { return };
    let names: BTreeSet<&str> = fields.iter().map(|f| f.name.as_str()).collect();
    let named = names.len() == fields.len() && !names.contains("*");
    let mut inner = &mut *row;
    while let ir::Expr::Cast { expr, .. } = inner {
        inner = expr;
    }
    let items = match inner {
        ir::Expr::Row(items) => {
            let Some(items) = expand_items(catalog, items, fields.len(), notes) else { return };
            items
        }
        ir::Expr::Column(parts) if named => {
            parts.retain(|p| p != "*");
            fields.iter().map(|f| ir::Expr::Column(parts.iter().chain([&f.name]).cloned().collect())).collect()
        }
        _ => return,
    };
    let field = |(item, ty): (ir::Expr, Option<ir::TypeName>)| match ty {
        Some(ty) => ir::Expr::Cast { expr: Box::new(item), ty },
        None => item,
    };
    *row = ir::Expr::Row(items.into_iter().zip(casts).map(field).collect());
}

/// Takes `items`, those of a row of `len` fields, with each `(expr).*` among them written out. None, and `items` as they
/// were, when the binder did not note what one stands for.
fn expand_items(catalog: &Catalog, items: &mut Vec<ir::Expr>, len: usize, notes: &FunctionItems) -> Option<Vec<ir::Expr>> {
    // The names of the fields of each item that is a star.
    let star = |item: &ir::Expr| match field_star(item) {
        Some(whole) => notes.get(&expr_key(whole)).map(|cols| Some(cols.iter().map(|c| c.name.clone()).collect::<Vec<_>>())),
        None => Some(None),
    };
    let stars = items.iter().map(star).collect::<Option<Vec<_>>>()?;
    if stars.iter().map(|s| s.as_ref().map_or(1, Vec::len)).sum::<usize>() != len {
        return None;
    }
    let mut out = Vec::with_capacity(len);
    for (mut item, names) in std::mem::take(items).into_iter().zip(stars) {
        match (&mut item, names) {
            (ir::Expr::Function(f), Some(names)) => {
                // Before it is copied: what the binder noted in it is known by its address.
                f.args.iter_mut().for_each(|whole| replace_stars(catalog, whole, notes));
                let whole = f.args.first()?;
                out.extend(names.into_iter().map(|field| ir::Expr::FieldAccess { expr: Box::new(whole.clone()), field }));
            }
            // Moved, not copied, for the same reason.
            _ => out.push(item),
        }
    }
    Some(out)
}

fn expand_stars_in<S: Stored>(catalog: &Catalog, stored: &mut S, fields: impl FnOnce(&mut S) -> FunctionItems) {
    let mut holds = false;
    stored.leaves(&mut |leaf| {
        holds |= match leaf {
            Leaf::Projection(items) => items.iter().any(|i| matches!(i, SelectItem::FieldStar(_))),
            Leaf::FromFunction(..) => true,
            Leaf::Compared(row) => matches!(row, ir::Expr::Cast { .. }),
            _ => false,
        }
    });
    if !holds {
        return;
    }
    let fields = fields(stored);
    replace_stars(catalog, stored, &fields);
}

/// The part of [`expand_stars_in`] that changes `stored`, of which the binder noted `fields`.
fn replace_stars<S: Stored>(catalog: &Catalog, stored: &mut S, fields: &FunctionItems) {
    // Before any star is replaced: the expression of one can have such a function too.
    stored.leaves(&mut |leaf| {
        if let Leaf::FromFunction(call, _, columns) = leaf {
            *columns = fields.get(&function_item_key(call)).and_then(|cols| crate::stored_names::of_function(cols));
        }
    });
    stored.leaves(&mut |leaf| {
        if let Leaf::Compared(row) = leaf
            && matches!(row, ir::Expr::Cast { .. })
            && let Some(cols) = fields.get(&expr_key(row))
        {
            split_compared(catalog, row, cols, fields);
        }
    });
    stored.leaves(&mut |leaf| {
        let Leaf::Projection(items) = leaf else { return };
        // The keys are the addresses of the expressions: look them up before any moves.
        let names: Vec<Option<Vec<String>>> = items
            .iter()
            .map(|i| match i {
                SelectItem::FieldStar(e) => fields.get(&expr_key(e)).map(|cols| cols.iter().map(|c| c.name.clone()).collect()),
                _ => None,
            })
            // The columns of a subquery can share a name, which then stands for none of them. Its star stays.
            .map(|names: Option<Vec<String>>| {
                names.filter(|names| names.iter().collect::<std::collections::HashSet<_>>().len() == names.len())
            })
            .collect();
        for (item, names) in std::mem::take(items).into_iter().zip(names) {
            match (item, names) {
                (SelectItem::FieldStar(e), Some(names)) => items.extend(names.into_iter().map(|field| {
                    let expr = ir::Expr::FieldAccess { expr: Box::new(e.clone()), field };
                    SelectItem::Expr { expr, alias: None }
                })),
                (item, _) => items.push(item),
            }
        }
    });
}
