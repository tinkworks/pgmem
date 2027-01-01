//! What the table statistics views (`pg_stat_xact_user_tables`) and `pg_class.relfilenode` say about a
//! statement: the scans PostgreSQL makes for it, and the relations it stores anew. pgmem reads tables
//! where it likes; what is counted here is PostgreSQL's reading. Which queries go through an index is its
//! planner's choice, made from sizes pgmem does not have: a lookup by key counts as an index scan
//! wherever an index starts with one of the columns.

use crate::catalog_views::toast_oid;
use pgmem_catalog::{ColumnDef, Oid, TableDef};
use pgmem_storage::Txn;

/// Counts `scans` lookups by `columns` that found `rows` rows of `table`, each through an index or,
/// without one, by reading the whole table.
pub(crate) fn count_lookups(txn: &Txn, table: &TableDef, columns: &[usize], scans: usize, rows: usize) {
    match lookup_index(table, columns) {
        Some(index) => txn.count_index_scans(table.oid, index, scans, rows),
        None => (0..scans).for_each(|_| txn.count_full_scan(table.oid)),
    }
}

/// The index with the longest prefix of columns among `columns`.
fn lookup_index(table: &TableDef, columns: &[usize]) -> Option<Oid> {
    let prefix = |i: &pgmem_catalog::IndexDef| i.columns.iter().take_while(|c| columns.contains(c)).count();
    let usable = table.indexes.iter().filter(|i| i.exprs.is_empty() && i.predicate.is_none() && i.valid);
    usable.map(|i| (prefix(i), i.oid)).filter(|(n, _)| *n > 0).max_by_key(|(n, _)| *n).map(|(_, oid)| oid)
}

/// Counts the scan of `table` that builds an index on it or checks its rows. A partitioned table has
/// no rows of its own to read.
pub(crate) fn count_table_scan(txn: &Txn, table: Oid) {
    if !txn.catalog().is_partitioned(table) {
        txn.count_full_scan(table);
    }
}

/// Table `oid` is in the catalog now: its indexes are built, each by a scan.
pub(crate) fn created(txn: &mut Txn, oid: Oid) {
    txn.created_table(oid);
    let indexes = txn.catalog().table_by_oid(oid).map_or(0, |t| t.indexes.len());
    (0..indexes).for_each(|_| count_table_scan(txn, oid));
}

/// `table` gets new files: its own, that of its TOAST relation and those of its indexes.
pub(crate) fn stored_anew(txn: &mut Txn, table: &TableDef) {
    if txn.catalog().is_partitioned(table.oid) {
        return;
    }
    txn.new_filenode(table.oid);
    if table.has_toast_relation {
        txn.new_filenode(toast_oid(table.oid));
    }
    table.indexes.iter().for_each(|i| txn.new_filenode(i.oid));
}

/// Table `oid` was copied, so every row has a value for every column (`RelationClearMissing`). `TRUNCATE` makes
/// new files too, but leaves the missing values.
pub(crate) fn missing_stored(txn: &mut Txn, oid: Oid) {
    let Some(table) = txn.catalog().table_by_oid(oid).filter(|t| t.columns.iter().any(ColumnDef::has_missing)) else { return };
    let mut def = TableDef::clone(table);
    def.columns.iter_mut().filter(|c| c.has_missing()).for_each(|c| c.missing_stored = true);
    txn.catalog_mut().replace_table(&def.qualified(), def);
}

/// `CLUSTER`, `VACUUM FULL` and `REFRESH MATERIALIZED VIEW` copy a table and build its indexes again.
/// `reads`: the copy is made from the table.
pub(crate) fn copied(txn: &mut Txn, table: &TableDef, reads: bool) {
    stored_anew(txn, table);
    missing_stored(txn, table.oid);
    (0..table.indexes.len() + usize::from(reads)).for_each(|_| count_table_scan(txn, table.oid));
}
