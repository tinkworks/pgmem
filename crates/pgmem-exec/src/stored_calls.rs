//! Which user functions the calls in stored expressions stand for. Postgres stores a call with its
//! function's OID. pgmem keeps the call as written, and a name can mean another function later: under
//! another `search_path`, or once an overload is added. So the statement that stores an expression
//! records the functions with its calls ([`pgmem_ir::CalledFunctions`]), for `pg_depend` and what a DROP
//! takes along. Views, policies, rules and function bodies keep their own search path or names.

use crate::bind::dml::physical_scope;
use crate::bind::{Binder, Clause, Ctx, Level, Scope};
use pgmem_catalog::{Catalog, ConstraintKind, Oid, PartitionKeyPart, QualName, TableDef, TypeDefKind};
use pgmem_ir::{AlterTableAction, Expr, Statement};
use pgmem_storage::Txn;
use pgmem_types::SqlResult;
use pgmem_types::context::{search_path, with_search_path};

/// After `stmt` ran, under its search path: records the functions of the calls it stored.
pub(crate) fn record(stmt: &Statement, txn: &mut Txn) {
    let stores = matches!(
        stmt,
        Statement::CreateTable(_)
            | Statement::AlterTable(_)
            | Statement::CreateIndex(_)
            | Statement::CreateDomain(_)
            | Statement::AlterDomain(_)
            | Statement::CreateTrigger(_)
            | Statement::CreateStatistics(_)
            | Statement::CreateFunction(_)
    );
    if !stores {
        return;
    }
    let cat = txn.catalog();
    let retyped = retyped_columns(stmt, cat);
    let new = |e: &Expr| calls(e, |recorded| recorded.is_none());
    let mut tables = Vec::new();
    let mut keys = Vec::new();
    for t in cat.tables() {
        let columns: Vec<&str> = retyped.iter().filter(|(oid, _)| *oid == t.oid).map(|(_, c)| c.as_str()).collect();
        let stale = |e: &Expr| new(e) || (!columns.is_empty() && reads(e, &columns) && calls(e, |_| true));
        let over_table = |e: &mut Expr| {
            if stale(e) {
                over_scope(cat, e, physical_scope(t, &t.name));
            }
        };
        let defaults = t.columns.iter().filter_map(|c| c.default.as_ref());
        if defaults.clone().any(new) || row_exprs(t).any(stale) {
            let mut def = TableDef::clone(t);
            for e in def.columns.iter_mut().filter_map(|c| c.default.as_mut()).filter(|e| new(e)) {
                over_scope(cat, e, Scope::default());
            }
            row_exprs_mut(&mut def).for_each(over_table);
            tables.push((t.qualified(), def));
        }
        if let Some(key) = cat.partition_key(t.oid) {
            let mut key = key.clone();
            let mut changed = false;
            for part in &mut key.parts {
                if let PartitionKeyPart::Expr(e) = part
                    && stale(e)
                {
                    over_table(e);
                    changed = true;
                }
            }
            if changed {
                keys.push((t.oid, key));
            }
        }
    }
    let mut types = Vec::new();
    for t in cat.types() {
        let TypeDefKind::Domain { default, checks, .. } = &t.kind else { continue };
        if !default.iter().chain(checks.iter().map(|c| &c.expr)).any(new) {
            continue;
        }
        let mut def = (**t).clone();
        if let TypeDefKind::Domain { base, default, checks, .. } = &mut def.kind {
            for e in default.iter_mut().filter(|e| new(e)) {
                over_scope(cat, e, Scope::default());
            }
            for e in checks.iter_mut().map(|c| &mut c.expr).filter(|e| new(e)) {
                resolve(cat, e, |b, e| b.bind_domain_check(e, base).map(drop));
            }
        }
        types.push((QualName::new(&t.schema, &t.name), def));
    }
    let mut functions = Vec::new();
    for f in cat.functions().filter(|f| f.args.iter().filter_map(|a| a.default.as_ref()).any(new)) {
        let mut def = (**f).clone();
        for e in def.args.iter_mut().filter_map(|a| a.default.as_mut()).filter(|e| new(e)) {
            over_scope(cat, e, Scope::default());
        }
        functions.push(def);
    }
    let mut statistics = Vec::new();
    for s in cat.statistics().filter(|s| s.exprs.iter().any(new)) {
        let Some(table) = cat.table_by_oid(s.table) else { continue };
        let mut def = (**s).clone();
        for e in def.exprs.iter_mut().filter(|e| new(e)) {
            over_scope(cat, e, physical_scope(table, &table.name));
        }
        statistics.push(def);
    }
    let mut triggers = Vec::new();
    for t in cat.triggers().filter(|t| t.when.as_ref().is_some_and(new)) {
        let mut scope = Scope::default();
        // The condition of a trigger on a view cannot read rows.
        if let Some(table) = cat.table_by_oid(t.table) {
            scope = physical_scope(table, "new");
            scope.cols.extend(physical_scope(table, "old").cols);
        }
        let mut def = (**t).clone();
        if let Some(e) = &mut def.when {
            over_scope(cat, e, scope);
        }
        triggers.push(def);
    }
    if tables.is_empty() && keys.is_empty() && types.is_empty() && functions.is_empty() && statistics.is_empty() && triggers.is_empty() {
        return;
    }
    let cat = txn.catalog_mut();
    tables.into_iter().for_each(|(name, def)| cat.replace_table(&name, def));
    keys.into_iter().for_each(|(oid, key)| cat.set_partition_key(oid, Some(key)));
    types.into_iter().for_each(|(name, def)| cat.replace_type(&name, def));
    functions.into_iter().for_each(|def| cat.put_function(def));
    statistics.into_iter().for_each(|def| cat.put_statistics(def));
    triggers.into_iter().for_each(|def| cat.put_trigger(def));
}

/// Whether `e` has a call whose record is `wanted`.
fn calls(e: &Expr, wanted: impl Fn(Option<&[Oid]>) -> bool) -> bool {
    let mut found = false;
    e.walk(&mut |x| {
        if let Expr::Function(call) = x {
            found = found || wanted(call.called.recorded());
        }
    });
    found
}

fn reads(e: &Expr, columns: &[&str]) -> bool {
    e.referenced_columns().iter().any(|c| columns.contains(&c.as_str()))
}

/// The expressions of a table over its rows, except its partition key.
fn row_exprs(t: &TableDef) -> impl Iterator<Item = &Expr> {
    let constraints = t.constraints.iter().flat_map(|c| {
        let (check, elements, predicate) = match &c.kind {
            ConstraintKind::Check { expr } => (Some(expr), None, None),
            ConstraintKind::Exclude { elements, predicate, .. } => (None, Some(elements), predicate.as_ref()),
            _ => (None, None, None),
        };
        check.into_iter().chain(elements.into_iter().flatten().map(|(e, _)| e)).chain(predicate)
    });
    let indexes = t.indexes.iter().flat_map(|i| i.exprs.iter().chain(&i.predicate));
    t.columns.iter().filter_map(|c| c.generated.as_ref()).chain(constraints).chain(indexes)
}

/// [`row_exprs`] with mutable access.
fn row_exprs_mut(t: &mut TableDef) -> impl Iterator<Item = &mut Expr> {
    let constraints = t.constraints.iter_mut().flat_map(|c| {
        let (check, elements, predicate) = match &mut c.kind {
            ConstraintKind::Check { expr } => (Some(expr), None, None),
            ConstraintKind::Exclude { elements, predicate, .. } => (None, Some(elements), predicate.as_mut()),
            _ => (None, None, None),
        };
        check.into_iter().chain(elements.into_iter().flatten().map(|(e, _)| e)).chain(predicate)
    });
    let indexes = t.indexes.iter_mut().flat_map(|i| i.exprs.iter_mut().chain(&mut i.predicate));
    t.columns.iter_mut().filter_map(|c| c.generated.as_mut()).chain(constraints).chain(indexes)
}

/// The columns whose type `stmt` changed, by table: Postgres analyzes the expressions that read
/// them again, and another overload can fit the new type.
fn retyped_columns(stmt: &Statement, cat: &Catalog) -> Vec<(Oid, String)> {
    let Statement::AlterTable(at) = stmt else { return Vec::new() };
    let columns: Vec<&String> =
        at.actions.iter().filter_map(|a| if let AlterTableAction::AlterType { column, .. } = a { Some(column) } else { None }).collect();
    if columns.is_empty() {
        return Vec::new();
    }
    let Some(root) = cat.lookup_table(&at.name).ok().map(|t| t.oid) else { return Vec::new() };
    let mut tables = vec![root];
    let mut next = 0;
    while let Some(t) = tables.get(next).copied() {
        next += 1;
        let partitions = cat.partitions(t).into_iter().map(|(p, _)| p.oid);
        for child in cat.inherit_children(t).into_iter().chain(partitions) {
            if !tables.contains(&child) {
                tables.push(child);
            }
        }
    }
    tables.into_iter().flat_map(|t| columns.iter().map(move |c| (t, (*c).clone()))).collect()
}

fn over_scope(cat: &Catalog, e: &mut Expr, scope: Scope) {
    let level = Level::new(scope);
    resolve(cat, e, |b, e| b.bind_expr(e, &Ctx::new(&level).with_clause(Clause::Check)).map(drop));
}

/// Records the functions the binder picks for the calls of `e`; `bind` binds it where it is used.
fn resolve(cat: &Catalog, e: &mut Expr, bind: impl Fn(&Binder, &Expr) -> SqlResult<()>) {
    // What an expression called before goes first: its schema need not be on the path now.
    let mut path: Vec<String> = Vec::new();
    let mut user = false;
    e.walk(&mut |x| {
        if let Expr::Function(call) = x {
            user = user || cat.functions().any(|f| f.name == call.name.base());
            path.extend(call.called.recorded().into_iter().flatten().filter_map(|o| cat.function_by_oid(*o)).map(|f| f.schema.clone()));
        }
    });
    if !user {
        record_calls(e, |_| Vec::new());
        return;
    }
    path.extend(search_path().entries);
    with_search_path(&path, || {
        let b = Binder::new(cat, &[]);
        let bound = b.deferring_conversions(|| bind(&b, e)).is_ok();
        let picked = b.function_names();
        record_calls(e, |name| {
            if bound {
                return picked.iter().filter(|(n, _)| *n == name.0).map(|(_, oid)| *oid).collect();
            }
            // Any of them may be meant.
            cat.find_functions(name).iter().map(|f| f.oid).collect()
        });
    });
}

fn record_calls(e: &mut Expr, functions: impl Fn(&pgmem_ir::ObjectName) -> Vec<Oid>) {
    e.walk_mut(&mut |x| {
        if let Expr::Function(call) = x {
            let functions = functions(&call.name);
            call.called.record(&functions);
        }
    });
}
