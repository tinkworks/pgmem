//! `CREATE TYPE ... AS RANGE` (`DefineRange` in `typecmds.c`): the range type, its multirange
//! type, their constructor functions and the cast between them.

use crate::bind::{Binder, resolve_type_name};
use crate::opclass;
use crate::session::QueryResult;
use pgmem_catalog::{ArgMode, CastDef, Catalog, FuncArg, FuncReturn, FunctionDef, SubtypeDiff, TypeDef, TypeDefKind};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};

/// The btree access method (`pg_am.oid`), which orders a range's bounds.
const BTREE: u32 = 403;

/// Builtin immutable functions of two arguments of one type that return `double precision`:
/// what `subtype_diff` accepts. pgmem's recorded `pg_proc` rows carry no result type.
const DIFF_FUNCTIONS: &[&str] = &[
    "atan2",
    "atan2d",
    "cash_div_cash",
    "daterange_subdiff",
    "dpow",
    "float8div",
    "float8larger",
    "float8mi",
    "float8mul",
    "float8pl",
    "float8smaller",
    "int4range_subdiff",
    "int8range_subdiff",
    "numrange_subdiff",
    "pow",
    "power",
    "tsrange_subdiff",
    "tstzrange_subdiff",
];

/// 2BP01 for `what`, which only goes with `owner` (`type floatrange`).
pub(crate) fn required(what: &str, owner: &str) -> SqlError {
    SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {what} because {owner} requires it"))
        .with_hint(format!("You can drop {owner} instead."))
}

fn exists(name: &str) -> SqlError {
    SqlError::new(code::DUPLICATE_OBJECT, format!("type \"{name}\" already exists"))
}

/// The attributes of the statement, resolved.
#[derive(Default)]
struct Attributes<'a> {
    subtype: Option<Type>,
    opclass: Option<&'a ir::ObjectName>,
    collation: Option<&'a ir::ObjectName>,
    canonical: bool,
    subtype_diff: Option<&'a ir::ObjectName>,
    /// The schema and name `multirange_type_name` gives.
    multirange: Option<(String, String)>,
}

impl<'a> Attributes<'a> {
    fn read(catalog: &Catalog, attributes: &'a [(String, ir::RangeAttribute)]) -> SqlResult<Attributes<'a>> {
        let mut out = Attributes::default();
        for (attribute, value) in attributes {
            let named = || match value {
                ir::RangeAttribute::Name(n) => Ok(n),
                ir::RangeAttribute::Missing => Err(SqlError::syntax(format!("{attribute} requires a parameter"))),
                _ => Err(SqlError::syntax(format!("argument of {attribute} must be a name"))),
            };
            match attribute.as_str() {
                "subtype" => match value {
                    ir::RangeAttribute::Type(t) => out.subtype = Some(subtype(catalog, t)?),
                    ir::RangeAttribute::Missing => return Err(SqlError::syntax("subtype requires a parameter")),
                    _ => return Err(SqlError::syntax("argument of subtype must be a type name")),
                },
                "subtype_opclass" => out.opclass = Some(named()?),
                "collation" => out.collation = Some(named()?),
                "canonical" => {
                    named()?;
                    out.canonical = true;
                }
                "subtype_diff" => out.subtype_diff = Some(named()?),
                "multirange_type_name" => {
                    let n = named()?;
                    out.multirange = Some((catalog.creation_schema(n)?, n.base().to_owned()));
                }
                other => return Err(SqlError::syntax(format!("type attribute \"{other}\" not recognized"))),
            }
        }
        Ok(out)
    }
}

fn subtype(catalog: &Catalog, name: &ir::TypeName) -> SqlResult<Type> {
    let pseudo = |n: &str| SqlError::datatype_mismatch(format!("range subtype cannot be {n}"));
    match resolve_type_name(catalog, name) {
        Ok((t @ (Type::Record | Type::Unknown | Type::Void), _)) => Err(pseudo(&t.name())),
        Ok((t, _)) => Ok(t),
        // The pseudo-types that pgmem knows by name only.
        Err(e) => Err(
            match crate::catalog_views::builtin_type_name(|_, n| {
                n == name.name && (n.starts_with("any") || matches!(n, "record" | "trigger" | "internal" | "cstring"))
            }) {
                Some((_, _, shown)) if name.schema.as_deref().is_none_or(|s| s == "pg_catalog") => pseudo(shown),
                _ => e,
            },
        ),
    }
}

/// `findRangeSubOpclass`: the btree operator class of the subtype.
fn subtype_opclass(sub: &Type, name: Option<&ir::ObjectName>) -> SqlResult<u32> {
    if let Some(n) = name {
        return Ok(opclass::resolve("btree", sub, Some(n.base()), false)?.oid);
    }
    match opclass::default_for(BTREE, sub) {
        Some(o) => Ok(o.oid),
        // The extension types' classes are not in pgmem's `pg_opclass`.
        None if matches!(sub.base(), Type::CiText | Type::HStore) => Ok(0),
        None => Err(SqlError::new(
            code::UNDEFINED_OBJECT,
            format!("data type {} has no default operator class for access method \"btree\"", sub.name()),
        )
        .with_hint("You must specify an operator class for the range type or define a default operator class for the subtype.")),
    }
}

/// `rngcollation`: the `COLLATION` given, else the subtype's.
fn range_collation(catalog: &Catalog, sub: &Type, name: Option<&ir::ObjectName>) -> SqlResult<u32> {
    if name.is_some() && crate::catalog_views::type_storage(sub).4 == 0 {
        return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "range collation specified but subtype does not support collation"));
    }
    crate::typeddl::domain_collation(catalog, sub, name)
}

/// `findRangeSubtypeDiffFunction`.
fn subtype_diff(catalog: &Catalog, name: &ir::ObjectName, sub: &Type) -> SqlResult<SubtypeDiff> {
    let types = [sub.clone(), sub.clone()];
    let signature = crate::functions::signature(&name.to_string(), &types);
    let (diff, returns_float8, immutable) =
        if name.schema().is_none_or(|s| s == "pg_catalog") && crate::catalog_views::builtin_function_exists(name.base(), &types) {
            let immutable = crate::catalog_views::builtin_function_immutable(name.base());
            let float8 = DIFF_FUNCTIONS.contains(&name.base()) || name.base() == "random_normal";
            (SubtypeDiff::Builtin(name.base().to_owned()), float8, immutable)
        } else {
            let f = catalog
                .find_functions(name)
                .into_iter()
                .find(|f| f.input_types() == types)
                .ok_or_else(|| SqlError::new(code::UNDEFINED_FUNCTION, format!("function {signature} does not exist")))?;
            (SubtypeDiff::User(f.oid), f.ret == FuncReturn::Scalar(Type::Float8), f.volatility == 'i')
        };
    let bad = |what: &str| SqlError::new(code::INVALID_OBJECT_DEFINITION, format!("range subtype diff function {signature} must {what}"));
    if !returns_float8 {
        return Err(bad("return type double precision"));
    }
    if !immutable {
        return Err(bad("be immutable"));
    }
    Ok(diff)
}

/// `makeMultirangeTypeName`: `range` in the range type's name becomes `multirange`; a name
/// without it gets `_multirange` appended. The result is cut to 63 bytes.
fn multirange_name(range: &str) -> String {
    match range.find("range") {
        Some(i) => clip(&format!("{}multi{}", &range[..i], &range[i..]), 63),
        None => format!("{}_multirange", clip(range, 63 - "_multirange".len())),
    }
}

/// `pg_mbcliplen`: at most `max` bytes, whole characters.
fn clip(s: &str, max: usize) -> String {
    s[..s.floor_char_boundary(max)].to_owned()
}

fn constructor(oid: u32, schema: &str, name: &str, args: Vec<(ArgMode, Type)>, ret: Type) -> FunctionDef {
    let multi = matches!(ret, Type::Multirange(_));
    let kind = match args.as_slice() {
        [(ArgMode::Variadic, _)] => 2,
        a => a.len(),
    };
    FunctionDef {
        oid,
        schema: schema.to_owned(),
        name: name.to_owned(),
        procedure: false,
        args: args.into_iter().map(|(mode, ty)| FuncArg { name: None, ty, mode, default: None }).collect(),
        ret: FuncReturn::Scalar(ret),
        language: pgmem_catalog::INTERNAL_LANGUAGE.to_owned(),
        body: format!("{}range_constructor{kind}", if multi { "multi" } else { "" }),
        sql_body: None,
        volatility: 'i',
        // A NULL bound means unbounded.
        strict: multi,
        security_definer: false,
        leakproof: false,
        parallel: 's',
        cost: 1.0,
        rows: 0.0,
        config: Vec::new(),
        extensions: Vec::new(),
        aggregate: None,
    }
}

pub(crate) fn create_range(
    type_name: &ir::ObjectName,
    attributes: &[(String, ir::RangeAttribute)],
    txn: &mut Txn,
    binder: &Binder,
) -> SqlResult<QueryResult> {
    let catalog = binder.catalog;
    let schema = catalog.creation_schema(type_name)?;
    let name = type_name.base().to_owned();
    if catalog.type_exists(&schema, &name) {
        return Err(exists(&name));
    }
    let given = Attributes::read(catalog, attributes)?;
    let sub = given.subtype.ok_or_else(|| SqlError::syntax("type attribute \"subtype\" is required"))?;
    let opclass = subtype_opclass(&sub, given.opclass)?;
    let collation = range_collation(catalog, &sub, given.collation)?;
    if given.canonical {
        return Err(SqlError::new(code::INVALID_OBJECT_DEFINITION, "cannot specify a canonical function without a pre-created shell type")
            .with_hint("Create the type as a shell type, then create its canonicalization function, then do a full CREATE TYPE."));
    }
    let subdiff = given.subtype_diff.map(|n| subtype_diff(catalog, n, &sub)).transpose()?;

    // DefineRange's order of OIDs: the array type, the multirange type and its array type, the
    // range type, the constructors, the cast.
    let cat = txn.catalog_mut();
    let array_oid = cat.alloc_oid();
    let multirange = cat.alloc_oid();
    let multirange_array = cat.alloc_oid();
    let range = cat.alloc_oid();
    let kind = TypeDefKind::Range { subtype: sub.clone(), opclass, collation, subdiff, multirange };
    cat.create_type(TypeDef { oid: range, array_oid, schema: schema.clone(), name: name.clone(), kind })?;
    let (multi_schema, multi_name) = match given.multirange {
        Some((s, n)) if cat.type_exists(&s, &n) => {
            // The new range type itself is met on the unique index.
            if s == schema && n == name {
                let ns = cat.namespace_oid(&s).unwrap_or(0);
                return Err(SqlError::new(
                    code::UNIQUE_VIOLATION,
                    "duplicate key value violates unique constraint \"pg_type_typname_nsp_index\"",
                )
                .with_detail(format!("Key (typname, typnamespace)=({n}, {ns}) already exists."))
                .with_constraint("pg_type_typname_nsp_index"));
            }
            return Err(exists(&n));
        }
        Some(given) => given,
        None => {
            let n = multirange_name(&name);
            if cat.type_exists(&schema, &n) || cat.array_type_owner(&schema, &n).is_some() {
                return Err(exists(&n)
                    .with_detail(format!("Failed while creating a multirange type for type \"{name}\"."))
                    .with_hint("You can manually specify a multirange type name using the \"multirange_type_name\" attribute."));
            }
            (schema.clone(), n)
        }
    };
    cat.create_type(TypeDef {
        oid: multirange,
        array_oid: multirange_array,
        schema: multi_schema.clone(),
        name: multi_name.clone(),
        kind: TypeDefKind::Multirange { subtype: sub.clone(), range },
    })?;

    let bounds = [(ArgMode::In, sub.clone()), (ArgMode::In, sub)];
    let flags = [(ArgMode::In, Type::Text)];
    let of_range = [bounds.to_vec(), [bounds.as_slice(), &flags].concat()];
    for args in of_range {
        let oid = cat.alloc_oid();
        cat.put_function(constructor(oid, &schema, &name, args, Type::Range(range)));
    }
    let of_multirange =
        [Vec::new(), vec![(ArgMode::In, Type::Range(range))], vec![(ArgMode::Variadic, Type::array_of(Type::Range(range)))]];
    let mut cast_function = 0;
    for args in of_multirange {
        let oid = cat.alloc_oid();
        if matches!(args.as_slice(), [(ArgMode::In, _)]) {
            cast_function = oid;
        }
        cat.put_function(constructor(oid, &multi_schema, &multi_name, args, Type::Multirange(multirange)));
    }
    let oid = cat.alloc_oid();
    cat.put_cast(CastDef {
        oid,
        source: Type::Range(range),
        target: Type::Multirange(multirange),
        function: Some(cast_function),
        context: 'e',
        method: 'f',
        function_args: 1,
    });
    Ok(crate::typeddl::tag("CREATE TYPE"))
}

#[cfg(test)]
mod tests {
    use super::multirange_name;

    #[test]
    fn multirange_names() {
        assert_eq!(multirange_name("floatrange"), "floatmultirange");
        assert_eq!(multirange_name("rangerange"), "multirangerange");
        assert_eq!(multirange_name("period"), "period_multirange");
        // Cut to 63 bytes without splitting a character.
        assert_eq!(multirange_name(&"é".repeat(40)), format!("{}_multirange", "é".repeat(26)));
        assert_eq!(multirange_name(&format!("{}range", "x".repeat(57))), format!("{}multir", "x".repeat(57)));
    }
}
