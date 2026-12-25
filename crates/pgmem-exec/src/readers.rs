//! What goes with an object when it is dropped: the users of a type or of a relation's row type,
//! inheritance children, and the views and row-level security policies that read a relation,
//! with what depends on those in turn. `DROP` lists them in the order Postgres does
//! (`findDependentObjects`): by OID, each followed by its own dependents.

use crate::catalog_views::rowtype_oid_of;
use crate::ddl::display_name;
use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid, PolicyDef, QualName, Relation, TableDef, ViewDef};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::sync::Arc;

pub(crate) enum Reader {
    View(Arc<ViewDef>),
    Policy(Arc<PolicyDef>),
    /// An inheritance child.
    Child(Arc<TableDef>),
}

impl Reader {
    fn oid(&self) -> Oid {
        match self {
            Reader::View(v) => v.oid,
            Reader::Policy(p) => p.oid,
            Reader::Child(t) => t.oid,
        }
    }

    fn describe(&self, cat: &Catalog) -> String {
        match self {
            Reader::View(v) => format!("view {}", display_name(cat, &QualName::new(&v.schema, &v.name))),
            Reader::Policy(p) => {
                let table = cat.table_by_oid(p.table).map_or_else(|| "?".to_owned(), |t| display_name(cat, &t.qualified()));
                format!("policy {} on table {table}", p.name)
            }
            Reader::Child(t) => format!("table {}", display_name(cat, &t.qualified())),
        }
    }

    /// The name of a view or child table.
    fn relation(&self) -> Option<QualName> {
        match self {
            Reader::View(v) => Some(QualName::new(&v.schema, &v.name)),
            Reader::Child(t) => Some(t.qualified()),
            Reader::Policy(_) => None,
        }
    }

    /// Whether an earlier drop has not taken it along.
    fn exists(&self, cat: &Catalog) -> bool {
        match self {
            Reader::View(v) => cat.views().any(|x| x.oid == v.oid),
            Reader::Policy(p) => cat.policies().any(|x| x.oid == p.oid),
            Reader::Child(t) => cat.table_by_oid(t.oid).is_some(),
        }
    }
}

/// Readers with the description of what each reads.
pub(crate) type Readers = Vec<(Reader, String)>;

/// The readers of `rel` (described as `on`), directly or through others. Those in `dropping`
/// (relations and types dropped by the same statement) and the policies on them are left out.
fn of_relation(cat: &Catalog, rel: &Relation, on: &str, dropping: &[QualName]) -> Readers {
    let mut out = Vec::new();
    collect(cat, rel.oid(), on, dropping, &mut out);
    let mut gone = Vec::new();
    if let Relation::Table(t) = rel {
        // The sequences its columns own go with it, and so do its partitions.
        for s in cat.owned_sequences(t) {
            let on = format!("sequence {}", display_name(cat, &QualName::new(&s.schema, &s.name)));
            collect(cat, s.oid, &on, dropping, &mut out);
        }
        gone.extend(cat.partition_descendants(t.oid).iter().map(|p| p.oid));
    }
    // A policy on a table that goes too is part of it.
    gone.extend(out.iter().filter_map(|(r, _)| if let Reader::Child(t) = r { Some(t.oid) } else { None }));
    out.retain(|(r, _)| !matches!(r, Reader::Policy(p) if gone.contains(&p.table)));
    out
}

/// The views reading column `column` of table `table`, with their own readers.
pub(crate) fn of_column(cat: &Catalog, table: &TableDef, column: &str, dropping: &[QualName]) -> Readers {
    let on = format!("column {column} of table {}", display_name(cat, &table.qualified()));
    let mut out = Vec::new();
    let mut views = crate::deps::views_using_column(cat, table.oid, column);
    views.sort_by_key(|v| v.oid);
    add(cat, views.into_iter().map(Reader::View).collect(), &on, dropping, &mut out);
    out
}

/// View `oid`, which reads `on`, with its own readers.
pub(crate) fn of_view(cat: &Catalog, oid: Oid, on: &str) -> Readers {
    let mut out = Vec::new();
    add(cat, cat.views().filter(|v| v.oid == oid).cloned().map(Reader::View).collect(), on, &[], &mut out);
    out
}

/// Adds the readers of relation `oid` that `out` does not have yet.
pub(crate) fn collect(cat: &Catalog, oid: Oid, on: &str, dropping: &[QualName], out: &mut Readers) {
    let views = crate::deps::dependent_views(cat, oid).into_iter().map(Reader::View);
    let policies = cat.policies_reading(oid).into_iter().map(Reader::Policy);
    let children = cat.inherit_children(oid).into_iter().filter_map(|c| cat.table_by_oid(c).cloned()).map(Reader::Child);
    let mut direct: Vec<Reader> = views.chain(policies).chain(children).collect();
    direct.sort_by_key(Reader::oid);
    add(cat, direct, on, dropping, out);
}

fn add(cat: &Catalog, direct: Vec<Reader>, on: &str, dropping: &[QualName], out: &mut Readers) {
    for r in direct {
        let name = match &r {
            Reader::Policy(p) => cat.table_by_oid(p.table).map(|t| t.qualified()),
            _ => r.relation(),
        };
        if name.is_some_and(|n| dropping.contains(&n)) || out.iter().any(|(seen, _)| seen.oid() == r.oid()) {
            continue;
        }
        let below = r.relation().map(|_| (r.oid(), r.describe(cat)));
        out.push((r, on.to_owned()));
        if let Some((oid, shown)) = below {
            collect(cat, oid, &shown, dropping, out);
        }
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
        // Before the users of its row type, which it may read itself.
        match r {
            Reader::View(v) => {
                txn.catalog_mut().drop_view(&QualName::new(&v.schema, &v.name));
            }
            Reader::Child(t) => {
                txn.catalog_mut().drop_table(&t.qualified());
            }
            Reader::Policy(p) => {
                txn.catalog_mut().drop_policy(p.oid);
                continue;
            }
        }
        crate::typeddl::drop_dependents(txn, rowtype_oid_of(r.oid()), dropping, dropped, env, state)?;
    }
    Ok(())
}

/// How messages name a relation (`materialized view m`).
fn describe_relation(cat: &Catalog, rel: &Relation) -> String {
    let kind = match rel {
        Relation::Table(t) if t.matview.is_some() => "materialized view",
        other => other.kind_name(),
    };
    format!("{kind} {}", display_name(cat, &QualName::new(rel.schema(), rel.name())))
}

/// The DETAIL lines for what depends on the relation or type `oid`, those in `dropping` aside.
pub(crate) fn user_lines(cat: &Catalog, oid: Oid, dropping: &[QualName]) -> Vec<String> {
    if let Some(rel) = cat.relation_by_oid(oid) {
        let readers = of_relation(cat, &rel, &describe_relation(cat, &rel), dropping);
        // A child's columns go with the child.
        let children = readers.iter().filter_map(|(r, _)| if let Reader::Child(t) = r { Some(t.qualified()) } else { None });
        let going: Vec<QualName> = dropping.iter().cloned().chain(children).collect();
        let mut out = crate::rowtype_deps::drop_lines(cat, oid, rel.name(), &going);
        out.extend(lines(cat, &readers, dropping));
        return out;
    }
    let mut out = Vec::new();
    if let Some(t) = cat.type_by_oid(oid).filter(|t| t.oid == oid) {
        crate::typeddl::dependent_lines(cat, oid, &crate::typeddl::display(oid, &t.name), dropping, &mut out);
    }
    out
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
    let children = readers.iter().filter_map(|(r, _)| if let Reader::Child(t) = r { Some(t.qualified()) } else { None });
    let going: Vec<QualName> = dropping.iter().cloned().chain(children).collect();
    crate::typeddl::drop_dependents(txn, rowtype_oid_of(oid), &going, dropped, env, state)?;
    drop_all(txn, &readers, dropping, dropped, env, state)
}
