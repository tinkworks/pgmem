//! What depends on a relation (Postgres' `pg_depend` for the cases pgmem models): views on
//! the relations they read, column defaults and views on the sequences they draw from.

use pgmem_catalog::{Catalog, Oid, QualName, SequenceDef, ViewDef};
use pgmem_ir as ir;
use std::sync::Arc;

/// The OIDs of the relations `view` reads.
fn view_reads(catalog: &Catalog, view: &ViewDef) -> Vec<Oid> {
    let names = crate::views::referenced_relations(&view.query);
    pgmem_types::context::with_search_path(&view.search_path, || {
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

/// Every view depending on `oid`, directly or through other views (dependents first in
/// drop order: the deepest last).
pub fn dependent_views_transitive(catalog: &Catalog, oid: Oid) -> Vec<Arc<ViewDef>> {
    let mut out: Vec<Arc<ViewDef>> = Vec::new();
    let mut frontier = vec![oid];
    while let Some(o) = frontier.pop() {
        for v in dependent_views(catalog, o) {
            if !out.iter().any(|x| x.oid == v.oid) {
                frontier.push(v.oid);
                out.push(v);
            }
        }
    }
    out
}

/// Views reading column `column` of table `oid` directly (a `*` reads every column).
pub fn views_using_column(catalog: &Catalog, oid: Oid, column: &str) -> Vec<Arc<ViewDef>> {
    reading_views(catalog, oid).into_iter().filter(|v| query_mentions(&v.query, column)).collect()
}

fn query_mentions(q: &ir::Query, column: &str) -> bool {
    let refs = crate::views::references(q);
    refs.wildcard || refs.columns.iter().any(|c| c == column)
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

/// Something that depends on a sequence, directly or through a view.
#[derive(Clone)]
enum Dependent {
    Default { table: QualName, slot: usize },
    View(QualName),
    MatView(QualName),
}

/// An object that goes with a dropped sequence, and what it depends on (`sequence s`, `view v`).
pub(crate) struct SequenceUser {
    what: Dependent,
    on: String,
}

impl SequenceUser {
    /// How DROP reports it (`default value for column c of table t`).
    pub(crate) fn describe(&self, catalog: &Catalog) -> String {
        let name = |q: &QualName| crate::deparse::relation_name(catalog, &q.schema, &q.name);
        match &self.what {
            Dependent::Default { table, slot } => {
                let column = catalog.table_q(table).map(|t| t.columns[*slot].name.clone()).unwrap_or_default();
                format!("default value for column {column} of table {}", name(table))
            }
            Dependent::View(v) => format!("view {}", name(v)),
            Dependent::MatView(v) => format!("materialized view {}", name(v)),
        }
    }

    /// Its line in the DETAIL of a refused DROP.
    pub(crate) fn detail(&self, catalog: &Catalog) -> String {
        format!("{} depends on {}", self.describe(catalog), self.on)
    }

    /// Drops it (CASCADE).
    pub(crate) fn drop(&self, txn: &mut pgmem_storage::Txn) {
        match &self.what {
            Dependent::Default { table, slot } => {
                if let Some(t) = txn.catalog().table_q(table).cloned() {
                    let mut def = (*t).clone();
                    def.columns[*slot].default = None;
                    txn.catalog_mut().replace_table(table, def);
                }
            }
            Dependent::View(v) => {
                txn.catalog_mut().drop_view(v);
            }
            Dependent::MatView(v) => {
                txn.catalog_mut().drop_table(v);
            }
        }
    }
}

/// A view or materialized view and the relations its query depends on.
struct Reader {
    oid: Oid,
    what: Dependent,
    reads: Vec<Oid>,
}

struct SequenceUsers<'a> {
    catalog: &'a Catalog,
    readers: Vec<Reader>,
    seen: Vec<(Oid, usize)>,
    out: Vec<SequenceUser>,
}

impl SequenceUsers<'_> {
    /// Adds what depends on relation `oid`. As `findDependentObjects` does, the newest dependent
    /// comes first and each follows its own dependents: the report is this list reversed.
    fn add(&mut self, oid: Oid, on: &str, defaults: Vec<(QualName, usize)>) {
        let mut direct: Vec<((Oid, usize), Dependent)> = self
            .readers
            .iter()
            .filter(|r| r.oid != oid && r.reads.contains(&oid))
            .map(|r| ((r.oid, 0), r.what.clone()))
            .chain(defaults.into_iter().filter_map(|(table, slot)| {
                let t = self.catalog.table_q(&table)?;
                Some(((t.oid, slot + 1), Dependent::Default { table, slot }))
            }))
            .collect();
        direct.sort_by_key(|(key, _)| std::cmp::Reverse(*key));
        for (key, what) in direct {
            if self.seen.contains(&key) {
                continue;
            }
            self.seen.push(key);
            let user = SequenceUser { what, on: on.to_owned() };
            if !matches!(user.what, Dependent::Default { .. }) {
                self.add(key.0, &user.describe(self.catalog), Vec::new());
            }
            self.out.push(user);
        }
    }
}

/// What depends on `sequences`: column defaults, views, and the views over those, in the order
/// Postgres reports them. `gone` holds the relations the statement drops anyway; what only
/// depends through them is left out.
pub(crate) fn sequence_users(catalog: &Catalog, sequences: &[Arc<SequenceDef>], gone: &[Oid]) -> Vec<SequenceUser> {
    if sequences.is_empty() {
        return Vec::new();
    }
    let views =
        catalog.views().map(|v| (v.oid, Dependent::View(QualName::new(&v.schema, &v.name)), &v.query, &v.constants, &v.search_path));
    let matviews = catalog
        .tables()
        .filter_map(|t| t.matview.as_ref().map(|m| (t.oid, Dependent::MatView(t.qualified()), &m.query, &m.constants, &m.search_path)));
    let readers = views
        .chain(matviews)
        .filter(|(oid, ..)| !gone.contains(oid))
        .map(|(oid, what, query, constants, path)| {
            let mut reads = crate::catalog_views::query_relations(catalog, query, path);
            reads.extend(constants);
            Reader { oid, what, reads }
        })
        .collect();
    let mut users = SequenceUsers { catalog, readers, seen: Vec::new(), out: Vec::new() };
    let mut newest_first: Vec<&Arc<SequenceDef>> = sequences.iter().collect();
    newest_first.sort_by_key(|s| std::cmp::Reverse(s.oid));
    for s in newest_first {
        let mut defaults = defaults_using_sequence(catalog, s.oid);
        defaults.retain(|(t, _)| catalog.table_q(t).is_none_or(|t| !gone.contains(&t.oid)));
        let on = format!("sequence {}", crate::deparse::relation_name(catalog, &s.schema, &s.name));
        users.add(s.oid, &on, defaults);
    }
    users.out.reverse();
    users.out
}
