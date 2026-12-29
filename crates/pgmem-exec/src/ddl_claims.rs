//! What DDL waits for besides relation locks: another open transaction that inserted the same name
//! into a system catalog, or updated the same row of one. Postgres meets both when it writes the
//! row; pgmem compares the catalog before and after the statement and claims what is new.

use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, CatalogName, CatalogRow, Oid, QualName, Relation};
use pgmem_ir::{self as ir, CommentTarget, ObjectType, Statement};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::collections::BTreeSet;

type Key = (String, Vec<pgmem_types::GroupKey>);

fn text_key(index: &str, key: &str) -> Key {
    (index.to_owned(), vec![Value::Text(key.to_owned()).group_key()])
}

fn row_key(row: &CatalogRow) -> Key {
    text_key("row", &format!("{row:?}"))
}

/// The names of relations other open transactions have created.
pub fn relations_in_flight(txn: &Txn, catalog: &Catalog) -> BTreeSet<QualName> {
    txn.catalog_keys_of_others(pgmem_catalog::CLASS_NAME_INDEX).iter().filter_map(|k| catalog.relation_name_of(k)).collect()
}

/// A unique violation in a system catalog.
fn exists(name: &CatalogName) -> SqlError {
    SqlError::new(code::UNIQUE_VIOLATION, format!("duplicate key value violates unique constraint \"{}\"", name.index))
        .with_detail(format!("Key {} already exists.", name.shown))
}

/// The objects a statement locks (Postgres' `LockDatabaseObject`, a tuple lock for roles) before it
/// looks at them again: it goes on from what a transaction that had them committed.
fn locked_objects(stmt: &Statement, catalog: &Catalog) -> Vec<Oid> {
    let types = |names: &[ir::ObjectName]| -> Vec<Oid> {
        names.iter().filter_map(|n| catalog.lookup_type(n).ok().flatten().map(|t| t.oid)).collect()
    };
    let schema = |n: &str| catalog.schema(n).map(|s| s.oid);
    let functions = |name: &ir::ObjectName| -> Vec<Oid> {
        let named = |f: &&std::sync::Arc<pgmem_catalog::FunctionDef>| f.name == name.base() && name.schema().is_none_or(|s| s == f.schema);
        catalog.functions().filter(named).map(|f| f.oid).collect()
    };
    match stmt {
        Statement::Drop(d) => match d.object_type {
            ObjectType::Type | ObjectType::Domain => types(&d.names),
            ObjectType::Schema => d.names.iter().filter_map(|n| schema(n.base())).collect(),
            _ => Vec::new(),
        },
        Statement::DropFunction { items, kind, .. } => {
            let found = |(name, types): &(ir::ObjectName, Option<Vec<ir::TypeName>>)| {
                crate::functions::find_for_drop(catalog, name, types.as_deref(), *kind).ok().flatten()
            };
            items.iter().filter_map(found).map(|f| f.oid).collect()
        }
        Statement::AlterType(at) => types(std::slice::from_ref(&at.name)),
        Statement::AlterDomain(ad) => types(std::slice::from_ref(&ad.name)),
        Statement::SetSchema { object_type: ObjectType::Type | ObjectType::Domain, name, .. } => types(std::slice::from_ref(name)),
        Statement::AlterSchema { name, .. } => schema(name).into_iter().collect(),
        Statement::DropRole { names, .. } => names.iter().filter_map(|n| catalog.role(n).map(|r| r.oid)).collect(),
        Statement::Comment { target, name, .. } => match target {
            CommentTarget::Schema => schema(name.base()).into_iter().collect(),
            CommentTarget::Type | CommentTarget::Domain => types(std::slice::from_ref(name)),
            CommentTarget::Function(_) | CommentTarget::Aggregate(_) => functions(name),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// An `ALTER DOMAIN` that adds a constraint has chosen its name before it waits for another that adds one
/// of that name, on the unique index of `pg_constraint`.
fn constraint_taken(ad: &ir::AlterDomain, catalog: &Catalog, committed: &Catalog) -> SqlResult<()> {
    let (Ok(Some(domain)), Some(name)) = (catalog.lookup_type(&ad.name), crate::typeddl::added_constraint(ad, catalog)) else {
        return Ok(());
    };
    let now = committed.type_by_oid(domain.oid).map(|t| &t.kind);
    let Some(pgmem_catalog::TypeDefKind::Domain { not_null, checks, .. }) = now else { return Ok(()) };
    if not_null.as_ref() != Some(&name) && checks.iter().all(|c| c.name != name) {
        return Ok(());
    }
    Err(exists(&CatalogName {
        index: "pg_constraint_conrelid_contypid_conname_index",
        shown: format!("(conrelid, contypid, conname)=(0, {}, {name})", domain.oid),
        key: name,
    }))
}

/// A statement that updates the `pg_type` row of a type or domain fails if the transaction it waited for did
/// too, or dropped it. One that adds an attribute, a label or a constraint does not.
fn type_row_updated(stmt: &Statement, base: &Catalog, committed: &Catalog) -> SqlResult<()> {
    use ir::AlterDomainAction as A;
    let name = match stmt {
        Statement::AlterDomain(ad) => match ad.action {
            A::SetDefault(_) | A::DropDefault | A::SetNotNull { .. } | A::DropNotNull | A::Rename(_) => &ad.name,
            _ => return Ok(()),
        },
        Statement::AlterType(at) if matches!(at.action, ir::AlterTypeAction::Rename(_)) => &at.name,
        Statement::SetSchema { object_type: ObjectType::Type | ObjectType::Domain, name, .. } => name,
        _ => return Ok(()),
    };
    let Ok(Some(ty)) = base.lookup_type(name) else { return Ok(()) };
    let row = CatalogRow::Object(ty.oid);
    // The new constraint is what finds no domain.
    let adds_constraint = matches!(stmt, Statement::AlterDomain(ad) if matches!(ad.action, A::SetNotNull { .. }));
    if adds_constraint && !committed.has_row(&row) {
        return Ok(());
    }
    if updated_rows(base, committed).contains(&row) { Err(concurrently_updated(committed, &row)) } else { Ok(()) }
}

fn concurrently_updated(committed: &Catalog, row: &CatalogRow) -> SqlError {
    SqlError::internal(if committed.has_row(row) { "tuple concurrently updated" } else { "tuple concurrently deleted" })
}

/// Before the statement runs: waits for the transactions that have an object it locks. One that
/// waited is restarted, to start from what they committed.
pub fn lock_objects(stmt: &Statement, catalog: &Catalog, txn: &Txn) -> SqlResult<()> {
    let objects = locked_objects(stmt, catalog);
    if !objects.is_empty() {
        let waited = txn.claim_keys(0, objects.into_iter().map(|o| row_key(&CatalogRow::Object(o))).collect())?;
        if waited {
            let committed = txn.committed_catalog();
            if let Statement::AlterDomain(ad) = stmt {
                constraint_taken(ad, catalog, &committed)?;
            }
            type_row_updated(stmt, txn.catalog_base().map_or(catalog, |b| b), &committed)?;
            txn.restart_after_wait()?;
        }
    }
    let locker = txn.locker();
    crate::object_locks::before(stmt, catalog).into_iter().try_for_each(|(oid, mode)| locker.lock(oid, mode))
}

/// The rows that differ. Renaming a schema, function or attribute updates its own, not those of the objects that use it.
fn updated_rows(before: &Catalog, after: &Catalog) -> BTreeSet<CatalogRow> {
    let followed = crate::fielddeps::with_field_names_of(before, after);
    let before = followed.as_ref().unwrap_or(before);
    let functions = after.renamed_functions(before);
    if !functions.is_empty() && before.with_schemas_of(after, crate::ddl::rename_schema).is_none() {
        let mut followed = before.clone();
        crate::body_moves::rename_functions(&mut followed, &functions);
        let mut rows = after.updated_rows(&followed);
        rows.extend(functions.into_iter().map(|(oid, _)| CatalogRow::Object(oid)));
        return rows;
    }
    match before.with_schemas_of(after, crate::ddl::rename_schema) {
        None => after.updated_rows(before),
        Some((followed, schemas)) => {
            let mut rows = after.updated_rows(&followed);
            rows.extend(schemas.into_iter().map(CatalogRow::Object));
            rows
        }
    }
}

/// After the statement ran on `before`: waits for the transactions that created a name it created
/// or changed a catalog row it changed, and fails if they committed.
pub fn claim_changes(before: &Catalog, txn: &Txn) -> SqlResult<()> {
    if txn.catalog_base().is_none() {
        return Ok(());
    }
    let after = txn.catalog();
    let names = after.new_names(before);
    let rows = updated_rows(before, after);
    if names.is_empty() && rows.is_empty() {
        return Ok(());
    }
    let keys = names.iter().map(|n| text_key(n.index, &n.key)).chain(rows.iter().map(row_key)).collect();
    txn.claim_keys(0, keys)?;
    let committed = txn.committed_catalog();
    let Some(base) = txn.catalog_base().filter(|b| !std::sync::Arc::ptr_eq(b, &committed)) else { return Ok(()) };
    if let Some(name) = Catalog::taken_since(&names, base, &committed) {
        return Err(exists(name));
    }
    let theirs = updated_rows(base, &committed);
    match rows.intersection(&theirs).next() {
        None => Ok(()),
        Some(row) => match after.default_privileges_name(row) {
            Some(name) if !base.has_row(row) => Err(exists(&name)),
            _ => Err(concurrently_updated(&committed, row)),
        },
    }
}

/// Before a `CREATE TABLE`, `CREATE VIEW` or `CREATE SEQUENCE` runs: a second creator of a relation
/// name another open transaction is creating waits for it to end, as Postgres does on the unique
/// indexes of `pg_type` and `pg_class`: if the first one committed, it fails with 23505 (the name
/// is only visible to its snapshot after the wait); if it rolled back, the statement starts over,
/// holding the name, to read the rows committed while it waited. A name the statement's
/// catalog already has is not claimed: `IF NOT EXISTS` skips it, `OR REPLACE` and the error for an
/// existing name wait on the relation's lock, not on a key.
pub fn claim_created_name(stmt: &Statement, catalog: &Catalog, txn: &Txn) -> SqlResult<()> {
    let Some((schema, name, has_type)) = crate::lock_levels::created_name(stmt, catalog) else { return Ok(()) };
    if catalog.relation(&schema, &name).is_some() {
        return Ok(());
    }
    // `RangeVarGetAndCheckCreationNamespace`: the schema is not dropped or renamed until the end.
    if let Some(oid) = crate::object_locks::shared_schema(catalog, &schema) {
        txn.locker().lock(oid, crate::object_locks::CREATE_IN)?;
    }
    // The type is inserted first, so a table or view meets another one's name on its type.
    let mut names = Vec::new();
    if has_type {
        names.push(catalog.type_name_entry(&schema, &name));
    }
    names.push(catalog.class_name_entry(&schema, &name));
    if !txn.claim_keys(0, names.iter().map(|n| text_key(n.index, &n.key)).collect())? {
        return Ok(());
    }
    let committed = txn.committed_catalog();
    let base = txn.catalog_base().cloned().unwrap_or_else(|| std::sync::Arc::new(catalog.clone()));
    Catalog::taken_since(&names, &base, &committed).map_or_else(|| txn.restart_after_wait(), |n| Err(exists(n)))
}

/// The locks and names a DDL statement takes before it runs. One that had to wait is restarted.
pub fn lock_before(stmt: &Statement, catalog: &Catalog, txn: &Txn, env: &SessionEnv) -> SqlResult<()> {
    let locker = txn.locker();
    for (oid, mode) in crate::lock_levels::locks_before_name(stmt, catalog) {
        locker.lock(oid, mode)?;
    }
    claim_created_name(stmt, catalog, txn)?;
    // `RemoveRelations` locks the relation before what depends on it, its row type too: one that waits for
    // a user of the relation must not keep that user from the type.
    let relations_first = matches!(
        stmt,
        Statement::Drop(d) if matches!(d.object_type, ObjectType::Table | ObjectType::View | ObjectType::MaterializedView)
    );
    if !relations_first {
        lock_objects(stmt, catalog, txn)?;
    }
    for (oid, mode) in crate::lock_levels::ddl_locks(stmt, catalog) {
        locker.lock(oid, mode)?;
    }
    if relations_first {
        lock_objects(stmt, catalog, txn)?;
    }
    for (oid, mode) in crate::cascade_locks::locks(stmt, catalog, env) {
        locker.lock(oid, mode)?;
    }
    Ok(())
}

/// The tables whose `pg_class` row the statement that ran on `before` updates in place
/// (`index_update_stats`): it waits for a transaction that has updated the row, and keeps nothing.
fn updated_in_place(stmt: &Statement, before: &Catalog, after: &Catalog) -> Vec<Oid> {
    let relation = |name: &ir::ObjectName| before.find_relation(name).ok().flatten();
    match stmt {
        Statement::CreateIndex(ci) => match relation(&ci.table) {
            Some(Relation::Table(t)) => {
                let tables = std::iter::once(t.oid).chain(before.partition_descendants(t.oid).into_iter().map(|p| p.oid));
                let indexes = |c: &Catalog, t: Oid| c.table_by_oid(t).map_or(0, |t| t.indexes.len());
                tables.filter(|t| indexes(after, *t) != indexes(before, *t)).collect()
            }
            _ => Vec::new(),
        },
        Statement::Reindex(r) => match r.name.as_ref().filter(|_| r.kind != ir::ReindexKind::Schema).and_then(relation) {
            Some(Relation::Table(t)) => {
                std::iter::once(&t).chain(&before.partition_descendants(t.oid)).filter(|t| !t.indexes.is_empty()).map(|t| t.oid).collect()
            }
            Some(Relation::Index { table, .. }) => before.table_q(&table).map(|t| t.oid).into_iter().collect(),
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Waits for a transaction that updated the `pg_class` row of `relation`, as an update in place does.
pub(crate) fn await_relation_row(txn: &Txn, relation: Oid) -> SqlResult<()> {
    let (index, key) = row_key(&CatalogRow::Object(relation));
    txn.await_key(&std::sync::Arc::new((0, index.into(), key)))
}

/// The locks a DDL statement that ran on `before` keeps on what its definitions use and on what it created. The
/// former may restart the statement: what it created would be locked under an OID that is gone then.
pub fn lock_created(stmt: &Statement, before: &Catalog, txn: &Txn) -> SqlResult<()> {
    crate::object_locks::after(before, txn)?;
    for table in updated_in_place(stmt, before, txn.catalog()) {
        await_relation_row(txn, table)?;
    }
    for (oid, mode) in crate::lock_levels::created_locks(stmt, before, txn.catalog()) {
        txn.lock_relation(oid, mode)?;
    }
    Ok(())
}
