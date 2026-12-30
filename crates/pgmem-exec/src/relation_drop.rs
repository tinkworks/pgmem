//! What goes with a relation or column that `DROP` names. It follows `pg_depend`
//! (`catalog_views::Dependencies`), as Postgres does. Most relations have no dependents, so a quick look
//! comes first: working out the graph reads the whole catalog.

use crate::catalog_views::{self as views, CLASS_CLASS_OID, Dependent};
use crate::column_drop::Column;
use crate::constant_users::ConstantUsers;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, ConstraintKind, FunctionDef, Oid, QualName};
use std::sync::Arc;

/// What dropping the relations or columns `roots` (an OID, and a column number or 0) together takes along, in
/// the order Postgres reports it.
pub(crate) fn users(cat: &Catalog, env: &SessionEnv, roots: &[(Oid, i32)]) -> Vec<Dependent> {
    let relations: Vec<Oid> = roots.iter().map(|(oid, _)| *oid).collect();
    if !may_be_used(cat, &relations) {
        return Vec::new();
    }
    views::Dependencies::new(cat, env).of_parts(CLASS_CLASS_OID, roots)
}

/// [`users`] of `columns`, which `roots` names as OIDs and column numbers.
pub(crate) fn column_users(cat: &Catalog, env: &SessionEnv, columns: &[Column], roots: &[(Oid, i32)]) -> Vec<Dependent> {
    if !may_columns_be_used(cat, columns) {
        return Vec::new();
    }
    views::Dependencies::new(cat, env).of_parts(CLASS_CLASS_OID, roots)
}

/// Whether anything can depend on one of `columns`. True too often is only slow.
pub(crate) fn may_columns_be_used(cat: &Catalog, columns: &[Column]) -> bool {
    let relations: Vec<Oid> = columns.iter().map(|(table, _)| *table).collect();
    crate::column_drop::are_used(cat, columns) || may_be_used(cat, &relations)
}

/// Whether anything can depend on one of `relations` or on what goes with them. True too often is only slow.
fn may_be_used(cat: &Catalog, relations: &[Oid]) -> bool {
    // An extension depends on what its members do.
    if !cat.extension_members().is_empty() {
        return true;
    }
    let mut all = relations.to_vec();
    all.extend(relations.iter().flat_map(|r| cat.partition_descendants(*r)).map(|p| p.oid));
    let tables: Vec<_> = all.iter().filter_map(|r| cat.table_by_oid(*r)).collect();
    let sequences: Vec<Oid> = tables.iter().flat_map(|t| cat.owned_sequences(t)).map(|s| s.oid).collect();
    // One that references a partitioned table references its partitions too.
    let ancestors = relations.iter().flat_map(|r| cat.partition_ancestors(*r)).filter_map(|r| cat.table_by_oid(r));
    let referable: Vec<QualName> = tables.iter().copied().chain(ancestors).map(|t| t.qualified()).collect();
    let referenced =
        |c: &pgmem_catalog::Constraint| matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, .. } if referable.contains(ref_table));
    all.extend(sequences);
    cat.tables().any(|t| !all.contains(&t.oid) && t.constraints.iter().any(referenced))
        || all.iter().any(|r| {
            !crate::typeddl::dependents(cat, views::rowtype_oid_of(*r)).is_empty()
                || !cat.inherit_children(*r).is_empty()
                || !cat.policies_reading(*r).is_empty()
                || !cat.rules_reading(*r).is_empty()
        })
        || !ConstantUsers::of_relations(cat, &all).is_empty()
}

/// The functions with a SQL-standard body that uses relation `oid`.
fn bodies_using(cat: &Catalog, oid: Oid) -> impl Iterator<Item = &Arc<FunctionDef>> {
    // Binding a body takes longer than looking for the OID in it.
    let uses = move |f: &FunctionDef| ConstantUsers::may_name(cat, f, oid) && views::relations_of_body(cat, f).contains(&oid);
    cat.functions().filter(move |f| f.sql_body.is_some() && uses(f))
}

/// What a `CASCADE` locks.
#[derive(Default)]
pub(crate) struct Going {
    /// The relations that go as a whole, those named first.
    pub relations: Vec<Oid>,
    /// The functions that go. What else uses them is not here.
    pub functions: Vec<Oid>,
}

impl Going {
    /// What goes with `relations` and `functions`.
    pub(crate) fn with(cat: &Catalog, relations: Vec<Oid>, functions: Vec<Oid>) -> Going {
        let mut out = Going { relations, functions };
        let (mut next_relation, mut next_function) = (0, 0);
        loop {
            if let Some(oid) = out.relations.get(next_relation).copied() {
                next_relation += 1;
                let views = crate::deps::dependent_views(cat, oid).into_iter().map(|v| v.oid);
                let relations = views.chain(crate::deps::dependent_matviews(cat, oid, None)).chain(cat.inherit_children(oid));
                add(&mut out.relations, relations.chain(cat.partition_descendants(oid).iter().map(|p| p.oid)));
                add(&mut out.functions, bodies_using(cat, oid).map(|f| f.oid));
            } else if let Some(oid) = out.functions.get(next_function).copied() {
                next_function += 1;
                let calling = cat.functions().filter(|f| views::functions_of_function(cat, f).contains(&oid));
                add(&mut out.functions, calling.map(|f| f.oid));
                let reading = cat.views().filter(|v| views::functions_of_query(cat, &v.query, &v.search_path, &v.constants).contains(&oid));
                let stored = cat.tables().filter(|t| t.matview.is_some() && views::functions_of_table(cat, t).contains(&oid));
                add(&mut out.relations, reading.map(|v| v.oid).chain(stored.map(|t| t.oid)));
            } else {
                return out;
            }
        }
    }
}

fn add(to: &mut Vec<Oid>, oids: impl IntoIterator<Item = Oid>) {
    for oid in oids {
        if !to.contains(&oid) {
            to.push(oid);
        }
    }
}
