//! `CLUSTER table [USING index]`. pgmem keeps rows in insertion order whatever the indexes, so
//! only the index a table is clustered on is recorded (`indisclustered`).

use crate::roles::{current_role, has_privilege};
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, GrantObject, IndexDef, Relation, TableDef};
use pgmem_ir::ObjectName;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};
use std::collections::VecDeque;
use std::sync::Arc;

pub(crate) fn cluster(table: &ObjectName, index: Option<&str>, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let (table, index) = target(txn.catalog(), table, index)?;
    let pos = find_index(txn.catalog(), &table, &index)?;
    check_clusterable(&table.indexes[pos])?;
    let mut notices = Vec::new();
    if txn.catalog().is_partitioned(table.oid) {
        // The partitions are clustered on their part of the index, level by level; a partitioned
        // index itself is never marked. MAINTAIN on the parent doesn't cover its partitions.
        let role = current_role(env);
        let mut pending = VecDeque::from(txn.catalog().index_children(table.indexes[pos].oid));
        while let Some(oid) = pending.pop_front() {
            pending.extend(txn.catalog().index_children(oid));
            let Some(Relation::Index { table, .. }) = txn.catalog().relation_by_oid(oid) else { continue };
            let Some(t) = txn.catalog().table_q(&table).cloned() else { continue };
            if txn.catalog().is_partitioned(t.oid) {
                continue;
            }
            if has_privilege(txn.catalog(), env, &role, &GrantObject::Relation(t.oid), 'm') {
                mark(txn, &t, oid);
            } else {
                let message = format!("permission denied to cluster \"{}\", skipping it", t.name);
                notices.push(Notice { severity: "WARNING", code: code::WARNING, message });
            }
        }
    } else {
        mark(txn, &table, table.indexes[pos].oid);
    }
    Ok(QueryResult { tag: "CLUSTER".into(), notices, ..Default::default() })
}

/// CLUSTER of a partitioned table commits per partition, so a transaction block refuses it
/// (once the table and the index are known to exist).
pub(crate) fn refused_in_block(catalog: &Catalog, table: &ObjectName, index: Option<&str>) -> bool {
    target(catalog, table, index).is_ok_and(|(t, _)| catalog.is_partitioned(t.oid))
}

/// The table to cluster and the name of the index to use: the one given or, without one, the
/// index the table was last clustered on.
fn target(catalog: &Catalog, name: &ObjectName, index: Option<&str>) -> SqlResult<(Arc<TableDef>, String)> {
    let table = match catalog.find_relation(name)? {
        Some(Relation::Table(t)) => t,
        Some(other) => return Err(not_a_table(&other)),
        None => return Err(SqlError::undefined_table(&name.to_string())),
    };
    let index = match index {
        Some(i) if catalog.relation(&table.schema, i).is_none() => return Err(missing_index(i, &table)),
        Some(i) => i.to_owned(),
        None => table.indexes.iter().find(|i| i.clustered).map(|i| i.name.clone()).ok_or_else(|| {
            let message = format!("there is no previously clustered index for table \"{}\"", table.name);
            SqlError::new(code::UNDEFINED_OBJECT, message)
        })?,
    };
    Ok((table, index))
}

pub(crate) fn not_a_table(rel: &Relation) -> SqlError {
    SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table or materialized view", rel.name()))
}

fn missing_index(name: &str, table: &TableDef) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("index \"{name}\" for table \"{}\" does not exist", table.name))
}

/// The position of index `name` among the table's indexes, with Postgres' errors for a name
/// that is no index of this table.
pub(crate) fn find_index(catalog: &Catalog, table: &TableDef, name: &str) -> SqlResult<usize> {
    if let Some(pos) = table.indexes.iter().position(|i| i.name == name) {
        return Ok(pos);
    }
    Err(match catalog.relation(&table.schema, name) {
        Some(Relation::Index { .. }) => {
            SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not an index for table \"{}\"", table.name))
        }
        Some(_) => SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not an index")),
        None => missing_index(name, table),
    })
}

/// `check_index_is_clusterable`.
pub(crate) fn check_clusterable(index: &IndexDef) -> SqlResult<()> {
    let name = &index.name;
    let message = if !matches!(index.method.as_str(), "btree" | "gist") {
        format!("cannot cluster on index \"{name}\" because access method does not support clustering")
    } else if index.predicate.is_some() {
        format!("cannot cluster on partial index \"{name}\"")
    } else if !index.valid {
        format!("cannot cluster on invalid index \"{name}\"")
    } else {
        return Ok(());
    };
    Err(SqlError::feature_not_supported(message))
}

/// Makes `index` the only one `table` is marked as clustered on (`mark_index_clustered`).
fn mark(txn: &mut Txn, table: &TableDef, index: u32) {
    let mut def = table.clone();
    for i in &mut def.indexes {
        i.clustered = i.oid == index;
    }
    txn.catalog_mut().replace_table(&table.qualified(), def);
    crate::scan_counts::copied(txn, table, true);
}
