//! The locks on objects that are not relations (Postgres' `LockDatabaseObject`): a statement that makes
//! something use a type, function or schema keeps others from dropping it until the transaction ends, and
//! waits for one that is dropping it. They are kept with the relation locks, by OID.
//!
//! Every use locked is one that `DROP` itself finds, so that a `DROP` that waited is refused as one that
//! runs afterwards. Not locked yet are a function in a view, a CHECK constraint or an index, and an
//! argument's type: COMMIT still refuses the merge (`pgmem_catalog`'s `merge.rs`).

use crate::catalog_views::{NAMESPACE_CLASS_OID, PROC_CLASS_OID, TYPE_CLASS_OID, rule_types, trigger_when_users};
use crate::lock_levels::{ACCESS_EXCLUSIVE, ACCESS_SHARE, ROW_EXCLUSIVE, SHARE};
use pgmem_catalog::{Catalog, FunctionDef, Oid, SubtypeDiff, TableDef, TypeDef, TypeDefKind};
use pgmem_ir::{self as ir, ObjectType, Statement};
use pgmem_storage::locks::{RelationLock, TableLockMode};
use pgmem_storage::{Isolation, Txn};
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::collections::BTreeSet;

/// Held on what a definition uses: conflicts with `DROP`.
const USE: TableLockMode = ACCESS_SHARE;
/// Held on the schema of a new relation: conflicts with `DROP SCHEMA`, and with a rename, after which the
/// statement looks for the schema again. Other objects follow a renamed schema (`Catalog::follow_schemas`).
pub(crate) const CREATE_IN: TableLockMode = ROW_EXCLUSIVE;
const RENAME: TableLockMode = SHARE;
const DROP: TableLockMode = ACCESS_EXCLUSIVE;

/// The catalog of the object a lock is on and the mode Postgres has for it, or None for a relation.
pub(crate) fn shown(catalog: &Catalog, lock: &RelationLock) -> Option<(Oid, TableLockMode)> {
    let class = if catalog.schema_by_oid(lock.relation).is_some() {
        NAMESPACE_CLASS_OID
    } else if catalog.function_by_oid(lock.relation).is_some() {
        PROC_CLASS_OID
    } else if catalog.type_by_oid(lock.relation).is_some() {
        TYPE_CLASS_OID
    } else {
        return None;
    };
    Some((class, if lock.mode <= CREATE_IN { ACCESS_SHARE } else { ACCESS_EXCLUSIVE }))
}

/// The schema `name` if other sessions use it too.
pub(crate) fn shared_schema(catalog: &Catalog, name: &str) -> Option<Oid> {
    catalog.schema(name).filter(|s| !s.name.starts_with("pg_temp_")).map(|s| s.oid)
}

/// The locks `stmt` takes before it runs.
pub(crate) fn before(stmt: &Statement, catalog: &Catalog) -> Vec<(Oid, TableLockMode)> {
    match stmt {
        Statement::AlterSchema { name, rename_to: Some(_) } => shared_schema(catalog, name).map(|oid| (oid, RENAME)).into_iter().collect(),
        // As for `CREATE TABLE` (`claim_created_name`): a composite type is a relation too.
        Statement::SetSchema { object_type, schema, .. } if !matches!(object_type, ObjectType::Type | ObjectType::Domain) => {
            shared_schema(catalog, schema).map(|oid| (oid, CREATE_IN)).into_iter().collect()
        }
        Statement::CreateType(ct) if matches!(ct.kind, ir::CreateTypeKind::Composite(_)) => {
            let schema = match ct.name.schema() {
                None => catalog.creation_schema(&ct.name),
                Some(schema) => catalog.target_schema(schema, ct.name.base()),
            };
            schema.ok().and_then(|s| shared_schema(catalog, &s)).map(|oid| (oid, CREATE_IN)).into_iter().collect()
        }
        Statement::DropFunction { items, kind, .. } => {
            let found = |(name, types): &(ir::ObjectName, Option<Vec<ir::TypeName>>)| {
                crate::functions::find_for_drop(catalog, name, types.as_deref(), *kind).ok().flatten()
            };
            items.iter().filter_map(found).map(|f| (f.oid, DROP)).collect()
        }
        Statement::Drop(d) => match d.object_type {
            ObjectType::Type | ObjectType::Domain => {
                let mut out = d.names.iter().filter_map(|n| catalog.lookup_type(n).ok().flatten()).map(|t| t.oid).collect();
                if d.cascade {
                    types_over(catalog, &mut out);
                }
                out.into_iter().map(|oid| (oid, DROP)).collect()
            }
            ObjectType::Schema => {
                let schemas: Vec<_> = d.names.iter().filter_map(|n| catalog.schema(n.base())).collect();
                let mut out: Vec<Oid> = schemas.iter().map(|s| s.oid).collect();
                if d.cascade {
                    schemas.iter().for_each(|s| members(catalog, &s.name, &mut out));
                    types_over(catalog, &mut out);
                }
                out.into_iter().map(|oid| (oid, DROP)).collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// Adds the types that a CASCADE drops with the types in `oids`: domains and ranges over them.
fn types_over(catalog: &Catalog, oids: &mut Vec<Oid>) {
    let mut next = 0;
    while let Some(oid) = oids.get(next).copied() {
        next += 1;
        if catalog.type_by_oid(oid).is_none() {
            continue;
        }
        for (dependent, _) in crate::typeddl::dependents(catalog, oid) {
            if let Some(over) = dependent.type_oid().filter(|over| !oids.contains(over)) {
                oids.push(over);
            }
        }
    }
}

/// The relations, types and functions in a schema.
fn members(catalog: &Catalog, schema: &str, out: &mut Vec<Oid>) {
    for t in catalog.tables().filter(|t| t.schema == schema) {
        out.push(t.oid);
        out.extend(t.indexes.iter().map(|i| i.oid));
    }
    out.extend(catalog.views().filter(|v| v.schema == schema).map(|v| v.oid));
    out.extend(catalog.sequences().filter(|s| s.schema == schema).map(|s| s.oid));
    out.extend(catalog.types().filter(|t| t.schema == schema).map(|t| t.oid));
    out.extend(catalog.functions().filter(|f| f.schema == schema).map(|f| f.oid));
}

/// After a statement ran on the catalog `before`: locks what it dropped, and what the definitions it made
/// or changed use now. Fails if another transaction has dropped one of those.
pub(crate) fn after(before: &Catalog, txn: &Txn) -> SqlResult<()> {
    let Some(base) = txn.catalog_base() else { return Ok(()) };
    let now = txn.catalog();
    for oid in now.lost_objects(before) {
        // Nobody else knows an object of this transaction.
        if kind(base, oid).is_some() {
            txn.lock_relation(oid, DROP)?;
        }
    }
    let had = Uses::of(before, &before.definitions_since(now));
    for (oid, mode) in Uses::of(now, &now.definitions_since(before)).0.difference(&had.0) {
        let Some(what) = kind(base, *oid) else { continue };
        let waited = txn.lock_relation(*oid, *mode)?;
        // A stricter level's snapshot may be older than the statement: COMMIT refuses it.
        if (waited || txn.isolation() == Isolation::ReadCommitted) && kind(&txn.committed_catalog(), *oid).is_none() {
            return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("referenced {what} was concurrently dropped")));
        }
    }
    Ok(())
}

/// What the object is called, if `catalog` has it.
fn kind(catalog: &Catalog, oid: Oid) -> Option<&'static str> {
    if catalog.schema_by_oid(oid).is_some() {
        Some("schema")
    } else if catalog.function_by_oid(oid).is_some() {
        Some("function")
    } else {
        catalog.type_by_oid(oid).map(|_| "type")
    }
}

/// The objects definitions use, and the lock on each.
#[derive(Default)]
struct Uses(BTreeSet<(Oid, TableLockMode)>);

impl Uses {
    /// Those of the definitions in `defs`, which are of `catalog`.
    fn of(catalog: &Catalog, defs: &Catalog) -> Uses {
        let mut out = Uses::default();
        for t in defs.tables() {
            out.schema(catalog, &t.schema, CREATE_IN);
            out.table(catalog, t);
        }
        for v in defs.views() {
            out.schema(catalog, &v.schema, CREATE_IN);
            out.query(catalog, &v.query, &v.constants);
        }
        for t in defs.types() {
            out.schema(catalog, &t.schema, USE);
            out.type_def(t);
        }
        for f in defs.functions() {
            out.schema(catalog, &f.schema, USE);
        }
        for s in defs.statistics() {
            out.schema(catalog, &s.schema, USE);
        }
        for c in defs.collations() {
            out.schema(catalog, &c.schema, USE);
        }
        for c in defs.casts() {
            out.ty(&c.source);
            out.ty(&c.target);
            out.oids(c.function);
        }
        for t in defs.triggers().filter(|t| t.parent == 0) {
            let (functions, types) = trigger_when_users(catalog, t);
            out.oids(functions.into_iter().chain(types).chain([t.function]));
        }
        out.oids(defs.event_triggers().map(|t| t.function));
        for p in defs.policies() {
            out.oids(p.exprs().flat_map(|e| e.pins.functions.iter().map(|(_, oid)| *oid)));
        }
        for r in defs.rules() {
            out.oids(r.pins.functions.iter().map(|(_, oid)| *oid).chain(rule_types(catalog, r)));
        }
        out
    }

    fn oids(&mut self, oids: impl IntoIterator<Item = Oid>) {
        self.0.extend(oids.into_iter().map(|oid| (oid, USE)));
    }

    fn schema(&mut self, catalog: &Catalog, name: &str, mode: TableLockMode) {
        self.0.extend(shared_schema(catalog, name).map(|oid| (oid, mode)));
    }

    fn ty(&mut self, ty: &Type) {
        match ty {
            Type::Array(element) => self.ty(element),
            Type::Enum(oid) | Type::Domain(oid) | Type::Composite(oid) | Type::Range(oid) | Type::Multirange(oid) => self.oids([*oid]),
            _ => {}
        }
    }

    /// A type name in an expression.
    fn named(&mut self, catalog: &Catalog, name: &ir::TypeName) {
        if name.schema.is_some()
            && let Ok((ty, _)) = crate::bind::resolve_type_name(catalog, name)
        {
            self.ty(&ty);
        }
    }

    fn query(&mut self, catalog: &Catalog, query: &ir::Query, constants: &[Oid]) {
        query.clone().walk_types_mut(&mut |name| self.named(catalog, name));
        self.oids(constants.iter().copied().filter(|oid| catalog.type_by_oid(*oid).is_some()));
    }

    fn table(&mut self, catalog: &Catalog, t: &TableDef) {
        if let Some(m) = &t.matview {
            return self.query(catalog, &m.query, &m.constants);
        }
        self.oids(t.of_type);
        for (_, c) in t.live_columns() {
            self.ty(&c.ty);
            if let Some(default) = &c.default {
                default.clone().walk_types_mut(&mut |name| self.named(catalog, name));
                self.oids(called(catalog, default));
            }
        }
    }

    fn type_def(&mut self, t: &TypeDef) {
        match &t.kind {
            TypeDefKind::Domain { base, .. } => self.ty(base),
            TypeDefKind::Range { subtype, subdiff, .. } => {
                self.ty(subtype);
                self.oids(subdiff.iter().filter_map(|d| if let SubtypeDiff::User(oid) = d { Some(*oid) } else { None }));
            }
            TypeDefKind::Composite { fields, .. } => fields.iter().for_each(|f| self.ty(&f.ty)),
            TypeDefKind::Enum { .. } | TypeDefKind::Multirange { .. } => {}
        }
    }
}

/// The user functions a default calls, as `deps::defaults_using_function` finds them. Which overload a call
/// is of is not stored: one that may be of several is left out.
fn called(catalog: &Catalog, default: &ir::Expr) -> Vec<Oid> {
    let mut out = Vec::new();
    default.walk(&mut |e| {
        let ir::Expr::Function(call) = e else { return };
        let fits = |f: &&std::sync::Arc<FunctionDef>| {
            f.name == call.name.base() && call.name.schema().is_none_or(|s| s == f.schema) && call.args.len() <= f.input_types().len()
        };
        let mut found = catalog.functions().filter(fits);
        if let (Some(f), None) = (found.next(), found.next()) {
            out.push(f.oid);
        }
    });
    out
}
