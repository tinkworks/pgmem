//! What depends on a relation (Postgres' `pg_depend` for the cases pgmem models): views on
//! the relations they read, column defaults and views on the sequences they draw from.

use pgmem_catalog::{Catalog, Oid, QualName, TableDef, ViewDef};
use pgmem_ir as ir;
use std::sync::Arc;

/// The OIDs of the relations `query` reads.
fn query_reads(catalog: &Catalog, query: &ir::Query, search_path: &[String]) -> Vec<Oid> {
    let names = crate::views::referenced_relations(query);
    pgmem_types::context::with_search_path(search_path, || {
        names.iter().filter_map(|n| catalog.find_relation(n).ok().flatten().map(|r| r.oid())).collect()
    })
}

/// Views reading relation `oid` directly.
pub fn reading_views(catalog: &Catalog, oid: Oid) -> Vec<Arc<ViewDef>> {
    catalog.views().filter(|v| v.oid != oid && query_reads(catalog, &v.query, &v.search_path).contains(&oid)).cloned().collect()
}

/// Whether a view's query depends on relation `oid` directly: it reads it, or names it in a
/// `regclass` constant (`constants`, or the argument of `nextval('s')`).
fn query_depends(catalog: &Catalog, oid: Oid, query: &ir::Query, constants: &[Oid], search_path: &[String]) -> bool {
    constants.contains(&oid)
        || query_reads(catalog, query, search_path).contains(&oid)
        || (catalog.sequences().any(|s| s.oid == oid) && crate::catalog_views::query_relations(catalog, query, search_path).contains(&oid))
}

/// Views depending on relation `oid` directly.
pub fn dependent_views(catalog: &Catalog, oid: Oid) -> Vec<Arc<ViewDef>> {
    let depends = |v: &ViewDef| query_depends(catalog, oid, &v.query, &v.constants, &v.search_path);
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
        None => t.matview.as_ref().is_some_and(|m| query_depends(catalog, oid, &m.query, &m.constants, &m.search_path)),
    };
    catalog.tables().filter(|t| t.oid != oid && reads(t)).map(|t| t.oid).collect()
}

/// The sequence name a `nextval('name')` / `currval` / `setval` call holds as a constant.
pub(crate) fn sequence_argument(call: &ir::FunctionCall) -> Option<&str> {
    let builtin = match call.name.0.as_slice() {
        [n] => n,
        [schema, n] if schema == "pg_catalog" => n,
        _ => return None,
    };
    if !matches!(builtin.as_str(), "nextval" | "currval" | "setval") {
        return None;
    }
    call.args.first().and_then(crate::catalog_views::regclass_literal)
}

/// The sequences `e` names in such calls.
fn sequences_in(e: &ir::Expr) -> Vec<String> {
    let mut out = Vec::new();
    e.walk(&mut |x| {
        if let ir::Expr::Function(f) = x {
            out.extend(sequence_argument(f).map(str::to_owned));
        }
    });
    out
}

/// Columns whose DEFAULT draws from sequence `oid`: (table, column slot).
pub fn defaults_using_sequence(catalog: &Catalog, oid: Oid) -> Vec<(QualName, usize)> {
    let mut out = Vec::new();
    for t in catalog.tables() {
        for (i, c) in t.live_columns() {
            let names = c.default.as_ref().map(sequences_in).unwrap_or_default();
            if names.is_empty() {
                continue;
            }
            let uses = pgmem_types::context::with_search_path(&[t.schema.clone(), "public".into()], || {
                names.iter().any(|n| crate::reg::relation_from_text(n, catalog).ok().flatten().is_some_and(|r| r.oid() == oid))
            });
            if uses {
                out.push((t.qualified(), i));
            }
        }
    }
    out
}

/// Columns whose DEFAULT calls user function `f`: (table, column slot).
pub fn defaults_using_function(catalog: &Catalog, f: &pgmem_catalog::FunctionDef) -> Vec<(QualName, usize)> {
    let mut out = Vec::new();
    for t in catalog.tables() {
        for (i, c) in t.live_columns() {
            let Some(d) = &c.default else { continue };
            let mut uses = false;
            d.walk(&mut |x| {
                if let ir::Expr::Function(call) = x
                    && call.name.base() == f.name
                    && (call.name.0.len() == 1 || call.name.0[0] == f.schema)
                    && call.args.len() <= f.input_types().len()
                {
                    uses = true;
                }
            });
            if uses {
                out.push((t.qualified(), i));
            }
        }
    }
    out
}
