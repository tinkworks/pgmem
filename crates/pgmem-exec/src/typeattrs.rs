//! `ALTER TYPE ... {ADD | DROP | ALTER | RENAME} ATTRIBUTE` on composite types
//! (`AlterCompositeType` in `tablecmds.c`, which runs them as `ALTER TABLE` commands on the
//! type's relation, in passes: drops, then type changes, then additions).

use crate::bind::{Binder, resolve_type_name};
use crate::eval::StatementState;
use crate::fielddeps;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, TypeDef, TypeDefKind};
use pgmem_ir::{self as ir, TypeAttributeAction as Action};
use pgmem_storage::Txn;
use pgmem_types::usertype::Field;
use pgmem_types::{SqlError, SqlResult, Type, code};

/// The composite type `name` for an attribute action: Postgres resolves it as a relation, so
/// an enum or domain is "no such relation" and a table or view "not a composite type".
pub(crate) fn composite(cat: &Catalog, name: &ir::ObjectName) -> SqlResult<TypeDef> {
    if let Some(t) = cat.lookup_type(name)?
        && matches!(t.kind, TypeDefKind::Composite { .. })
    {
        return Ok((*t).clone());
    }
    if cat.lookup_relation(name)?.is_some() {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a composite type", name.base())));
    }
    Err(SqlError::undefined_table(&name.to_string()))
}

fn fields_of(def: &TypeDef) -> &[Field] {
    match &def.kind {
        TypeDefKind::Composite { fields, .. } => fields,
        _ => &[],
    }
}

fn missing_column(attr: &str, ty: &str) -> SqlError {
    SqlError::undefined_column(&format!("\"{attr}\" of relation \"{ty}\""))
}

/// Replaces the type's field list (and the stored definition).
fn put_fields(txn: &mut Txn, def: &mut TypeDef, fields: Vec<Field>) {
    if let TypeDefKind::Composite { fields: f, .. } = &mut def.kind {
        *f = fields;
    }
    let key = pgmem_catalog::QualName::new(&def.schema, &def.name);
    txn.catalog_mut().replace_type(&key, def.clone());
}

/// An attribute's type, typmod and collation.
struct Resolved {
    ty: Type,
    typmod: i32,
    collation: Option<pgmem_catalog::Oid>,
    ndims: i16,
}

/// Resolves the type and `COLLATE` of an attribute being added or retyped; a composite type
/// cannot hold itself.
fn attribute_type(cat: &Catalog, def: &TypeDef, ty: &ir::TypeName, collation: Option<&ir::ObjectName>) -> SqlResult<Resolved> {
    let (t, typmod) = resolve_type_name(cat, ty)?;
    let collation = collation.map(|c| crate::collation::resolve_for_column(cat, &t, c)).transpose()?.flatten();
    if crate::rowtype_deps::contains_rowtype(cat, &t, def.oid) {
        return Err(crate::rowtype_deps::self_member(&def.name));
    }
    Ok(Resolved { ty: t, typmod, collation, ndims: ty.attndims() })
}

pub(crate) fn alter_attributes(
    name: &ir::ObjectName,
    actions: &[Action],
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let def = composite(txn.catalog(), name)?;
    let ty_name = def.name.clone();
    let mut notices: Vec<Notice> = Vec::new();

    // Parse analysis and the prepare phase (all before anything changes): the types and
    // collations resolve and the attributes to retype exist.
    let mut resolved: Vec<Option<Resolved>> = Vec::with_capacity(actions.len());
    let typed = |action: &Action, cascade: bool| {
        crate::typed_tables::check_cascade(binder.catalog, env, (def.oid, &ty_name), &table_action(action), cascade)
    };
    for a in actions {
        if let Action::Add { cascade, .. } | Action::Drop { cascade, .. } = a {
            typed(a, *cascade)?;
        }
        resolved.push(match a {
            Action::Add { ty, collation, .. } => Some(attribute_type(binder.catalog, &def, ty, collation.as_ref())?),
            Action::AlterType { name: attr, ty, collation, .. } => {
                if !fields_of(&def).iter().any(|f| f.name == *attr) {
                    return Err(missing_column(attr, &ty_name));
                }
                Some(attribute_type(binder.catalog, &def, ty, collation.as_ref())?)
            }
            Action::Drop { .. } => None,
        });
    }
    // A type change would have to rewrite the values stored in other tables' columns and in stored
    // expressions, which Postgres does not do for composite types.
    if actions.iter().any(|a| matches!(a, Action::AlterType { .. }))
        && let Some(user) = crate::rowtype_deps::first_user(binder.catalog, def.oid)
    {
        return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot alter type \"{ty_name}\" because {user} uses it")));
    }

    for a in actions {
        if let Action::AlterType { cascade, .. } = a {
            typed(a, *cascade)?;
        }
    }

    // Execution: Postgres' passes.
    for a in actions {
        let Action::Drop { name: attr, if_exists, cascade } = a else { continue };
        drop_attribute(txn, name, attr, DropOptions { if_exists: *if_exists, cascade: *cascade }, &mut notices, env, state)?;
    }
    let mut retyped: Vec<&str> = Vec::new();
    for (a, r) in actions.iter().zip(&resolved) {
        let (Action::AlterType { name: attr, .. }, Some(r)) = (a, r) else { continue };
        let mut def = composite(txn.catalog(), name)?;
        let mut fields = fields_of(&def).to_vec();
        let Some(f) = fields.iter_mut().find(|f| f.name == *attr) else { return Err(missing_column(attr, &ty_name)) };
        if retyped.contains(&attr.as_str()) {
            return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, format!("cannot alter type of column \"{attr}\" twice")));
        }
        retyped.push(attr);
        fielddeps::check_retyped(txn.catalog(), def.oid, attr)?;
        *f = Field { id: f.id, name: attr.clone(), ty: r.ty.clone(), typmod: r.typmod, collation: r.collation, ndims: r.ndims };
        put_fields(txn, &mut def, fields);
    }
    for (a, r) in actions.iter().zip(&resolved) {
        let (Action::Add { name: attr, .. }, Some(r)) = (a, r) else { continue };
        let mut def = composite(txn.catalog(), name)?;
        let mut fields = fields_of(&def).to_vec();
        if fields.iter().any(|f| f.name == *attr) {
            return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{attr}\" of relation \"{ty_name}\" already exists")));
        }
        // Above the numbers `CREATE TYPE` gives, and no other attribute's, also of a dropped one.
        let id = txn.catalog().alloc_oid();
        fields.push(Field { id, name: attr.clone(), ty: r.ty.clone(), typmod: r.typmod, collation: r.collation, ndims: r.ndims });
        put_fields(txn, &mut def, fields);
        // Stored values of the type get a NULL for the new attribute.
        fielddeps::fit_values(txn, def.oid, crate::rowtype_deps::FieldChange::Append)?;
    }
    let on_tables: Vec<ir::AlterTableAction> = actions.iter().map(table_action).collect();
    crate::typed_tables::follow(txn, def.oid, &on_tables, env, state)?;
    Ok(QueryResult { tag: "ALTER TYPE".into(), notices, ..Default::default() })
}

/// `IF EXISTS` and `CASCADE` of a `DROP ATTRIBUTE`.
#[derive(Clone, Copy)]
struct DropOptions {
    if_exists: bool,
    cascade: bool,
}

/// The relation and number of attribute `attr` of composite type `def`, if anything reads it: that look comes first,
/// as working out the whole graph takes longer.
pub(crate) fn used_attribute(cat: &Catalog, def: &TypeDef, attr: &str) -> Option<(pgmem_catalog::Oid, i32)> {
    let TypeDefKind::Composite { relid, .. } = &def.kind else { return None };
    let attnum = def.kind.attnum(attr)?;
    (!fielddeps::readers(cat, def.oid, attr).is_empty()).then_some((*relid, attnum))
}

fn drop_attribute(
    txn: &mut Txn,
    name: &ir::ObjectName,
    attr: &str,
    DropOptions { if_exists, cascade }: DropOptions,
    notices: &mut Vec<Notice>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let def = composite(txn.catalog(), name)?;
    let ty_name = def.name.as_str();
    if !fields_of(&def).iter().any(|f| f.name == attr) {
        if if_exists {
            notices.push(Notice {
                severity: "NOTICE",
                code: "00000",
                message: format!("column \"{attr}\" of relation \"{ty_name}\" does not exist, skipping"),
            });
            return Ok(());
        }
        return Err(missing_column(attr, ty_name));
    }
    // What reads the attribute (CHECKs, indexes, generated columns, views, functions) needs CASCADE.
    let used = used_attribute(txn.catalog(), &def, attr);
    let users = used.map_or_else(Vec::new, |a| crate::catalog_views::dependents_of_attribute(txn.catalog(), env, a));
    if !users.is_empty() {
        if !cascade {
            return Err(crate::functions::still_used(&format!("column {attr} of composite type {ty_name}"), &users));
        }
        crate::collation::drop_with_users(&[], &users, txn, env, state)?;
        notices.push(crate::ddl::cascade_notice(&users.into_iter().map(|u| u.label).collect::<Vec<_>>()));
    }
    let mut def = composite(txn.catalog(), name)?;
    let Some((i, attnum)) = def.kind.drop_field(attr) else { return Ok(()) };
    if let TypeDefKind::Composite { relid, .. } = &def.kind {
        txn.catalog_mut().drop_attribute_comment(*relid, attnum);
    }
    txn.catalog_mut().replace_type(&pgmem_catalog::QualName::new(&def.schema, &def.name), def.clone());
    fielddeps::fit_values(txn, def.oid, crate::rowtype_deps::FieldChange::Remove(i))
}

/// What `action` does to a typed table of the type.
pub(crate) fn table_action(action: &Action) -> ir::AlterTableAction {
    match action {
        Action::Add { name, ty, collation, .. } => {
            let collate = |c: &ir::ObjectName| ir::ColumnConstraint {
                name: None,
                kind: ir::ColumnConstraintKind::Collate(c.clone()),
                timing: ir::ConstraintTiming::default(),
                reloptions: Vec::new(),
            };
            let constraints = collation.iter().map(collate).collect();
            ir::AlterTableAction::AddColumn {
                if_not_exists: false,
                column: ir::ColumnDef { name: name.clone(), ty: ty.clone(), constraints },
            }
        }
        Action::Drop { name, if_exists, .. } => {
            ir::AlterTableAction::DropColumn { name: name.clone(), if_exists: *if_exists, cascade: true }
        }
        Action::AlterType { name, ty, collation, .. } => {
            ir::AlterTableAction::AlterType { column: name.clone(), ty: ty.clone(), collation: collation.clone(), using: None }
        }
    }
}

/// `ALTER TYPE name RENAME ATTRIBUTE from TO to [CASCADE]`: of a table, view or other relation it
/// is `ALTER TABLE ... RENAME COLUMN`.
pub(crate) fn rename_attribute(
    name: &ir::ObjectName,
    from: &str,
    to: &str,
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let tag = || "ALTER TYPE".to_owned();
    let rename = ir::AlterTableAction::RenameColumn { old: from.to_owned(), new: to.to_owned() };
    if txn.catalog().lookup_relation(name)?.is_some() {
        let object = ir::ObjectType::Table;
        let at = ir::AlterTable { object, name: name.clone(), if_exists: false, only: false, actions: vec![rename] };
        return Ok(QueryResult { tag: tag(), ..crate::alter_table::alter_table(&at, txn, env, state)? });
    }
    let mut def = composite(txn.catalog(), name)?;
    crate::typed_tables::check_cascade(txn.catalog(), env, (def.oid, &def.name), &rename, cascade)?;
    let mut fields = fields_of(&def).to_vec();
    let Some(i) = fields.iter().position(|f| f.name == from) else {
        return Err(SqlError::undefined_column(&format!("\"{from}\"")));
    };
    if fields.iter().any(|f| f.name == to) {
        return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{to}\" of relation \"{}\" already exists", def.name)));
    }
    to.clone_into(&mut fields[i].name);
    fielddeps::rename(txn, def.oid, from, to);
    put_fields(txn, &mut def, fields);
    crate::typed_tables::follow(txn, def.oid, &[rename], env, state)?;
    Ok(QueryResult { tag: tag(), ..Default::default() })
}
