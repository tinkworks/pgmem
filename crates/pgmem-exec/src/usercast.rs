//! User-defined casts: CREATE CAST / DROP CAST (`DefineCast` in `functioncmds.c`) and the
//! lookup the binder applies them through.

use crate::bind::resolve_type_name;
use crate::cast::CoercionContext;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{CastDef, Catalog, FuncReturn};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};
use std::sync::Arc;

/// `pg_cast`'s class OID (the `classoid` of comments on casts).
pub const CAST_CLASS_OID: u32 = 2605;

/// The coercion context a `castcontext` letter allows.
pub fn context_of(c: char) -> CoercionContext {
    match c {
        'i' => CoercionContext::Implicit,
        'a' => CoercionContext::Assignment,
        _ => CoercionContext::Explicit,
    }
}

/// The user cast from `from` to `to` usable in `context` (a domain converts like its base).
pub fn find(cat: &Catalog, from: &Type, to: &Type, context: CoercionContext) -> Option<Arc<CastDef>> {
    let (from, to) = (from.base(), to.base());
    if from == to || from == Type::Unknown {
        return None;
    }
    cat.cast_in_effect(&from, &to).filter(|c| context_of(c.context) <= context)
}

/// Whether a user cast converts `from` to `to` in `context`: one between the types themselves or, where
/// arrays have none, between their elements (`find_coercion_pathway`).
pub fn converts(cat: &Catalog, from: &Type, to: &Type, context: CoercionContext) -> bool {
    find(cat, from, to, context).is_some() || elements(cat, &from.base(), &to.base(), context).is_some()
}

/// The element types of the arrays `from` and `to` when a user cast converts one array to the other
/// element by element.
pub fn elements<'t>(cat: &Catalog, from: &'t Type, to: &'t Type, context: CoercionContext) -> Option<(&'t Type, &'t Type)> {
    let (Some(a), Type::Array(b)) = (from.element(), to) else { return None };
    // A cast between the arrays counts also where `context` doesn't allow it.
    (cat.cast_in_effect(from, to).is_none() && converts(cat, a, b, context)).then_some((a, &**b))
}

fn pseudo(t: &Type) -> bool {
    matches!(t, Type::Void | Type::Record | Type::Unknown)
}

/// `IsBinaryCoercible` for the types pgmem knows.
pub(crate) fn binary_coercible(a: &Type, b: &Type) -> bool {
    let (a, b) = (a.base(), b.base());
    a == b
        || matches!(
            (&a, &b),
            (Type::Varchar | Type::Bpchar | Type::Text, Type::Text | Type::Varchar)
                | (Type::Text, Type::Bpchar)
                | (Type::Int4 | Type::Oid | Type::Reg(_), Type::Int4 | Type::Oid | Type::Reg(_))
                | (Type::Cidr, Type::Inet)
        )
}

/// The type as an error message prints it, qualified (`format_type_be_qualified`).
fn qualified(cat: &Catalog, t: &Type) -> String {
    let builtin = |t: &Type| format!("pg_catalog.{}", t.typname());
    match t {
        Type::Array(e) => format!("{}[]", qualified(cat, e)),
        Type::Enum(_) | Type::Composite(_) | Type::Domain(_) | Type::Range(_) | Type::Multirange(_) => {
            cat.type_by_oid(t.oid()).map_or_else(|| builtin(t), |d| format!("{}.{}", d.schema, d.name))
        }
        other => builtin(other),
    }
}

fn already_exists(cat: &Catalog, s: &Type, t: &Type) -> SqlError {
    let (s, t) = (crate::catalog_views::type_name_text(cat, s, false), crate::catalog_views::type_name_text(cat, t, false));
    SqlError::new(code::DUPLICATE_OBJECT, format!("cast from type {s} to type {t} already exists"))
}

/// The 42704 error for a cast that does not exist, types named as `format_type_be` does.
pub(crate) fn missing_cast(cat: &Catalog, s: &Type, t: &Type) -> SqlError {
    let (s, t) = (crate::catalog_views::type_name_text(cat, s, false), crate::catalog_views::type_name_text(cat, t, false));
    SqlError::new(code::UNDEFINED_OBJECT, format!("cast from type {s} to type {t} does not exist"))
}

/// CREATE CAST.
pub(crate) fn create_cast(cc: &ir::CreateCast, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    crate::ownership::check_type_usage(&cat, env, &cc.source)?;
    let (source, _) = resolve_type_name(&cat, &cc.source)?;
    crate::ownership::check_type_usage(&cat, env, &cc.target)?;
    let (target, _) = resolve_type_name(&cat, &cc.target)?;
    for (t, what) in [(&source, "source"), (&target, "target")] {
        if pseudo(t) {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("{what} data type {} is a pseudo-type", t.name())));
        }
    }
    crate::ownership::check_cast_owner(&cat, env, &source, &target)?;
    let bad = |m: &str| SqlError::new(code::INVALID_OBJECT_DEFINITION, m.to_owned());
    let (function, method) = if let Some((name, args)) = &cc.function {
        let f = crate::functions::find_routine(&cat, name, Some(args))?;
        let inputs = f.input_types();
        if inputs.is_empty() || inputs.len() > 3 {
            return Err(bad("cast function must take one to three arguments"));
        }
        if !binary_coercible(&source, &inputs[0]) {
            return Err(bad("argument of cast function must match or be binary-coercible from source data type"));
        }
        if inputs.len() > 1 && inputs[1] != Type::Int4 {
            return Err(bad("second argument of cast function must be type integer"));
        }
        if inputs.len() > 2 && inputs[2] != Type::Bool {
            return Err(bad("third argument of cast function must be type boolean"));
        }
        let ret = match &f.ret {
            FuncReturn::Scalar(t) | FuncReturn::SetOf(t) => t.clone(),
            _ => Type::Record,
        };
        if !binary_coercible(&ret, &target) {
            return Err(bad("return data type of cast function must match or be binary-coercible to target data type"));
        }
        if f.returns_set() {
            return Err(bad("cast function must not return a set"));
        }
        if source == target && inputs.len() < 2 {
            return Err(bad("source data type and target data type are the same"));
        }
        (Some(f), 'f')
    } else {
        (None, if cc.inout { 'i' } else { 'b' })
    };
    let mut result = QueryResult { tag: "CREATE CAST".into(), ..Default::default() };
    let warn = |m: &str| Notice { severity: "WARNING", code: "01000", message: m.to_owned() };
    if matches!(source, Type::Domain(_)) {
        result.notices.push(warn("cast will be ignored because the source data type is a domain"));
    } else if matches!(target, Type::Domain(_)) {
        result.notices.push(warn("cast will be ignored because the target data type is a domain"));
    }
    if method == 'b' {
        // Composite values are 8-byte aligned, other varlena values 4-byte aligned.
        if source.size() != target.size() || matches!(source, Type::Composite(_)) != matches!(target, Type::Composite(_)) {
            return Err(bad("source and target data types are not physically compatible"));
        }
        if matches!(source, Type::Enum(_)) || matches!(target, Type::Enum(_)) {
            return Err(bad("enum data types are not binary-compatible"));
        }
        if matches!(source, Type::Domain(_)) || matches!(target, Type::Domain(_)) {
            return Err(bad("domain data types must not be marked binary-compatible"));
        }
        if source == target {
            return Err(bad("source data type and target data type are the same"));
        }
    }
    if cat.find_cast(&source, &target).is_some() || crate::catalog_views::provided_cast_oid(source.oid(), target.oid()).is_some() {
        return Err(already_exists(&cat, &source, &target));
    }
    let oid = txn.catalog_mut().alloc_oid();
    let function_args = function.as_ref().map_or(0, |f| f.input_types().len());
    let function = function.map(|f| f.oid);
    txn.catalog_mut().put_cast(CastDef { oid, source, target, function, context: cc.context, method, function_args });
    Ok(result)
}

/// DROP CAST.
pub(crate) fn drop_cast(source: &ir::TypeName, target: &ir::TypeName, if_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    let cat = txn.catalog().clone();
    let (s, t) = match (resolve_type_name(&cat, source), resolve_type_name(&cat, target)) {
        (Ok((s, _)), Ok((t, _))) => (s, t),
        (Err(e), _) | (_, Err(e)) if if_exists && e.code == code::UNDEFINED_OBJECT => {
            return Ok(QueryResult {
                tag: "DROP CAST".into(),
                notices: vec![Notice { severity: "NOTICE", code: "00000", message: format!("{}, skipping", e.message) }],
                ..Default::default()
            });
        }
        (Err(e), _) | (_, Err(e)) => return Err(e),
    };
    match cat.find_cast(&s, &t) {
        Some(c) => {
            if let Some(f) = c.function.filter(|f| cat.range_constructor(*f).is_some()).and_then(|f| cat.function_by_oid(f)) {
                let f = crate::functions::qualified_signature(&cat, f);
                return Err(crate::rangeddl::required(&describe(&cat, c), &format!("function {f}")));
            }
            txn.catalog_mut().drop_cast(c.oid);
            Ok(QueryResult { tag: "DROP CAST".into(), ..Default::default() })
        }
        None if let Some(c) = crate::extensions::provided_cast(s.oid(), t.oid()) => {
            let cast = format!("cast from {} to {}", s.name(), t.name());
            Err(crate::rangeddl::required(&cast, &format!("extension {}", c.extension)))
        }
        None if crate::catalog_views::builtin_cast_exists(s.oid(), t.oid()) => Err(SqlError::new(
            code::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop cast from {} to {} because it is required by the database system", s.name(), t.name()),
        )),
        None if if_exists => Ok(QueryResult {
            tag: "DROP CAST".into(),
            notices: vec![Notice {
                severity: "NOTICE",
                code: "00000",
                message: format!("cast from type {} to type {} does not exist, skipping", qualified(&cat, &s), qualified(&cat, &t)),
            }],
            ..Default::default()
        }),
        None => Err(missing_cast(&cat, &s, &t)),
    }
}

/// `cast from integer to mood`, how `pg_describe_object` and dependency messages name a cast.
pub fn describe(cat: &Catalog, c: &CastDef) -> String {
    let (s, t) = (crate::catalog_views::type_name_text(cat, &c.source, false), crate::catalog_views::type_name_text(cat, &c.target, false));
    format!("cast from {s} to {t}")
}
