//! ALTER TABLE attribute actions that only record catalog state (no physical effect):
//! `SET STATISTICS | STORAGE | COMPRESSION`, `REPLICA IDENTITY`, `CLUSTER ON`,
//! `SET WITHOUT CLUSTER` and `SET [UN]LOGGED`.

use crate::catalog_views::type_storage;
use crate::cluster::{check_clusterable, find_index};
use crate::eval::StatementState;
use pgmem_catalog::{ConstraintKind, QualName, TableDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};

pub(crate) const SYSTEM_COLUMNS: [&str; 6] = ["tableoid", "cmax", "xmax", "cmin", "xmin", "ctid"];

/// Applies `action` if it is one of the attribute actions; Ok(false) for any other.
pub(crate) fn apply(
    txn: &mut Txn,
    current: &QualName,
    table: &TableDef,
    action: &ir::AlterTableAction,
    state: &StatementState,
) -> SqlResult<bool> {
    use ir::AlterTableAction as A;
    let mut def = table.clone();
    // The action the partitions get too, when it recurses.
    let mut child_action = None;
    match action {
        A::SetStatistics { column, target } => {
            let ir::StatisticsColumn::Name(name) = column else {
                return Err(SqlError::feature_not_supported("cannot refer to non-index column by number"));
            };
            let stattarget = crate::alter_table::statistics_target(*target, state)?;
            let i = column_index(&def, name)?;
            if def.columns[i].generated.is_some() && def.columns[i].generated_kind == pgmem_ir::GeneratedKind::Virtual {
                return Err(SqlError::feature_not_supported(format!(
                    "cannot alter statistics on virtual generated column \"{}\"",
                    def.columns[i].name
                )));
            }
            def.columns[i].stattarget = stattarget;
            let target = stattarget.map_or(-1, i64::from);
            child_action = Some(A::SetStatistics { column: column.clone(), target });
        }
        A::SetStorage { column, storage } => {
            let i = column_index(&def, column)?;
            def.columns[i].storage = storage_code(&def.columns[i].ty, def.columns[i].typmod, storage)?;
            child_action = Some(action.clone());
        }
        A::SetCompression { column, method } => {
            let i = column_index(&def, column)?;
            def.columns[i].compression = compression_code(&def.columns[i].ty, def.columns[i].typmod, method)?;
            // Postgres does not propagate SET COMPRESSION to inheritance or partition children.
        }
        A::ReplicaIdentity { kind, index } => {
            let chosen = match index {
                Some(name) => Some(find_index(txn.catalog(), &def, name)?),
                None => None,
            };
            if let Some(pos) = chosen {
                let idx = &def.indexes[pos];
                let deferrable = def.constraints.iter().any(|c| c.name == idx.name && c.deferrable);
                if !idx.unique {
                    return Err(SqlError::new(
                        code::WRONG_OBJECT_TYPE,
                        format!("cannot use non-unique index \"{}\" as replica identity", idx.name),
                    ));
                }
                if deferrable {
                    return Err(SqlError::feature_not_supported(format!(
                        "cannot use non-immediate index \"{}\" as replica identity",
                        idx.name
                    )));
                }
                if !idx.exprs.is_empty() {
                    return Err(SqlError::feature_not_supported(format!(
                        "cannot use expression index \"{}\" as replica identity",
                        idx.name
                    )));
                }
                if idx.predicate.is_some() {
                    return Err(SqlError::feature_not_supported(format!("cannot use partial index \"{}\" as replica identity", idx.name)));
                }
                if let Some(&c) = idx.columns.iter().find(|&&c| !def.columns[c].not_null) {
                    return Err(SqlError::new(
                        code::WRONG_OBJECT_TYPE,
                        format!(
                            "index \"{}\" cannot be used as replica identity because column \"{}\" is nullable",
                            idx.name, def.columns[c].name
                        ),
                    ));
                }
            }
            for (i, idx) in def.indexes.iter_mut().enumerate() {
                idx.replica = chosen == Some(i);
            }
            def.replident = *kind;
        }
        A::ClusterOn(index) => {
            if txn.catalog().partition_key(def.oid).is_some() {
                return Err(SqlError::feature_not_supported("cannot mark index clustered in partitioned table"));
            }
            let chosen = match index {
                Some(name) => {
                    let pos = find_index(txn.catalog(), &def, name)?;
                    check_clusterable(&def.indexes[pos])?;
                    Some(pos)
                }
                None => None,
            };
            for (i, idx) in def.indexes.iter_mut().enumerate() {
                idx.clustered = chosen == Some(i);
            }
        }
        A::SetUnlogged(unlogged) => {
            let cat = txn.catalog();
            if def.schema.starts_with("pg_temp_") {
                return Err(SqlError::new(
                    code::INVALID_TABLE_DEFINITION,
                    format!("cannot change logged status of table \"{}\" because it is temporary", def.name),
                ));
            }
            if def.unlogged != *unlogged {
                // A permanent table may only reference permanent tables: an unlogged table
                // cannot be referenced by a logged one, and a logged one cannot reference it.
                let (word, other) = if *unlogged { ("unlogged", "logged") } else { ("logged", "unlogged") };
                for t in cat.tables() {
                    for c in &t.constraints {
                        let ConstraintKind::ForeignKey { ref_table, .. } = &c.kind else { continue };
                        let referenced = cat.table_q(ref_table);
                        let (referencing, target) = (&**t, referenced.map(|r| &**r));
                        let peer = if *unlogged && target.is_some_and(|r| r.oid == def.oid) {
                            Some(referencing)
                        } else if !*unlogged && referencing.oid == def.oid {
                            target
                        } else {
                            None
                        };
                        if let Some(p) = peer
                            && p.oid != def.oid
                            && p.unlogged != *unlogged
                            && !p.schema.starts_with("pg_temp_")
                        {
                            return Err(SqlError::new(
                                code::INVALID_TABLE_DEFINITION,
                                format!(
                                    "could not change table \"{}\" to {word} because it references {other} table \"{}\"",
                                    def.name, p.name
                                ),
                            ));
                        }
                    }
                }
            }
            if def.unlogged != *unlogged {
                crate::scan_counts::stored_anew(txn, &def);
                state.row_checks.borrow_mut().get_or_insert_default().rewritten(def.oid);
            }
            def.unlogged = *unlogged;
        }
        _ => return Ok(false),
    }
    let oid = def.oid;
    txn.catalog_mut().replace_table(current, def);
    if let Some(child) = child_action {
        let partitions: Vec<QualName> = txn.catalog().partitions(oid).into_iter().map(|(t, _)| t.qualified()).collect();
        for p in partitions {
            let t = txn.catalog().table_q(&p).cloned().ok_or_else(|| SqlError::undefined_table(&p.name))?;
            apply(txn, &p, &t, &child, state)?;
        }
    }
    Ok(true)
}

/// The stored `attstorage` value for `storage` on a column of `ty` (Postgres'
/// `SetStorage`/inline `STORAGE` validation).
pub(crate) fn storage_code(ty: &pgmem_types::Type, typmod: i32, storage: &str) -> SqlResult<Option<char>> {
    let (len, _, _, default, _) = type_storage(ty);
    let chosen = match storage.to_ascii_lowercase().as_str() {
        "plain" => Some('p'),
        "external" => Some('e'),
        "extended" => Some('x'),
        "main" => Some('m'),
        "default" => None,
        _ => return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid storage type \"{storage}\""))),
    };
    if len != -1 && chosen.is_some_and(|c| c != 'p') {
        return Err(SqlError::feature_not_supported(format!(
            "column data type {} can only have storage PLAIN",
            crate::deparse::pg::format_type(ty, typmod)
        )));
    }
    Ok(chosen.filter(|c| *c != default))
}

/// The stored `attcompression` value for `method` on a column of `ty` (Postgres'
/// `SetCompression`/inline `COMPRESSION` validation).
pub(crate) fn compression_code(ty: &pgmem_types::Type, typmod: i32, method: &str) -> SqlResult<Option<char>> {
    let (_, _, _, default, _) = type_storage(ty);
    if !matches!(default, 'x' | 'm') {
        return Err(SqlError::feature_not_supported(format!(
            "column data type {} does not support compression",
            crate::deparse::pg::format_type(ty, typmod)
        )));
    }
    match method.to_ascii_lowercase().as_str() {
        "default" => Ok(None),
        "pglz" => Ok(Some('p')),
        "lz4" => Ok(Some('l')),
        _ => Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid compression method \"{method}\""))),
    }
}

fn column_index(def: &TableDef, name: &str) -> SqlResult<usize> {
    def.column_index(name).ok_or_else(|| {
        if SYSTEM_COLUMNS.contains(&name) {
            SqlError::feature_not_supported(format!("cannot alter system column \"{name}\""))
        } else {
            SqlError::undefined_column(&format!("\"{name}\" of relation \"{}\"", def.name))
        }
    })
}
