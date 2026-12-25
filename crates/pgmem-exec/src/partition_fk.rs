//! Foreign keys of partitions (`tablecmds.c` `CloneFkReferencing`): each foreign key of a
//! partitioned table has one on every partition, linked to it by `pg_constraint.conparentid`.
//! A partition's own matching foreign key is attached, else the parent's is copied.

use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Constraint, ConstraintKind, Oid, TableDef};
use pgmem_ir::AlterTableAction;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::sync::Arc;

fn foreign_keys(table: &TableDef) -> impl Iterator<Item = &Constraint> {
    table.constraints.iter().filter(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. }))
}

/// Links the foreign keys a new partition was created with to its parent's: `CREATE TABLE ...
/// PARTITION OF` copied them in the same order.
pub(crate) fn link_copies(catalog: &mut Catalog, parent: &TableDef, part: &TableDef) {
    for (p, c) in foreign_keys(parent).zip(foreign_keys(part)) {
        catalog.set_foreign_key_parent(c.oid, Some(p.oid));
    }
}

/// `ATTACH PARTITION`: gives the partition (and its own partitions) all of the parent's foreign
/// keys, checking its rows.
pub(crate) fn attach(txn: &mut Txn, parent: &TableDef, part: Oid, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    for con in foreign_keys(parent) {
        inherit(txn, parent, con, part, true, env, state)?;
    }
    Ok(())
}

/// Gives partition `part`, and its own partitions, the foreign key `con` of `parent`. `check`:
/// whether the rows of a table that gets a copy must satisfy it.
pub(crate) fn inherit(
    txn: &mut Txn,
    parent: &TableDef,
    con: &Constraint,
    part: Oid,
    check: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let catalog = txn.catalog().clone();
    let table = catalog.table_by_oid(part).cloned().ok_or_else(|| SqlError::internal("partition vanished"))?;
    if let Some(own) = catalog.attachable_foreign_key(parent, con, &table) {
        txn.catalog_mut().set_foreign_key_parent(own.oid, Some(con.oid));
        if con.validated && !own.validated {
            let validate = AlterTableAction::ValidateConstraint { name: own.name.clone() };
            crate::ddl::alter_table_action(txn, &table.qualified(), &validate, true, env, state)?;
        }
        return Ok(());
    }
    let mut copy = con.clone();
    copy.oid = txn.catalog_mut().alloc_oid();
    copy.name = copy_name(&catalog, &table, &con.name);
    if let ConstraintKind::ForeignKey { columns, delete_set_columns, .. } = &mut copy.kind {
        for slot in columns.iter_mut().chain(delete_set_columns) {
            *slot = crate::partition_index::slot_by_name(parent, &table, *slot)
                .ok_or_else(|| SqlError::internal("partition lacks a foreign key column"))?;
        }
    }
    let mut def = (*table).clone();
    def.constraints.push(copy.clone());
    txn.catalog_mut().replace_table(&table.qualified(), def.clone());
    txn.catalog_mut().set_foreign_key_parent(copy.oid, Some(con.oid));
    if check {
        crate::ddl::validate_constraint(txn, &def, &copy.name, &catalog, env, state)?;
    }
    for sub in catalog.partitions(part).into_iter().map(|(t, _)| t.oid) {
        inherit(txn, &def, &copy, sub, check, env, state)?;
    }
    Ok(())
}

/// The name of the copy of foreign key `name` on `table`: the same, or if the table already has
/// a constraint of that name, the first `<name>_<n>` that is free in the schema.
fn copy_name(catalog: &Catalog, table: &TableDef, name: &str) -> String {
    let used =
        table.has_constraint(name) || table.live_columns().any(|(_, c)| c.not_null && crate::inherit::not_null_name(table, c) == name);
    if !used {
        return name.to_owned();
    }
    let mut n = 0;
    loop {
        n += 1;
        let name = pgmem_catalog::make_object_name(name, None, &n.to_string());
        if !crate::bind::ddl::constraint_name_in_schema(catalog, &table.schema, &name) {
            return name;
        }
    }
}

/// The foreign key a partition's one (`con` of `table`) stems from, with its table: that of the
/// topmost ancestor that has it. PostgreSQL's triggers on the referenced table belong to it.
pub(crate) fn root(catalog: &Catalog, table: &Arc<TableDef>, con: &Constraint) -> (Arc<TableDef>, String) {
    let (mut table, mut con) = (Arc::clone(table), con.clone());
    while let Some((t, c)) = parent_of(catalog, &table, &con) {
        (table, con) = (t, c);
    }
    (table, con.name)
}

/// The parent table and the constraint there that `con` of partition `table` belongs to.
pub(crate) fn parent_of(catalog: &Catalog, table: &TableDef, con: &Constraint) -> Option<(Arc<TableDef>, Constraint)> {
    let oid = catalog.foreign_key_parent(con.oid)?;
    let parent = catalog.table_by_oid(catalog.partition_of(table.oid)?.parent)?;
    let con = parent.constraints.iter().find(|c| c.oid == oid)?;
    Some((Arc::clone(parent), con.clone()))
}

/// The copies of foreign key `con` of `table` on the partitions below it: (table, constraint).
pub(crate) fn copies(catalog: &Catalog, table: Oid, con: Oid) -> Vec<(Arc<TableDef>, Constraint)> {
    let mut out = Vec::new();
    for (part, _) in catalog.partitions(table) {
        if let Some(c) = part.constraints.iter().find(|c| catalog.foreign_key_parent(c.oid) == Some(con)).cloned() {
            let below = copies(catalog, part.oid, c.oid);
            out.push((part, c));
            out.extend(below);
        }
    }
    out
}

/// `DETACH PARTITION`: the partition's foreign keys are its own.
pub(crate) fn detach(catalog: &mut Catalog, part: &TableDef) {
    for c in foreign_keys(part) {
        catalog.set_foreign_key_parent(c.oid, None);
    }
}

/// `ALTER CONSTRAINT` works on the topmost foreign key only.
pub(crate) fn check_alter(catalog: &Catalog, table: &TableDef, name: &str) -> SqlResult<()> {
    let Some(con) = table.constraints.iter().find(|c| c.name == name) else { return Ok(()) };
    let Some((parent, of)) = parent_of(catalog, table, con) else { return Ok(()) };
    Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("cannot alter constraint \"{name}\" on relation \"{}\"", table.name))
        .with_detail(format!("Constraint \"{name}\" is derived from constraint \"{}\" of relation \"{}\".", of.name, parent.name))
        .with_hint("You may alter the constraint it derives from instead."))
}
