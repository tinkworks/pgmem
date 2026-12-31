//! CREATE / ALTER / DROP for enum, composite, range and domain types (Postgres' `typecmds.c` and
//! `pg_enum.c`), with the dependency checks of `DROP TYPE` (`dependency.c`).

use crate::bind::{Binder, Clause, Ctx, Level, Scope, resolve_type_name};
use crate::column_drop::Node;
use crate::ddl::{newest_rows, rows_to_check};
use crate::eval::{EvalCtx, StatementState, eval};
use crate::fielddeps::FieldUser;
use crate::function_deps::{FunctionDependents, Known};
use crate::session::{Notice, QueryResult, SessionEnv};
use crate::system_domains::domain_def;
use pgmem_catalog::{Catalog, DomainCheck, ExtMemberClass, FuncReturn, Oid, QualName, Relation, TypeDef, TypeDefKind, type_mentions};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::usertype::{EnumLabel, Field};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};
use std::cell::{Cell, RefCell};

pub(crate) fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

fn notice(code: &'static str, message: String) -> Notice {
    Notice { severity: "NOTICE", code, message }
}

fn not_found(name: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist"))
}

/// A type as `format_type_be` prints it (qualified unless visible); `name` for one the
/// statement's type registry does not have.
pub(crate) fn display(oid: Oid, name: &str) -> String {
    pgmem_types::usertype::lookup(oid).map_or_else(|| name.to_owned(), |_| pgmem_types::usertype::type_name(oid))
}

/// The longest enum label (NAMEDATALEN - 1 bytes).
const MAX_LABEL: usize = 63;

pub fn create_type(ct: &ir::CreateType, txn: &mut Txn, binder: &Binder) -> SqlResult<QueryResult> {
    if let ir::CreateTypeKind::Range(attributes) = &ct.kind {
        return crate::rangeddl::create_range(&ct.name, attributes, txn, binder);
    }
    let schema = binder.catalog.creation_schema(&ct.name)?;
    let name = ct.name.base().to_owned();
    let cat = txn.catalog_mut();
    let kind = match &ct.kind {
        ir::CreateTypeKind::Range(_) => unreachable!("handled above"),
        ir::CreateTypeKind::Enum(labels) => {
            for l in labels {
                if l.len() > MAX_LABEL {
                    return Err(SqlError::new(code::INVALID_NAME, format!("invalid enum label \"{l}\""))
                        .with_detail(format!("Labels must be {MAX_LABEL} bytes or less.")));
                }
            }
            TypeDefKind::Enum { labels: Vec::new() }
        }
        ir::CreateTypeKind::Composite(attrs) => {
            let mut fields: Vec<Field> = Vec::with_capacity(attrs.len());
            for (n, t, collation) in attrs {
                if fields.iter().any(|f| &f.name == n) {
                    return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{n}\" specified more than once")));
                }
                let (ty, typmod) = resolve_type_name(binder.catalog, t)?;
                let collation = match collation {
                    Some(c) => crate::collation::resolve_for_column(binder.catalog, &ty, c)?,
                    None => None,
                };
                let id = u32::try_from(fields.len() + 1).unwrap_or(u32::MAX);
                fields.push(Field { id, name: n.clone(), ty, typmod, collation, ndims: t.attndims() });
            }
            TypeDefKind::Composite { fields, relid: 0, dropped: Vec::new() }
        }
    };
    // Array type OID first, as AssignTypeArrayOid does.
    let array_oid = cat.alloc_oid();
    let oid = cat.alloc_oid();
    let kind = match (kind, &ct.kind) {
        (TypeDefKind::Enum { .. }, ir::CreateTypeKind::Enum(labels)) => {
            let mut out: Vec<EnumLabel> = Vec::with_capacity(labels.len());
            for (i, l) in labels.iter().enumerate() {
                if out.iter().any(|x| &x.label == l) {
                    return Err(SqlError::new(
                        code::UNIQUE_VIOLATION,
                        "duplicate key value violates unique constraint \"pg_enum_typid_label_index\"",
                    )
                    .with_detail(format!("Key (enumtypid, enumlabel)=({oid}, {l}) already exists."))
                    .with_constraint("pg_enum_typid_label_index"));
                }
                #[allow(clippy::cast_precision_loss)]
                out.push(EnumLabel { oid: cat.alloc_oid(), sort: (i + 1) as f32, label: l.clone() });
            }
            TypeDefKind::Enum { labels: out }
        }
        (TypeDefKind::Composite { fields, dropped, .. }, _) => TypeDefKind::Composite { fields, relid: cat.alloc_oid(), dropped },
        (other, _) => other,
    };
    let is_enum = matches!(kind, TypeDefKind::Enum { .. });
    cat.create_type(TypeDef { oid, array_oid, schema, name, kind })?;
    if is_enum {
        txn.created_enum_type(oid);
    }
    Ok(tag("CREATE TYPE"))
}

pub fn create_domain(cd: &ir::CreateDomain, txn: &mut Txn, binder: &Binder) -> SqlResult<QueryResult> {
    let schema = binder.catalog.creation_schema(&cd.name)?;
    let name = cd.name.base().to_owned();
    let (base, typmod) = resolve_type_name(binder.catalog, &cd.ty)?;
    if matches!(base, Type::Record | Type::Unknown | Type::Void) {
        return Err(SqlError::datatype_mismatch(format!("\"{}\" is not a valid base type for a domain", base.name())));
    }
    let collation = domain_collation(binder.catalog, &base, cd.collation.as_ref()).map_err(|e| {
        crate::bind::about(e, &[code::DATATYPE_MISMATCH], || {
            pgmem_types::ErrorRef::Type(cd.ty.schema.iter().chain([&cd.ty.name]).cloned().collect::<Vec<_>>().join("."))
        })
    })?;
    let (default, typdefault) = match &cd.default {
        Some(d) => {
            validate_default(binder, d, &base, &name)?;
            stored_default(binder.catalog, &base, typmod, d)?
        }
        // A domain over a domain starts with a copy of the base domain's default (DefineDomain
        // copies typdefaultbin and typdefault text); later changes to the base's default do not
        // reach it.
        None => match &base {
            Type::Domain(inner) => match domain_def(binder.catalog, *inner).map(|t| &t.kind) {
                Some(TypeDefKind::Domain { default, typdefault, .. }) => (default.clone(), typdefault.clone()),
                _ => (None, None),
            },
            _ => (None, None),
        },
    };
    let mut checks: Vec<DomainCheck> = Vec::new();
    let mut not_null = None;
    // The constraints get their names in the order they are written.
    for i in 0..=cd.checks.len() {
        if let Some(nn) = cd.not_null.as_ref().filter(|nn| nn.after_checks == i) {
            not_null = Some(constraint_name(binder.catalog, &schema, &name, nn.name.as_deref(), "not_null", None, &checks)?);
        }
        let Some((cname, expr)) = cd.checks.get(i) else { break };
        binder.bind_domain_check(expr, &base)?;
        let cname = constraint_name(binder.catalog, &schema, &name, cname.as_deref(), "check", not_null.as_deref(), &checks)?;
        checks.push(DomainCheck { oid: 0, name: cname, expr: expr.clone(), validated: true });
    }
    let cat = txn.catalog_mut();
    let array_oid = cat.alloc_oid();
    let oid = cat.alloc_oid();
    for c in &mut checks {
        c.oid = cat.alloc_oid();
    }
    let ndims = i32::try_from(cd.ty.array_dims).unwrap_or(i32::MAX);
    let kind = TypeDefKind::Domain { base, typmod, not_null, default, typdefault, checks, collation, ndims };
    cat.create_type(TypeDef { oid, array_oid, schema, name, kind })?;
    Ok(tag("CREATE DOMAIN"))
}

/// `typcollation` of a new domain: its `COLLATE` if given (checked as a column's), else the
/// base type's (a base domain's own `typcollation`).
pub(crate) fn domain_collation(cat: &Catalog, base: &Type, collation: Option<&ir::ObjectName>) -> SqlResult<u32> {
    if let Some(c) = collation {
        return Ok(crate::collation::resolve_for_column(cat, base, c)?.unwrap_or(crate::collation::DEFAULT_COLLATION));
    }
    Ok(match base {
        Type::Domain(inner) => match domain_def(cat, *inner).map(|t| &t.kind) {
            Some(TypeDefKind::Domain { collation, .. }) => *collation,
            _ => 0,
        },
        _ => crate::catalog_views::type_storage(base).4,
    })
}

/// The name of a new constraint of `domain`: the one given, which none of its constraints
/// (`not_null` and `checks`) may have, else `ChooseConstraintName`'s (`d_check`, `d_check1`, ...),
/// which no constraint in the schema has.
fn constraint_name(
    cat: &Catalog,
    schema: &str,
    domain: &str,
    given: Option<&str>,
    label: &str,
    not_null: Option<&str>,
    checks: &[DomainCheck],
) -> SqlResult<String> {
    let taken = |n: &str| not_null == Some(n) || checks.iter().any(|c| c.name == n);
    match given {
        Some(n) if taken(n) => {
            Err(SqlError::new(code::DUPLICATE_OBJECT, format!("constraint \"{n}\" for domain \"{domain}\" already exists")))
        }
        Some(n) => Ok(n.to_owned()),
        None => Ok(pgmem_catalog::choose_object_name(domain, &[], label, |n| {
            !taken(n) && !crate::bind::ddl::constraint_name_in_schema(cat, schema, n)
        })),
    }
}

/// The name of the constraint that `ALTER DOMAIN` adds, if it adds one and can.
pub(crate) fn added_constraint(ad: &ir::AlterDomain, cat: &Catalog) -> Option<String> {
    let domain = cat.lookup_type(&ad.name).ok().flatten()?;
    let TypeDefKind::Domain { not_null, checks, .. } = &domain.kind else { return None };
    let (given, label) = match &ad.action {
        ir::AlterDomainAction::AddCheck { name, .. } => (name.as_deref(), "check"),
        ir::AlterDomainAction::SetNotNull { name } if not_null.is_none() => (name.as_deref(), "not_null"),
        _ => return None,
    };
    constraint_name(cat, &domain.schema, &domain.name, given, label, not_null.as_deref(), checks).ok()
}

/// A domain DEFAULT must convert to the base type. The typmod and the domain's constraints
/// apply when it is used: `varchar(3) DEFAULT 'abcdef'` is accepted.
fn validate_default(binder: &Binder, d: &ir::Expr, base: &Type, domain: &str) -> SqlResult<()> {
    let empty = Level::new(Scope::default());
    let ctx = Ctx::new(&empty).with_clause(Clause::Default);
    let (e, t) = binder.bind_expr(d, &ctx)?;
    match crate::bind::coerce_assignment(binder, e, &t, base, -1, domain) {
        Err(mut e) if e.code == code::DATATYPE_MISMATCH => {
            e.message = e.message.replacen(" but expression is ", " but default expression is ", 1);
            Err(e)
        }
        bound => bound.map(|_| ()),
    }
}

/// What a domain over `base` keeps of its DEFAULT `d`: the expression and `typdefault`. Nothing of a NULL constant.
fn stored_default(cat: &Catalog, base: &Type, typmod: i32, d: &ir::Expr) -> SqlResult<(Option<ir::Expr>, Option<String>)> {
    if crate::deparse::is_null_domain_default(cat, base, typmod, d)? {
        return Ok((None, None));
    }
    let text = crate::deparse::deparse_domain_default(cat, "", base, typmod, d).or_else(too_deep_only)?;
    Ok((Some(d.clone()), text))
}

fn user_type(cat: &Catalog, name: &ir::ObjectName) -> SqlResult<TypeDef> {
    let base = name.base();
    if let Some(t) = cat.lookup_type(name)? {
        return Ok((*t).clone());
    }
    if matches!(cat.lookup_relation(name)?, Some(Relation::Table(_) | Relation::View(_))) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("{base} is a table's row type")).with_hint("Use ALTER TABLE instead."));
    }
    Err(not_found(base))
}

/// Columns of tables declared with `oid` itself (not arrays or other types over it).
fn direct_columns(cat: &Catalog, oid: Oid) -> Vec<(QualName, usize)> {
    let mut out = Vec::new();
    for t in cat.tables() {
        for (i, c) in t.live_columns() {
            if !matches!(c.ty, Type::Array(_)) && type_mentions(&c.ty, oid) {
                out.push((t.qualified(), i));
            }
        }
    }
    out
}

/// Domain `oid` and the domains over it, at any depth.
fn with_domains_over(cat: &Catalog, oid: Oid) -> Vec<Oid> {
    let mut domains = vec![oid];
    let mut next = 0;
    while let Some(d) = domains.get(next).copied() {
        next += 1;
        let over = cat.types().filter(|t| matches!(&t.kind, TypeDefKind::Domain { base, .. } if *base == Type::Domain(d)));
        let new: Vec<Oid> = over.map(|t| t.oid).filter(|o| !domains.contains(o)).collect();
        domains.extend(new);
    }
    domains
}

/// The tables with columns of domain `oid`, or of a domain over it: what Postgres locks in
/// `get_rels_with_domain` before it checks a new constraint against their rows.
pub(crate) fn tables_of_domain(cat: &Catalog, oid: Oid) -> Vec<Oid> {
    let mut tables: Vec<Oid> = with_domains_over(cat, oid)
        .iter()
        .flat_map(|d| direct_columns(cat, *d))
        .filter_map(|(t, _)| cat.table_q(&t).map(|t| t.oid))
        .collect();
    tables.sort_unstable();
    tables.dedup();
    tables
}

fn rename_type(txn: &mut Txn, mut def: TypeDef, new: &str) -> SqlResult<()> {
    let schema = def.schema.clone();
    let old = def.name.clone();
    {
        let cat = txn.catalog();
        cat.ensure_type_name_free(&schema, new)?;
    }
    def.name = new.to_owned();
    txn.catalog_mut().replace_type(&QualName::new(&schema, &old), def);
    rewrite_type_refs(txn, &schema, &old, &schema, new);
    Ok(())
}

/// `ALTER TYPE ... RENAME` / `SET SCHEMA` and renames of relations, whose row types have their names
/// ([`Catalog::rewrite_type_refs`]).
pub(crate) fn rewrite_type_refs(txn: &mut Txn, old_schema: &str, old_name: &str, new_schema: &str, new_name: &str) {
    txn.catalog_mut().rewrite_type_refs(&[(QualName::new(old_schema, old_name), QualName::new(new_schema, new_name))]);
}

/// `ALTER COLLATION ... RENAME` / `SET SCHEMA` (`old` and `new` are schema and name).
pub(crate) fn rewrite_collation_refs(txn: &mut Txn, old: (&str, &str), new: (&str, &str)) {
    txn.catalog_mut().rewrite_collation_refs(&[(QualName::new(old.0, old.1), QualName::new(new.0, new.1))]);
}

pub fn alter_type(at: &ir::AlterType, txn: &mut Txn, binder: &Binder, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    match &at.action {
        ir::AlterTypeAction::Attributes(actions) => return crate::typeattrs::alter_attributes(&at.name, actions, txn, binder, env, state),
        ir::AlterTypeAction::RenameAttribute { from, to, cascade } => {
            return crate::typeattrs::rename_attribute(&at.name, from, to, *cascade, txn, env, state);
        }
        _ => {}
    }
    let mut def = user_type(binder.catalog, &at.name)?;
    if let ir::AlterTypeAction::Rename(new) = &at.action {
        rename_type(txn, def, new)?;
        return Ok(tag("ALTER TYPE"));
    }
    let name = def.name.clone();
    let mut notices = Vec::new();
    let shown = display(def.oid, &name);
    let not_enum = || SqlError::new(code::WRONG_OBJECT_TYPE, format!("{shown} is not an enum"));
    let mut added = None;
    let mut renamed = None;
    let cat = txn.catalog_mut();
    match &at.action {
        ir::AlterTypeAction::AddValue { value, if_not_exists, neighbor } => {
            let TypeDefKind::Enum { labels } = &mut def.kind else { return Err(not_enum()) };
            if labels.iter().any(|l| &l.label == value) {
                if *if_not_exists {
                    notices.push(notice(code::DUPLICATE_OBJECT, format!("enum label \"{value}\" already exists, skipping")));
                    return Ok(QueryResult { tag: "ALTER TYPE".into(), notices, ..Default::default() });
                }
                return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("enum label \"{value}\" already exists")));
            }
            if value.len() > MAX_LABEL {
                return Err(SqlError::new(code::INVALID_NAME, format!("invalid enum label \"{value}\""))
                    .with_detail(format!("Labels must be {MAX_LABEL} bytes or less.")));
            }
            let pos = match neighbor {
                None => labels.len(),
                Some((before, n)) => {
                    let i = labels
                        .iter()
                        .position(|l| &l.label == n)
                        .ok_or_else(|| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("\"{n}\" is not an existing enum label")))?;
                    if *before { i } else { i + 1 }
                }
            };
            let label_oid = cat.alloc_oid();
            insert_label(labels, pos, value.clone(), label_oid);
            added = Some(label_oid);
        }
        ir::AlterTypeAction::RenameValue { from, to } => {
            let TypeDefKind::Enum { labels } = &mut def.kind else { return Err(not_enum()) };
            if labels.iter().any(|l| &l.label == to) && from != to {
                return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("enum label \"{to}\" already exists")));
            }
            let l = labels
                .iter_mut()
                .find(|l| &l.label == from)
                .ok_or_else(|| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("\"{from}\" is not an existing enum label")))?;
            l.label.clone_from(to);
            renamed = Some((from, to));
        }
        ir::AlterTypeAction::Rename(_) => unreachable!("handled above"),
        ir::AlterTypeAction::Attributes(_) | ir::AlterTypeAction::RenameAttribute { .. } => unreachable!("handled above"),
        ir::AlterTypeAction::NoOp => return Ok(tag("ALTER TYPE")),
    }
    let key = QualName::new(&def.schema, &name);
    let type_oid = def.oid;
    if let Some((from, _)) = renamed.filter(|(from, to)| from != to) {
        let mut after = cat.clone();
        after.replace_type(&key, def.clone());
        let types = crate::usertypes::registry(&after, &std::collections::HashSet::new());
        crate::enum_labels::rename_in_expressions(txn, from, types);
    }
    txn.catalog_mut().replace_type(&key, def);
    if let Some(label_oid) = added {
        txn.added_enum_value(type_oid, label_oid);
    }
    Ok(QueryResult { tag: "ALTER TYPE".into(), notices, ..Default::default() })
}

/// `AddEnumLabel`: the new label sorts between its neighbors (the midpoint of their sort
/// orders), after the last label as `last + 1`; when the midpoint is not representable the
/// labels are renumbered `1, 2, ...` first, as `RenumberEnumType` does.
fn insert_label(labels: &mut Vec<EnumLabel>, pos: usize, label: String, oid: Oid) {
    let sort_at = |labels: &[EnumLabel]| -> Option<f32> {
        match (pos.checked_sub(1).and_then(|p| labels.get(p)), labels.get(pos)) {
            (None, None) => Some(1.0),
            (Some(prev), None) => Some(prev.sort + 1.0),
            (None, Some(next)) => Some(next.sort - 1.0),
            (Some(prev), Some(next)) => {
                let mid = (prev.sort + next.sort) / 2.0;
                (mid > prev.sort && mid < next.sort).then_some(mid)
            }
        }
    };
    let sort = sort_at(labels).unwrap_or_else(|| {
        for (i, l) in labels.iter_mut().enumerate() {
            #[allow(clippy::cast_precision_loss)]
            {
                l.sort = (i + 1) as f32;
            }
        }
        sort_at(labels).unwrap_or(0.0)
    });
    labels.insert(pos, EnumLabel { oid, sort, label });
}

pub fn alter_domain(
    ad: &ir::AlterDomain,
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let base_name = ad.name.base().to_owned();
    let mut def = binder.catalog.lookup_type(&ad.name)?.map(|t| (*t).clone()).ok_or_else(|| not_found(&base_name))?;
    let name = def.name.clone();
    let oid = def.oid;
    if !matches!(def.kind, TypeDefKind::Domain { .. }) {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("{name} is not a domain")));
    }
    match &ad.action {
        ir::AlterDomainAction::Rename(new) => {
            rename_type(txn, def, new)?;
            return Ok(tag("ALTER DOMAIN"));
        }
        ir::AlterDomainAction::NoOp => return Ok(tag("ALTER DOMAIN")),
        _ => {}
    }
    let constraints_before: Vec<Oid> = crate::catalog_views::domain_constraints(txn.catalog(), &def).iter().map(|c| c.oid).collect();
    let TypeDefKind::Domain { base, typmod, not_null, default, typdefault, checks, .. } = &mut def.kind else {
        return Ok(tag("ALTER DOMAIN"));
    };
    let base = base.clone();
    let typmod = *typmod;
    let mut notices = Vec::new();
    let missing = |c: &str| SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{c}\" of domain \"{name}\" does not exist"));
    match &ad.action {
        ir::AlterDomainAction::SetDefault(e) => {
            validate_default(binder, e, &base, &def.name)?;
            (*default, *typdefault) = stored_default(binder.catalog, &base, typmod, e)?;
        }
        ir::AlterDomainAction::DropDefault => {
            *default = None;
            *typdefault = None;
        }
        ir::AlterDomainAction::SetNotNull { .. } if not_null.is_some() => {}
        ir::AlterDomainAction::SetNotNull { name: cname } => {
            let cname = constraint_name(binder.catalog, &def.schema, &name, cname.as_deref(), "not_null", None, checks)?;
            check_nested_values(txn.catalog(), oid)?;
            for (table, slot, v) in domain_values(txn, oid) {
                if v.is_null() {
                    return Err(column_error(
                        code::NOT_NULL_VIOLATION,
                        &table.name,
                        &txn_column(txn, &table, slot),
                        "contains null values",
                    ));
                }
            }
            *not_null = Some(cname);
        }
        ir::AlterDomainAction::DropNotNull => *not_null = None,
        ir::AlterDomainAction::AddCheck { name: cname, expr, not_valid } => {
            let bound = binder.bind_domain_check(expr, &base)?;
            let cname = constraint_name(binder.catalog, &def.schema, &name, cname.as_deref(), "check", not_null.as_deref(), checks)?;
            if !not_valid {
                validate_check(txn, oid, &bound, env, state)?;
            }
            let coid = txn.catalog_mut().alloc_oid();
            checks.push(DomainCheck { oid: coid, name: cname, expr: expr.clone(), validated: !not_valid });
        }
        ir::AlterDomainAction::ValidateConstraint(c) => {
            if not_null.as_ref() == Some(c) {
                return Err(SqlError::new(
                    code::WRONG_OBJECT_TYPE,
                    format!("constraint \"{c}\" of domain \"{name}\" is not a check constraint"),
                ));
            }
            let check = checks.iter_mut().find(|x| &x.name == c).ok_or_else(|| missing(c))?;
            let bound = binder.bind_domain_check(&check.expr, &base)?;
            validate_check(txn, oid, &bound, env, state)?;
            check.validated = true;
        }
        ir::AlterDomainAction::DropConstraint { name: c, if_exists } => {
            if not_null.as_ref() == Some(c) {
                *not_null = None;
            } else if let Some(i) = checks.iter().position(|x| &x.name == c) {
                checks.remove(i);
            } else if *if_exists {
                notices.push(notice("00000", format!("constraint \"{c}\" of domain \"{name}\" does not exist, skipping")));
            } else {
                return Err(missing(c));
            }
        }
        ir::AlterDomainAction::RenameConstraint { from, to } => {
            let domain = Type::Domain(oid).name();
            let taken = not_null.as_ref() == Some(to) || checks.iter().any(|x| &x.name == to);
            let mut names = not_null.iter_mut().chain(checks.iter_mut().map(|x| &mut x.name));
            let renamed = names.find(|n| *n == from).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{from}\" for domain {domain} does not exist"))
            })?;
            if taken {
                return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("constraint \"{to}\" for domain {domain} already exists")));
            }
            renamed.clone_from(to);
        }
        ir::AlterDomainAction::Rename(_) | ir::AlterDomainAction::NoOp => {}
    }
    // The comments on a dropped constraint go with it.
    let kept: Vec<Oid> = crate::catalog_views::domain_constraints(txn.catalog(), &def).iter().map(|c| c.oid).collect();
    for gone in constraints_before.into_iter().filter(|o| !kept.contains(o)) {
        txn.catalog_mut().drop_comments(gone);
    }
    let key = QualName::new(&def.schema, &name);
    txn.catalog_mut().replace_type(&key, def);
    Ok(QueryResult { tag: "ALTER DOMAIN".into(), notices, ..Default::default() })
}

fn txn_column(txn: &Txn, table: &QualName, slot: usize) -> String {
    txn.catalog().table_q(table).and_then(|t| t.columns.get(slot)).map(|c| c.name.clone()).unwrap_or_default()
}

fn column_error(code: &'static str, table: &str, column: &str, what: &str) -> SqlError {
    SqlError::new(code, format!("column \"{column}\" of table \"{table}\" {what}")).with_table(table).with_column(column)
}

/// Every stored value of a column declared with domain `oid` or a domain over it: (table, slot, value).
fn domain_values(txn: &Txn, oid: Oid) -> Vec<(QualName, usize, Value)> {
    let mut out: Vec<(QualName, usize, Value)> = Vec::new();
    let cat = txn.catalog();
    for (table, slot) in with_domains_over(cat, oid).into_iter().flat_map(|d| direct_columns(cat, d)) {
        let Some(def) = txn.catalog().table_q(&table).cloned() else { continue };
        // One scan checks all of a table's columns.
        let rows = if out.iter().any(|(t, ..)| *t == table) { newest_rows(txn, &def) } else { rows_to_check(txn, &def) };
        for (_, row) in rows {
            out.push((table.clone(), slot, row[slot].clone()));
        }
    }
    out
}

/// Whether `ALTER DOMAIN` checks the values stored in columns of the domain.
pub(crate) fn checks_values(action: &ir::AlterDomainAction) -> bool {
    use ir::AlterDomainAction as A;
    matches!(action, A::SetNotNull { .. } | A::AddCheck { not_valid: false, .. } | A::ValidateConstraint(_))
}

/// The types whose values have values of domain `oid`, or of a domain over it, as a part: a new column of one would
/// hide them from the check (`find_composite_type_dependencies` locks these).
pub(crate) fn types_with_domain(cat: &Catalog, oid: Oid) -> Vec<Oid> {
    let domains = with_domains_over(cat, oid);
    let has = |ty: &Type| domains.iter().any(|d| holds_inside(cat, ty, *d, false, 0));
    let relations = cat.tables().map(|t| t.oid).chain(cat.views().map(|v| v.oid)).map(crate::catalog_views::rowtype_oid_of);
    let rows = relations.filter(|oid| has(&Type::Composite(*oid)));
    let types = cat.types().filter(|t| has(&t.as_type())).map(|t| t.oid);
    let arrays = domains.iter().filter_map(|d| cat.type_by_oid(*d)).map(|t| t.array_oid);
    rows.chain(types).chain(arrays).collect()
}

/// Refuses a constraint for domain `oid` when a column stores its values inside of others: in arrays, ranges,
/// composite values or rows (`find_composite_type_dependencies`).
fn check_nested_values(cat: &Catalog, oid: Oid) -> SqlResult<()> {
    for domain in with_domains_over(cat, oid) {
        for t in cat.tables() {
            if let Some((_, c)) = t.live_columns().find(|(_, c)| holds_inside(cat, &c.ty, domain, false, 0)) {
                return Err(SqlError::feature_not_supported(format!(
                    "cannot alter type \"{}\" because column \"{}.{}\" uses it",
                    Type::Domain(domain).name(),
                    t.name,
                    c.name
                )));
            }
        }
    }
    Ok(())
}

/// Whether `ty` is `domain` or a domain over it, at any depth.
fn is_over(cat: &Catalog, ty: &Type, domain: Oid) -> bool {
    let Type::Domain(oid) = ty else { return false };
    *oid == domain || crate::usertypes::domain_parent(cat, *oid).is_some_and(|(base, _)| is_over(cat, &base, domain))
}

/// Whether values of `ty` have values of `domain` as a part. `inside`: `ty` is that of a part.
fn holds_inside(cat: &Catalog, ty: &Type, domain: Oid, inside: bool, depth: usize) -> bool {
    // Types cannot contain themselves; the limit is that of `rowtype_deps`.
    if depth > 32 {
        return false;
    }
    let part = |ty: &Type| holds_inside(cat, ty, domain, true, depth + 1);
    let kind = |oid: Oid| cat.type_by_oid(oid).map(|t| &t.kind);
    match ty {
        Type::Domain(o) if *o == domain => inside,
        Type::Domain(o) => match kind(*o) {
            // A domain over `domain` is searched for itself.
            Some(TypeDefKind::Domain { base, .. }) if is_over(cat, base, domain) => false,
            Some(TypeDefKind::Domain { base, .. }) => holds_inside(cat, base, domain, inside, depth + 1),
            _ => false,
        },
        Type::Array(element) => part(element),
        Type::Range(o) | Type::Multirange(o) => {
            matches!(kind(*o), Some(TypeDefKind::Range { subtype, .. } | TypeDefKind::Multirange { subtype, .. }) if part(subtype))
        }
        Type::Composite(o) => match kind(*o) {
            Some(TypeDefKind::Composite { fields, .. }) => fields.iter().any(|f| part(&f.ty)),
            _ => crate::catalog_views::rowtype_relation(cat, *o).is_some_and(|(relation, _)| match cat.table_by_oid(relation) {
                Some(t) => t.live_columns().any(|(_, c)| part(&c.ty)),
                None => cat.views().filter(|v| v.oid == relation).any(|v| v.column_types.iter().any(|(ty, _)| part(ty))),
            }),
        },
        _ => false,
    }
}

fn validate_check(txn: &Txn, oid: Oid, check: &crate::plan::Expr, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    check_nested_values(txn.catalog(), oid)?;
    let ctx = EvalCtx::new(txn, &[], env, state);
    for (table, slot, v) in domain_values(txn, oid) {
        if matches!(eval(check, std::slice::from_ref(&v), &ctx)?, Value::Bool(false)) {
            return Err(column_error(
                code::CHECK_VIOLATION,
                &table.name,
                &txn_column(txn, &table, slot),
                "contains values that violate the new constraint",
            ));
        }
    }
    Ok(())
}

/// Something that depends on a type and goes away with `DROP TYPE ... CASCADE`.
#[derive(Clone, Debug)]
pub(crate) enum Dependent {
    /// A table column.
    Column { table: QualName, table_oid: Oid, slot: usize, column: String },
    /// The default of a column of another type, which names the type (`'a'::mood` in a column
    /// that has since become text).
    Default { table: QualName, table_oid: Oid, slot: usize, column: String },
    /// A domain or range type over the type.
    Type { name: QualName, oid: Oid },
    /// An attribute of a composite type.
    Attribute { ty: QualName, oid: Oid, field: String },
    /// A user-defined cast from or to the type.
    Cast { oid: Oid, label: String },
    /// A typed table of the type.
    Table { name: QualName, oid: Oid },
    /// A view or materialized view whose query names the type.
    View { name: QualName, node: Node },
    /// A rule on `relation` with a constant of the type or a cast to it.
    Rule { relation: QualName, oid: Oid, label: String },
    /// A trigger on `relation` whose WHEN condition uses the type.
    Trigger { relation: QualName, oid: Oid, label: String },
    /// A constraint, index, policy or statistics object of `relation` (a table or domain) whose
    /// expression names the type.
    Expression { relation: QualName, user: FieldUser, label: String },
    /// A function whose signature, argument defaults or SQL-standard body name the type. `name` is its
    /// `functions::dropped_name`.
    Function { name: QualName, oid: Oid, label: String },
}

impl Dependent {
    pub(crate) fn describe(&self, cat: &Catalog) -> String {
        let shown = |name: &QualName| crate::ddl::display_name(cat, name);
        match self {
            Dependent::Column { table, column, .. } => format!("column {column} of table {}", shown(table)),
            Dependent::Default { table, column, .. } => format!("default value for column {column} of table {}", shown(table)),
            Dependent::Type { name, oid } => format!("type {}", display(*oid, &name.name)),
            Dependent::Attribute { ty, field, .. } => format!("column {field} of composite type {}", ty.name),
            Dependent::Cast { label, .. }
            | Dependent::Rule { label, .. }
            | Dependent::Trigger { label, .. }
            | Dependent::Expression { label, .. }
            | Dependent::Function { label, .. } => label.clone(),
            Dependent::Table { name, .. } => format!("table {}", shown(name)),
            Dependent::View { name, .. } => format!("view {}", shown(name)),
        }
    }

    /// Its OID and column number, a column default's those of its `pg_attrdef` row; none for an attribute.
    pub(crate) fn object(&self, cat: &Catalog) -> Option<(Oid, i32)> {
        Some(match self {
            Dependent::Column { table_oid, slot, .. } => (*table_oid, i32::try_from(slot + 1).unwrap_or(0)),
            Dependent::Default { table_oid, slot, .. } => crate::function_deps::default_object((*table_oid, *slot)),
            Dependent::Type { oid, .. }
            | Dependent::Cast { oid, .. }
            | Dependent::Table { oid, .. }
            | Dependent::Rule { oid, .. }
            | Dependent::Trigger { oid, .. }
            | Dependent::Function { oid, .. } => (*oid, 0),
            Dependent::View { node, .. } => (node.order().0, 0),
            Dependent::Expression { user, .. } => user.object(cat),
            Dependent::Attribute { .. } => return None,
        })
    }

    /// Creation order (OIDs are allocated in order), the order `pg_depend` lists them in.
    fn order(&self) -> (Oid, usize) {
        match self {
            Dependent::Column { table_oid, slot, .. } | Dependent::Default { table_oid, slot, .. } => (*table_oid, *slot),
            Dependent::Type { oid, .. }
            | Dependent::Attribute { oid, .. }
            | Dependent::Cast { oid, .. }
            | Dependent::Table { oid, .. }
            | Dependent::Rule { oid, .. }
            | Dependent::Trigger { oid, .. }
            | Dependent::Function { oid, .. } => (*oid, 0),
            Dependent::View { node, .. } => node.order(),
            Dependent::Expression { user, .. } => (user.order(), 0),
        }
    }
}

/// How a [`Dependent`] depends on a type.
#[derive(Clone, Debug)]
pub(crate) enum Via {
    Direct,
    /// Through the type's array type.
    Array,
    /// Through an object that goes with the type (a range's multirange type), described as DETAIL
    /// lines do (`type floatmultirange`).
    Member(String),
    /// The same through one of a range type's constructor functions.
    Constructor(String),
}

thread_local! {
    /// The types and functions whose dependents are being listed or dropped (see [`Visit`]).
    static VISITED: RefCell<Vec<Oid>> = const { RefCell::new(Vec::new()) };
}

/// While it lives, the type or function does not count as a dependent of anything, nor does what is a part of it:
/// it can use what depends on it (a `subtype_diff` that calls the range type's constructor), and goes anyway.
/// With its row type, a table or view counts as visited. (`findDependentObjects` keeps a stack for this.)
pub(crate) struct Visit;

impl Visit {
    pub(crate) fn new(oid: Oid) -> Visit {
        VISITED.with_borrow_mut(|v| v.push(oid));
        Visit
    }

    pub(crate) fn has(oid: Oid) -> bool {
        VISITED.with_borrow(|v| v.contains(&oid))
    }

    fn has_relation(oid: Oid) -> bool {
        Visit::has(crate::catalog_views::rowtype_oid_of(oid))
    }

    /// Whether what `user` is, or is a part of, is visited.
    pub(crate) fn has_user(cat: &Catalog, user: &FieldUser) -> bool {
        match user {
            FieldUser::DomainCheck { domain, .. } => cat.type_by_name(&domain.schema, &domain.name).is_some_and(|t| Visit::has(t.oid)),
            FieldUser::Partitioned { oid, .. } | FieldUser::Object(Node::View(oid) | Node::MatView(oid)) => Visit::has_relation(*oid),
            user => user.table(cat).is_some_and(Visit::has_relation),
        }
    }

    fn has_dependent(cat: &Catalog, dep: &Dependent) -> bool {
        let named = |name: &QualName| cat.relation(&name.schema, &name.name).is_some_and(|r| Visit::has_relation(r.oid()));
        match dep {
            Dependent::Type { oid, .. } | Dependent::Attribute { oid, .. } | Dependent::Function { oid, .. } => Visit::has(*oid),
            Dependent::Column { table_oid: oid, .. } | Dependent::Default { table_oid: oid, .. } | Dependent::Table { oid, .. } => {
                Visit::has_relation(*oid)
            }
            Dependent::View { node, .. } => Visit::has_relation(node.order().0),
            Dependent::Rule { relation, .. } | Dependent::Trigger { relation, .. } => named(relation),
            Dependent::Expression { user, .. } => Visit::has_user(cat, user),
            Dependent::Cast { .. } => false,
        }
    }
}

impl Drop for Visit {
    fn drop(&mut self) {
        VISITED.with_borrow_mut(Vec::pop);
    }
}

/// The objects that depend on type `oid`: those reached through its array type first, then (for
/// a range) through its constructor functions and its multirange type, then the direct ones, each in
/// creation order (`findDependentObjects`' order).
pub(crate) fn dependents(cat: &Catalog, oid: Oid) -> Vec<(Dependent, Via)> {
    let _visit = Visit::new(oid);
    let mut out = all_dependents(cat, oid);
    out.retain(|(d, _)| !Visit::has_dependent(cat, d));
    out
}

/// [`dependents`], with those that are visited.
pub(crate) fn all_dependents(cat: &Catalog, oid: Oid) -> Vec<(Dependent, Via)> {
    let mut out = own_dependents(cat, oid);
    let Some(TypeDefKind::Range { multirange, .. }) = cat.type_by_oid(oid).filter(|t| t.oid == oid).map(|t| &t.kind) else {
        return out;
    };
    let is_array = |(_, v): &(Dependent, Via)| matches!(v, Via::Array);
    let direct = out.split_off(out.iter().position(|d| !is_array(d)).unwrap_or(out.len()));
    let multi = cat.type_by_oid(*multirange).map(|t| display(t.oid, &t.name)).unwrap_or_default();
    let (multi_array, multi_direct): (Vec<_>, Vec<_>) = own_dependents(cat, *multirange).into_iter().partition(is_array);
    let member = |list: Vec<(Dependent, Via)>, on: String| list.into_iter().map(move |(d, _)| (d, Via::Member(on.clone())));
    let multi_array: Vec<_> = member(multi_array, format!("type {multi}[]")).collect();
    let multi_direct: Vec<_> = member(multi_direct, format!("type {multi}")).collect();

    // What the others take along is not listed with a constructor, and what uses several goes with the last.
    let others: Vec<(Dependent, Via)> = out.iter().chain(&multi_array).chain(&multi_direct).chain(&direct).cloned().collect();
    let types = others.iter().filter_map(|(d, _)| if let Dependent::Type { name, .. } = d { Some(name.clone()) } else { None });
    let mut known = known(cat, &others, &types.collect::<Vec<_>>());
    let used = |f| !crate::function_deps::type_dependents(cat, f, &mut Known::default()).is_empty();
    if cat.range_functions(oid).any(|f| used(f)) {
        let mut taken = Vec::new();
        list_objects(cat, others, &[], &mut taken);
        known.objects.extend(taken);
    }
    let mut of = |f: &pgmem_catalog::FunctionDef| -> Vec<(Dependent, Via)> {
        let on = Via::Constructor(format!("function {}", crate::functions::qualified_signature(cat, f)));
        crate::function_deps::type_dependents(cat, f, &mut known).into_iter().map(|d| (d, on.clone())).collect()
    };
    // The cast to the multirange type runs one of them.
    let casts: Vec<Oid> = cat.casts().filter_map(|c| c.function).collect();
    let (of_cast, functions): (Vec<_>, Vec<_>) = cat.range_functions(oid).partition(|f| casts.contains(&f.oid));
    let (of_range, of_multi): (Vec<_>, Vec<_>) =
        functions.into_iter().partition(|f| matches!(cat.range_constructor(f.oid), Some(Type::Range(_))));
    let mut by_function = |functions: Vec<&std::sync::Arc<pgmem_catalog::FunctionDef>>| -> Vec<(Dependent, Via)> {
        let newest_first: Vec<_> = functions.into_iter().rev().map(|f| of(f)).collect();
        newest_first.into_iter().rev().flatten().collect()
    };
    let (of_cast, of_multi, of_range) = (by_function(of_cast), by_function(of_multi), by_function(of_range));
    out.extend(of_range.into_iter().chain(multi_array).chain(of_multi).chain(of_cast).chain(multi_direct).chain(direct));
    out
}

/// Finds a type in definitions. What finds it says whether through its array type; an expression that names
/// both types is reached from the type itself.
struct Names<'a> {
    cat: &'a Catalog,
    oid: Oid,
    array: Option<Oid>,
}

impl Names<'_> {
    fn of(cat: &Catalog, oid: Oid) -> Names<'_> {
        let of_relation =
            || crate::catalog_views::rowtype_relation(cat, oid).map(|(rel, _)| crate::catalog_views::rowtype_array_oid_of(rel));
        let of_extension = || crate::extensions::type_by_oid(cat, oid).map(|_| oid + 1);
        let array = cat.type_by_oid(oid).map(|t| t.array_oid).or_else(of_relation).or_else(of_extension);
        Names { cat, oid, array }
    }

    fn ty(&self, t: &Type) -> Option<bool> {
        match t {
            Type::Array(e) if type_mentions(e, self.oid) => Some(true),
            t if type_mentions(t, self.oid) => Some(false),
            _ => None,
        }
    }

    /// Among the OIDs of types a definition uses.
    fn oids(&self, oids: &[Oid]) -> Option<bool> {
        if oids.contains(&self.oid) {
            return Some(false);
        }
        self.array.is_some_and(|a| oids.contains(&a)).then_some(true)
    }

    /// In a type name or a `regtype` constant.
    fn leaf(&self, leaf: &ir::Leaf) -> Option<bool> {
        match leaf {
            ir::Leaf::Type(ty) if ty.schema.is_some() => self.ty(&crate::bind::resolve_type_name(self.cat, ty).ok()?.0),
            ir::Leaf::String(s) => self.oids(&[crate::reg::stored_oid(s)?]),
            _ => None,
        }
    }

    fn expr(&self, e: &ir::Expr) -> Option<bool> {
        let mut found = Vec::new();
        e.clone().walk_leaves_mut(&mut |leaf| found.extend(self.leaf(&leaf)));
        found.into_iter().min()
    }

    fn statement(&self, s: &ir::Statement) -> Option<bool> {
        let mut found = Vec::new();
        s.clone().walk_leaves_mut(&mut |leaf| found.extend(self.leaf(&leaf)));
        found.into_iter().min()
    }

    /// In the argument defaults or SQL-standard body of a function.
    fn function_code(&self, f: &pgmem_catalog::FunctionDef) -> Option<bool> {
        let defaults = f.args.iter().filter_map(|a| a.default.as_ref()).filter_map(|e| self.expr(e));
        let body = f.sql_body.iter().flat_map(|b| &b.statements).filter_map(|s| self.statement(s));
        defaults.chain(body).min()
    }
}

/// Whether the default of a domain, or the argument defaults or body of a function, uses type `oid`.
pub(crate) fn code_uses(cat: &Catalog, dependent: &Dependent, oid: Oid) -> bool {
    let names = Names::of(cat, oid);
    match dependent {
        Dependent::Type { oid, .. } => matches!(
            cat.type_by_oid(*oid).map(|t| &t.kind),
            Some(TypeDefKind::Domain { default: Some(e), .. }) if names.expr(e).is_some()
        ),
        Dependent::Function { oid, .. } => cat.function_by_oid(*oid).is_some_and(|f| names.function_code(f).is_some()),
        _ => false,
    }
}

/// [`dependents`] on the type itself and its array type.
fn own_dependents(cat: &Catalog, oid: Oid) -> Vec<(Dependent, Via)> {
    let mut via_array = Vec::new();
    let mut direct = Vec::new();
    let names = Names::of(cat, oid);
    let mentions = |t: &Type| names.ty(t);
    // How a stored query names the type: through its array type, itself or not at all.
    let query_mentions = |q: &ir::Query, constants: &[Oid]| -> Option<bool> {
        let mut found = None;
        q.clone().walk_types_mut(&mut |ty| {
            if ty.schema.is_some()
                && let Ok((named, _)) = crate::bind::resolve_type_name(cat, ty)
            {
                found = found.or_else(|| mentions(&named));
            }
        });
        found.or_else(|| names.oids(constants))
    };
    for v in cat.views() {
        if let Some(arr) = query_mentions(&v.query, &v.constants) {
            let d = Dependent::View { name: QualName::new(&v.schema, &v.name), node: Node::View(v.oid) };
            if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
        }
    }
    for t in cat.tables() {
        // The view depends on the type as a whole, not only its columns.
        if let Some(mv) = &t.matview
            && let Some(arr) = query_mentions(&mv.query, &mv.constants)
        {
            let d = Dependent::View { name: t.qualified(), node: Node::MatView(t.oid) };
            if arr {
                via_array.push((d, Via::Array))
            } else {
                direct.push((d, Via::Direct))
            }
            continue;
        }
        if t.of_type == Some(oid) {
            direct.push((Dependent::Table { name: t.qualified(), oid: t.oid }, Via::Direct));
        }
        for (slot, c) in t.live_columns() {
            if let Some(arr) = mentions(&c.ty) {
                let d = Dependent::Column { table: t.qualified(), table_oid: t.oid, slot, column: c.name.clone() };
                if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
            } else if let Some(arr) = c.written_default().and_then(|e| names.expr(e)) {
                let d = Dependent::Default { table: t.qualified(), table_oid: t.oid, slot, column: c.name.clone() };
                if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
            }
        }
    }
    for t in cat.types() {
        match &t.kind {
            TypeDefKind::Domain { base, .. } | TypeDefKind::Range { subtype: base, .. } if let Some(arr) = mentions(base) => {
                let d = Dependent::Type { name: QualName::new(&t.schema, &t.name), oid: t.oid };
                if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
            }
            TypeDefKind::Composite { fields, .. } => {
                for f in fields {
                    if let Some(arr) = mentions(&f.ty) {
                        let d = Dependent::Attribute { ty: QualName::new(&t.schema, &t.name), oid: t.oid, field: f.name.clone() };
                        if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
                    }
                }
            }
            _ => {}
        }
    }
    // A range's cast to its multirange goes with the types.
    let own_cast = |c: &pgmem_catalog::CastDef| c.function.and_then(|f| cat.range_constructor(f)).is_some();
    for c in cat.casts().filter(|c| (type_mentions(&c.source, oid) || type_mentions(&c.target, oid)) && !own_cast(c)) {
        direct.push((Dependent::Cast { oid: c.oid, label: crate::usercast::describe(cat, c) }, Via::Direct));
    }
    let array = names.array;
    for r in cat.rules() {
        let types = crate::catalog_views::rule_objects(cat, r);
        let Some(rel) = cat.relation_by_oid(r.table) else { continue };
        let d = Dependent::Rule { relation: QualName::new(rel.schema(), rel.name()), oid: r.oid, label: crate::rules::describe(cat, r) };
        if types.contains(&oid) {
            direct.push((d, Via::Direct));
        } else if array.is_some_and(|a| types.contains(&a)) {
            via_array.push((d, Via::Array));
        }
    }
    trigger_dependents(cat, oid, array, &mut via_array, &mut direct);
    let own_type = |e: &pgmem_catalog::ExtensionDef| crate::extensions::types_of(cat, e.oid).iter().any(|t| t.oid() == oid);
    let ext = GOING.get().or_else(|| cat.extensions().find(|e| own_type(e)).map(|e| e.oid));
    for (d, arr) in function_dependents(cat, ext, &names) {
        if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
    }
    expression_dependents(cat, |e| names.expr(e), &mut via_array, &mut direct);
    via_array.sort_by_key(|(d, _)| d.order());
    direct.sort_by_key(|(d, _)| d.order());
    via_array.extend(direct);
    via_array
}

/// Adds the triggers whose WHEN condition uses type `oid` or its array type.
fn trigger_dependents(
    cat: &Catalog,
    oid: Oid,
    array: Option<Oid>,
    via_array: &mut Vec<(Dependent, Via)>,
    direct: &mut Vec<(Dependent, Via)>,
) {
    // A partition's clone goes with the trigger it was cloned from.
    for t in cat.triggers().filter(|t| t.parent == 0) {
        let types = crate::catalog_views::trigger_when_users(cat, t).1;
        let Some(rel) = cat.relation_by_oid(t.table) else { continue };
        let label = format!("trigger {} on table {}", t.name, rel.name());
        let d = Dependent::Trigger { relation: QualName::new(rel.schema(), rel.name()), oid: t.oid, label };
        if types.contains(&oid) {
            direct.push((d, Via::Direct));
        } else if array.is_some_and(|a| types.contains(&a)) {
            via_array.push((d, Via::Array));
        }
    }
}

thread_local! {
    /// The extension being dropped (see [`with_extension`]).
    static GOING: Cell<Option<Oid>> = const { Cell::new(None) };
}

/// Runs `f`, which lists or drops what depends on extension `ext`. In it every type that goes, such
/// as a domain over one of the extension's types, takes along the functions that use it.
pub(crate) fn with_extension<R>(ext: Oid, f: impl FnOnce() -> R) -> R {
    struct Restore(Option<Oid>);
    impl Drop for Restore {
        fn drop(&mut self) {
            GOING.set(self.0);
        }
    }
    let _restore = Restore(GOING.replace(Some(ext)));
    f()
}

/// The types of a function's arguments and result.
pub(crate) fn signature_types(f: &pgmem_catalog::FunctionDef) -> Vec<&Type> {
    let returns = match &f.ret {
        FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => vec![t],
        FuncReturn::Table(columns) => columns.iter().map(|(_, t)| t).collect(),
        FuncReturn::EventTrigger | FuncReturn::None => Vec::new(),
    };
    f.args.iter().map(|a| &a.ty).chain(returns).collect()
}

/// The functions using a type in their signature, argument defaults or SQL-standard body, and whether
/// each does through its array type. `ext` is the extension the type goes with, if any.
fn function_dependents(cat: &Catalog, ext: Option<Oid>, names: &Names) -> Vec<(Dependent, bool)> {
    // Its own functions go with the extension, and a range type's constructors with the type.
    let members = ext.map(|e| cat.members_of_extension(e)).unwrap_or_default();
    let own = |f: Oid| members.iter().any(|m| m.class == ExtMemberClass::Function && m.oid == f) || cat.range_constructor(f).is_some();
    let mut out = Vec::new();
    for f in cat.functions().filter(|f| !own(f.oid)) {
        let types = signature_types(f).into_iter().filter_map(|ty| names.ty(ty));
        if let Some(arr) = types.chain(names.function_code(f)).min() {
            let label = format!("function {}", crate::functions::qualified_signature(cat, f));
            out.push((Dependent::Function { name: crate::functions::dropped_name(f), oid: f.oid, label }, arr));
        }
    }
    out
}

/// Adds the parts of tables and domains whose expressions name the type (`mentions`: whether through
/// its array type). What goes with a table or column that is a dependent too is left out.
fn expression_dependents(
    cat: &Catalog,
    mentions: impl Fn(&ir::Expr) -> Option<bool>,
    via_array: &mut Vec<(Dependent, Via)>,
    direct: &mut Vec<(Dependent, Via)>,
) {
    let mut parts = Vec::new();
    for (user, arr) in crate::fielddeps::expression_users(cat, &mentions) {
        let dep = match user {
            FieldUser::Generated { table, column, table_oid } => {
                let Some(slot) = cat.table_by_oid(table_oid).and_then(|t| t.column_index(&column)) else { continue };
                let known = |(d, _): &(Dependent, Via)| matches!(d, Dependent::Column { table_oid: t, slot: s, .. } if (*t, *s) == (table_oid, slot));
                if via_array.iter().chain(&*direct).any(known) {
                    continue;
                }
                Dependent::Column { table, table_oid, slot, column }
            }
            FieldUser::Partitioned { table, oid } => {
                if direct.iter().any(|(d, _)| matches!(d, Dependent::Table { oid: t, .. } if *t == oid)) {
                    continue;
                }
                Dependent::Table { name: table, oid }
            }
            user => {
                parts.push((user, arr));
                continue;
            }
        };
        if arr { via_array.push((dep, Via::Array)) } else { direct.push((dep, Via::Direct)) }
    }
    for t in cat.types() {
        if let TypeDefKind::Domain { default: Some(e), .. } = &t.kind
            && let Some(arr) = mentions(e)
            && !via_array.iter().chain(&*direct).any(|(d, _)| matches!(d, Dependent::Type { oid, .. } if *oid == t.oid))
        {
            let d = Dependent::Type { name: QualName::new(&t.schema, &t.name), oid: t.oid };
            if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
        }
    }
    let mut tables: Vec<Oid> = Vec::new();
    let mut columns: Vec<crate::column_drop::Column> = Vec::new();
    let mut types: Vec<Oid> = Vec::new();
    for (d, _) in via_array.iter().chain(&*direct) {
        match d {
            Dependent::Table { oid, .. } => {
                tables.push(*oid);
                tables.extend(cat.partition_descendants(*oid).iter().map(|p| p.oid));
            }
            Dependent::Column { table_oid, slot, .. } => columns.push((*table_oid, *slot)),
            Dependent::Type { oid, .. } => types.push(*oid),
            _ => {}
        }
    }
    let stays = |(d, _): &(Dependent, Via)| match d {
        Dependent::Column { table_oid, .. } | Dependent::Default { table_oid, .. } => !tables.contains(table_oid),
        _ => true,
    };
    via_array.retain(stays);
    direct.retain(stays);
    for (user, arr) in parts {
        let Some(relation) = user.owner(cat) else { continue };
        if user.table(cat).is_some_and(|t| tables.contains(&t))
            || cat.type_by_name(&relation.schema, &relation.name).is_some_and(|t| types.contains(&t.oid))
            || columns.iter().any(|c| user.goes_with(cat, *c))
        {
            continue;
        }
        let label = match &user {
            FieldUser::Object(node) => node.describe(cat),
            user => user.describe(cat),
        };
        let d = Dependent::Expression { relation, user, label };
        if arr { via_array.push((d, Via::Array)) } else { direct.push((d, Via::Direct)) }
    }
}

/// What a relation with a row type is called in messages about it.
fn row_type_owner(r: &Relation) -> Option<&'static str> {
    match r {
        Relation::Table(t) if t.matview.is_some() => Some("materialized view"),
        Relation::Table(_) => Some("table"),
        Relation::View(_) => Some("view"),
        Relation::Sequence(_) | Relation::Index { .. } => None,
    }
}

/// Objects with lower OIDs are part of the system itself (`FirstUnpinnedObjectId`); later ones
/// were made by initdb's scripts.
pub(crate) const FIRST_UNPINNED_OID: Oid = 12_000;

/// Why `DROP TYPE name` (or `name[]`, with `array`) cannot drop a type that is no `pg_type`
/// entry of its own making: a builtin type, a relation's row type, or an array type, which goes
/// with its element type. `None` when there is no such type.
fn undroppable(cat: &Catalog, name: &ir::ObjectName, array: bool, domain_only: bool) -> SqlResult<Option<SqlError>> {
    let builtin = || matches!(name.schema(), None | Some("pg_catalog")).then(|| Type::from_sql_name(name.base())).flatten();
    let Some(ty) = crate::usertypes::lookup_type(cat, name)?.or_else(builtin) else { return Ok(None) };
    if ty.is_domain() && !array {
        // A domain of information_schema, whose views have columns of it.
        let message = format!("cannot drop type {} because other objects depend on it", ty.name());
        return Ok(Some(
            SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, message)
                .with_hint("Use DROP ... CASCADE to drop the dependent objects too."),
        ));
    }
    if domain_only {
        let brackets = if array { "[]" } else { "" };
        return Ok(Some(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}{brackets}\" is not a domain"))));
    }
    let ty = if array && !matches!(ty, Type::Array(_)) { Type::array_of(ty) } else { ty };
    let element = if let Type::Array(e) = &ty { e.as_ref() } else { &ty };
    if element.oid() < FIRST_UNPINNED_OID {
        return Ok(Some(SqlError::new(
            code::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop type {} because it is required by the database system", ty.name()),
        )));
    }
    let shown = format!("type {}", ty.name());
    if *element != ty {
        return Ok(Some(crate::rangeddl::required(&shown, &format!("type {}", element.name()))));
    }
    if ty.oid() < pgmem_catalog::FIRST_USER_OID {
        // initdb's scripts make views, but for information_schema's `sql_*` tables.
        let kind = if name.base().starts_with("sql_") { "table" } else { "view" };
        return Ok(Some(crate::rangeddl::required(&shown, &format!("{kind} {}", ty.name()))));
    }
    let relation = cat.lookup_relation(name)?;
    Ok(relation.as_ref().and_then(row_type_owner).map(|kind| crate::rangeddl::required(&shown, &format!("{kind} {}", ty.name()))))
}

pub fn drop_types(d: &ir::Drop, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let domain_only = d.object_type == ir::ObjectType::Domain;
    let tag_name = if domain_only { "DROP DOMAIN" } else { "DROP TYPE" };
    let mut notices = Vec::new();
    let mut defs: Vec<std::sync::Arc<TypeDef>> = Vec::new();
    for (i, name) in d.names.iter().enumerate() {
        let array = d.arrays.get(i).copied().unwrap_or(false);
        let found = match txn.catalog().lookup_type(name) {
            Err(e) if d.if_exists && e.code == code::INVALID_SCHEMA_NAME => {
                notices.push(notice("00000", format!("{}, skipping", e.message)));
                continue;
            }
            found => found?.filter(|_| !array),
        };
        let Some(def) = found else {
            if let Some(e) = undroppable(txn.catalog(), name, array, domain_only)? {
                return Err(e);
            }
            let shown = format!("{}{}", name.base(), if array { "[]" } else { "" });
            if d.if_exists {
                notices.push(notice("00000", format!("type \"{shown}\" does not exist, skipping")));
                continue;
            }
            return Err(not_found(&shown));
        };
        if domain_only && !matches!(def.kind, TypeDefKind::Domain { .. }) {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{name}\" is not a domain")));
        }
        if let TypeDefKind::Multirange { range, .. } = &def.kind {
            let owner = format!("type {}", Type::Range(*range).name());
            return Err(crate::rangeddl::required(&format!("type {}", def.as_type().name()), &owner));
        }
        if !defs.iter().any(|known| known.oid == def.oid) {
            defs.push(def);
        }
    }
    let types: Vec<Oid> = defs.iter().map(|t| t.oid).collect();
    let users = users(txn.catalog(), env, &types);
    if !users.is_empty() && !d.cascade {
        let shown = defs.first().map(|t| display(t.oid, &t.name)).unwrap_or_default();
        let mut e = crate::functions::still_used(&format!("type {shown}"), &users);
        if defs.len() > 1 {
            "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
        }
        state.notices.borrow_mut().append(&mut notices);
        return Err(e);
    }
    // `drop_together` takes what the search by name finds, so nothing that only it knows may go unannounced.
    if users.is_empty() && !d.cascade {
        let mut lines: Vec<String> = outside_dependents(txn.catalog(), &types).into_iter().rev().flat_map(|(_, lines)| lines).collect();
        crate::ddl::keep_last_lines(&mut lines);
        if !lines.is_empty() {
            let shown = defs.first().map(|t| display(t.oid, &t.name)).unwrap_or_default();
            let mut e = crate::ddl::dependents_error("type", &shown, lines);
            if defs.len() > 1 {
                "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
            }
            state.notices.borrow_mut().append(&mut notices);
            return Err(e);
        }
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    drop_together(txn, types, env, state)?;
    if !users.is_empty() {
        notices.push(crate::ddl::cascade_notice(&users.into_iter().map(|u| u.label).collect::<Vec<_>>()));
    }
    Ok(QueryResult { tag: tag_name.into(), notices, ..Default::default() })
}

/// What dropping `types` together takes along, in the order Postgres reports it (`catalog_views::Dependencies`).
pub(crate) fn users(cat: &Catalog, env: &SessionEnv, types: &[Oid]) -> Vec<crate::catalog_views::Dependent> {
    if !are_used(cat, types) {
        return Vec::new();
    }
    crate::catalog_views::dependents_of(cat, env, crate::catalog_views::TYPE_CLASS_OID, types)
}

/// Whether anything depends on one of `types`. Most types that are dropped have no dependents, so this quick look
/// comes first: working out the graph reads the whole catalog.
pub(crate) fn are_used(cat: &Catalog, types: &[Oid]) -> bool {
    // A constant without a type of its own (`f('a')`) gets it from one of these.
    types.iter().any(|t| !dependents(cat, *t).is_empty())
}

pub(crate) fn drop_one(
    txn: &mut Txn,
    def: &TypeDef,
    cascade: bool,
    dropping: &[QualName],
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    if !cascade && !dependents(txn.catalog(), def.oid).is_empty() {
        let name = display(def.oid, &def.name);
        let mut lines = Vec::new();
        dependent_lines(txn.catalog(), def.oid, &name, &[], &mut lines);
        return Err(crate::ddl::dependents_error("type", &name, lines));
    }
    drop_dependents(txn, def.oid, dropping, dropped, env, state)?;
    let commented = commented_parts(txn.catalog(), def);
    txn.catalog_mut().drop_type(&QualName::new(&def.schema, &def.name));
    for oid in commented {
        txn.catalog_mut().drop_comments(oid);
    }
    Ok(())
}

/// The objects with comments of their own that go with a type, itself included: a composite's relation, a domain's
/// constraints, a range's multirange type and constructors.
pub(crate) fn commented_parts(cat: &Catalog, def: &TypeDef) -> Vec<Oid> {
    let mut out = vec![def.oid];
    match &def.kind {
        TypeDefKind::Composite { relid, .. } => out.push(*relid),
        TypeDefKind::Domain { .. } => out.extend(crate::catalog_views::domain_constraints(cat, def).iter().map(|c| c.oid)),
        TypeDefKind::Range { multirange, .. } => {
            out.push(*multirange);
            out.extend(cat.range_functions(def.oid).map(|f| f.oid));
        }
        TypeDefKind::Multirange { .. } | TypeDefKind::Enum { .. } => {}
    }
    out
}

/// Whether `dep` is one of the relations and types in `dropping`, or a part of one.
fn is_dropped(dep: &Dependent, dropping: &[QualName]) -> bool {
    match dep {
        Dependent::Column { table: name, .. }
        | Dependent::Default { table: name, .. }
        | Dependent::Type { name, .. }
        | Dependent::View { name, .. }
        | Dependent::Table { name, .. }
        | Dependent::Function { name, .. }
        | Dependent::Rule { relation: name, .. }
        | Dependent::Trigger { relation: name, .. }
        | Dependent::Expression { relation: name, .. }
        | Dependent::Attribute { ty: name, .. } => dropping.contains(name),
        Dependent::Cast { .. } => false,
    }
}

/// The table columns among `dependents`.
fn columns_of(dependents: &[(Dependent, Via)]) -> Vec<crate::column_drop::Column> {
    let column = |(d, _): &(Dependent, Via)| match d {
        Dependent::Column { table_oid, slot, .. } => Some((*table_oid, *slot)),
        _ => None,
    };
    dependents.iter().filter_map(column).collect()
}

/// `dependents`, which a drop reports itself, as those of the functions among them see it.
fn known(cat: &Catalog, dependents: &[(Dependent, Via)], dropping: &[QualName]) -> Known {
    let mut known = Known { columns: columns_of(dependents), dropping: dropping.to_vec(), ..Known::default() };
    for (d, _) in dependents {
        let Some(object) = d.object(cat) else { continue };
        known.objects.push(object);
        if let Dependent::Table { oid, .. } = d {
            known.add_table(cat, *oid);
        }
    }
    known
}

/// `dependents` in the order they are visited, if a function is among them: what uses several of them
/// goes with the first.
fn newest_first(dependents: &[(Dependent, Via)]) -> impl Iterator<Item = &(Dependent, Via)> {
    let functions = dependents.iter().any(|(d, _)| matches!(d, Dependent::Function { .. }));
    dependents.iter().rev().filter(move |_| functions)
}

/// Adds what goes with `dep`, if it is a column, to `known`. The functions visited later leave it out.
fn with_column(cat: &Catalog, dep: &Dependent, columns: &[crate::column_drop::Column], known: &mut Known) {
    if let Dependent::Column { table_oid, column, .. } = dep {
        crate::column_drop::listed_objects(cat, *table_oid, column, columns, &known.dropping, &mut known.objects);
    }
}

/// Whether `dep` is one of `types`, or a part of one.
fn is_part_of(dep: &Dependent, types: &[Oid]) -> bool {
    matches!(dep, Dependent::Type { oid, .. } | Dependent::Attribute { oid, .. } if types.contains(oid))
}

/// The DETAIL lines for the objects outside `types` that keep the types from being dropped
/// together (`DROP OWNED`), by type. One that uses several types has a line for each.
pub(crate) fn outside_dependents(cat: &Catalog, types: &[Oid]) -> Vec<(Oid, Vec<String>)> {
    let _visits: Vec<Visit> = types.iter().map(|o| Visit::new(*o)).collect();
    let lines = |def: &std::sync::Arc<TypeDef>| {
        let mut lines = Vec::new();
        dependent_lines_outside(cat, def.oid, &display(def.oid, &def.name), &[], types, &mut lines);
        (def.oid, lines)
    };
    types.iter().filter_map(|o| cat.type_by_oid(*o)).map(lines).collect()
}

/// Drops `types` and what depends on them. Returns the objects that went with each type and are not
/// among them. A type goes after the types of the list that use it.
pub(crate) fn drop_together(
    txn: &mut Txn,
    mut types: Vec<Oid>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<(Oid, Vec<String>)>> {
    let mut groups: Vec<(Oid, Vec<String>)> = types.iter().map(|o| (*o, Vec::new())).collect();
    while !types.is_empty() {
        let unused = types.iter().position(|o| !dependents(txn.catalog(), *o).iter().any(|(d, _)| is_part_of(d, &types)));
        let oid = types.remove(unused.unwrap_or(0));
        // A dependent's cascade may have taken it already.
        if let Some(def) = txn.catalog().type_by_oid(oid).cloned() {
            let mut lines = Vec::new();
            // One that uses this one too, as they use each other, goes in its own turn.
            let _visits: Vec<Visit> = types.iter().map(|o| Visit::new(*o)).collect();
            drop_one(txn, &def, true, &[], &mut lines, env, state)?;
            if let Some((_, group)) = groups.iter_mut().find(|(o, _)| *o == oid) {
                *group = lines;
            }
        }
    }
    Ok(groups)
}

/// The DETAIL lines of `DROP` refused because of the objects depending on type `oid` (named
/// `name`): depth first through types over it, as `reportDependentObjects` lists them.
/// The relations and types in `dropping` (dropped by the same statement) are left out.
pub(crate) fn dependent_lines(cat: &Catalog, oid: Oid, name: &str, dropping: &[QualName], out: &mut Vec<String>) {
    dependent_lines_outside(cat, oid, name, dropping, &[], out);
}

/// [`dependent_lines`] without the types in `types` and their parts.
fn dependent_lines_outside(cat: &Catalog, oid: Oid, name: &str, dropping: &[QualName], types: &[Oid], out: &mut Vec<String>) {
    let _visit = Visit::new(oid);
    let all = dependents(cat, oid);
    let columns = columns_of(&all);
    // A rule, trigger or policy is listed with the type, not with a column that it uses too.
    let of_rule = |line: &String| {
        all.iter().any(|(d, _)| matches!(d, Dependent::Rule { label, .. } | Dependent::Trigger { label, .. } | Dependent::Expression { label, .. } if line.starts_with(&format!("{label} depends on "))))
    };
    // What the functions take along is listed with them, not with a column that it uses too.
    let mut known = known(cat, &all, dropping);
    let mut called: Vec<(Oid, Vec<String>)> = Vec::new();
    for (dep, _) in newest_first(&all).filter(|(d, _)| !is_dropped(d, dropping)) {
        with_column(cat, dep, &columns, &mut known);
        if let Dependent::Function { oid, .. } = dep
            && let Some(f) = cat.function_by_oid(*oid)
        {
            let _visit = Visit::new(*oid);
            called.push((*oid, FunctionDependents::of_known(cat, f, &mut known).into_lines()));
        }
    }
    // A materialized view already listed, as a reader of a column, takes its own columns along.
    let mut dropping = std::mem::take(&mut known.dropping);
    for (dep, via) in &all {
        if is_part_of(dep, types) || is_dropped(dep, &dropping) {
            continue;
        }
        let target = match via {
            Via::Direct => format!("type {name}"),
            Via::Array => format!("type {name}[]"),
            Via::Member(m) | Via::Constructor(m) => m.clone(),
        };
        if let Dependent::View { node, .. } = dep {
            let mut listed = Vec::new();
            out.extend(crate::column_drop::object_lines(cat, *node, &target, &dropping, &mut listed));
            dropping.extend(crate::column_drop::views(cat, &listed));
            continue;
        }
        out.push(format!("{} depends on {target}", dep.describe(cat)));
        if let Dependent::Type { name: over, oid } = dep {
            dependent_lines_outside(cat, *oid, &display(*oid, &over.name), &dropping, types, out);
        }
        if let Dependent::Function { oid, .. } = dep {
            out.extend(called.iter_mut().find(|(o, _)| o == oid).map(|(_, lines)| std::mem::take(lines)).unwrap_or_default());
        }
        if let Dependent::Table { oid, .. } = dep {
            out.extend(crate::readers::user_lines(cat, *oid, &dropping));
        }
        if let Dependent::Attribute { ty, oid, field } = dep {
            let on = format!("column {field} of composite type {}", ty.name);
            out.extend(crate::fielddeps::lines(cat, &crate::fielddeps::users(cat, *oid, field), &on));
        }
        if let Dependent::Column { table_oid, column, .. } = dep {
            let (lines, views) = crate::column_drop::lines(cat, *table_oid, column, &columns, &dropping);
            out.extend(lines.into_iter().filter(|l| !of_rule(l) && !known.repeats(l)));
            dropping.extend(views);
        }
    }
}

/// Adds the objects [`dependent_lines`] lists for type `oid` to `out`, as OID and column number.
/// What `out` has already is not followed again: a view can read a column of its own row type.
pub(crate) fn listed_objects(cat: &Catalog, oid: Oid, dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    let _visit = Visit::new(oid);
    list_objects(cat, dependents(cat, oid), dropping, out);
}

/// [`listed_objects`] for the dependents `all` of a type.
fn list_objects(cat: &Catalog, all: Vec<(Dependent, Via)>, dropping: &[QualName], out: &mut Vec<(Oid, i32)>) {
    let columns = columns_of(&all);
    let mut known = known(cat, &all, dropping);
    for (dep, _) in all.into_iter().filter(|(d, _)| !is_dropped(d, dropping)) {
        match dep {
            Dependent::Column { table_oid, slot, column, .. } => {
                let object = (table_oid, i32::try_from(slot + 1).unwrap_or(0));
                if out.contains(&object) {
                    continue;
                }
                out.push(object);
                crate::column_drop::listed_objects(cat, table_oid, &column, &columns, dropping, out);
            }
            Dependent::Default { table_oid, slot, .. } => out.push((crate::catalog_views::attrdef_oid(table_oid, slot + 1), 0)),
            Dependent::Type { oid, .. } if out.contains(&(oid, 0)) => {}
            Dependent::Type { oid, .. } => {
                out.push((oid, 0));
                listed_objects(cat, oid, dropping, out);
            }
            Dependent::Attribute { oid, field, .. } => {
                if let Some(kind @ TypeDefKind::Composite { relid, .. }) = cat.type_by_oid(oid).map(|t| &t.kind)
                    && let Some(attnum) = kind.attnum(&field)
                {
                    out.push((*relid, attnum));
                }
                crate::fielddeps::listed_objects(cat, &crate::fielddeps::users(cat, oid, &field), out);
            }
            Dependent::View { node, .. } => crate::column_drop::listed_with(cat, node, dropping, out),
            Dependent::Table { oid, .. } => {
                out.push((oid, 0));
                crate::readers::listed_objects(cat, oid, dropping, out);
            }
            Dependent::Cast { oid, .. } | Dependent::Rule { oid, .. } | Dependent::Trigger { oid, .. } => {
                out.push((oid, 0));
            }
            Dependent::Function { oid, .. } => {
                out.push((oid, 0));
                let listed = known.objects.len();
                if let Some(f) = cat.function_by_oid(oid) {
                    let _visit = Visit::new(oid);
                    FunctionDependents::of_known(cat, f, &mut known);
                }
                out.extend_from_slice(&known.objects[listed..]);
            }
            Dependent::Expression { user, .. } => out.push(user.object(cat)),
        }
    }
}

/// `DROP ... CASCADE` of the objects depending on type `oid`: columns and attributes using it
/// are dropped (those of relations and types in `dropping` aside), types over it go with their own
/// dependents. `dropped` collects their descriptions for the cascade notice.
pub(crate) fn drop_dependents(
    txn: &mut Txn,
    oid: Oid,
    dropping: &[QualName],
    dropped: &mut Vec<String>,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let _visit = Visit::new(oid);
    let all = dependents(txn.catalog(), oid);
    let columns = columns_of(&all);
    // The rules, triggers and parts of tables first: a column's cascade would list them.
    for (dep, _) in all.iter().filter(|(d, _)| !is_dropped(d, dropping)) {
        match dep {
            Dependent::Rule { oid, .. } => {
                txn.catalog_mut().drop_rule(*oid);
            }
            Dependent::Trigger { oid, .. } => {
                txn.catalog_mut().drop_comments(*oid);
                txn.catalog_mut().drop_trigger(*oid);
                crate::triggers::drop_clones_of(txn, *oid);
            }
            Dependent::Expression { user, .. } => {
                crate::fielddeps::drop_user(txn, user.clone(), dropping, env, state)?;
            }
            _ => {}
        }
    }
    // Then what the functions take along, so that each finds its dependents while the others are there.
    let mut called: Vec<(Oid, Vec<String>)> = Vec::new();
    let mut known = known(txn.catalog(), &all, dropping);
    for (dep, _) in newest_first(&all).filter(|(d, _)| !is_dropped(d, dropping)) {
        with_column(txn.catalog(), dep, &columns, &mut known);
        if let Dependent::Function { oid, .. } = dep
            && let Some(f) = txn.catalog().function_by_oid(*oid).cloned()
        {
            let _visit = Visit::new(*oid);
            let users = FunctionDependents::of_known(txn.catalog(), &f, &mut known);
            called.push((*oid, users.drop(txn, env, state)?));
        }
    }
    for (oid, _) in &called {
        txn.catalog_mut().drop_comments(*oid);
        txn.catalog_mut().drop_function(*oid);
    }
    for (dep, _) in all {
        // An earlier dependent's cascade may have taken the table already.
        let gone = match &dep {
            Dependent::Column { table, .. } | Dependent::Default { table, .. } | Dependent::Table { name: table, .. } => {
                txn.catalog().table_q(table).is_none()
            }
            _ => false,
        };
        if gone || is_dropped(&dep, dropping) {
            continue;
        }
        if let Dependent::View { node, .. } = dep {
            dropped.extend(crate::column_drop::drop_object(txn, node, dropping, env, state)?);
            continue;
        }
        dropped.push(dep.describe(txn.catalog()));
        match dep {
            Dependent::Function { oid, .. } => {
                dropped.extend(called.iter_mut().find(|(o, _)| *o == oid).map(|(_, lines)| std::mem::take(lines)).unwrap_or_default());
            }
            Dependent::View { .. } => {}
            Dependent::Table { name, oid } => crate::fielddeps::drop_table(txn, name, oid, dropped, env, state)?,
            Dependent::Column { table, column, .. } => {
                dropped.extend(crate::column_drop::cascade(txn, &table, &column, &columns, dropping, env, state)?);
                let action = ir::AlterTableAction::DropColumn { name: column, if_exists: true, cascade: true };
                crate::ddl::drop_dependent(txn, &table, &action, env, state)?;
            }
            Dependent::Default { table, column, .. } => crate::column_drop::drop_default(txn, &table, &column),
            Dependent::Type { name, .. } => {
                if let Some(inner) = txn.catalog().type_by_name(&name.schema, &name.name).cloned() {
                    drop_one(txn, &inner, true, dropping, dropped, env, state)?;
                }
            }
            Dependent::Cast { oid, .. } => {
                txn.catalog_mut().drop_cast(oid);
            }
            Dependent::Rule { .. } | Dependent::Trigger { .. } | Dependent::Expression { .. } => {}
            Dependent::Attribute { ty, oid, field } => {
                let users = crate::fielddeps::users(txn.catalog(), oid, &field);
                dropped.extend(crate::fielddeps::drop_all(txn, users, env, state)?);
                drop_attribute(txn, &ty, &field)?;
            }
        }
    }
    Ok(())
}

/// Removes attribute `field` of composite type `ty`, from stored values too. What reads it is
/// gone already.
pub(crate) fn drop_attribute(txn: &mut Txn, ty: &QualName, field: &str) -> SqlResult<()> {
    let Some(mut t) = txn.catalog().type_by_name(&ty.schema, &ty.name).map(|t| (**t).clone()) else { return Ok(()) };
    let Some((i, attnum)) = t.kind.drop_field(field) else { return Ok(()) };
    let TypeDefKind::Composite { relid, .. } = t.kind else { return Ok(()) };
    let oid = t.oid;
    txn.catalog_mut().replace_type(ty, t);
    // Stored values of the type lose the field, and its comment goes.
    txn.catalog_mut().drop_attribute_comment(relid, attnum);
    crate::fielddeps::fit_values(txn, oid, crate::rowtype_deps::FieldChange::Remove(i))
}

/// An error deparsing a stored text leaves the text out, except running out of stack: the
/// statement fails with it, as in Postgres, rather than store a missing text.
fn too_deep_only(e: SqlError) -> SqlResult<Option<String>> {
    if e.code == code::STATEMENT_TOO_COMPLEX { Err(e) } else { Ok(None) }
}
