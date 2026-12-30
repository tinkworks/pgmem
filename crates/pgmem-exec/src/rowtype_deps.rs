//! A table's or view's row type (and its array type) used by other objects: columns of other tables,
//! domains, attributes of composite types. They block DROP TABLE (CASCADE drops them), block
//! ALTER TABLE actions that would rewrite the table (`find_composite_type_dependencies`), and
//! follow ADD / DROP COLUMN in the values stored with the row type.

use crate::catalog_views::rowtype_oid_of;
use crate::column_drop::Node;
use crate::ddl::display_name;
use crate::fielddeps::FieldUser;
use crate::typeddl::{Dependent, Via, Visit, all_dependents};
use pgmem_catalog::{Catalog, ConstraintKind, Oid, QualName, TableDef, TypeDefKind};
use pgmem_ir as ir;
use pgmem_types::{SqlError, SqlResult, Type, Value, code};

/// `cannot alter table "a" because column "b.v" uses its row type` (0A000) for the ALTER
/// TABLE actions Postgres refuses while the row type is stored elsewhere: ALTER COLUMN TYPE,
/// and ADD COLUMN of a column that needs filling in (a non-null default, identity,
/// generated, or a domain with constraints).
pub(crate) fn check_alter(cat: &Catalog, table: &TableDef, action: &ir::AlterTableAction) -> SqlResult<()> {
    let refused = match action {
        ir::AlterTableAction::AlterType { column, .. } => table.column_index(column).is_some(),
        ir::AlterTableAction::AddColumn { column, if_not_exists } => {
            !(*if_not_exists && table.column_index(&column.name).is_some()) && needs_rewrite(cat, column)
        }
        _ => false,
    };
    if !refused {
        return Ok(());
    }
    match first_user(cat, rowtype_oid_of(table.oid)) {
        Some(user) => Err(SqlError::new(
            code::FEATURE_NOT_SUPPORTED,
            format!("cannot alter table \"{}\" because {user} uses its row type", table.name),
        )),
        None => Ok(()),
    }
}

/// True if adding `column` fills it in for existing rows (Postgres rewrites the table).
fn needs_rewrite(cat: &Catalog, column: &ir::ColumnDef) -> bool {
    use ir::ColumnConstraintKind as K;
    let filled = column.constraints.iter().any(|c| match &c.kind {
        K::Default(e) => !matches!(e, ir::Expr::Literal(ir::Literal::Null)),
        K::Generated { .. } | K::Identity { .. } => true,
        _ => false,
    });
    let serial = matches!(column.ty.name.as_str(), "serial" | "serial4" | "bigserial" | "serial8" | "smallserial" | "serial2")
        && column.ty.array_dims == 0;
    filled || serial || crate::bind::resolve_type_name(cat, &column.ty).is_ok_and(|(ty, _)| domain_has_constraints(cat, &ty))
}

/// `DomainHasConstraints`: the domain itself or one under it has any.
pub(crate) fn domain_has_constraints(cat: &Catalog, ty: &Type) -> bool {
    let Type::Domain(oid) = ty else { return false };
    match crate::system_domains::domain_def(cat, *oid).map(|t| &t.kind) {
        Some(TypeDefKind::Domain { base, not_null, checks, .. }) => {
            not_null.is_some() || !checks.is_empty() || domain_has_constraints(cat, base)
        }
        _ => false,
    }
}

/// What keeps type `oid` from changing (`column "t.c"`, `rule _RETURN on view v`): the first
/// table column storing it, or view or column default naming it, through its array type,
/// domains and composite types, in `pg_depend` order. A function counts for its argument defaults and body, not
/// for its signature. What only calls a constructor of a range over it
/// depends on that function.
pub(crate) fn first_user(cat: &Catalog, oid: Oid) -> Option<String> {
    let _visit = Visit::new(oid);
    let users = all_dependents(cat, oid).into_iter().filter(|(_, via)| !matches!(via, Via::Constructor(_)));
    users.map(|(dep, _)| dep).find_map(|dep| match dep {
        // A generated column whose expression names the type depends through its `pg_attrdef` row.
        Dependent::Column { table, table_oid, slot, column } => {
            let computes = |t: &TableDef| t.columns[slot].generated.is_some() && !pgmem_catalog::type_mentions(&t.columns[slot].ty, oid);
            Some(if cat.table_by_oid(table_oid).is_some_and(|t| computes(t)) {
                format!("default value for column {column} of table {}", display_name(cat, &table))
            } else {
                format!("column \"{}.{column}\"", table.name)
            })
        }
        Dependent::Type { .. } | Dependent::Function { .. } if crate::typeddl::code_uses(cat, &dep, oid) => Some(dep.describe(cat)),
        Dependent::Type { oid, .. } | Dependent::Attribute { oid, .. } if Visit::has(oid) => None,
        Dependent::Type { oid, .. } | Dependent::Attribute { oid, .. } => first_user(cat, oid),
        Dependent::Default { table, column, .. } => {
            Some(format!("default value for column {column} of table {}", display_name(cat, &table)))
        }
        // The expressions of an exclusion constraint are those of its index.
        Dependent::Expression { relation, user: FieldUser::Check { oid, name, .. }, .. } if is_exclusion(cat, &relation, oid) => {
            Some(format!("index {}", display_name(cat, &QualName::new(&relation.schema, &name))))
        }
        Dependent::Rule { label, .. } | Dependent::Trigger { label, .. } | Dependent::Expression { label, .. } => Some(label),
        Dependent::View { name, node } => Some(view_user(cat, oid, &name, node)),
        // A typed table has an error of its own.
        Dependent::Table { oid: table, .. } if cat.table_by_oid(table).is_some_and(|t| t.of_type == Some(oid)) => None,
        Dependent::Table { .. } => Some(dep.describe(cat)),
        Dependent::Cast { .. } | Dependent::Function { .. } => None,
    })
}

fn is_exclusion(cat: &Catalog, table: &QualName, constraint: Oid) -> bool {
    let exclusion = |c: &pgmem_catalog::Constraint| c.oid == constraint && matches!(c.kind, ConstraintKind::Exclude { .. });
    cat.table_q(table).is_some_and(|t| t.constraints.iter().any(exclusion))
}

/// How [`first_user`] names a view whose query names type `oid`: a materialized view that stores
/// the type by its column, any other by its rule.
fn view_user(cat: &Catalog, oid: Oid, name: &QualName, node: Node) -> String {
    let Node::MatView(relid) = node else {
        return format!("rule _RETURN on view {}", display_name(cat, name));
    };
    let stored = cat.table_by_oid(relid).and_then(|t| {
        let (_, column) = t.live_columns().find(|(_, c)| contains(cat, &c.ty, oid, false, 0))?;
        Some(format!("column \"{}.{}\"", t.name, column.name))
    });
    stored.unwrap_or_else(|| format!("rule _RETURN on materialized view {}", display_name(cat, name)))
}

/// DETAIL lines for DROP of the relation `oid` called `name`: the objects using its row type,
/// those of tables in `dropping` (dropped by the same statement) aside.
pub(crate) fn drop_lines(cat: &Catalog, oid: Oid, name: &str, dropping: &[QualName]) -> Vec<String> {
    let mut lines = Vec::new();
    let row_type = rowtype_oid_of(oid);
    crate::typeddl::dependent_lines(cat, row_type, &crate::typeddl::display(row_type, name), dropping, &mut lines);
    lines
}

/// A row type given a column of itself, directly or inside another type.
pub(crate) fn self_member(name: &str) -> SqlError {
    SqlError::new(code::INVALID_TABLE_DEFINITION, format!("composite type {name} cannot be made a member of itself"))
}

/// How ADD / DROP COLUMN changes the values of a row type.
#[derive(Clone, Copy)]
pub(crate) enum FieldChange {
    /// A column was added: values get a NULL field at the end.
    Append,
    /// The column at this position among the live columns was dropped.
    Remove(usize),
}

/// The lock [`rewrite_stored`] needs on a table: no other transaction may be writing to it. Postgres
/// takes none, as it leaves the stored values alone and reads them by the new definition. Readers
/// don't wait: they see the old rows with the old type, or both new.
pub(crate) const REWRITE_LOCK: pgmem_storage::locks::TableLockMode = crate::lock_levels::SHARE_ROW_EXCLUSIVE;

/// The tables that store values of row type `rowtype` (directly, in arrays, domains or other
/// composite values), with the columns that do.
pub(crate) fn stored_in(cat: &Catalog, rowtype: Oid) -> Vec<(Oid, Vec<(usize, Type)>)> {
    cat.tables()
        .map(|t| {
            let slots = t.live_columns().filter(|(_, c)| contains(cat, &c.ty, rowtype, false, 0)).map(|(slot, c)| (slot, c.ty.clone()));
            (t.oid, slots.collect::<Vec<_>>())
        })
        .filter(|(_, slots)| !slots.is_empty())
        .collect()
}

/// Rewrites the values of row type `rowtype` stored in other tables' columns ([`stored_in`]) after
/// `change`, and the missing values that rows written before `ADD COLUMN` read. A statement that names the type or its table locked them before it started
/// (`lock_levels::ddl_locks`), as `DROP TYPE` and `DROP COLLATION ... CASCADE` do. Another `CASCADE`
/// that gets here locks them now; if it has to wait for rows it did not see, its COMMIT fails
/// (`Txn::rewrite`).
pub(crate) fn rewrite_stored(txn: &mut pgmem_storage::Txn, rowtype: Oid, change: FieldChange) -> SqlResult<()> {
    for (table, slots) in stored_in(txn.catalog(), rowtype) {
        txn.lock_relation(table, REWRITE_LOCK)?;
        let cat = txn.catalog().clone();
        txn.relabel(table, |row| {
            for (slot, ty) in &slots {
                if let Some(v) = row.get_mut(*slot) {
                    rewrite_value(&cat, ty, v, rowtype, change, 0);
                }
            }
        });
        let Some(def) = cat.table_by_oid(table) else { continue };
        if slots.iter().all(|(slot, _)| def.columns[*slot].missing.is_null()) {
            continue;
        }
        let mut changed = (**def).clone();
        for (slot, ty) in &slots {
            rewrite_value(&cat, ty, &mut changed.columns[*slot].missing, rowtype, change, 0);
        }
        txn.catalog_mut().replace_table(&def.qualified(), changed);
    }
    Ok(())
}

/// True if a column of `ty` would make row type `rowtype` a member of itself (`CheckAttributeType`).
pub(crate) fn contains_rowtype(cat: &Catalog, ty: &Type, rowtype: Oid) -> bool {
    contains(cat, ty, rowtype, true, 0)
}

/// Nesting deeper than this is not followed (composite types cannot contain themselves).
const MAX_DEPTH: usize = 32;

/// True if values of `ty` can hold values of row type `rowtype`, as the bounds of ranges only if `in_ranges`:
/// [`rewrite_value`] does not change those.
fn contains(cat: &Catalog, ty: &Type, rowtype: Oid, in_ranges: bool, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    let part = |ty: &Type| contains(cat, ty, rowtype, in_ranges, depth + 1);
    match ty {
        Type::Composite(o) if *o == rowtype => true,
        Type::Composite(o) => crate::usertypes::composite_fields(*o).iter().any(|f| part(&f.ty)),
        Type::Array(e) => part(e),
        Type::Domain(o) => crate::usertypes::domain_parent(cat, *o).is_some_and(|(base, _)| part(&base)),
        Type::Range(o) | Type::Multirange(o) if in_ranges => match cat.type_by_oid(*o).map(|t| &t.kind) {
            Some(TypeDefKind::Range { subtype, .. } | TypeDefKind::Multirange { subtype, .. }) => part(subtype),
            _ => false,
        },
        _ => false,
    }
}

fn rewrite_value(cat: &Catalog, ty: &Type, v: &mut Value, rowtype: Oid, change: FieldChange, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    match (ty, v) {
        (_, Value::Null) => {}
        (ty, Value::ArrayElement(v)) => rewrite_value(cat, ty, v, rowtype, change, depth),
        (Type::Composite(o), Value::Record(_, fields)) if *o == rowtype => match change {
            FieldChange::Append => fields.push(Value::Null),
            FieldChange::Remove(i) if i < fields.len() => {
                fields.remove(i);
            }
            FieldChange::Remove(_) => {}
        },
        (Type::Composite(o), Value::Record(_, fields)) => {
            for (f, v) in crate::usertypes::composite_fields(*o).iter().zip(fields.iter_mut()) {
                rewrite_value(cat, &f.ty, v, rowtype, change, depth + 1);
            }
        }
        (Type::Array(e), Value::Array(items) | Value::BoundedArray(_, items)) => {
            for v in items {
                rewrite_value(cat, e, v, rowtype, change, depth + 1);
            }
        }
        (Type::Domain(o), v) => {
            if let Some((base, _)) = crate::usertypes::domain_parent(cat, *o) {
                rewrite_value(cat, &base, v, rowtype, change, depth + 1);
            }
        }
        _ => {}
    }
}

/// The fields of the composite or row type `oid` as stored values have them: an identity that a rename
/// keeps, and the type.
fn stored_fields(cat: &Catalog, oid: Oid) -> Vec<(usize, Type)> {
    if let Some(t) = cat.type_by_oid(oid) {
        let pgmem_catalog::TypeDefKind::Composite { fields, .. } = &t.kind else { return Vec::new() };
        return fields.iter().map(|f| (f.id as usize, f.ty.clone())).collect();
    }
    match cat.relation_by_oid(oid.wrapping_sub(pgmem_catalog::rowtype_oid(0))) {
        Some(pgmem_catalog::Relation::Table(t)) => t.live_columns().map(|(slot, c)| (slot, c.ty.clone())).collect(),
        Some(pgmem_catalog::Relation::View(v)) => v.column_types.iter().map(|(ty, _)| ty.clone()).enumerate().collect(),
        _ => Vec::new(),
    }
}

/// Whether values of `ty` have other fields in `new` than in `old`.
fn reshaped(old: &Catalog, new: &Catalog, ty: &Type, depth: usize) -> bool {
    if depth > MAX_DEPTH {
        return false;
    }
    match ty {
        Type::Composite(o) => {
            let (had, has) = (stored_fields(old, *o), stored_fields(new, *o));
            !had.iter().map(|(id, _)| id).eq(has.iter().map(|(id, _)| id)) || has.iter().any(|(_, ty)| reshaped(old, new, ty, depth + 1))
        }
        Type::Array(e) => reshaped(old, new, e, depth + 1),
        Type::Domain(o) => crate::usertypes::domain_parent(new, *o).is_some_and(|(base, _)| reshaped(old, new, &base, depth + 1)),
        _ => false,
    }
}

fn reshape_value(old: &Catalog, new: &Catalog, ty: &Type, v: &mut Value, depth: usize) {
    if depth > MAX_DEPTH {
        return;
    }
    match (ty, v) {
        (ty, Value::ArrayElement(v)) => reshape_value(old, new, ty, v, depth),
        (Type::Composite(o), Value::Record(_, fields)) => {
            let had = stored_fields(old, *o);
            let mut before: Vec<Value> = std::mem::take(fields);
            fields.extend(stored_fields(new, *o).into_iter().map(|(id, ty)| {
                let at = had.iter().position(|(h, _)| *h == id);
                let mut v = at.and_then(|i| before.get_mut(i)).map_or(Value::Null, |v| std::mem::replace(v, Value::Null));
                reshape_value(old, new, &ty, &mut v, depth + 1);
                v
            }));
        }
        (Type::Array(e), Value::Array(items) | Value::BoundedArray(_, items)) => {
            items.iter_mut().for_each(|v| reshape_value(old, new, e, v, depth + 1));
        }
        (Type::Domain(o), v) => {
            if let Some((base, _)) = crate::usertypes::domain_parent(new, *o) {
                reshape_value(old, new, &base, v, depth + 1);
            }
        }
        _ => {}
    }
}

/// How rows of `table` stored under the catalog `old` are read by `new`, if composite values in them have
/// other fields there: what [`rewrite_stored`] did to the newest rows, for those of an older snapshot.
pub(crate) fn reshape(old: &Catalog, new: &Catalog, table: &TableDef) -> Option<pgmem_storage::ReshapeRow> {
    let columns = table.live_columns().filter(|(_, c)| reshaped(old, new, &c.ty, 0));
    let columns: Vec<(usize, Type)> = columns.map(|(slot, c)| (slot, c.ty.clone())).collect();
    if columns.is_empty() {
        return None;
    }
    let (old, new) = (old.clone(), new.clone());
    Some(Box::new(move |row| {
        for (slot, ty) in &columns {
            if let Some(v) = row.get_mut(*slot) {
                reshape_value(&old, &new, ty, v, 0);
            }
        }
    }))
}
