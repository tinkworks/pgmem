//! What reads a relation and so goes with it: views and row-level security policies, with what
//! depends on those in turn. `DROP` lists them in the order Postgres does
//! (`findDependentObjects`): by OID, each followed by its own dependents.

use crate::catalog_views::rowtype_oid_of;
use crate::ddl::display_name;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid, PolicyDef, QualName, ViewDef};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use std::sync::Arc;

pub(crate) enum Reader {
    View(Arc<ViewDef>),
    Policy(Arc<PolicyDef>),
}

impl Reader {
    fn oid(&self) -> Oid {
        match self {
            Reader::View(v) => v.oid,
            Reader::Policy(p) => p.oid,
        }
    }

    fn describe(&self, cat: &Catalog) -> String {
        match self {
            Reader::View(v) => format!("view {}", display_name(cat, &QualName::new(&v.schema, &v.name))),
            Reader::Policy(p) => {
                let table = cat.table_by_oid(p.table).map_or_else(|| "?".to_owned(), |t| display_name(cat, &t.qualified()));
                format!("policy {} on table {table}", p.name)
            }
        }
    }
}

/// The views and policies reading relation `oid` (described as `on`), directly or through other
/// views, each with the description of what it reads. Those of the relations in `dropping`
/// (dropped by the same statement) are left out.
pub(crate) fn of_relation(cat: &Catalog, oid: Oid, on: &str, dropping: &[QualName]) -> Vec<(Reader, String)> {
    let mut out = Vec::new();
    collect(cat, oid, on, dropping, &mut out);
    out
}

/// Adds the readers of relation `oid` that `out` does not have yet.
pub(crate) fn collect(cat: &Catalog, oid: Oid, on: &str, dropping: &[QualName], out: &mut Vec<(Reader, String)>) {
    let views = crate::deps::dependent_views(cat, oid).into_iter().filter(|v| !dropping.contains(&QualName::new(&v.schema, &v.name)));
    let policies = cat.policies_reading(oid).into_iter().filter(|p| {
        let table = cat.table_by_oid(p.table);
        table.is_none_or(|t| !dropping.contains(&t.qualified()))
    });
    let mut direct: Vec<Reader> = views.map(Reader::View).chain(policies.map(Reader::Policy)).collect();
    direct.sort_by_key(Reader::oid);
    for r in direct {
        if out.iter().any(|(seen, _)| seen.oid() == r.oid()) {
            continue;
        }
        let below = if let Reader::View(v) = &r { Some((v.oid, r.describe(cat))) } else { None };
        out.push((r, on.to_owned()));
        if let Some((view, shown)) = below {
            collect(cat, view, &shown, dropping, out);
        }
    }
}

/// The DETAIL lines of a refused `DROP`.
pub(crate) fn lines(cat: &Catalog, readers: &[(Reader, String)], dropping: &[QualName]) -> Vec<String> {
    let mut lines = Vec::new();
    for (r, on) in readers {
        lines.push(format!("{} depends on {on}", r.describe(cat)));
        if let Reader::View(v) = r {
            lines.extend(crate::rowtype_deps::drop_lines(cat, v.oid, &v.name, dropping));
        }
    }
    lines
}

/// Drops the readers (`CASCADE`), the users of the views' row types included; `dropped` collects
/// what the notice lists.
pub(crate) fn drop_all(
    txn: &mut Txn,
    readers: &[(Reader, String)],
    dropping: &[QualName],
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &crate::eval::StatementState,
) -> SqlResult<()> {
    for (r, _) in readers {
        dropped.push(r.describe(txn.catalog()));
        match r {
            Reader::View(v) => {
                crate::typeddl::drop_dependents(txn, rowtype_oid_of(v.oid), dropping, dropped, env, state)?;
                txn.catalog_mut().drop_view(&QualName::new(&v.schema, &v.name));
            }
            Reader::Policy(p) => {
                txn.catalog_mut().drop_policy(p.oid);
            }
        }
    }
    Ok(())
}
