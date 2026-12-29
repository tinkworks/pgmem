//! What `CASCADE` of `DROP TYPE`, `DROP DOMAIN`, `DROP COLUMN` and `DROP ATTRIBUTE` locks before it runs: everything
//! that goes along, as `pg_depend` has it. (`relation_drop::Going` and `object_locks` do that for the other drops.)
//! A transaction that changes or uses one of these waits for the drop, or the drop for it.

use crate::catalog_views::{self as views, Dependent};
use crate::lock_levels::{ACCESS_EXCLUSIVE, SHARE_UPDATE_EXCLUSIVE};
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid};
use pgmem_ir::{self as ir, AlterTableAction, ObjectType, Statement};
use pgmem_storage::locks::TableLockMode;

/// The locks for `stmt`: on the types and functions that go, then on the relations that go or lose a part.
pub(crate) fn locks(stmt: &Statement, cat: &Catalog, env: &SessionEnv) -> Vec<(Oid, TableLockMode)> {
    let users = going(stmt, cat, env);
    let mut objects: Vec<Oid> = Vec::new();
    let mut relations: Vec<Oid> = Vec::new();
    let mut analyzed: Vec<Oid> = Vec::new();
    for u in &users {
        match u.class {
            views::TYPE_CLASS_OID | views::PROC_CLASS_OID => objects.push(u.oid),
            // Its name is no relation's. `RemoveStatisticsById` locks the table as `ANALYZE` does.
            crate::statistics::STATISTIC_EXT_CLASS_OID => analyzed.extend(cat.statistics_by_oid(u.oid).map(|s| s.table)),
            _ => {
                let of = crate::ddl::container(cat, env, u).and_then(|name| cat.relation(&name.schema, &name.name));
                relations.extend(of.map(|r| r.oid()));
                // A view goes with its row type.
                if u.class == views::CLASS_CLASS_OID && u.sub == 0 {
                    objects.extend(Some(views::rowtype_oid_of(u.oid)).filter(|ty| views::rowtype_relation(cat, *ty).is_some()));
                }
            }
        }
    }
    let dropped = objects.into_iter().chain(relations).map(|oid| (oid, ACCESS_EXCLUSIVE));
    dropped.chain(analyzed.into_iter().map(|oid| (oid, SHARE_UPDATE_EXCLUSIVE))).collect()
}

fn going(stmt: &Statement, cat: &Catalog, env: &SessionEnv) -> Vec<Dependent> {
    match stmt {
        Statement::Drop(d) if d.cascade && matches!(d.object_type, ObjectType::Type | ObjectType::Domain) => {
            let types: Vec<Oid> = d.names.iter().filter_map(|n| cat.lookup_type(n).ok().flatten()).map(|t| t.oid).collect();
            crate::typeddl::users(cat, env, &types)
        }
        Statement::AlterTable(at) => {
            let Ok(table) = cat.lookup_table(&at.name) else { return Vec::new() };
            let dropped = at.actions.iter().filter_map(|a| match a {
                AlterTableAction::DropColumn { name, cascade: true, .. } => Some(name),
                _ => None,
            });
            dropped.flat_map(|column| crate::column_drop::users(cat, env, &table, column, !at.only)).collect()
        }
        Statement::AlterType(at) => {
            let (ir::AlterTypeAction::Attributes(actions), Ok(Some(ty))) = (&at.action, cat.lookup_type(&at.name)) else {
                return Vec::new();
            };
            let dropped = actions.iter().filter_map(|a| match a {
                ir::TypeAttributeAction::Drop { name, cascade: true, .. } => Some(name),
                _ => None,
            });
            dropped.flat_map(|attr| crate::typeattrs::attribute_users(cat, env, &ty, attr)).collect()
        }
        _ => Vec::new(),
    }
}
