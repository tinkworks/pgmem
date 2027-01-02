//! The bridge between catalog type definitions and the I/O-level [`Registry`] that the
//! session installs for each statement: user types plus the row types of tables and views.

use crate::catalog_views::{rowtype_array_oid_of, rowtype_oid_of, rowtype_relid};
use crate::system_domains::{domain_def, system_domains};
use pgmem_catalog::{Catalog, TableDef, TypeDef, TypeDefKind, ViewDef};
use pgmem_types::usertype::{Field, Registry, TypeSource, UserKind, UserType};
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// The types that every database has and that PostgreSQL makes as a user would: the row types of the system
/// relations and the domains of `information_schema`.
fn system_types() -> &'static [Arc<UserType>] {
    static TYPES: OnceLock<Vec<Arc<UserType>>> = OnceLock::new();
    TYPES.get_or_init(|| {
        let domains = system_domains().iter().map(|d| Arc::new(d.user_type()));
        crate::catalog_views::system_row_types().iter().cloned().chain(domains).collect()
    })
}

/// The user types visible in `catalog`, including every table's and view's composite row type,
/// with the enum labels the running transaction may not use yet. They are made when they are
/// looked up: a statement that uses none costs the same however many tables there are (#435).
pub fn registry(catalog: &Catalog, uncommitted_enum_values: &HashSet<u32>) -> Arc<Registry> {
    pgmem_types::usertype::init_system_types(system_types());
    let extension_types = crate::extensions::EXTENSION_TYPES
        .iter()
        .filter_map(|(ext, typname, _)| catalog.extension(ext).map(|e| (*typname, e.schema.clone())));
    Arc::new(
        Registry::from_source(Arc::new(CatalogTypes::new(catalog.clone())))
            .with_uncommitted_enum_values(uncommitted_enum_values.iter().copied())
            .with_extension_types(extension_types),
    )
}

/// Whether `types` is what [`registry`] makes of `catalog` and `uncommitted_enum_values`. It can say no when
/// it is ([`Catalog::has_types_of`]).
pub(crate) fn is_registry_of(types: &Registry, catalog: &Catalog, uncommitted_enum_values: &HashSet<u32>) -> bool {
    types.only_source::<CatalogTypes>().is_some_and(|of| of.catalog.has_types_of(catalog))
        && types.has_uncommitted_enum_values(uncommitted_enum_values)
}

/// The types of a catalog, for the [`Registry`] of a statement that reads it.
#[derive(Debug)]
struct CatalogTypes {
    catalog: Catalog,
    /// `CREATE TYPE` and `CREATE DOMAIN` types, and their array types, by OID.
    defined: OnceLock<HashMap<u32, Arc<TypeDef>>>,
    /// Tables and views by OID, which tells the OID of their row types.
    relations: OnceLock<HashMap<u32, RowTypeOf>>,
    /// The types looked up so far.
    made: Mutex<HashMap<u32, Arc<UserType>>>,
}

#[derive(Debug)]
enum RowTypeOf {
    Table(Arc<TableDef>),
    View(Arc<ViewDef>),
}

impl CatalogTypes {
    fn new(catalog: Catalog) -> CatalogTypes {
        CatalogTypes { catalog, defined: OnceLock::new(), relations: OnceLock::new(), made: Mutex::default() }
    }

    fn defined(&self, oid: u32) -> Option<&Arc<TypeDef>> {
        let by_oid = || {
            let arrays = self.catalog.types().filter(|t| t.array_oid != 0).map(|t| (t.array_oid, Arc::clone(t)));
            arrays.chain(self.catalog.types().map(|t| (t.oid, Arc::clone(t)))).collect()
        };
        self.defined.get_or_init(by_oid).get(&oid)
    }

    fn relation(&self, oid: u32) -> Option<&RowTypeOf> {
        let by_oid = || {
            #[cfg(test)]
            tests::INDEXED.with(|n| n.set(n.get() + 1));
            let tables = self.catalog.tables().map(|t| (t.oid, RowTypeOf::Table(Arc::clone(t))));
            tables.chain(self.catalog.views().map(|v| (v.oid, RowTypeOf::View(Arc::clone(v))))).collect()
        };
        self.relations.get_or_init(by_oid).get(&oid)
    }

    fn make(&self, oid: u32) -> Option<UserType> {
        match rowtype_relid(oid) {
            Some((relation, false)) => self.relation(relation).map(|r| match r {
                RowTypeOf::Table(t) => row_type(t),
                RowTypeOf::View(v) => view_row_type(v),
            }),
            Some((_, true)) => None,
            None => self.defined(oid).filter(|t| t.oid == oid).map(|t| t.user_type()),
        }
    }
}

impl TypeSource for CatalogTypes {
    fn by_oid(&self, oid: u32) -> Option<Arc<UserType>> {
        let mut made = self.made.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(t) = made.get(&oid) {
            return Some(Arc::clone(t));
        }
        let t = Arc::new(self.make(oid)?);
        made.insert(oid, Arc::clone(&t));
        Some(t)
    }

    fn by_name(&self, schema: &str, name: &str) -> Option<Arc<UserType>> {
        let defined = || self.catalog.type_by_name(schema, name).map(|t| t.oid);
        let table = || self.catalog.table(schema, name).map(|t| rowtype_oid_of(t.oid));
        let view = || self.catalog.view(schema, name).map(|v| rowtype_oid_of(v.oid));
        self.by_oid(defined().or_else(table).or_else(view)?)
    }

    fn array_element(&self, array_oid: u32) -> Option<u32> {
        match rowtype_relid(array_oid) {
            Some((relation, true)) => self.relation(relation).map(|_| rowtype_oid_of(relation)),
            Some((_, false)) => None,
            None => self.defined(array_oid).filter(|t| t.array_oid == array_oid).map(|t| t.oid),
        }
    }

    fn row_parents(&self, child: u32) -> Vec<u32> {
        let Some((child, false)) = rowtype_relid(child) else { return Vec::new() };
        let partition_of = self.catalog.partition_of(child).map(|of| of.parent);
        partition_of.into_iter().chain(self.catalog.inherit_parents(child).iter().copied()).map(rowtype_oid_of).collect()
    }

    fn typed_as(&self, row: u32) -> Option<u32> {
        let (table, false) = rowtype_relid(row)? else { return None };
        self.catalog.table_by_oid(table)?.of_type
    }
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
        let find = |name: &str| system_types().iter().find(|t| t.schema == schema && t.name == name);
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
        pgmem_ir::Leaf::Collation(name, added) => crate::collation::canonicalize_name(name, added, catalog),
        pgmem_ir::Leaf::Operator(op) => crate::bind::operator::canonicalize_operator(catalog, op),
        _ => {}
    }
}

/// Schema-qualifies the user functions `stmt` names, as the current search path finds them: a stored
/// statement keeps meaning them whatever the path is when it runs.
pub(crate) fn qualify_functions(stmt: &mut pgmem_ir::Statement, catalog: &Catalog) {
    stmt.walk_leaves_mut(&mut |leaf| {
        if let pgmem_ir::Leaf::Function(name, added, _) = leaf {
            qualify_function(name, added, catalog);
        }
    });
}

/// Makes the relations that `stored`, a query or statement being stored, reads and writes their OIDs
/// ([`ObjectName::stored_relation`](pgmem_ir::ObjectName::stored_relation)), as the current search path finds
/// them.
pub(crate) fn store_relations<S: crate::stored_exprs::Stored>(stored: &mut S, catalog: &Catalog) {
    store_relations_except(stored, catalog, |_| false);
}

/// [`store_relations`], but the names that `hidden` holds for stay as they are: they stand for something else.
pub(crate) fn store_relations_except<S: crate::stored_exprs::Stored>(
    stored: &mut S,
    catalog: &Catalog,
    hidden: impl Fn(&pgmem_ir::ObjectName) -> bool,
) {
    use crate::catalog_views::{FromRelation, from_relation};
    each_relation(stored, |name, _| {
        if !hidden(name)
            && let Ok(Some(FromRelation::User(rel))) = from_relation(catalog, name)
        {
            *name = pgmem_ir::ObjectName::stored_relation(rel.oid(), name.base(), crate::stored_names::columns_of(&rel));
        }
    });
}

/// Visits the names of the relations `stored` reads and writes, not those of its WITH queries, with whether it
/// writes to them.
pub(crate) fn each_relation<S: crate::stored_exprs::Stored>(stored: &mut S, mut f: impl FnMut(&mut pgmem_ir::ObjectName, bool)) {
    use pgmem_ir::Leaf;
    let mut ctes: Vec<String> = Vec::new();
    stored.leaves(&mut |leaf| match leaf {
        Leaf::Cte(name) => ctes.push(name.to_owned()),
        Leaf::EndCtes(n) => ctes.truncate(ctes.len().saturating_sub(n)),
        Leaf::Relation(name) if name.0.len() == 1 && ctes.iter().any(|c| c == name.base()) => {}
        Leaf::Relation(name) => f(name, false),
        Leaf::Target(name) => f(name, true),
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
            if let pgmem_ir::Leaf::Function(name, ..) = leaf {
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

/// [`qualify_shared_functions`] and `store_definition_constants` for the table `oid` alone, while the statement
/// that changed it still runs: what it compares with this table's expressions was stored that way.
pub(crate) fn qualify_shared_in_table(txn: &mut pgmem_storage::Txn, oid: u32) {
    let Some(table) = txn.catalog().table_by_oid(oid).filter(|t| t.matview.is_none()).cloned() else { return };
    let def = crate::stored_exprs::rewrite_table(&table, &QualifyShared { catalog: txn.catalog() });
    let def = crate::stored_exprs::rewrite_table(&def, &crate::enum_labels::RegConstants::new(txn.catalog()));
    if def != *table {
        txn.catalog_mut().replace_table(&table.qualified(), def);
    }
}

/// `expr`, a statement's expression over the columns of `table`, as it would be stored.
pub(crate) fn qualify_shared_in_expr(expr: &pgmem_ir::Expr, table: &pgmem_catalog::TableDef, catalog: &Catalog) -> pgmem_ir::Expr {
    let expr = crate::stored_exprs::rewrite_over_table(expr, table, &QualifyShared { catalog });
    crate::stored_exprs::rewrite_over_table(&expr, table, &crate::enum_labels::RegConstants::new(catalog))
}

struct QualifyShared<'a> {
    catalog: &'a Catalog,
}

impl crate::stored_exprs::Rewriter for QualifyShared<'_> {
    fn apply<S: crate::stored_exprs::Stored>(&self, stored: &mut S, bind: impl Fn(&crate::bind::Binder, &S) -> pgmem_types::SqlResult<()>) {
        use pgmem_ir::Leaf;
        let mut holds = false;
        stored.leaves(&mut |leaf| {
            holds |= matches!(leaf, Leaf::Function(name, ..) if name.0.len() == 1 && !self.catalog.find_functions(name).is_empty());
        });
        if !holds {
            return;
        }
        let b = crate::bind::Binder::new(self.catalog, &[]);
        // What was bound before an error counts.
        let _ = b.deferring_conversions(|| bind(&b, stored));
        stored.leaves(&mut |leaf| {
            if let Leaf::Function(name, added, _) = leaf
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
            if let pgmem_ir::Leaf::Function(name, added, _) = leaf {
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
        if let pgmem_ir::Leaf::Function(name, added, _) = leaf {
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
            domain_def(catalog, *oid).map(|t| t.schema.clone())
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
    match &domain_def(catalog, oid)?.kind {
        TypeDefKind::Domain { base, typmod, .. } => Some((base.clone(), *typmod)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::session::{ServerClock, Session};

    thread_local! {
        /// How often the relations of a catalog were indexed by OID.
        pub(super) static INDEXED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
    }

    fn catalog(sql: &str) -> Arc<Catalog> {
        let db = Arc::new(pgmem_storage::Database::new());
        let mut s = Session::new(Arc::clone(&db), Arc::new(ServerClock::default()), "postgres", "postgres", 1);
        for stmt in pgmem_parse::parse(sql).expect("parse") {
            s.execute(&stmt, &[], &[]).unwrap_or_else(|e| panic!("{}", e.message));
        }
        Arc::clone(&db.current().catalog)
    }

    /// A row trigger that assigns to NEW reads the types of the statement: it goes through the tables once,
    /// not for every row (#753).
    #[test]
    fn a_trigger_does_not_index_the_tables_for_each_row() {
        let db = Arc::new(pgmem_storage::Database::new());
        let mut s = Session::new(Arc::clone(&db), Arc::new(ServerClock::default()), "postgres", "postgres", 1);
        let mut indexed = |sql: &str| {
            let before = INDEXED.get();
            for stmt in pgmem_parse::parse(sql).expect("parse") {
                s.execute(&stmt, &[], &[]).unwrap_or_else(|e| panic!("{}", e.message));
            }
            INDEXED.get() - before
        };
        indexed(
            "CREATE TABLE t (a int4, b int4);
             CREATE FUNCTION f() RETURNS trigger LANGUAGE plpgsql AS $$ BEGIN NEW.b := NEW.a; RETURN NEW; END $$;
             CREATE TRIGGER f BEFORE INSERT ON t FOR EACH ROW EXECUTE FUNCTION f()",
        );
        let one = indexed("INSERT INTO t VALUES (1)");
        let many = indexed("INSERT INTO t SELECT g FROM generate_series(1, 20) g");
        assert_eq!((one, many), (1, 1));
        // Also in a transaction that changed the types.
        indexed("BEGIN; CREATE TABLE later (a int4)");
        assert_eq!(indexed("INSERT INTO t SELECT g FROM generate_series(1, 20) g"), 1);
    }

    /// A registry serves a catalog until its types, or what a row type can be converted to, change (#753).
    #[test]
    fn a_registry_serves_a_catalog_with_the_same_types() {
        let none = HashSet::new();
        let before = "CREATE TABLE p (a int4) PARTITION BY LIST (a); CREATE TABLE h (a int4); CREATE TABLE c (a int4);
             CREATE TYPE mood AS ENUM ('sad')";
        let db = Arc::new(pgmem_storage::Database::new());
        let mut s = Session::new(Arc::clone(&db), Arc::new(ServerClock::default()), "postgres", "postgres", 1);
        let mut run = |sql: &str| {
            for stmt in pgmem_parse::parse(sql).expect("parse") {
                s.execute(&stmt, &[], &[]).unwrap_or_else(|e| panic!("{}", e.message));
            }
            Arc::clone(&db.current().catalog)
        };
        let mut c = run(before);
        for (sql, same) in [
            ("INSERT INTO h VALUES (1)", true),
            ("CREATE SEQUENCE s", true),
            ("CREATE TABLE t (a int4)", false),
            ("ALTER TABLE t ADD b int4", false),
            ("CREATE VIEW v AS SELECT 1 AS a", false),
            ("ALTER TYPE mood ADD VALUE 'ok'", false),
            ("ALTER TABLE p ATTACH PARTITION c FOR VALUES IN (1)", false),
            ("ALTER TABLE t DROP b", false),
            ("ALTER TABLE t INHERIT h", false),
            ("DROP TABLE t", false),
        ] {
            let types = registry(&c, &none);
            c = run(sql);
            assert_eq!(is_registry_of(&types, &c, &none), same, "{sql}");
        }
        assert!(!is_registry_of(&registry(&c, &none), &c, &HashSet::from([1])));
        assert!(!is_registry_of(&Registry::default(), &c, &none));
        let added = (*registry(&c, &none)).clone().with_type(row_type(c.tables().next().expect("a table")));
        assert!(!is_registry_of(&added, &c, &none));
    }

    #[test]
    fn types_are_found_by_oid_name_and_array() {
        let c = catalog(
            "CREATE TYPE mood AS ENUM ('sad', 'ok'); CREATE DOMAIN d AS int4; CREATE TYPE pair AS (x int4, y mood);
             CREATE TYPE span AS RANGE (subtype = int4);
             CREATE TABLE p (id int4, m mood) PARTITION BY LIST (id); CREATE TABLE p1 PARTITION OF p FOR VALUES IN (1);
             CREATE TABLE h (a int4); CREATE TABLE hc (b int4) INHERITS (h); CREATE VIEW v AS SELECT id FROM p",
        );
        let types = CatalogTypes::new((*c).clone());
        let defined = c.types().map(|t| t.user_type());
        let rows = c.tables().map(|t| row_type(t)).chain(c.views().map(|v| view_row_type(v)));
        let mut seen = 0;
        for t in defined.chain(rows) {
            assert_eq!(types.by_oid(t.oid).as_deref(), Some(&t));
            assert_eq!(types.by_name(&t.schema, &t.name).as_deref(), Some(&t));
            assert_eq!(types.array_element(t.array_oid), Some(t.oid), "{}", t.name);
            // Neither is taken for the other.
            assert_eq!((types.by_oid(t.array_oid), types.array_element(t.oid)), (None, None), "{}", t.name);
            seen += 1;
        }
        assert_eq!(seen, 10, "mood, d, pair, span and its multirange, p, p1, h, hc, v");
        assert_eq!((types.by_oid(23), types.array_element(1007), types.by_name("public", "nope")), (None, None, None));
        let row = |name: &str| c.table("public", name).map(|t| rowtype_oid_of(t.oid)).expect("table");
        assert_eq!(types.row_parents(row("p1")), [row("p")]);
        assert_eq!(types.row_parents(row("hc")), [row("h")]);
        assert!(types.row_parents(row("p")).is_empty());
    }

    /// Every statement gets a registry: it must not go through the tables for it (#435).
    #[test]
    fn a_type_is_made_when_it_is_looked_up() {
        let c = catalog("CREATE TYPE mood AS ENUM ('sad'); CREATE TABLE a (m mood); CREATE TABLE b (x int4)");
        let types = CatalogTypes::new((*c).clone());
        let made = || types.made.lock().map(|m| m.len()).unwrap_or_default();
        assert!(types.defined.get().is_none() && types.relations.get().is_none());
        let mood = c.type_by_name("public", "mood").expect("mood").oid;
        assert!(types.by_oid(mood).is_some() && types.by_oid(mood).is_some());
        assert_eq!((made(), types.relations.get().is_none()), (1, true));
        let row = rowtype_oid_of(c.table("public", "a").expect("a").oid);
        assert!(types.by_oid(row).is_some());
        assert_eq!(made(), 2);
    }
}
