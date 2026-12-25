//! The row type of the table a CREATE TABLE makes, for the expressions in that statement.
//! Postgres creates the relation and its type before it analyzes defaults, CHECKs and
//! generation expressions, so those can name the type: `CHECK ((ROW(z.*::z, 1) IS NOT NULL))`,
//! which is also how such a CHECK prints. Column types are resolved earlier and cannot.

use pgmem_catalog::{Catalog, TableDef};
use pgmem_ir as ir;
use pgmem_types::{SqlResult, context};
use std::sync::Arc;

/// Runs `f` on each expression of `ct` that is stored with the table.
fn each_expr(ct: &mut ir::CreateTable, f: &mut dyn FnMut(&mut ir::Expr)) {
    use ir::{ColumnConstraintKind as C, TableConstraintKind as T};
    for con in ct.columns.iter_mut().flat_map(|c| &mut c.constraints) {
        if let C::Check(e) | C::Default(e) | C::Generated { expr: e, .. } = &mut con.kind {
            f(e);
        }
    }
    for con in &mut ct.constraints {
        match &mut con.kind {
            T::Check(e) => f(e),
            T::Exclude { elements, predicate, .. } => elements.iter_mut().map(|(e, _)| e).chain(predicate).for_each(&mut *f),
            _ => {}
        }
    }
}

/// Whether an expression of `ct` names a type as the table, or as its array type (`_name`).
fn is_named(ct: &mut ir::CreateTable) -> bool {
    let table = ct.name.base().to_owned();
    let mut named = false;
    each_expr(ct, &mut |e| {
        e.walk_types_mut(&mut |ty| named |= ty.name == table || ty.name.strip_prefix('_') == Some(table.as_str()));
    });
    named
}

/// Schema-qualifies the type names in the expressions of `ct` as they resolve once its table
/// exists. Afterwards `canonicalize_type_names` has nothing left to do in them; on its own it
/// would take the row type of a table with the same name further down the search path.
pub(crate) fn canonicalize(ct: &mut ir::CreateTable, catalog: &Catalog) {
    if !is_named(ct) {
        return;
    }
    let Ok(schema) = catalog.creation_schema(&ct.name) else { return };
    let mut after = catalog.clone();
    // A table that cannot be created fails with its own error when it is bound.
    if after.create_table(TableDef { oid: after.alloc_oid(), ..TableDef::empty(&schema, ct.name.base()) }).is_ok() {
        each_expr(ct, &mut |e| crate::usertypes::canonicalize_expr_type_names(e, &after));
    }
}

/// When an expression of `ct` names the row type of `table`, which `ct` creates: gives the table
/// its OID and returns a catalog that has it. Its type can be looked up until the guard is dropped.
pub(super) fn enter(ct: &ir::CreateTable, catalog: &Catalog, table: &mut TableDef) -> SqlResult<Option<(Catalog, context::Guard)>> {
    if !is_named(&mut ct.clone()) {
        return Ok(None);
    }
    table.oid = catalog.alloc_oid();
    let mut after = catalog.clone();
    after.create_table(TableDef { columns: table.columns.clone(), oid: table.oid, ..TableDef::empty(&table.schema, &table.name) })?;
    let mut ctx = context::current();
    ctx.types = Arc::new((*ctx.types).clone().with_type(crate::usertypes::row_type(table)));
    Ok(Some((after, context::enter(ctx))))
}
