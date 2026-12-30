//! Typed tables (`CREATE TABLE ... OF type`, `ALTER TABLE ... [NOT] OF`): their columns are the
//! attributes of a composite type, and only `ALTER TYPE ... CASCADE` changes them.

use crate::bind::resolve_type_name;
use crate::eval::StatementState;
use crate::session::SessionEnv;
use pgmem_catalog::{Catalog, Oid, TableDef, TypeDefKind};
use pgmem_ir::{self as ir, AlterTableAction as A};
use pgmem_storage::Txn;
use pgmem_types::usertype::Field;
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::sync::Arc;

/// The type `ty` names and its attributes (`check_of_type`).
pub(crate) fn of_type(catalog: &Catalog, ty: &ir::TypeName) -> SqlResult<(Oid, Vec<Field>)> {
    let (t, _) = resolve_type_name(catalog, ty)?;
    let wrong = |message| SqlError::new(code::WRONG_OBJECT_TYPE, message);
    let Type::Composite(oid) = t else { return Err(wrong(format!("type {} is not a composite type", t.name()))) };
    match catalog.type_by_oid(oid).map(|t| &t.kind) {
        Some(TypeDefKind::Composite { fields, .. }) => Ok((oid, fields.clone())),
        _ => Err(wrong(format!("type {} is the row type of another table", t.name()))
            .with_detail("A typed table must use a stand-alone composite type created with CREATE TYPE.")),
    }
}

/// `CREATE TABLE ... OF type`: the statement with every column of the type, each with the options
/// it was given, and the type.
pub(crate) fn expand(catalog: &Catalog, ct: &ir::CreateTable) -> SqlResult<Option<(ir::CreateTable, Oid, Vec<Field>)>> {
    let Some(ty) = &ct.options.of_type else { return Ok(None) };
    let (oid, fields) = of_type(catalog, ty)?;
    for (i, c) in ct.columns.iter().enumerate() {
        if ct.columns[..i].iter().any(|x| x.name == c.name) {
            return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{}\" specified more than once", c.name)));
        }
        if !fields.iter().any(|f| f.name == c.name) {
            return Err(SqlError::undefined_column(&format!("\"{}\"", c.name)));
        }
    }
    let column = |f: &Field| {
        let options = ct.columns.iter().find(|c| c.name == f.name);
        // The type is the field's: see `bind_create_table`.
        let ty = ir::TypeName::simple("");
        ir::ColumnDef { name: f.name.clone(), ty, constraints: options.map(|c| c.constraints.clone()).unwrap_or_default() }
    };
    let expanded = ir::CreateTable { columns: fields.iter().map(column).collect(), ..ct.clone() };
    Ok(Some((expanded, oid, fields)))
}

/// Refuses the ALTER TABLE actions that would make the columns of typed table `t` differ from its
/// type's.
pub(crate) fn check_alter(t: &TableDef, action: &A) -> SqlResult<()> {
    if t.of_type.is_none() {
        return Ok(());
    }
    let message = match action {
        A::AddColumn { .. } => "cannot add column to typed table",
        A::DropColumn { .. } => "cannot drop column from typed table",
        A::RenameColumn { .. } => "cannot rename column of typed table",
        A::AlterType { .. } => "cannot alter column type of typed table",
        A::Inherit(_) => "cannot change inheritance of typed table",
        _ => return Ok(()),
    };
    Err(SqlError::new(code::WRONG_OBJECT_TYPE, message))
}

/// `ALTER TABLE table OF type`, or `NOT OF`.
pub(crate) fn alter_of(txn: &mut Txn, table: &TableDef, ty: Option<&ir::TypeName>) -> SqlResult<()> {
    let of = match ty {
        Some(ty) => Some(matching_type(txn.catalog(), table, ty)?),
        None if table.of_type.is_none() => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a typed table", table.name)));
        }
        None => None,
    };
    txn.catalog_mut().replace_table(&table.qualified(), TableDef { of_type: of, ..table.clone() });
    Ok(())
}

/// The type `ty`, whose attributes the columns of `table` have to match (`ATExecAddOf`).
fn matching_type(catalog: &Catalog, table: &TableDef, ty: &ir::TypeName) -> SqlResult<Oid> {
    let (oid, fields) = of_type(catalog, ty)?;
    if !catalog.inherit_parents(table.oid).is_empty() || catalog.partition_of(table.oid).is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "typed tables cannot inherit"));
    }
    let mut columns = table.live_columns().map(|(_, c)| c);
    for f in &fields {
        let Some(c) = columns.next() else {
            return Err(SqlError::datatype_mismatch(format!("table is missing column \"{}\"", f.name)));
        };
        if c.name != f.name {
            return Err(SqlError::datatype_mismatch(format!("table has column \"{}\" where type requires \"{}\"", c.name, f.name)));
        }
        if c.ty != f.ty || c.typmod != f.typmod || c.collation != f.collation {
            return Err(SqlError::datatype_mismatch(format!("table \"{}\" has different type for column \"{}\"", table.name, c.name)));
        }
    }
    match columns.next() {
        Some(c) => Err(SqlError::datatype_mismatch(format!("table has extra column \"{}\"", c.name))),
        None => Ok(oid),
    }
}

/// The typed tables of composite type `oid`, oldest first.
pub(crate) fn of(catalog: &Catalog, oid: Oid) -> Vec<Arc<TableDef>> {
    let mut tables: Vec<Arc<TableDef>> = catalog.tables().filter(|t| t.of_type == Some(oid)).cloned().collect();
    tables.sort_by_key(|t| t.oid);
    tables
}

/// Before `action` is done to composite type `oid`, named `name`, and its typed tables: without
/// CASCADE a type that has any keeps its attributes (`find_typed_table_dependencies`), with it the
/// current role has to own them.
pub(crate) fn check_cascade(catalog: &Catalog, env: &SessionEnv, (oid, name): (Oid, &str), action: &A, cascade: bool) -> SqlResult<()> {
    let tables = of(catalog, oid);
    if cascade || tables.is_empty() {
        return crate::ownership::check_typed_tables(catalog, env, &tables, action);
    }
    let message = format!("cannot alter type \"{name}\" because it is the type of a typed table");
    Err(SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, message).with_hint("Use ALTER ... CASCADE to alter the typed tables too."))
}

/// Does `actions`, what an ALTER TYPE did to composite type `oid`, to its typed tables.
pub(crate) fn follow(txn: &mut Txn, oid: Oid, actions: &[A], env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    for t in of(txn.catalog(), oid) {
        crate::alter_table::alter_columns(actions, false, t.qualified(), txn, env, state)?;
    }
    Ok(())
}
