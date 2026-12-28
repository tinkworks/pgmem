//! What goes with a relation that goes with a type or an extension (`relation_drop` has a `DROP` of the relation
//! itself): the users of a type or of a relation's row type,
//! inheritance children, and the views and row-level security policies that read a relation,
//! with what depends on those in turn. `DROP` lists them in the order Postgres does
//! (`findDependentObjects`): it visits the dependents from the newest (highest OID) to the oldest,
//! adds each after its own dependents, and reports the list backwards. So each is listed after
//! everything it depends on, with the last of those that lists it.

use crate::catalog_views::rowtype_oid_of;
use crate::ddl::display_name;
use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid, PolicyDef, QualName, Relation, RuleDef, SequenceDef, TableDef, ViewDef};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::sync::Arc;

pub(crate) enum Reader {
    View(Arc<ViewDef>),
    Policy(Arc<PolicyDef>),
    /// A rule on another relation.
    Rule(Arc<RuleDef>),
    /// An inheritance child.
    Child(Arc<TableDef>),
    /// A sequence a column owns. It goes with its table unreported, but its readers are listed.
    Sequence(Arc<SequenceDef>),
}

impl Reader {
    fn oid(&self) -> Oid {
        match self {
            Reader::View(v) => v.oid,
            Reader::Policy(p) => p.oid,
            Reader::Rule(r) => r.oid,
            Reader::Child(t) => t.oid,
            Reader::Sequence(s) => s.oid,
        }
    }

    fn describe(&self, cat: &Catalog) -> String {
        match self {
            Reader::View(v) => format!("view {}", display_name(cat, &QualName::new(&v.schema, &v.name))),
            Reader::Policy(p) => crate::rls::describe(cat, p),
            Reader::Rule(r) => crate::rules::describe(cat, r),
            Reader::Child(t) => format!("table {}", display_name(cat, &t.qualified())),
            Reader::Sequence(s) => format!("sequence {}", display_name(cat, &QualName::new(&s.schema, &s.name))),
        }
    }

    /// The name of a view, child table or sequence.
    fn relation(&self) -> Option<QualName> {
        match self {
            Reader::View(v) => Some(QualName::new(&v.schema, &v.name)),
            Reader::Child(t) => Some(t.qualified()),
            Reader::Sequence(s) => Some(QualName::new(&s.schema, &s.name)),
            Reader::Policy(_) | Reader::Rule(_) => None,
        }
    }

    /// Whether an earlier drop has not taken it along.
    fn exists(&self, cat: &Catalog) -> bool {
        match self {
            Reader::View(v) => cat.views().any(|x| x.oid == v.oid),
            Reader::Policy(p) => cat.policies().any(|x| x.oid == p.oid),
            Reader::Rule(r) => cat.rule_by_oid(r.oid).is_some(),
            Reader::Child(t) => cat.table_by_oid(t.oid).is_some(),
            Reader::Sequence(s) => cat.sequence(&s.schema, &s.name).is_some(),
        }
    }
}

/// Readers with the description of what each reads.
pub(crate) type Readers = Vec<(Reader, String)>;

/// The readers of `rel` (described as `on`), directly or through others. Those in `dropping`
/// (relations and types dropped by the same statement) and the policies on them are left out.
fn of_relation(cat: &Catalog, rel: &Relation, on: &str, dropping: &[QualName]) -> Readers {
    let mut out = of_relations(cat, &[(rel.oid(), on.to_owned())], dropping);
    let mut gone = Vec::new();
    if let Relation::Table(t) = rel {
        // Its partitions go with it.
        gone.extend(cat.partition_descendants(t.oid).iter().map(|p| p.oid));
    }
    // A policy on a table that goes too is part of it.
    gone.extend(out.iter().filter_map(|(r, _)| if let Reader::Child(t) = r { Some(t.oid) } else { None }));
    out.retain(|(r, _)| {
        !matches!(r, Reader::Policy(p) if gone.contains(&p.table)) && !matches!(r, Reader::Rule(r) if gone.contains(&r.table))
    });
    out
}

/// The readers of the relations `roots`, each an OID and its description.
pub(crate) fn of_relations(cat: &Catalog, roots: &[(Oid, String)], dropping: &[QualName]) -> Readers {
    let mut out = Vec::new();
    for (oid, on) in roots.iter().rev() {
        collect(cat, *oid, on, dropping, &mut out);
    }
    reported(out)
}

/// The readers [`add`] found, in the order they are reported.
fn reported(mut found: Readers) -> Readers {
    // A rule on a view that goes too is part of it.
    let going: Vec<Oid> = found.iter().filter(|(r, _)| matches!(r, Reader::View(_) | Reader::Child(_))).map(|(r, _)| r.oid()).collect();
    found.retain(|(r, _)| !matches!(r, Reader::Sequence(_)) && !matches!(r, Reader::Rule(r) if going.contains(&r.table)));
    found.reverse();
    found
}

/// `readers` without those in `seen`, which gets the rest.
pub(crate) fn unseen(mut readers: Readers, seen: &mut Vec<Oid>) -> Readers {
    readers.retain(|(r, _)| !seen.contains(&r.oid()));
    seen.extend(readers.iter().map(|(r, _)| r.oid()));
    readers
}

/// Adds the readers of relation `oid` that `out` does not have yet, last reported first.
fn collect(cat: &Catalog, oid: Oid, on: &str, dropping: &[QualName], out: &mut Readers) {
    let views = crate::deps::dependent_views(cat, oid).into_iter().map(Reader::View);
    let policies = cat.policies_reading(oid).into_iter().map(Reader::Policy);
    let rules = cat.rules_reading(oid).into_iter().map(Reader::Rule);
    let children = cat.inherit_children(oid).into_iter().filter_map(|c| cat.table_by_oid(c).cloned()).map(Reader::Child);
    let sequences = cat.table_by_oid(oid).into_iter().flat_map(|t| cat.owned_sequences(t)).cloned().map(Reader::Sequence);
    add(cat, views.chain(policies).chain(rules).chain(children).chain(sequences).collect(), on, dropping, out);
}

fn add(cat: &Catalog, mut direct: Vec<Reader>, on: &str, dropping: &[QualName], out: &mut Readers) {
    direct.sort_by_key(|r| std::cmp::Reverse(r.oid()));
    for r in direct {
        let name = match &r {
            Reader::Policy(p) => cat.table_by_oid(p.table).map(|t| t.qualified()),
            Reader::Rule(r) => cat.relation_by_oid(r.table).map(|t| QualName::new(t.schema(), t.name())),
            _ => r.relation(),
        };
        if name.is_some_and(|n| dropping.contains(&n)) || out.iter().any(|(seen, _)| seen.oid() == r.oid()) {
            continue;
        }
        if r.relation().is_some() {
            collect(cat, r.oid(), &r.describe(cat), dropping, out);
        }
        out.push((r, on.to_owned()));
    }
}

/// The DETAIL lines of a refused `DROP`.
pub(crate) fn lines(cat: &Catalog, readers: &Readers, dropping: &[QualName]) -> Vec<String> {
    // Each is listed once, wherever else it is reached.
    let listed: Vec<QualName> = dropping.iter().cloned().chain(readers.iter().filter_map(|(r, _)| r.relation())).collect();
    let mut lines = Vec::new();
    for (r, on) in readers {
        lines.push(format!("{} depends on {on}", r.describe(cat)));
        if let Some(name) = r.relation() {
            lines.extend(crate::rowtype_deps::drop_lines(cat, r.oid(), &name.name, &listed));
        }
    }
    lines
}

/// Drops the readers (`CASCADE`), the users of their row types included; `dropped` collects
/// what the notice lists.
pub(crate) fn drop_all(
    txn: &mut Txn,
    readers: &Readers,
    dropping: &[QualName],
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    for (r, _) in readers {
        if !r.exists(txn.catalog()) {
            continue;
        }
        dropped.push(r.describe(txn.catalog()));
        if let Some(name) = r.relation().filter(|_| !matches!(r, Reader::Sequence(_))) {
            // The users of its row type, which it can be itself. They are named with the type.
            let going: Vec<QualName> = dropping.iter().cloned().chain([name]).collect();
            crate::typeddl::drop_dependents(txn, rowtype_oid_of(r.oid()), &going, dropped, env, state)?;
        }
        match r {
            Reader::View(v) => {
                txn.catalog_mut().drop_view(&QualName::new(&v.schema, &v.name));
            }
            Reader::Child(t) => {
                txn.catalog_mut().drop_table(&t.qualified());
            }
            Reader::Policy(p) => {
                txn.catalog_mut().drop_policy(p.oid);
            }
            Reader::Rule(r) => {
                txn.catalog_mut().drop_rule(r.oid);
            }
            Reader::Sequence(_) => {}
        }
    }
    Ok(())
}

/// How messages name a relation (`materialized view m`).
pub(crate) fn describe_relation(cat: &Catalog, rel: &Relation) -> String {
    let kind = match rel {
        Relation::Table(t) if t.matview.is_some() => "materialized view",
        other => other.kind_name(),
    };
    format!("{kind} {}", display_name(cat, &QualName::new(rel.schema(), rel.name())))
}

/// The partitions of table `oid`, which go with it, by age.
pub(crate) fn partitions(cat: &Catalog, oid: Oid) -> Vec<Arc<TableDef>> {
    let mut out: Vec<Arc<TableDef>> = cat.partition_descendants(oid).into_iter().collect();
    out.sort_by_key(|p| p.oid);
    out
}

/// The DETAIL lines for what depends on the relation, type or extension `oid`, those in `dropping`
/// aside.
pub(crate) fn user_lines(cat: &Catalog, oid: Oid, dropping: &[QualName]) -> Vec<String> {
    more_user_lines(cat, oid, dropping, &mut Vec::new())
}

/// [`user_lines`] without the readers in `seen`, which gets those listed here.
pub(crate) fn more_user_lines(cat: &Catalog, oid: Oid, dropping: &[QualName], seen: &mut Vec<Oid>) -> Vec<String> {
    if let Some(rel) = cat.relation_by_oid(oid) {
        let readers = unseen(of_relation(cat, &rel, &describe_relation(cat, &rel), dropping), seen);
        // A child's columns go with the child, and each reader is listed once, below.
        let partitions = partitions(cat, oid);
        let names = readers.iter().filter_map(|(r, _)| r.relation()).chain(partitions.iter().map(|p| p.qualified()));
        let going: Vec<QualName> = dropping.iter().cloned().chain(names).collect();
        let mut out = crate::rowtype_deps::drop_lines(cat, oid, rel.name(), &going);
        partitions.iter().for_each(|p| out.extend(crate::rowtype_deps::drop_lines(cat, p.oid, &p.name, &going)));
        if !partitions.is_empty() {
            crate::ddl::keep_last_lines(&mut out);
        }
        out.extend(lines(cat, &readers, dropping));
        return out;
    }
    let mut out = Vec::new();
    let types = crate::extensions::types_of(cat, oid);
    if !types.is_empty() {
        let relation = |oid: &Oid| cat.relation_by_oid(*oid).map(|r| QualName::new(r.schema(), r.name()));
        let going: Vec<QualName> = dropping.iter().cloned().chain(seen.iter().filter_map(relation)).collect();
        crate::typeddl::with_extension(oid, || {
            for ty in types {
                crate::typeddl::dependent_lines(cat, ty.oid(), &ty.name(), &going, &mut out);
            }
        });
        // A function can use several types that go, but is listed once, and so is what calls it.
        let mut listed = std::collections::HashSet::new();
        out.retain(|line| listed.insert(line.split(" depends on ").next().unwrap_or_default().to_owned()));
    }
    if let Some(t) = cat.type_by_oid(oid).filter(|t| t.oid == oid) {
        crate::typeddl::dependent_lines(cat, oid, &crate::typeddl::display(oid, &t.name), dropping, &mut out);
    }
    out
}

/// Adds the objects [`user_lines`] lists for relation `oid` to `out`, as OID and column number.
pub(crate) fn listed_objects(cat: &Catalog, oid: Oid, dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    let Some(rel) = cat.relation_by_oid(oid) else { return };
    let mut rowtypes = vec![rowtype_oid_of(oid)];
    rowtypes.extend(partitions(cat, oid).iter().map(|p| rowtype_oid_of(p.oid)));
    for (r, _) in of_relation(cat, &rel, "", dropping) {
        if !out.contains(&(r.oid(), 0)) {
            out.push((r.oid(), 0));
            rowtypes.extend(r.relation().map(|_| rowtype_oid_of(r.oid())));
        }
    }
    for ty in rowtypes {
        crate::typeddl::listed_objects(cat, ty, dropping, out);
    }
}

/// Drops what [`user_lines`] lists for `oid` (`CASCADE`), not the object itself.
pub(crate) fn drop_users(
    txn: &mut Txn,
    oid: Oid,
    dropping: &[QualName],
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let Some(rel) = txn.catalog().relation_by_oid(oid) else {
        return crate::typeddl::drop_dependents(txn, oid, dropping, dropped, env, state);
    };
    let readers = of_relation(txn.catalog(), &rel, "", dropping);
    // Each reader goes below, a child with its columns.
    let partitions = partitions(txn.catalog(), oid);
    let names = readers.iter().filter_map(|(r, _)| r.relation()).chain(partitions.iter().map(|p| p.qualified()));
    let going: Vec<QualName> = dropping.iter().cloned().chain(names).collect();
    // What uses several of the row types goes with the newest, and is reported last.
    let mut groups = Vec::new();
    for relation in partitions.iter().rev().map(|p| p.oid).chain([oid]) {
        let mut group = Vec::new();
        crate::typeddl::drop_dependents(txn, rowtype_oid_of(relation), &going, &mut group, env, state)?;
        groups.push(group);
    }
    dropped.extend(groups.into_iter().rev().flatten());
    drop_all(txn, &readers, dropping, dropped, env, state)
}
