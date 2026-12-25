//! What goes with an object when it is dropped: the users of a type or of a relation's row type,
//! inheritance children, the views and row-level security policies that read a relation, and the
//! column defaults that draw from a sequence, with what depends on those in turn. `DROP` lists them in the order Postgres does
//! (`findDependentObjects`): it visits the dependents from the newest (highest OID) to the oldest,
//! adds each after its own dependents, and reports the list backwards. So each is listed after
//! everything it depends on, with the last of those that lists it.

use crate::catalog_views::rowtype_oid_of;
use crate::ddl::display_name;
use crate::deparse::relation_name;
use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, FunctionDef, Oid, PolicyDef, QualName, Relation, SequenceDef, TableDef, ViewDef};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::sync::Arc;

pub(crate) enum Reader {
    View(Arc<ViewDef>),
    Policy(Arc<PolicyDef>),
    /// An inheritance child or a materialized view.
    Table(Arc<TableDef>),
    /// A sequence a column owns. It goes with its table unreported, but its readers are listed.
    Sequence(Arc<SequenceDef>),
    /// The default of the column in `slot`, which draws from a sequence.
    Default {
        table: Arc<TableDef>,
        slot: usize,
    },
}

/// What tells readers apart: the OID and, for a column's default, the column's number.
pub(crate) type Key = (Oid, usize);

impl Reader {
    fn key(&self) -> Key {
        match self {
            Reader::Default { table, slot } => (table.oid, slot + 1),
            _ => (self.oid(), 0),
        }
    }

    fn oid(&self) -> Oid {
        match self {
            Reader::View(v) => v.oid,
            Reader::Policy(p) => p.oid,
            Reader::Table(t) | Reader::Default { table: t, .. } => t.oid,
            Reader::Sequence(s) => s.oid,
        }
    }

    fn describe(&self, cat: &Catalog) -> String {
        match self {
            Reader::View(v) => format!("view {}", relation_name(cat, &v.schema, &v.name)),
            Reader::Policy(p) => crate::rls::describe(cat, p),
            Reader::Table(t) => {
                let kind = if t.matview.is_some() { "materialized view" } else { "table" };
                format!("{kind} {}", relation_name(cat, &t.schema, &t.name))
            }
            Reader::Default { table, slot } => {
                format!(
                    "default value for column {} of table {}",
                    table.columns[*slot].name,
                    relation_name(cat, &table.schema, &table.name)
                )
            }
            Reader::Sequence(s) => format!("sequence {}", relation_name(cat, &s.schema, &s.name)),
        }
    }

    /// The name of a view, table or sequence.
    fn relation(&self) -> Option<QualName> {
        match self {
            Reader::View(v) => Some(QualName::new(&v.schema, &v.name)),
            Reader::Table(t) => Some(t.qualified()),
            Reader::Sequence(s) => Some(QualName::new(&s.schema, &s.name)),
            Reader::Policy(_) | Reader::Default { .. } => None,
        }
    }

    /// Whether an earlier drop has not taken it along.
    fn exists(&self, cat: &Catalog) -> bool {
        match self {
            Reader::View(v) => cat.views().any(|x| x.oid == v.oid),
            Reader::Policy(p) => cat.policies().any(|x| x.oid == p.oid),
            Reader::Table(t) => cat.table_by_oid(t.oid).is_some(),
            Reader::Sequence(s) => cat.sequence(&s.schema, &s.name).is_some(),
            Reader::Default { table, slot } => cat.table_by_oid(table.oid).is_some_and(|t| t.columns[*slot].default.is_some()),
        }
    }
}

/// Readers with the description of what each reads.
pub(crate) type Readers = Vec<(Reader, String)>;

/// The readers of `rel` (described as `on`), directly or through others. Those in `dropping`
/// (relations and types dropped by the same statement) and their policies and defaults are left
/// out.
fn of_relation(cat: &Catalog, rel: &Relation, on: &str, dropping: &[QualName]) -> Readers {
    let mut out = of_relations(cat, &[(rel.oid(), on.to_owned())], dropping);
    let mut gone = Vec::new();
    if let Relation::Table(t) = rel {
        // Its partitions go with it.
        gone.push(t.oid);
        gone.extend(cat.partition_descendants(t.oid).iter().map(|p| p.oid));
    }
    // A policy or default of a table that goes too is part of it.
    gone.extend(out.iter().filter_map(|(r, _)| if let Reader::Table(t) = r { Some(t.oid) } else { None }));
    out.retain(|(r, _)| match r {
        Reader::Policy(p) => !gone.contains(&p.table),
        Reader::Default { table, .. } => !gone.contains(&table.oid),
        _ => true,
    });
    out
}

/// The views and policies reading column `column` of table `table`, with their own readers.
pub(crate) fn of_column(cat: &Catalog, table: &TableDef, column: &str, dropping: &[QualName]) -> Readers {
    let on = format!("column {column} of table {}", display_name(cat, &table.qualified()));
    let views = crate::deps::views_using_column(cat, table.oid, column).into_iter().map(Reader::View);
    let policies = crate::rls::column_dependents(cat, table, column).into_iter().map(Reader::Policy);
    let mut out = Vec::new();
    add(cat, views.chain(policies).collect(), &on, dropping, &mut out);
    reported(out)
}

/// View `oid`, which reads `on`, with its own readers.
pub(crate) fn of_view(cat: &Catalog, oid: Oid, on: &str) -> Readers {
    let mut out = Vec::new();
    add(cat, cat.views().filter(|v| v.oid == oid).cloned().map(Reader::View).collect(), on, &[], &mut out);
    reported(out)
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
    found.retain(|(r, _)| !matches!(r, Reader::Sequence(_)));
    found.reverse();
    found
}

/// `readers` without those in `seen`, which gets the rest.
pub(crate) fn unseen(mut readers: Readers, seen: &mut Vec<Key>) -> Readers {
    readers.retain(|(r, _)| !seen.contains(&r.key()));
    seen.extend(readers.iter().map(|(r, _)| r.key()));
    readers
}

/// Adds the readers of relation `oid` that `out` does not have yet, last reported first.
fn collect(cat: &Catalog, oid: Oid, on: &str, dropping: &[QualName], out: &mut Readers) {
    let views = crate::deps::dependent_views(cat, oid).into_iter().map(Reader::View);
    let policies = cat.policies_reading(oid).into_iter().map(Reader::Policy);
    let children = cat.inherit_children(oid).into_iter().filter_map(|c| cat.table_by_oid(c).cloned()).map(Reader::Table);
    let matviews = crate::deps::dependent_matviews(cat, oid).into_iter().map(Reader::Table);
    let mut direct: Vec<Reader> = views.chain(matviews).chain(policies).chain(children).collect();
    if let Some(t) = cat.table_by_oid(oid) {
        // Partitions go with their table, and so do their sequences.
        for t in std::iter::once(Arc::clone(t)).chain(cat.partition_descendants(oid)) {
            direct.extend(cat.owned_sequences(&t).cloned().map(Reader::Sequence));
        }
    }
    if cat.sequences().any(|s| s.oid == oid) {
        let defaults = crate::deps::defaults_using_sequence(cat, oid).into_iter();
        direct.extend(defaults.filter_map(|(t, slot)| Some(Reader::Default { table: Arc::clone(cat.table_q(&t)?), slot })));
    }
    add(cat, direct, on, dropping, out);
}

fn add(cat: &Catalog, mut direct: Vec<Reader>, on: &str, dropping: &[QualName], out: &mut Readers) {
    direct.sort_by_key(|r| std::cmp::Reverse(r.key()));
    for r in direct {
        let name = match &r {
            Reader::Policy(p) => cat.table_by_oid(p.table).map(|t| t.qualified()),
            Reader::Default { table, .. } => Some(table.qualified()),
            _ => r.relation(),
        };
        if name.is_some_and(|n| dropping.contains(&n)) || out.iter().any(|(seen, _)| seen.key() == r.key()) {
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
        // Before the users of its row type, which it may read itself.
        match r {
            Reader::View(v) => {
                txn.catalog_mut().drop_view(&QualName::new(&v.schema, &v.name));
            }
            Reader::Table(t) => {
                txn.catalog_mut().drop_table(&t.qualified());
            }
            Reader::Policy(p) => {
                txn.catalog_mut().drop_policy(p.oid);
                continue;
            }
            Reader::Default { table, slot } => {
                if let Some(t) = txn.catalog().table_by_oid(table.oid).cloned() {
                    let mut def = (*t).clone();
                    def.columns[*slot].default = None;
                    txn.catalog_mut().replace_table(&t.qualified(), def);
                }
                continue;
            }
            Reader::Sequence(_) => continue,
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
    format!("{kind} {}", relation_name(cat, rel.schema(), rel.name()))
}

/// The policies calling function `f`, those on tables in `dropping` aside.
fn of_function(cat: &Catalog, f: &FunctionDef, dropping: &[QualName]) -> Readers {
    let on = format!("function {}", crate::functions::qualified_signature(cat, f));
    let stays = |p: &PolicyDef| cat.table_by_oid(p.table).is_some_and(|t| !dropping.contains(&t.qualified()));
    cat.policies_calling(f.oid).into_iter().filter(|p| stays(p)).map(|p| (Reader::Policy(p), on.clone())).collect()
}

/// The DETAIL lines for what depends on the relation, type or function `oid`, those in `dropping`
/// aside.
pub(crate) fn user_lines(cat: &Catalog, oid: Oid, dropping: &[QualName]) -> Vec<String> {
    more_user_lines(cat, oid, dropping, &mut Vec::new())
}

/// [`user_lines`] without the readers in `seen`, which gets those listed here.
pub(crate) fn more_user_lines(cat: &Catalog, oid: Oid, dropping: &[QualName], seen: &mut Vec<Key>) -> Vec<String> {
    if let Some(rel) = cat.relation_by_oid(oid) {
        let readers = unseen(of_relation(cat, &rel, &describe_relation(cat, &rel), dropping), seen);
        // A child's columns go with the child, and each reader is listed once, below.
        let going: Vec<QualName> = dropping.iter().cloned().chain(readers.iter().filter_map(|(r, _)| r.relation())).collect();
        let mut out = crate::rowtype_deps::drop_lines(cat, oid, rel.name(), &going);
        out.extend(lines(cat, &readers, dropping));
        return out;
    }
    if let Some(f) = cat.function_by_oid(oid) {
        return lines(cat, &unseen(of_function(cat, f, dropping), seen), dropping);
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
    if let Some(f) = txn.catalog().function_by_oid(oid) {
        let readers = of_function(txn.catalog(), f, dropping);
        return drop_all(txn, &readers, dropping, dropped, env, state);
    }
    let Some(rel) = txn.catalog().relation_by_oid(oid) else {
        return crate::typeddl::drop_dependents(txn, oid, dropping, dropped, env, state);
    };
    let readers = of_relation(txn.catalog(), &rel, "", dropping);
    let children = readers.iter().filter_map(|(r, _)| if let Reader::Table(t) = r { Some(t.qualified()) } else { None });
    let going: Vec<QualName> = dropping.iter().cloned().chain(children).collect();
    crate::typeddl::drop_dependents(txn, rowtype_oid_of(oid), &going, dropped, env, state)?;
    drop_all(txn, &readers, dropping, dropped, env, state)
}
