//! Which extensions a DROP reaches. A member goes only with its extension, so a DROP that
//! cascades to one drops the whole extension: the dependency graph is walked the way Postgres'
//! `findDependentObjects` walks `pg_depend`, and reported as `reportDependentObjects` does.

use super::PLPGSQL_EXTENSION_OID;
use super::depend::{Addr, EVENT_TRIGGER_CLASS_OID, EXTENSION_CLASS_OID, REWRITE_CLASS_OID, TYPE_CLASS_OID, dependencies, describe_object};
use super::model::{
    ATTRDEF_CLASS_OID, CLASS_CLASS_OID, CONSTRAINT_CLASS_OID, Model, NAMESPACE_CLASS_OID, PROC_CLASS_OID, TRIGGER_CLASS_OID, attrdef_oid,
};

use crate::rls::POLICY_CLASS_OID;
use crate::session::SessionEnv;
use crate::statistics::STATISTIC_EXT_CLASS_OID;
use pgmem_catalog::{Catalog, ExtMemberClass, Oid};

/// An object a statement drops.
#[derive(Clone, Copy)]
pub(crate) enum DropTarget {
    Object(ExtMemberClass, Oid),
    /// A table's column, by position (from 0).
    Column(Oid, usize),
    Extension(Oid),
}

/// What a DROP that reaches an extension takes along.
pub(crate) struct DropPlan {
    /// The dropped object, when the statement names one.
    pub target: Option<String>,
    /// The other objects to report, each with the one it depends on.
    pub dependents: Vec<(String, String)>,
    /// The extensions dropped.
    pub extensions: Vec<String>,
}

const ORIGINAL: u8 = 1;
const NORMAL: u8 = 2;
/// Reached by an auto, internal or extension dependency: dropped without a report.
const SILENT: u8 = 4;
/// Reached from an object it owns.
const REVERSE: u8 = 8;
/// A column of a relation that is dropped as a whole.
const SUBOBJECT: u8 = 16;

struct Found {
    addr: Addr,
    flags: u8,
    dependee: Option<Addr>,
}

struct Walk {
    /// (dependent, referenced, deptype)
    edges: Vec<(Addr, Addr, char)>,
    stack: Vec<(Addr, u8)>,
    found: Vec<Found>,
    provided: Vec<(Addr, String)>,
}

fn same_object(a: Addr, b: Addr) -> bool {
    a.0 == b.0 && a.1 == b.1
}

/// Whether `entry` already covers `object` (the object itself or, for a column, its relation);
/// adds the flags to it.
fn covers(entry: Addr, entry_flags: &mut u8, object: Addr, flags: u8) -> bool {
    if !same_object(entry, object) {
        return false;
    }
    if entry.2 == object.2 {
        *entry_flags |= flags;
        return true;
    }
    if object.2 == 0 && flags != 0 {
        *entry_flags |= flags | SUBOBJECT;
    }
    entry.2 == 0
}

impl Walk {
    fn on_stack(&mut self, object: Addr, flags: u8, depth: usize) -> bool {
        self.stack[..depth].iter_mut().rev().any(|(a, f)| covers(*a, f, object, flags))
    }

    fn is_found(&mut self, object: Addr, flags: u8) -> bool {
        self.found.iter_mut().rev().any(|t| covers(t.addr, &mut t.flags, object, flags))
    }

    /// `findDependentObjects`; the first `depth` stack entries lead here. False when the
    /// statement names an object another one owns.
    fn visit(&mut self, object: Addr, flags: u8, depth: usize) -> bool {
        if self.on_stack(object, flags, depth) || self.is_found(object, flags) {
            return true;
        }
        let here = |a: Addr| same_object(a, object) && (object.2 == 0 || a.2 == object.2);
        // A column of a partition key is owned by its table.
        let owners: Vec<Addr> = self
            .edges
            .iter()
            .filter(|(from, to, ty)| here(*from) && (object.2 != 0 || !same_object(*to, object)) && matches!(ty, 'i' | 'e'))
            .map(|(_, to, _)| *to)
            .collect();
        for owner in owners {
            if depth == 0 {
                return false;
            }
            if self.on_stack(owner, 0, depth) {
                continue;
            }
            // The owner is dropped instead, and this object with it.
            let ok = self.visit(owner, REVERSE, depth);
            self.is_found(object, flags);
            return ok;
        }
        let mut dependents: Vec<(Addr, u8)> = self
            .edges
            .iter()
            .filter(|(from, to, _)| here(*to) && !same_object(*from, object))
            .map(|(from, _, ty)| (*from, if *ty == 'n' { NORMAL } else { SILENT }))
            .collect();
        // Newer objects first. An extension's own types, whose OIDs are fixed, are its oldest.
        let age = |a: Addr| if self.provided.iter().any(|(p, _)| *p == a) { 0 } else { a.1 };
        dependents.sort_by_key(|(a, _)| (std::cmp::Reverse(age(*a)), a.0, a.2));
        self.stack.truncate(depth);
        self.stack.push((object, flags));
        for (dependent, how) in dependents {
            if !self.visit(dependent, how, depth + 1) {
                return false;
            }
            self.stack.truncate(depth + 1);
        }
        let flags = self.stack[depth].1;
        let dependee = depth.checked_sub(1).map(|i| self.stack[i].0);
        self.found.push(Found { addr: object, flags, dependee });
        true
    }
}

/// The types (and their array types) the installed extensions provide, as messages name them.
fn provided_types(catalog: &Catalog) -> Vec<(Addr, String)> {
    let types = catalog.extensions().flat_map(|e| crate::extensions::extension_types(&e.name));
    types
        .flat_map(|t| [t.clone(), pgmem_types::Type::array_of(t.clone())])
        .map(|t| (Addr(TYPE_CLASS_OID, t.oid(), 0), format!("type {}", t.name())))
        .collect()
}

/// `pg_depend` with extension membership and the columns of the types an extension provides.
fn edges(m: &Model) -> Vec<(Addr, Addr, char)> {
    let mut edges = dependencies(m);
    // plpgsql is not in the catalog and cannot be dropped, so neither can it be reached.
    for member in m.catalog.extension_members().iter().filter(|x| x.ext != PLPGSQL_EXTENSION_OID) {
        edges.push((object(member.class, member.oid), Addr(EXTENSION_CLASS_OID, member.ext, 0), 'e'));
    }
    for e in m.catalog.extensions() {
        for ty in crate::extensions::extension_types(&e.name) {
            let element = Addr(TYPE_CLASS_OID, ty.oid(), 0);
            let array = Addr(TYPE_CLASS_OID, pgmem_types::Type::array_of(ty.clone()).oid(), 0);
            edges.push((element, Addr(EXTENSION_CLASS_OID, e.oid, 0), 'e'));
            edges.push((array, element, 'i'));
            for t in m.tables() {
                for (slot, c) in t.live_columns() {
                    let used = if c.ty == *ty { element } else { array };
                    if c.ty == *ty || c.ty.element() == Some(ty) {
                        // A materialized view goes as a whole: its query uses the type.
                        let user = if t.matview.is_some() { object(ExtMemberClass::Relation, t.oid) } else { column(t.oid, slot) };
                        edges.push((user, used, 'n'));
                    }
                }
            }
        }
    }
    edges
}

fn object(class: ExtMemberClass, oid: Oid) -> Addr {
    let class = match class {
        ExtMemberClass::Relation => CLASS_CLASS_OID,
        ExtMemberClass::Function => PROC_CLASS_OID,
        ExtMemberClass::Type => TYPE_CLASS_OID,
        ExtMemberClass::Schema => NAMESPACE_CLASS_OID,
    };
    Addr(class, oid, 0)
}

fn column(rel: Oid, slot: usize) -> Addr {
    Addr(CLASS_CLASS_OID, rel, i32::try_from(slot + 1).unwrap_or(0))
}

impl Walk {
    fn new(m: &Model) -> Self {
        Self { edges: edges(m), stack: Vec::new(), found: Vec::new(), provided: provided_types(m.catalog) }
    }

    fn describe(&self, m: &Model, a: Addr) -> String {
        match self.provided.iter().find(|(p, _)| *p == a) {
            Some((_, name)) => name.clone(),
            None => describe_object(m, a.0, a.1, a.2).unwrap_or_default(),
        }
    }

    /// What `reportDependentObjects` lists, in its order.
    fn reported(&self) -> impl Iterator<Item = &Found> {
        self.found.iter().rev().filter(|f| f.flags & (ORIGINAL | SUBOBJECT | SILENT) == 0)
    }
}

/// What dropping an extension takes along.
pub(crate) struct ExtensionUsers {
    /// Relations, or one column of them (by position, from 0), dependents first.
    pub relations: Vec<(Oid, Option<usize>)>,
    /// Column defaults: the table and the column's position (from 0).
    pub defaults: Vec<(Oid, usize)>,
    /// Constraints of tables and domains.
    pub constraints: Vec<Oid>,
    pub functions: Vec<Oid>,
    pub types: Vec<Oid>,
    pub triggers: Vec<Oid>,
    pub policies: Vec<Oid>,
    pub statistics: Vec<Oid>,
    /// Rules of `CREATE RULE`, and those of views, which go with their view.
    pub rules: Vec<Oid>,
    pub event_triggers: Vec<Oid>,
    /// The objects the cascade notice reports.
    pub reported: Vec<String>,
}

pub(crate) fn extension_users(catalog: &Catalog, env: &SessionEnv, ext: Oid) -> ExtensionUsers {
    let m = Model::new(catalog, env);
    let mut walk = Walk::new(&m);
    walk.visit(Addr(EXTENSION_CLASS_OID, ext, 0), ORIGINAL, 0);
    let relations = walk
        .found
        .iter()
        .filter(|f| f.addr.0 == CLASS_CLASS_OID && f.flags & SUBOBJECT == 0)
        .map(|f| (f.addr.1, usize::try_from(f.addr.2).ok().and_then(|a| a.checked_sub(1))))
        .collect();
    let of_class = |class: Oid| -> Vec<Oid> { walk.found.iter().filter(|f| f.addr.0 == class).map(|f| f.addr.1).collect() };
    let attrdefs = of_class(ATTRDEF_CLASS_OID);
    let defaults = m
        .tables()
        .into_iter()
        .flat_map(|t| t.live_columns().map(|(slot, _)| (t.oid, slot)))
        .filter(|(table, slot)| attrdefs.contains(&attrdef_oid(*table, slot + 1)))
        .collect();
    ExtensionUsers {
        relations,
        defaults,
        constraints: of_class(CONSTRAINT_CLASS_OID),
        functions: of_class(PROC_CLASS_OID),
        types: of_class(TYPE_CLASS_OID),
        triggers: of_class(TRIGGER_CLASS_OID),
        policies: of_class(POLICY_CLASS_OID),
        statistics: of_class(STATISTIC_EXT_CLASS_OID),
        rules: of_class(REWRITE_CLASS_OID),
        event_triggers: of_class(EVENT_TRIGGER_CLASS_OID),
        reported: walk.reported().map(|f| walk.describe(&m, f.addr)).collect(),
    }
}

/// What dropping `targets` takes along, when that includes an extension they do not name.
pub(crate) fn extensions_reached(catalog: &Catalog, env: &SessionEnv, targets: &[DropTarget]) -> Option<DropPlan> {
    let m = Model::new(catalog, env);
    let mut walk = Walk::new(&m);
    let targets: Vec<Addr> = targets
        .iter()
        .map(|t| match *t {
            DropTarget::Object(class, oid) => object(class, oid),
            DropTarget::Column(rel, slot) => column(rel, slot),
            DropTarget::Extension(oid) => Addr(EXTENSION_CLASS_OID, oid, 0),
        })
        .collect();
    for t in &targets {
        if !walk.visit(*t, ORIGINAL, 0) {
            return None;
        }
    }
    let describe = |a: Addr| walk.describe(&m, a);
    let reached = |f: &&Found| f.addr.0 == EXTENSION_CLASS_OID && f.flags & ORIGINAL == 0;
    let extensions: Vec<String> = walk
        .found
        .iter()
        .filter(reached)
        .filter_map(|f| catalog.extensions().find(|e| e.oid == f.addr.1).map(|e| e.name.clone()))
        .collect();
    if extensions.is_empty() {
        return None;
    }
    let dependents = walk.reported().map(|f| (describe(f.addr), f.dependee.map(describe).unwrap_or_default())).collect();
    let target = if let [t] = targets[..] { Some(describe(t)) } else { None };
    Some(DropPlan { target, dependents, extensions })
}
