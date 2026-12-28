//! What depends on a relation (Postgres' `pg_depend` for the cases pgmem models): views on
//! the relations they read, column defaults on the sequences they draw from.

use pgmem_catalog::{Catalog, Oid, QualName, TableDef, ViewDef};
use pgmem_ir as ir;
use std::sync::Arc;

/// The OIDs of the relations `view` reads.
fn view_reads(catalog: &Catalog, view: &ViewDef) -> Vec<Oid> {
    reads(catalog, &view.query, &view.search_path)
}

fn reads(catalog: &Catalog, query: &ir::Query, search_path: &[String]) -> Vec<Oid> {
    let names = crate::views::referenced_relations(query);
    pgmem_types::context::with_search_path(search_path, || {
        names.iter().filter_map(|n| catalog.find_relation(n).ok().flatten().map(|r| r.oid())).collect()
    })
}

/// Views reading relation `oid` directly.
pub fn reading_views(catalog: &Catalog, oid: Oid) -> Vec<Arc<ViewDef>> {
    catalog.views().filter(|v| v.oid != oid && view_reads(catalog, v).contains(&oid)).cloned().collect()
}

/// Views depending on relation `oid` directly: they read it or name it in a `regclass` constant.
pub fn dependent_views(catalog: &Catalog, oid: Oid) -> Vec<Arc<ViewDef>> {
    let depends = |v: &ViewDef| v.constants.contains(&oid) || view_reads(catalog, v).contains(&oid);
    catalog.views().filter(|v| v.oid != oid && depends(v)).cloned().collect()
}

/// Views reading the column in `slot` of relation `oid` directly (a `*` reads every
/// column the relation had when the view was created).
pub fn views_using_column(catalog: &Catalog, oid: Oid, slot: usize) -> Vec<Arc<ViewDef>> {
    catalog.views().filter(|v| v.oid != oid && crate::catalog_views::view_reads_column(catalog, v, oid, slot)).cloned().collect()
}

/// The materialized views depending on relation `oid`, or reading its column in `slot`, directly.
pub(crate) fn dependent_matviews(catalog: &Catalog, oid: Oid, slot: Option<usize>) -> Vec<Oid> {
    let reads = |t: &TableDef| match slot {
        Some(slot) => crate::catalog_views::matview_reads_column(catalog, t, oid, slot),
        None => t.matview.as_ref().is_some_and(|m| m.constants.contains(&oid) || reads(catalog, &m.query, &m.search_path).contains(&oid)),
    };
    catalog.tables().filter(|t| t.oid != oid && reads(t)).map(|t| t.oid).collect()
}

/// Whether `e` calls `nextval`, `currval` or `setval` with sequence `oid`, which is stored as its OID. One
/// given as text (`nextval('s'::text)`) is looked up when it runs: nothing depends on it.
fn draws_from(e: &ir::Expr, oid: Oid) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if let ir::Expr::Function(f) = x
            && matches!(f.name.base(), "nextval" | "currval" | "setval")
            && let Some(ir::Expr::Literal(ir::Literal::String(s))) = f.args.first()
        {
            found |= s.parse() == Ok(oid);
        }
    });
    found
}

/// Columns whose DEFAULT draws from sequence `oid`: (table, column slot).
pub fn defaults_using_sequence(catalog: &Catalog, oid: Oid) -> Vec<(QualName, usize)> {
    let mut out = Vec::new();
    for t in catalog.tables() {
        for (i, c) in t.live_columns() {
            if c.default.iter().chain(&c.own_default).any(|d| draws_from(d, oid)) {
                out.push((t.qualified(), i));
            }
        }
    }
    out
}
