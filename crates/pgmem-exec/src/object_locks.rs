//! The locks on objects that are not relations (Postgres' `LockDatabaseObject`): a statement that makes
//! something use a type, function, collation or schema keeps others from dropping it until the transaction ends, and
//! waits for one that is dropping it. They are kept with the relation locks, by OID. The row type of a
//! table or view has a lock of its own, which `DROP TABLE` takes too.
//!
//! `ALTER FUNCTION ... RENAME`, `SET SCHEMA` and `OWNER TO` lock the function as a `DROP` does. What waited
//! for one goes on with the function under its new name.
//!
//! Only uses that `DROP` itself finds are locked, so that a `DROP` that waited is refused as one that
//! runs afterwards.

use crate::catalog_views::{
    self as views, COLLATION_CLASS_OID, NAMESPACE_CLASS_OID, PROC_CLASS_OID, TYPE_CLASS_OID, rule_objects, trigger_when_relations,
    trigger_when_users,
};
use crate::lock_levels::{ACCESS_EXCLUSIVE, ACCESS_SHARE, ROW_EXCLUSIVE, SHARE};
use pgmem_catalog::{Catalog, FuncReturn, Oid, SubtypeDiff, TableDef, TypeDef, TypeDefKind};
use pgmem_ir::{self as ir, ObjectType, Statement};
use pgmem_storage::Txn;
use pgmem_storage::locks::{RelationLock, TableLockMode};
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::collections::BTreeSet;

/// Held on what a definition uses: conflicts with `DROP`.
const USE: TableLockMode = ACCESS_SHARE;
/// Held on the schema of a new relation, and by `GRANT ... ON SCHEMA`: conflicts with `DROP SCHEMA`, and with a
/// rename, after which the statement looks for the schema again. Other objects follow a renamed schema (`Catalog::follow_schemas`),
/// and all follow a renamed function (`Catalog::follow_functions`).
pub(crate) const CREATE_IN: TableLockMode = ROW_EXCLUSIVE;
const RENAME: TableLockMode = SHARE;
const DROP: TableLockMode = ACCESS_EXCLUSIVE;

/// The catalog of the object a lock is on and the mode Postgres has for it, or None for a relation.
pub(crate) fn shown(catalog: &Catalog, lock: &RelationLock) -> Option<(Oid, TableLockMode)> {
    let class = if catalog.schema_by_oid(lock.relation).is_some() {
        NAMESPACE_CLASS_OID
    } else if catalog.function_by_oid(lock.relation).is_some() {
        PROC_CLASS_OID
    } else if catalog.collation_by_oid(lock.relation).is_some() {
        COLLATION_CLASS_OID
    } else if is_type(catalog, lock.relation) {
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
        Statement::AlterFunction { name, types, kind, actions } => {
            use ir::AlterFunctionAction as A;
            // Every other action only updates the function's row.
            let locks = actions.iter().any(|a| matches!(a, A::RenameTo(_) | A::SetSchema(_) | A::OwnerTo(_)));
            let found = || crate::functions::find_for_drop(catalog, name, types.as_deref(), *kind).ok().flatten();
            locks.then(found).flatten().map(|f| (f.oid, DROP)).into_iter().collect()
        }
        Statement::Grant(g) => match &g.target {
            ir::GrantTarget::Functions(functions) => {
                let found = |(name, types): &(ir::ObjectName, Option<Vec<ir::TypeName>>)| {
                    crate::functions::find_for_drop(catalog, name, types.as_deref(), ir::RoutineKind::Routine).ok().flatten()
                };
                functions.iter().filter_map(found).map(|f| (f.oid, USE)).collect()
            }
            ir::GrantTarget::Types(names) | ir::GrantTarget::Domains(names) => {
                names.iter().filter_map(|n| catalog.lookup_type(n).ok().flatten()).map(|t| (t.oid, USE)).collect()
            }
            ir::GrantTarget::Schemas(names) => names.iter().filter_map(|n| shared_schema(catalog, n)).map(|oid| (oid, CREATE_IN)).collect(),
            _ => Vec::new(),
        },
        // New columns of these would hide values from the check.
        Statement::AlterDomain(ad) if crate::typeddl::checks_values(&ad.action) => {
            let domain = catalog.lookup_type(&ad.name).ok().flatten();
            let types = domain.map(|d| crate::typeddl::types_with_domain(catalog, d.oid)).unwrap_or_default();
            types.into_iter().map(|oid| (oid, DROP)).collect()
        }
        Statement::DropCollation { names, .. } => {
            names.iter().filter_map(|n| crate::collation::find(catalog, n).ok().flatten()).map(|oid| (oid, DROP)).collect()
        }
        Statement::Drop(d) => match d.object_type {
            ObjectType::Type | ObjectType::Domain => {
                let mut out: Vec<Oid> = d.names.iter().filter_map(|n| catalog.lookup_type(n).ok().flatten()).map(|t| t.oid).collect();
                if d.cascade {
                    users(catalog, &mut out);
                }
                // A range type's multirange type and constructors go with it.
                let with_type = |oid: &Oid| match &catalog.type_by_oid(*oid)?.kind {
                    TypeDefKind::Range { multirange, .. } => {
                        Some(catalog.range_functions(*oid).map(|f| f.oid).chain([*multirange]).collect::<Vec<_>>())
                    }
                    _ => None,
                };
                let with_types: Vec<Oid> = out.iter().filter_map(with_type).flatten().collect();
                out.extend(with_types);
                out.into_iter().map(|oid| (oid, DROP)).collect()
            }
            ObjectType::Schema => {
                let schemas: Vec<_> = d.names.iter().filter_map(|n| catalog.schema(n.base())).collect();
                let mut out: Vec<Oid> = schemas.iter().map(|s| s.oid).collect();
                if d.cascade {
                    schemas.iter().for_each(|s| members(catalog, &s.name, &mut out));
                }
                out.into_iter().map(|oid| (oid, DROP)).collect()
            }
            ObjectType::Table | ObjectType::View | ObjectType::MaterializedView => {
                let named = d.names.iter().filter_map(|n| Some(catalog.find_relation(n).ok()??.oid()));
                let relations = named.flat_map(|oid| {
                    [oid].into_iter().chain(crate::readers::partitions(catalog, oid).into_iter().map(|p| p.oid)).collect::<Vec<_>>()
                });
                let relations: Vec<Oid> = relations.collect();
                let mut out: Vec<Oid> = relations.iter().filter_map(|oid| rowtype(catalog, *oid)).collect();
                if d.cascade {
                    users(catalog, &mut out);
                    let functions = out.iter().copied().filter(|oid| catalog.function_by_oid(*oid).is_some()).collect();
                    let named = relations.len();
                    let going = crate::relation_drop::Going::with(catalog, relations, functions);
                    let more: Vec<Oid> = going.relations.into_iter().skip(named).filter_map(|oid| rowtype(catalog, oid)).collect();
                    out.extend(more.into_iter().chain(going.functions));
                }
                out.into_iter().map(|oid| (oid, DROP)).collect()
            }
            _ => Vec::new(),
        },
        _ => Vec::new(),
    }
}

/// The row type of relation `oid`, if it has one.
fn rowtype(catalog: &Catalog, oid: Oid) -> Option<Oid> {
    Some(views::rowtype_oid_of(oid)).filter(|ty| views::rowtype_relation(catalog, *ty).is_some())
}

/// The relation whose columns are the attributes of the composite or row type `oid`.
fn relation_of(catalog: &Catalog, oid: Oid) -> Option<Oid> {
    match catalog.type_by_oid(oid).map(|t| &t.kind) {
        Some(TypeDefKind::Composite { relid, .. }) => Some(*relid),
        Some(_) => None,
        None => views::rowtype_relation(catalog, oid).map(|(relation, _)| relation),
    }
}

/// Whether `oid` is a type of `catalog`, or a relation's row type.
fn is_type(catalog: &Catalog, oid: Oid) -> bool {
    catalog.type_by_oid(oid).is_some() || views::rowtype_relation(catalog, oid).is_some()
}

/// What to lock for a use of the type, collation or schema `oid`: of an array type the element type, which it
/// goes with.
pub(crate) fn locked(catalog: &Catalog, oid: Oid) -> Option<Oid> {
    if let Some(schema) = catalog.schema_by_oid(oid) {
        return shared_schema(catalog, &schema.name);
    }
    if catalog.collation_by_oid(oid).is_some() {
        return Some(oid);
    }
    if let Some((relation, _)) = views::rowtype_relation(catalog, oid) {
        return Some(views::rowtype_oid_of(relation));
    }
    // Found by the OID of its array type too.
    catalog.type_by_oid(oid).map(|t| t.oid)
}

/// Adds the types and functions that a CASCADE drops with the types in `oids`.
fn users(catalog: &Catalog, oids: &mut Vec<Oid>) {
    let mut listed = Vec::new();
    for oid in oids.iter().filter(|oid| is_type(catalog, **oid)) {
        crate::typeddl::listed_objects(catalog, *oid, &[], &mut listed);
    }
    for (oid, sub) in listed {
        let dropped = catalog.type_by_oid(oid).is_some() || catalog.function_by_oid(oid).is_some();
        if sub == 0 && dropped && !oids.contains(&oid) {
            oids.push(oid);
        }
    }
}

/// The relations, their row types, the types, the functions and the collations in a schema.
fn members(catalog: &Catalog, schema: &str, out: &mut Vec<Oid>) {
    for t in catalog.tables().filter(|t| t.schema == schema) {
        out.extend([t.oid, views::rowtype_oid_of(t.oid)]);
        out.extend(t.indexes.iter().map(|i| i.oid));
    }
    out.extend(catalog.views().filter(|v| v.schema == schema).flat_map(|v| [v.oid, views::rowtype_oid_of(v.oid)]));
    out.extend(catalog.sequences().filter(|s| s.schema == schema).map(|s| s.oid));
    out.extend(catalog.types().filter(|t| t.schema == schema).map(|t| t.oid));
    out.extend(catalog.functions().filter(|f| f.schema == schema).map(|f| f.oid));
    out.extend(catalog.collations().filter(|c| c.schema == schema).map(|c| c.oid));
}

/// After a statement ran on the catalog `before`: locks what it dropped, and what the definitions it made
/// or changed use now. Fails if another transaction has dropped one of those.
pub(crate) fn after(before: &Catalog, txn: &Txn) -> SqlResult<()> {
    let Some(base) = txn.catalog_base() else { return Ok(()) };
    let now = txn.catalog();
    let rowtypes = now.lost_relations(before).into_iter().filter_map(|oid| rowtype(before, oid));
    for oid in now.lost_objects(before).into_iter().chain(rowtypes) {
        // Nobody else knows an object of this transaction.
        if kind(base, oid).is_some() {
            txn.lock_relation(oid, DROP)?;
        }
    }
    let had = Uses::of(before, &before.definitions_since(now));
    // CREATE OR REPLACE locks the function as a DROP does, once it has replaced it.
    let defs = now.definitions_since(before);
    for f in defs.functions() {
        let replaced = |b: &std::sync::Arc<pgmem_catalog::FunctionDef>| b.body != f.body || b.sql_body != f.sql_body;
        if base.function_by_oid(f.oid).is_some() && before.function_by_oid(f.oid).is_some_and(replaced) {
            txn.lock_relation(f.oid, DROP)?;
        }
    }
    let uses = Uses::of(now, &defs);
    // The relation of a type is locked in the order of the statements that drop it: a table before its row type,
    // a composite type before its relation. A statement that waited for new attributes starts over with them.
    let mut relations: BTreeSet<Oid> = uses.rowtypes.difference(&had.rowtypes).copied().collect();
    relations.extend(uses.read.difference(&had.read));
    relations.retain(|oid| base.relation_by_oid(*oid).is_some() || base.composite_by_relid(*oid).is_some());
    let (composites, tables): (Vec<Oid>, Vec<Oid>) = relations.into_iter().partition(|oid| base.composite_by_relid(*oid).is_some());
    tables.into_iter().try_for_each(|oid| lock_attributes(txn, base, oid))?;
    for (oid, mode) in uses.objects.difference(&had.objects) {
        let Some(what) = kind(base, *oid) else { continue };
        txn.lock_relation(*oid, *mode)?;
        if kind(&txn.committed_catalog(), *oid).is_none() {
            return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("referenced {what} was concurrently dropped")));
        }
    }
    for oid in uses.relations.difference(&had.relations).filter(|oid| base.relation_by_oid(**oid).is_some()) {
        txn.lock_relation(*oid, USE)?;
        if txn.committed_catalog().relation_by_oid(*oid).is_none() {
            return Err(SqlError::new(code::UNDEFINED_OBJECT, "referenced relation was concurrently dropped"));
        }
    }
    composites.into_iter().try_for_each(|oid| lock_attributes(txn, base, oid))
}

/// Locks the relation of a composite or row type whose attributes a definition made on top of `base` uses. If another
/// transaction has changed them, the statement starts over with those the type has now. After a rename of the type
/// it goes on: it has looked the name up.
fn lock_attributes(txn: &Txn, base: &Catalog, relation: Oid) -> SqlResult<()> {
    txn.lock_relation(relation, ACCESS_SHARE)?;
    let committed = txn.committed_catalog();
    let changed = match (attributes(base, relation), attributes(&committed, relation)) {
        (Some(had), Some(has)) => had != has,
        // What is gone is reported by the lock on its type.
        _ => false,
    };
    if changed { txn.restart_definitions() } else { Ok(()) }
}

/// The columns of a table, view or composite type: number, name and type.
fn attributes(catalog: &Catalog, relation: Oid) -> Option<Vec<(u32, String, Type, i32)>> {
    if let Some(ty) = catalog.composite_by_relid(relation) {
        let TypeDefKind::Composite { fields, .. } = &ty.kind else { return None };
        return Some(fields.iter().map(|f| (f.id, f.name.clone(), f.ty.clone(), f.typmod)).collect());
    }
    if let Some(t) = catalog.table_by_oid(relation) {
        let number = |i: usize| u32::try_from(i).unwrap_or(u32::MAX);
        return Some(t.live_columns().map(|(i, c)| (number(i), c.name.clone(), c.ty.clone(), c.typmod)).collect());
    }
    let view = catalog.views().find(|v| v.oid == relation)?;
    let columns = (0u32..).zip(view.columns.iter().zip(&view.column_types));
    Some(columns.map(|(i, (name, (ty, typmod)))| (i, name.clone(), ty.clone(), *typmod)).collect())
}

/// What the object is called, if `catalog` has it.
fn kind(catalog: &Catalog, oid: Oid) -> Option<&'static str> {
    if catalog.schema_by_oid(oid).is_some() {
        Some("schema")
    } else if catalog.function_by_oid(oid).is_some() {
        Some("function")
    } else if catalog.collation_by_oid(oid).is_some() {
        Some("collation")
    } else {
        is_type(catalog, oid).then_some("type")
    }
}

/// The objects definitions use, and the lock on each.
#[derive(Default)]
struct Uses {
    objects: BTreeSet<(Oid, TableLockMode)>,
    /// The relations that constants name (`nextval('s')`, `'t'::regclass`). What a query reads is locked before.
    relations: BTreeSet<Oid>,
    /// The tables, views and composite types' relations whose rows are, or are part of, the values of a column
    /// (`CheckAttributeType`) or of a constant.
    rowtypes: BTreeSet<Oid>,
    /// Those a column of which a definition reads as an attribute (`(x).a`), or as a column of a function in FROM.
    read: BTreeSet<Oid>,
}

impl Uses {
    /// Those of the definitions in `defs`, which are of `catalog`.
    fn of(catalog: &Catalog, defs: &Catalog) -> Uses {
        let mut out = Uses::default();
        for t in defs.tables() {
            out.schema(catalog, &t.schema, CREATE_IN);
            out.table(catalog, t);
            t.live_columns().for_each(|(_, c)| out.column(catalog, &c.ty));
        }
        for v in defs.views() {
            out.schema(catalog, &v.schema, CREATE_IN);
            out.query(catalog, &v.query, &v.constants);
            v.column_types.iter().for_each(|(ty, _)| out.column(catalog, ty));
            out.oids(views::functions_of_query(catalog, &v.query, &v.search_path, &v.constants));
        }
        for t in defs.types() {
            out.schema(catalog, &t.schema, USE);
            out.type_def(catalog, t);
            out.oids(views::functions_of_type(catalog, t));
        }
        for f in defs.functions() {
            out.schema(catalog, &f.schema, USE);
            crate::typeddl::signature_types(f).into_iter().for_each(|ty| out.ty(catalog, ty));
            f.args.iter().filter_map(|a| a.default.as_ref()).for_each(|e| out.expr(catalog, e));
            if let (Some(_), FuncReturn::Scalar(ty) | FuncReturn::SetOf(ty)) = (&f.sql_body, &f.ret) {
                out.column(catalog, ty);
            }
            for mut statement in f.sql_body.iter().flat_map(|b| &b.statements).cloned() {
                statement.walk_leaves_mut(&mut |leaf| out.leaf(catalog, &leaf));
            }
            out.oids(views::functions_of_function(catalog, f));
        }
        for s in defs.statistics() {
            out.schema(catalog, &s.schema, USE);
            out.oids(views::functions_of_statistics(catalog, s));
        }
        for c in defs.collations() {
            out.schema(catalog, &c.schema, USE);
        }
        for c in defs.casts() {
            out.ty(catalog, &c.source);
            out.ty(catalog, &c.target);
            out.oids(c.function);
        }
        for t in defs.triggers().filter(|t| t.parent == 0) {
            let (functions, types) = trigger_when_users(catalog, t);
            let types = types.into_iter().filter_map(|oid| locked(catalog, oid));
            out.relations.extend(trigger_when_relations(catalog, t).into_iter().filter(|oid| *oid != t.table));
            out.oids(functions.into_iter().chain(types).chain([t.function]));
        }
        out.oids(defs.event_triggers().map(|t| t.function));
        for p in defs.policies() {
            out.oids(p.exprs().flat_map(|e| e.pins.functions.iter().map(|(_, oid)| *oid)));
        }
        for r in defs.rules() {
            out.oids(r.pins.functions.iter().map(|(_, oid)| *oid));
            let types = rule_objects(catalog, r).into_iter().filter_map(|oid| locked(catalog, oid));
            out.oids(types);
            out.constants(catalog, &r.constants);
        }
        // CHECK constraints, indexes, generated columns, partition keys, statistics objects and policies.
        let exprs = std::cell::RefCell::new(&mut out);
        crate::fielddeps::expression_users(defs, |e| {
            exprs.borrow_mut().expr(catalog, e);
            None::<()>
        });
        let attributes = crate::fielddeps::attribute_uses(defs, catalog);
        out.read.extend(attributes.read.into_iter().filter_map(|ty| relation_of(catalog, ty)));
        // PostgreSQL locks these only until it has the value: the change does not wait for the definition there.
        attributes.written.iter().for_each(|ty| out.column(catalog, ty));
        out
    }

    fn oids(&mut self, oids: impl IntoIterator<Item = Oid>) {
        self.objects.extend(oids.into_iter().map(|oid| (oid, USE)));
    }

    fn schema(&mut self, catalog: &Catalog, name: &str, mode: TableLockMode) {
        self.objects.extend(shared_schema(catalog, name).map(|oid| (oid, mode)));
    }

    fn ty(&mut self, catalog: &Catalog, ty: &Type) {
        match ty {
            Type::Array(element) => {
                // `ALTER DOMAIN` keeps out new arrays of the domain, but not new columns of the domain itself.
                if let Type::Domain(oid) = **element {
                    self.oids(catalog.type_by_oid(oid).map(|t| t.array_oid));
                }
                self.ty(catalog, element);
            }
            Type::Enum(oid) | Type::Domain(oid) | Type::Composite(oid) | Type::Range(oid) | Type::Multirange(oid) => self.oids([*oid]),
            _ => {}
        }
    }

    /// The relations behind the type of a column.
    fn column(&mut self, catalog: &Catalog, ty: &Type) {
        match ty {
            Type::Array(element) => self.column(catalog, element),
            Type::Domain(oid) | Type::Range(oid) | Type::Multirange(oid) => match catalog.type_by_oid(*oid).map(|t| &t.kind) {
                Some(TypeDefKind::Domain { base, .. }) => self.column(catalog, base),
                Some(TypeDefKind::Range { subtype, .. }) => self.column(catalog, subtype),
                _ => {}
            },
            Type::Composite(oid) => {
                if let Some(TypeDefKind::Composite { relid, fields, .. }) = catalog.type_by_oid(*oid).map(|t| &t.kind) {
                    if self.rowtypes.insert(*relid) {
                        fields.iter().for_each(|f| self.column(catalog, &f.ty));
                    }
                } else if let Some((relation, _)) = views::rowtype_relation(catalog, *oid)
                    && self.rowtypes.insert(relation)
                {
                    if let Some(t) = catalog.table_by_oid(relation) {
                        t.live_columns().for_each(|(_, c)| self.column(catalog, &c.ty));
                    } else if let Some(v) = catalog.views().find(|v| v.oid == relation) {
                        v.column_types.iter().for_each(|(ty, _)| self.column(catalog, ty));
                    }
                }
            }
            _ => {}
        }
    }

    /// A type name, collation or constant stored as an OID in an expression.
    fn leaf(&mut self, catalog: &Catalog, leaf: &ir::Leaf) {
        match leaf {
            ir::Leaf::Type(name) if name.schema.is_some() => {
                if let Ok((ty, _)) = crate::bind::resolve_type_name(catalog, name) {
                    self.ty(catalog, &ty);
                }
            }
            ir::Leaf::Collation(name) => self.oids(crate::collation::find(catalog, name).ok().flatten()),
            ir::Leaf::String(s) => match crate::reg::stored_oid(s) {
                Some(oid) => self.oids(locked(catalog, oid)),
                None => self.relations.extend(s.parse().ok().filter(|oid| catalog.relation_by_oid(*oid).is_some())),
            },
            _ => {}
        }
    }

    fn expr(&mut self, catalog: &Catalog, e: &ir::Expr) {
        e.clone().walk_leaves_mut(&mut |leaf| self.leaf(catalog, &leaf));
    }

    fn query(&mut self, catalog: &Catalog, query: &ir::Query, constants: &[Oid]) {
        query.clone().walk_leaves_mut(&mut |leaf| self.leaf(catalog, &leaf));
        self.constants(catalog, constants);
    }

    /// What the constants of a query or rule name.
    fn constants(&mut self, catalog: &Catalog, constants: &[Oid]) {
        self.oids(constants.iter().filter_map(|oid| locked(catalog, *oid)));
        self.relations.extend(constants.iter().filter(|oid| catalog.relation_by_oid(**oid).is_some()));
    }

    fn table(&mut self, catalog: &Catalog, t: &TableDef) {
        self.oids(views::functions_of_table(catalog, t));
        if let Some(m) = &t.matview {
            return self.query(catalog, &m.query, &m.constants);
        }
        self.oids(t.of_type);
        self.oids(t.indexes.iter().flat_map(|i| &i.key_options).map(|o| o.collation));
        for (_, c) in t.live_columns() {
            self.ty(catalog, &c.ty);
            self.oids(c.collation);
            for default in c.default.iter().chain(&c.own_default) {
                self.expr(catalog, default);
            }
        }
    }

    fn type_def(&mut self, catalog: &Catalog, t: &TypeDef) {
        match &t.kind {
            TypeDefKind::Domain { base, default, collation, .. } => {
                self.ty(catalog, base);
                self.oids([*collation]);
                default.iter().for_each(|e| self.expr(catalog, e));
            }
            TypeDefKind::Range { subtype, subdiff, collation, .. } => {
                self.ty(catalog, subtype);
                self.oids([*collation]);
                self.oids(subdiff.iter().filter_map(|d| if let SubtypeDiff::User(oid) = d { Some(*oid) } else { None }));
            }
            TypeDefKind::Composite { fields, .. } => fields.iter().for_each(|f| {
                self.ty(catalog, &f.ty);
                self.column(catalog, &f.ty);
                self.oids(f.collation);
            }),
            TypeDefKind::Enum { .. } | TypeDefKind::Multirange { .. } => {}
        }
    }
}
