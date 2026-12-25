//! `aclitem` functions: role checks of its input, `aclexplode`, `acldefault`, `makeaclitem`,
//! `aclcontains` (`@>`) and `pg_get_acl`.

use crate::eval::EvalCtx;
use crate::funcs::{Resolved, resolved, strict};
use crate::plan::Row;
use crate::session::Notice;
use pgmem_catalog::{DefaultPrivilege, GrantObject};
use pgmem_types::acl::{AclItem, NAMES};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};

fn oid_arg(v: &Value) -> u32 {
    match v {
        Value::Oid(o) | Value::Reg(_, o, _) => *o,
        other => other.as_i64().and_then(|o| u32::try_from(o).ok()).unwrap_or(0),
    }
}

fn role_oid(ctx: &EvalCtx, name: &str) -> Option<u32> {
    crate::reg::role_oid(ctx.txn.catalog(), &ctx.env.user, name)
}

/// A role's name by OID: PUBLIC for 0, the number of one that does not exist.
fn role_name(ctx: &EvalCtx, oid: u32) -> String {
    if oid == 0 { String::new() } else { role_by_oid(ctx, oid).unwrap_or_else(|| oid.to_string()) }
}

/// The session user, created or predefined role with this OID.
pub fn role_by_oid(ctx: &EvalCtx, oid: u32) -> Option<String> {
    let user = &ctx.env.user;
    if role_oid(ctx, user) == Some(oid) {
        return Some(user.clone());
    }
    let created = ctx.txn.catalog().roles().find(|r| r.oid == oid).map(|r| r.name.clone());
    created.or_else(|| crate::catalog_views::predefined_role_name(oid).map(str::to_owned))
}

/// An `aclitem` (or an array of them) just read from text: its roles must exist, and the
/// session user is the grantor when it names none.
pub fn with_roles(v: Value, ctx: &EvalCtx) -> SqlResult<Value> {
    let s = match v {
        Value::Text(s) => s,
        Value::Array(items) => return Ok(Value::Array(items.into_iter().map(|v| with_roles(v, ctx)).collect::<SqlResult<_>>()?)),
        other => return Ok(other),
    };
    let mut item = AclItem::parse(&s)?;
    for name in [Some(&item.grantee), item.grantor.as_ref()].into_iter().flatten() {
        if !name.is_empty() && role_oid(ctx, name).is_none() {
            return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist")));
        }
    }
    if item.grantor.is_none() {
        item.grantor = Some(ctx.env.user.clone());
        ctx.state.notices.borrow_mut().push(Notice {
            severity: "WARNING",
            code: "0L000",
            message: "defaulting grantor to user ID 10".to_owned(),
        });
    }
    Ok(Value::Text(item.to_string()))
}

fn items(v: &Value) -> SqlResult<Vec<AclItem>> {
    match v {
        Value::Array(vs) => vs.iter().filter_map(Value::as_str).map(AclItem::parse).collect(),
        _ => Ok(Vec::new()),
    }
}

/// `aclexplode(aclitem[])`: a row per privilege, (grantor, grantee, privilege_type, is_grantable).
pub fn explode(a: &[Value], ctx: &EvalCtx) -> SqlResult<Vec<Row>> {
    let mut rows = Vec::new();
    for item in items(&a[0])? {
        // A name without a role is the bootstrap superuser's, seen from another role's session.
        let bootstrap = |name: &str| if name.is_empty() { 0 } else { crate::catalog_views::SUPERUSER_OID };
        let oid = |name: &str| Value::Oid(role_oid(ctx, name).or_else(|| name.parse().ok()).unwrap_or_else(|| bootstrap(name)));
        for (letter, name) in NAMES.iter().filter(|(c, _)| item.privileges.contains(c)) {
            rows.push(vec![
                oid(item.grantor.as_deref().unwrap_or("")),
                oid(&item.grantee),
                Value::Text((*name).to_owned()),
                Value::Bool(item.grantable.contains(letter)),
            ]);
        }
    }
    Ok(rows)
}

/// `acldefault("char", owner)`: the privileges of a new object of the kind.
fn default_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let kind = a[0].as_str().and_then(|s| s.chars().next()).unwrap_or('\0');
    let owner = role_name(ctx, oid_arg(&a[1]));
    // The kinds pgmem has no objects of: (PUBLIC's, the owner's) privileges.
    let (public, own) = match kind {
        'c' => return Ok(Value::Array(Vec::new())),
        'l' => ("U", "U"),
        'L' => ("", "rw"),
        'p' => ("", "sA"),
        't' => ("", "C"),
        'F' | 'S' => ("", "U"),
        'r' | 's' | 'd' | 'f' | 'n' | 'T' => {
            let items = DefaultPrivilege::hardwired(&owner, if kind == 's' { 'S' } else { kind });
            let item = |x: pgmem_catalog::DefaultItem| AclItem {
                grantee: x.grantee,
                grantor: Some(owner.clone()),
                privileges: x.privileges,
                grantable: x.grantable,
            };
            return Ok(Value::Array(items.into_iter().map(|x| Value::Text(item(x).to_string())).collect()));
        }
        other => return Err(SqlError::internal(format!("unrecognized object type abbreviation: {other}"))),
    };
    let item = |grantee: &str, p: &str| {
        let item =
            AclItem { grantee: grantee.to_owned(), grantor: Some(owner.clone()), privileges: p.chars().collect(), grantable: Vec::new() };
        Value::Text(item.to_string())
    };
    let public = (!public.is_empty()).then(|| item("", public));
    Ok(Value::Array(public.into_iter().chain([item(&owner, own)]).collect()))
}

/// `makeaclitem(grantee, grantor, privileges, is_grantable)`.
fn make_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let role = |v: &Value| role_name(ctx, oid_arg(v));
    let privileges = a[2]
        .as_str()
        .unwrap_or("")
        .split(',')
        .map(|w| {
            let w = w.trim();
            let wanted = if w.eq_ignore_ascii_case("temp") { "TEMPORARY" } else { w };
            let found = NAMES.iter().find(|(_, n)| n.eq_ignore_ascii_case(wanted)).map(|(c, _)| *c);
            found.ok_or_else(|| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("unrecognized privilege type: \"{w}\"")))
        })
        .collect::<SqlResult<Vec<char>>>()?;
    let grantable = if a[3].as_bool() == Some(true) { privileges.clone() } else { Vec::new() };
    Ok(Value::Text(AclItem { grantee: role(&a[0]), grantor: Some(role(&a[1])), privileges, grantable }.to_string()))
}

/// Whether an entry for the same grantee and grantor holds every privilege of the item.
fn contains_fn(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let want = AclItem::parse(a[1].as_str().unwrap_or(""))?;
    let holds = |x: &AclItem| {
        x.grantee == want.grantee
            && x.grantor == want.grantor
            && want.privileges.iter().all(|p| x.privileges.contains(p))
            && want.grantable.iter().all(|p| x.grantable.contains(p))
    };
    Ok(Value::Bool(items(&a[0])?.iter().any(holds)))
}

/// `aclitem[] @> aclitem`.
pub fn contains() -> SqlResult<Option<Resolved>> {
    resolved(strict("aclcontains", contains_fn), vec![Type::array_of(Type::AclItem), Type::AclItem], Type::Bool)
}

/// `pg_get_acl(classid, objid, objsubid)`: the ACL of a relation, column, function, type or schema.
fn get_acl_fn(a: &[Value], ctx: &EvalCtx) -> SqlResult<Value> {
    let (catalog, oid) = (ctx.txn.catalog(), oid_arg(&a[1]));
    let class = crate::catalog_views::system_relation_by_oid(oid_arg(&a[0])).map_or("", |d| d.name);
    let object = match class {
        "pg_class" => match i16::try_from(oid_arg(&a[2])) {
            Ok(attnum) if attnum > 0 => return Ok(crate::roles::column_acl(catalog, oid, attnum)),
            _ => GrantObject::Relation(oid),
        },
        "pg_proc" => GrantObject::Function(oid),
        "pg_type" => GrantObject::Type(oid),
        "pg_namespace" => match catalog.schema_by_oid(oid) {
            Some(s) => GrantObject::Schema(s.name.clone()),
            None if oid == pgmem_catalog::PG_CATALOG_NAMESPACE_OID => GrantObject::Schema(pgmem_catalog::PG_CATALOG.to_owned()),
            None => return Ok(Value::Null),
        },
        _ => return Ok(Value::Null),
    };
    Ok(crate::roles::acl_value(catalog, ctx.env, &object))
}

pub fn function(name: &str, n: usize) -> SqlResult<Option<Resolved>> {
    let list = Type::array_of(Type::AclItem);
    match (name, n) {
        ("acldefault", 2) => resolved(strict("acldefault", default_fn), vec![Type::Char, Type::Oid], list),
        ("makeaclitem", 4) => resolved(strict("makeaclitem", make_fn), vec![Type::Oid, Type::Oid, Type::Text, Type::Bool], Type::AclItem),
        ("aclcontains", 2) => contains(),
        ("pg_get_acl", 3) => resolved(strict("pg_get_acl", get_acl_fn), vec![Type::Oid, Type::Oid, Type::Int4], list),
        _ => Ok(None),
    }
}
