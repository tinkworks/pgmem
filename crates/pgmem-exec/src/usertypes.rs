//! The bridge between catalog type definitions and the I/O-level [`Registry`] that the
//! session installs for each statement: user types plus the row types of tables and views.

use crate::catalog_views::{rowtype_array_oid_of, rowtype_oid_of};
use pgmem_catalog::{Catalog, TableDef, TypeDef, TypeDefKind, ViewDef};
use pgmem_types::usertype::{Field, Registry, UserKind, UserType};
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::collections::HashSet;
use std::sync::Arc;

/// The user types visible in `catalog`, including every table's and view's composite row type,
/// with the enum labels the running transaction may not use yet.
pub fn registry(catalog: &Catalog, uncommitted_enum_values: &HashSet<u32>) -> Arc<Registry> {
    pgmem_types::usertype::init_system_types(crate::catalog_views::system_row_types());
    let user = catalog.types().map(|t| Arc::new(t.user_type()));
    let rows = catalog.tables().map(|t| Arc::new(row_type(t))).chain(catalog.views().map(|v| Arc::new(view_row_type(v))));
    let parents = catalog
        .tables()
        .filter_map(|t| catalog.partition_of(t.oid).map(|of| (t.oid, of.parent)))
        .chain(catalog.inherit_links().into_iter().map(|(child, parent, _)| (child, parent)))
        .map(|(child, parent)| (rowtype_oid_of(child), rowtype_oid_of(parent)));
    let extension_types = crate::extensions::EXTENSION_TYPES
        .iter()
        .filter_map(|(ext, typname, _)| catalog.extension(ext).map(|e| (*typname, e.schema.clone())));
    Arc::new(
        Registry::new(user.chain(rows))
            .with_uncommitted_enum_values(uncommitted_enum_values.iter().copied())
            .with_row_parents(parents)
            .with_extension_types(extension_types),
    )
}

/// The number of the column in place `i` (from 0) of a relation.
fn number(i: usize) -> u32 {
    u32::try_from(i + 1).unwrap_or(u32::MAX)
}

/// The composite row type of `t`.
pub(crate) fn row_type(t: &TableDef) -> UserType {
    let fields = t
        .live_columns()
        .map(|(slot, c)| Field {
            id: number(slot),
            name: c.name.clone(),
            ty: c.ty.clone(),
            typmod: c.typmod,
            collation: c.collation,
            ndims: c.ndims,
        })
        .collect();
    UserType {
        oid: rowtype_oid_of(t.oid),
        array_oid: rowtype_array_oid_of(t.oid),
        name: t.name.clone(),
        schema: t.schema.clone(),
        kind: UserKind::Composite { fields, relid: t.oid },
    }
}

/// The composite row type of view `v`.
fn view_row_type(v: &ViewDef) -> UserType {
    let fields = v
        .columns
        .iter()
        .zip(&v.column_types)
        .enumerate()
        .map(|(i, (name, (ty, typmod)))| Field {
            id: number(i),
            name: name.clone(),
            ty: ty.clone(),
            typmod: *typmod,
            collation: None,
            ndims: 0,
        })
        .collect();
    UserType {
        oid: rowtype_oid_of(v.oid),
        array_oid: rowtype_array_oid_of(v.oid),
        name: v.name.clone(),
        schema: v.schema.clone(),
        kind: UserKind::Composite { fields, relid: v.oid },
    }
}

/// A user type (or a relation's row type) by possibly qualified name, through the search path.
pub fn lookup_type(catalog: &Catalog, name: &pgmem_ir::ObjectName) -> SqlResult<Option<Type>> {
    catalog.resolve(name, |schema, n| type_in(catalog, schema, n))
}

fn type_in(catalog: &Catalog, schema: &str, name: &str) -> Option<Type> {
    if let Some(t) = crate::extensions::type_in_schema(catalog, schema, name) {
        return Some(t);
    }
    if let Some(t) = catalog.type_by_name(schema, name) {
        return Some(t.as_type());
    }
    if let Some(t) = catalog.table(schema, name) {
        return Some(Type::Composite(rowtype_oid_of(t.oid)));
    }
    if let Some(v) = catalog.view(schema, name) {
        return Some(Type::Composite(rowtype_oid_of(v.oid)));
    }
    if pgmem_catalog::is_system_schema(schema) {
        let find = |name: &str| crate::catalog_views::system_row_types().iter().find(|t| t.schema == schema && t.name == name);
        let element = || find(name.strip_prefix('_')?);
        return find(name).map(|t| t.as_type()).or_else(|| element().map(|t| Type::array_of(t.as_type())));
    }
    // The array type of a user type or row type, by its pg_type name (`_name`).
    let owner = catalog.array_type_owner(schema, name)?;
    let elem = match catalog.type_by_oid(owner) {
        Some(t) => t.as_type(),
        None => Type::Composite(rowtype_oid_of(owner)),
    };
    Some(Type::array_of(elem))
}

/// A user type definition by name, or 42704.
pub fn type_def(catalog: &Catalog, name: &pgmem_ir::ObjectName) -> SqlResult<Arc<TypeDef>> {
    catalog.lookup_type(name)?.ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", name.base())))
}

/// The fields of a composite type: a `CREATE TYPE ... AS (...)` type or a table row type.
pub fn composite_fields(oid: u32) -> Vec<Field> {
    pgmem_types::usertype::lookup(oid).map(|t| t.fields().to_vec()).unwrap_or_default()
}

/// Schema-qualifies every user-type `TypeName` and user collation in `stmt` against `catalog` and the current
/// search path. Postgres stores expressions with resolved type OIDs, so later renames and
/// search_path changes do not alter what a stored expression refers to; pgmem's IR keeps type
/// names, so canonicalize them when a statement's expressions are about to be stored.
pub(crate) fn canonicalize_type_names(stmt: &mut pgmem_ir::Statement, catalog: &Catalog) {
    stmt.walk_leaves_mut(&mut |leaf| {
        canonicalize_leaf(leaf, catalog);
    });
}

fn canonicalize_leaf(leaf: pgmem_ir::Leaf, catalog: &Catalog) {
    match leaf {
        pgmem_ir::Leaf::Type(ty) => canonicalize_type_name(ty, catalog),
        pgmem_ir::Leaf::Collation(name) => crate::collation::canonicalize_name(name, catalog),
        _ => {}
    }
}

/// Schema-qualifies the relations and user functions `stmt` names, as the current search path
/// finds them: a stored statement keeps meaning them whatever the path is when it runs.
pub(crate) fn qualify_names(stmt: &mut pgmem_ir::Statement, catalog: &Catalog) {
    use pgmem_ir::{Leaf, ObjectName};
    let mut ctes: Vec<String> = Vec::new();
    let qualify = |name: &mut ObjectName| {
        if let ([base], Ok(Some(rel))) = (name.0.as_slice(), catalog.find_relation(name)) {
            *name = ObjectName(vec![rel.schema().to_owned(), base.clone()]);
        }
    };
    stmt.walk_leaves_mut(&mut |leaf| match leaf {
        Leaf::Cte(name) => ctes.push(name.to_owned()),
        Leaf::EndCtes(n) => ctes.truncate(ctes.len().saturating_sub(n)),
        Leaf::Relation(name) if name.0.len() == 1 && ctes.iter().any(|c| c == name.base()) => {}
        Leaf::Relation(name) | Leaf::Target(name) => qualify(name),
        Leaf::Function(name, added) => qualify_function(name, added, catalog),
        _ => {}
    });
}

/// Schema-qualifies an unqualified name of user functions. A name PostgreSQL or an extension has too
/// stays as it is: the arguments tell which one is called ([`qualify_shared_functions`]).
fn qualify_function(name: &mut pgmem_ir::ObjectName, added: &mut pgmem_ir::SchemaAdded, catalog: &Catalog) {
    if name.0.len() == 1
        && !is_shared(name.base())
        && let Some(f) = catalog.find_functions(name).first()
    {
        *name = pgmem_ir::ObjectName(vec![f.schema.clone(), f.name.clone()]);
        added.0 = true;
    }
}

/// Whether PostgreSQL or an extension has a function called `name`.
pub(crate) fn is_shared(name: &str) -> bool {
    crate::catalog_views::builtin_procs().iter().any(|p| p.name == name)
        || crate::extensions::extension_procs().iter().any(|p| p.name == name)
}

/// Whether the expressions `stmt` stores in a table, index, domain, statistics object or argument default
/// may call a user function by a name that PostgreSQL or an extension has too.
pub(crate) fn calls_shared_function(stmt: &mut pgmem_ir::Statement, catalog: &Catalog) -> bool {
    let mut found = false;
    if stores_expressions(stmt) {
        stmt.walk_leaves_mut(&mut |leaf| {
            if let pgmem_ir::Leaf::Function(name, _) = leaf {
                found |= name.0.len() == 1 && is_shared(name.base()) && !catalog.find_functions(name).is_empty();
            }
        });
    }
    found
}

/// Schema-qualifies the user functions with such names in the expressions just stored, as
/// [`qualify_stored_functions`] does those with names of their own: once stored, an expression can be
/// bound where it is used, which tells whose function each call is of.
pub(crate) fn qualify_shared_functions(txn: &mut pgmem_storage::Txn) {
    use crate::stored_exprs::Change;
    let catalog = txn.catalog().clone();
    let mut changes = crate::stored_exprs::changes(&catalog, &QualifyShared { catalog: &catalog });
    changes.retain(|c| match c {
        Change::Table(_, def) => def.matview.is_none(),
        Change::PartitionKey(..) | Change::Type(..) | Change::Function(_) | Change::Statistics(_) => true,
        // These keep the search path or the functions they were made with.
        Change::View(..) | Change::Policy(_) | Change::Rule(_) | Change::Trigger(_) => false,
    });
    crate::stored_exprs::store(txn, changes);
}

/// [`qualify_shared_functions`] and `store_function_constants` for the table `oid` alone, while the statement
/// that changed it still runs: what it compares with this table's expressions was stored that way.
pub(crate) fn qualify_shared_in_table(txn: &mut pgmem_storage::Txn, oid: u32) {
    let Some(table) = txn.catalog().table_by_oid(oid).filter(|t| t.matview.is_none()).cloned() else { return };
    let def = crate::stored_exprs::rewrite_table(&table, &QualifyShared { catalog: txn.catalog() });
    let def = crate::stored_exprs::rewrite_table(&def, &crate::enum_labels::FunctionConstants { catalog: txn.catalog() });
    if def != *table {
        txn.catalog_mut().replace_table(&table.qualified(), def);
    }
}

/// `expr`, a statement's expression over the columns of `table`, as it would be stored.
pub(crate) fn qualify_shared_in_expr(expr: &pgmem_ir::Expr, table: &pgmem_catalog::TableDef, catalog: &Catalog) -> pgmem_ir::Expr {
    let expr = crate::stored_exprs::rewrite_over_table(expr, table, &QualifyShared { catalog });
    crate::stored_exprs::rewrite_over_table(&expr, table, &crate::enum_labels::FunctionConstants { catalog })
}

struct QualifyShared<'a> {
    catalog: &'a Catalog,
}

impl crate::stored_exprs::Rewriter for QualifyShared<'_> {
    fn apply<S: crate::stored_exprs::Stored>(&self, stored: &mut S, bind: impl Fn(&crate::bind::Binder, &S) -> pgmem_types::SqlResult<()>) {
        use pgmem_ir::Leaf;
        let mut holds = false;
        stored.leaves(&mut |leaf| {
            holds |= matches!(leaf, Leaf::Function(name, _) if name.0.len() == 1 && !self.catalog.find_functions(name).is_empty());
        });
        if !holds {
            return;
        }
        let b = crate::bind::Binder::new(self.catalog, &[]);
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b, stored));
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, added) = leaf
                && name.0.len() == 1
                && let Some(f) = b.function_called_at(name).and_then(|oid| self.catalog.function_by_oid(oid))
            {
                name.0.insert(0, f.schema.clone());
                added.0 = true;
            }
        });
    }
}

/// Schema-qualifies the user functions called by the expressions `stmt` stores in a table, index,
/// domain, statistics object or argument default, as PostgreSQL stores their OIDs. Views, policies and
/// rules keep the search path they were made with instead.
pub(crate) fn qualify_stored_functions(stmt: &mut pgmem_ir::Statement, catalog: &Catalog) {
    if stores_expressions(stmt) {
        stmt.walk_leaves_mut(&mut |leaf| {
            if let pgmem_ir::Leaf::Function(name, added) = leaf {
                qualify_function(name, added, catalog);
            }
        });
    }
}

pub(crate) fn stores_expressions(stmt: &pgmem_ir::Statement) -> bool {
    use pgmem_ir::Statement as S;
    match stmt {
        S::CreateTable(ct) => ct.as_query.is_none(),
        S::AlterTable(_) | S::CreateIndex(_) | S::CreateDomain(_) | S::AlterDomain(_) | S::CreateStatistics(_) | S::CreateFunction(_) => {
            true
        }
        _ => false,
    }
}

/// [`qualify_stored_functions`] of one expression.
pub(crate) fn qualify_expr_functions(expr: &mut pgmem_ir::Expr, catalog: &Catalog) {
    expr.walk_leaves_mut(&mut |leaf| {
        if let pgmem_ir::Leaf::Function(name, added) = leaf {
            qualify_function(name, added, catalog);
        }
    });
}

pub(crate) fn canonicalize_expr_type_names(expr: &mut pgmem_ir::Expr, catalog: &Catalog) {
    expr.walk_leaves_mut(&mut |leaf| canonicalize_leaf(leaf, catalog));
}

fn canonicalize_type_name(ty: &mut pgmem_ir::TypeName, catalog: &Catalog) {
    let Ok((resolved, _)) = crate::bind::resolve_type_name(catalog, ty) else { return };
    let Some(schema) = user_type_schema(catalog, &resolved) else { return };
    ty.schema_added.0 |= ty.schema.is_none();
    ty.schema = Some(schema);
}

/// A type name that resolves to `ty` whatever the search path; `None` when there is none.
pub(crate) fn type_name_of(catalog: &Catalog, ty: &Type) -> Option<pgmem_ir::TypeName> {
    let element = match ty {
        Type::Array(elem) => elem,
        other => other,
    };
    let name = pgmem_ir::TypeName {
        array_dims: usize::from(matches!(ty, Type::Array(_))),
        schema: user_type_schema(catalog, element),
        ..pgmem_ir::TypeName::simple(if *element == Type::Char { "\"char\"".to_owned() } else { element.typname() })
    };
    crate::bind::resolve_type_name(catalog, &name).is_ok_and(|(t, _)| t == *ty).then_some(name)
}

/// The schema owning a user type or a relation's row type (through arrays).
fn user_type_schema(catalog: &Catalog, ty: &Type) -> Option<String> {
    match ty {
        Type::CiText | Type::HStore => crate::extensions::type_by_oid(catalog, ty.oid()).map(|(_, schema, _)| schema),
        Type::Array(elem) => user_type_schema(catalog, elem),
        Type::Enum(oid) | Type::Domain(oid) | Type::Range(oid) | Type::Multirange(oid) => {
            catalog.type_by_oid(*oid).map(|t| t.schema.clone())
        }
        Type::Composite(oid) => {
            if let Some(def) = catalog.type_by_oid(*oid) {
                return Some(def.schema.clone());
            }
            let table = catalog.tables().find(|t| rowtype_oid_of(t.oid) == *oid).map(|t| &t.schema);
            table.or_else(|| catalog.views().find(|v| rowtype_oid_of(v.oid) == *oid).map(|v| &v.schema)).cloned()
        }
        _ => None,
    }
}

/// A domain's immediate base type and typmod (which may itself be a domain).
pub fn domain_parent(catalog: &Catalog, oid: u32) -> Option<(Type, i32)> {
    match &catalog.type_by_oid(oid)?.kind {
        TypeDefKind::Domain { base, typmod, .. } => Some((base.clone(), *typmod)),
        _ => None,
    }
}
