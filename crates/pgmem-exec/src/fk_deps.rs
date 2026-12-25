//! Foreign keys depend on the unique index of the key they reference: DROP CONSTRAINT and DROP
//! INDEX of it are refused, or with CASCADE drop the foreign keys too. `column_drop` has DROP COLUMN.

use crate::ddl::{cascade_notice, dependents_error, display_name, drop_fk};
use crate::session::Notice;
use pgmem_catalog::{Catalog, ConstraintKind, Oid, QualName, TableDef};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;

/// A foreign key: its table and constraint name.
pub(crate) type Fk = (QualName, String);

/// The foreign keys using index `index`, in creation order.
pub(crate) fn on_index(cat: &Catalog, index: Oid) -> Vec<Fk> {
    let mut out: Vec<(Oid, Fk)> = cat
        .tables()
        .flat_map(|o| {
            // A partition's copy goes with its parent's.
            o.constraints.iter().filter(|c| cat.foreign_key_parent(c.oid).is_none()).filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { ref_index, .. } if *ref_index == index => Some((c.oid, (o.qualified(), c.name.clone()))),
                _ => None,
            })
        })
        .collect();
    out.sort_by_key(|(oid, _)| *oid);
    out.into_iter().map(|(_, fk)| fk).collect()
}

/// Refuses to drop `what` (`"constraint"`, `"index"`) named `name` while `fks`
/// depend on it (as `on`, e.g. `index t_pkey`), or with CASCADE drops them.
pub(crate) fn drop_dependents(
    txn: &mut Txn,
    fks: &[Fk],
    (what, name, on): (&str, &str, &str),
    cascade: bool,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    if fks.is_empty() {
        return Ok(());
    }
    let members: Vec<String> = fks.iter().map(|(t, con)| format!("constraint {con} on table {}", display_name(txn.catalog(), t))).collect();
    if !cascade {
        let lines: Vec<String> = members.iter().map(|m| format!("{m} depends on {on}")).collect();
        return Err(dependents_error(what, name, lines.join("\n")));
    }
    for (t, con) in fks {
        drop_fk(txn, t, con);
    }
    notices.push(cascade_notice(&members));
    Ok(())
}

/// How a dependency on index `index` of `table` is reported. On a partitioned table the
/// foreign key also has a clone per partition, on that partition's index; Postgres reports
/// the one on the newest index of the tree.
pub(crate) fn reported_index(cat: &Catalog, table: &TableDef, index: &str) -> String {
    let mut shown = QualName::new(&table.schema, index);
    if let Some(idx) = table.indexes.iter().find(|i| i.name == index) {
        let mut newest = idx.oid;
        let mut stack = cat.index_children(idx.oid);
        while let Some(oid) = stack.pop() {
            if let Some((t, i)) = cat.index_by_oid(oid) {
                if oid > newest {
                    newest = oid;
                    shown = QualName::new(&t.schema, &i.name);
                }
                stack.extend(cat.index_children(oid));
            }
        }
    }
    display_name(cat, &shown)
}

/// ALTER TABLE ... DROP CONSTRAINT of a primary key or unique constraint foreign keys use.
pub(crate) fn drop_key_constraint(txn: &mut Txn, table: &TableDef, name: &str, cascade: bool, notices: &mut Vec<Notice>) -> SqlResult<()> {
    let is_key = table
        .constraints
        .iter()
        .any(|c| c.name == name && matches!(c.kind, ConstraintKind::PrimaryKey { .. } | ConstraintKind::Unique { .. }));
    if !is_key {
        return Ok(());
    }
    let Some(oid) = table.indexes.iter().find(|i| i.name == name).map(|i| i.oid) else { return Ok(()) };
    let cat = txn.catalog();
    let fks = on_index(cat, oid);
    let shown = display_name(cat, &table.qualified());
    let index = reported_index(cat, table, name);
    drop_dependents(txn, &fks, ("constraint", &format!("{name} on table {shown}"), &format!("index {index}")), cascade, notices)
}
