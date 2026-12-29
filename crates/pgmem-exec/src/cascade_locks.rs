//! What `CASCADE` of `DROP TYPE`, `DROP DOMAIN`, `DROP COLUMN`, `DROP ATTRIBUTE` and `DROP SCHEMA`, and `DROP OWNED`
//! lock before they run: everything that goes along, as `pg_depend` has it. (`relation_drop::Going` and
//! `object_locks` do that for the other drops.) A transaction that changes or uses one of these waits for the drop,
//! or the drop for it.

use crate::catalog_views as views;
use crate::lock_levels::{ACCESS_EXCLUSIVE, SHARE_UPDATE_EXCLUSIVE};
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid, Relation};
use pgmem_ir::{self as ir, AlterTableAction, ObjectType, Statement};
use pgmem_storage::locks::TableLockMode;

/// A class, an OID, and a column number or 0.
type Address = (Oid, Oid, i32);

/// The locks for `stmt`: on the types, functions and other objects that go, then on the relations that go or lose a
/// part.
pub(crate) fn locks(stmt: &Statement, cat: &Catalog, env: &SessionEnv) -> Vec<(Oid, TableLockMode)> {
    let mut objects: Vec<Oid> = Vec::new();
    let mut relations: Vec<Oid> = Vec::new();
    let mut analyzed: Vec<Oid> = Vec::new();
    let mut rewritten: Vec<Oid> = Vec::new();
    for (class, oid, sub) in going(stmt, cat, env) {
        match class {
            // An array type goes with its element type.
            views::TYPE_CLASS_OID => objects.extend(crate::object_locks::locked(cat, oid)),
            views::PROC_CLASS_OID | views::COLLATION_CLASS_OID | views::NAMESPACE_CLASS_OID => objects.push(oid),
            // Its name is no relation's. `RemoveStatisticsById` locks the table as `ANALYZE` does.
            crate::statistics::STATISTIC_EXT_CLASS_OID => analyzed.extend(cat.statistics_by_oid(oid).map(|s| s.table)),
            _ => {
                let of = crate::ddl::container(cat, env, class, oid).and_then(|name| cat.relation(&name.schema, &name.name));
                // An index or sequence can be called as the domain of a check.
                let of = of.filter(|r| class != views::CONSTRAINT_CLASS_OID || matches!(r, Relation::Table(_)));
                relations.extend(of.map(|r| r.oid()));
                if class == views::CLASS_CLASS_OID && sub != 0 {
                    // The tables with values of the composite or row type that loses an attribute.
                    let ty = cat.composite_by_relid(oid).map_or_else(|| views::rowtype_oid_of(oid), |t| t.oid);
                    rewritten.extend(crate::rowtype_deps::stored_in(cat, ty).into_iter().map(|(t, _)| t));
                }
                // A view goes with its row type.
                if class == views::CLASS_CLASS_OID && sub == 0 {
                    objects.extend(Some(views::rowtype_oid_of(oid)).filter(|ty| views::rowtype_relation(cat, *ty).is_some()));
                }
            }
        }
    }
    let dropped = objects.into_iter().chain(relations).map(|oid| (oid, ACCESS_EXCLUSIVE));
    let stored = rewritten.into_iter().map(|oid| (oid, crate::rowtype_deps::REWRITE_LOCK));
    dropped.chain(stored).chain(analyzed.into_iter().map(|oid| (oid, SHARE_UPDATE_EXCLUSIVE))).collect()
}

/// Everything that goes, as class, OID and column number: what goes silently too, such as a partition in another
/// schema or its clone of a foreign key.
fn going(stmt: &Statement, cat: &Catalog, env: &SessionEnv) -> Vec<Address> {
    let everything = |roots: &[Address]| views::Dependencies::new(cat, env).everything(roots);
    match stmt {
        Statement::Drop(d) if d.cascade && d.object_type == ObjectType::Schema => {
            let schemas: Vec<_> = d.names.iter().filter_map(|n| cat.schema(n.base())).cloned().collect();
            if !crate::ddl::are_used(cat, &schemas) {
                return Vec::new();
            }
            everything(&schemas.iter().map(|s| (views::NAMESPACE_CLASS_OID, s.oid, 0)).collect::<Vec<_>>())
        }
        // Partitions of others go without CASCADE too. PostgreSQL also locks what then keeps it from dropping anything.
        Statement::DropOwned { roles, .. } => {
            let mut owned: Vec<Address> =
                crate::roles::owned_by_named(cat, env, roles).into_iter().map(|(class, oid)| (class, oid, 0)).collect();
            if !owned.is_empty() {
                owned.extend(everything(&owned));
            }
            owned
        }
        Statement::Drop(d) if d.cascade && matches!(d.object_type, ObjectType::Type | ObjectType::Domain) => {
            let types: Vec<Oid> = d.names.iter().filter_map(|n| cat.lookup_type(n).ok().flatten()).map(|t| t.oid).collect();
            if !crate::typeddl::are_used(cat, &types) {
                return Vec::new();
            }
            everything(&types.iter().map(|t| (views::TYPE_CLASS_OID, *t, 0)).collect::<Vec<_>>())
        }
        Statement::AlterTable(at) => {
            let Ok(table) = cat.lookup_table(&at.name) else { return Vec::new() };
            let dropped = at.actions.iter().filter_map(|a| match a {
                AlterTableAction::DropColumn { name, cascade: true, .. } => Some(name),
                _ => None,
            });
            let used = dropped.map(|column| crate::column_drop::used_columns(cat, &table, column, !at.only)).filter(|c| !c.is_empty());
            used.flat_map(|c| everything(&c.iter().map(|(t, n)| (views::CLASS_CLASS_OID, *t, *n)).collect::<Vec<_>>())).collect()
        }
        Statement::AlterType(at) => {
            let (ir::AlterTypeAction::Attributes(actions), Ok(Some(ty))) = (&at.action, cat.lookup_type(&at.name)) else {
                return Vec::new();
            };
            let dropped = actions.iter().filter_map(|a| match a {
                ir::TypeAttributeAction::Drop { name, cascade: true, .. } => Some(name),
                _ => None,
            });
            let used = dropped.filter_map(|attr| crate::typeattrs::used_attribute(cat, &ty, attr));
            let along = |a: (Oid, i32)| views::Dependencies::with_attribute(cat, env, a).everything(&[(views::CLASS_CLASS_OID, a.0, a.1)]);
            used.flat_map(along).collect()
        }
        _ => Vec::new(),
    }
}
