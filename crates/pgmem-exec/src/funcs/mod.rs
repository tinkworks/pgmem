//! Builtin functions and operators, with Postgres-style overload resolution.
//!
//! A resolver takes the argument types (after literal/parameter inference) and returns the
//! implementation, the types each argument must be coerced to, and the result type.

pub mod array;
pub mod catalog;
pub mod datetime;
pub mod hstore;
mod interval_format;
pub mod json;
pub mod math;
pub mod misc;
pub mod netbits;
pub mod numfmt;
pub mod pgcrypto;
pub mod range;
mod signals;
pub mod sqljson;
pub mod string;
pub mod trgm;
pub mod tsearch;

use crate::cast::{CoercionContext, can_coerce};
use crate::eval::EvalCtx;
use crate::plan::Func;
use pgmem_types::{SqlError, SqlResult, Type, Value, code, compare_values};
use std::cmp::Ordering;

/// A resolved call: implementation, argument coercion targets, result type.
#[derive(Clone, Debug)]
pub struct Resolved {
    pub func: Func,
    pub args: Vec<Type>,
    pub ret: Type,
}

/// Whether a resolved builtin is immutable (may be constant-folded). Operator implementations
/// are immutable; named functions use `pg_proc.provolatile` recorded from Postgres 18. User
/// functions and names absent from that data are not considered immutable.
pub fn is_immutable(func: &Func) -> bool {
    if let Some(immutable) = func.immutable {
        return immutable;
    }
    if let Some(immutable) = tsearch::is_immutable(func) {
        return immutable;
    }
    if func.name.chars().any(|c| c.is_ascii_alphabetic() || c == '_') {
        crate::catalog_views::builtin_function_immutable(func.name)
    } else {
        true
    }
}

/// Whether a builtin returns a value for every argument of the types it is resolved for, and
/// depends on nothing else: the comparisons, a collation's sort keys and a few text functions.
/// (Comparing records of different shapes does fail; Postgres' planner moves that comparison too.)
pub fn cannot_fail(func: &Func) -> bool {
    matches!(func.name, "=" | "<>" | "<" | "<=" | ">" | ">=" | "__pgmem_collation_key" | "left" | "right" | "lower" | "upper" | "length")
}

/// Whether a builtin returns one value for the same arguments all through a query, though it may
/// fail: the `to_reg*` lookups, which read only the catalog and the session, neither of which a
/// query can change while it runs ([`crate::catalog_views::cache`]).
pub fn is_fixed(func: &Func) -> bool {
    matches!(
        func.name,
        "to_regclass"
            | "to_regtype"
            | "to_regnamespace"
            | "to_regrole"
            | "to_regproc"
            | "to_regprocedure"
            | "to_regoper"
            | "to_regoperator"
            | "to_regcollation"
    )
}

pub(crate) const fn strict(name: &'static str, f: crate::plan::ScalarFn) -> Func {
    Func { name, f, strict: true, immutable: None }
}

pub(crate) const fn lenient(name: &'static str, f: crate::plan::ScalarFn) -> Func {
    Func { name, f, strict: false, immutable: None }
}

pub(crate) fn resolved(func: Func, args: Vec<Type>, ret: Type) -> SqlResult<Option<Resolved>> {
    Ok(Some(Resolved { func, args, ret }))
}

fn type_list(types: &[Type]) -> String {
    types.iter().map(Type::name).collect::<Vec<_>>().join(", ")
}

pub fn no_function(name: &str, types: &[Type]) -> SqlError {
    SqlError::undefined_function(format!("function {name}({}) does not exist", type_list(types)))
        .with_hint("No function matches the given name and argument types. You might need to add explicit type casts.")
}

/// No best candidate among the functions `name` that take `types`.
pub fn ambiguous_function(name: &str, types: &[Type]) -> SqlError {
    SqlError::new(code::AMBIGUOUS_FUNCTION, format!("function {name}({}) is not unique", type_list(types)))
        .with_hint("Could not choose a best candidate function. You might need to add explicit type casts.")
}

/// No best candidate among the operators `op` that take `l` and `r`.
pub fn ambiguous_operator(op: &str, l: Option<&Type>, r: &Type) -> SqlError {
    let left = l.map(|l| format!("{} ", l.name())).unwrap_or_default();
    SqlError::new(code::AMBIGUOUS_FUNCTION, format!("operator is not unique: {left}{op} {}", r.name()))
        .with_hint("Could not choose a best candidate operator. You might need to add explicit type casts.")
}

pub fn no_operator(op: &str, l: Option<&Type>, r: &Type) -> SqlError {
    let text = match l {
        Some(l) => format!("operator does not exist: {} {op} {}", l.name(), r.name()),
        None => format!("operator does not exist: {op} {}", r.name()),
    };
    let hint = if l.is_some() {
        "No operator matches the given name and argument types. You might need to add explicit type casts."
    } else {
        "No operator matches the given name and argument type. You might need to add an explicit type cast."
    };
    SqlError::undefined_function(text).with_hint(hint)
}

/// Resolves a function call by name. `None` means "no such function name" (the caller may
/// try aggregates); an error means the name exists but no overload fits.
pub fn resolve_function(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    // octet_length(bpchar) counts the padding; every other string function sees it trimmed.
    if name == "octet_length" && args == [Type::Bpchar] {
        let f = strict("octet_length", |a, _| Ok(Value::Int4(i32::try_from(a[0].as_str().map_or(0, str::len)).unwrap_or(i32::MAX))));
        return resolved(f, vec![Type::Bpchar], Type::Int4);
    }
    // An array of a domain over an array holds values of the domain, not of its base type.
    if name == "array_fill" && args.first().is_some_and(array::holds_arrays) {
        return array::resolve(name, args);
    }
    // The value searched for and the elements meet at a common type of the types they have: a `citext`
    // is no `text`, and a domain that both share stays.
    if matches!(name, "array_position" | "array_positions") {
        return array::resolve(name, args);
    }
    let args: Vec<Type> = args.iter().map(lookup_type).collect();
    let args = args.as_slice();
    if let Some(r) = range::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = netbits::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = pgcrypto::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = trgm::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = hstore::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = tsearch::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = math::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = string::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = datetime::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = json::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = sqljson::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = array::resolve(name, args)? {
        return Ok(Some(r));
    }
    if let Some(r) = catalog::resolve(name, args)? {
        return Ok(Some(r));
    }
    misc::resolve(name, args)
}

/// The type an overload lookup sees for an argument: the string types resolve through
/// `text` (their implicit casts). `json` stays itself: json and jsonb have separate
/// functions and operators.
fn lookup_type(t: &Type) -> Type {
    t.lookup_type()
}

/// Rank used to pick the common numeric type of mixed operands.
fn numeric_rank(t: &Type) -> Option<u8> {
    Some(match t {
        Type::Int2 => 1,
        Type::Int4 => 2,
        Type::Int8 => 3,
        Type::Numeric => 4,
        Type::Float4 => 5,
        Type::Float8 => 6,
        _ => return None,
    })
}

/// The type both numeric operands are promoted to: integers widen, numeric beats integers,
/// any float makes the operation float8 (float4 only when both sides are float4).
pub fn numeric_common(l: &Type, r: &Type) -> Option<Type> {
    let (a, b) = (numeric_rank(l)?, numeric_rank(r)?);
    if l == r {
        return Some(l.clone());
    }
    if a >= 5 || b >= 5 {
        return Some(Type::Float8);
    }
    Some(if a >= b { l.clone() } else { r.clone() })
}

fn datetime_rank(t: &Type) -> Option<u8> {
    Some(match t {
        Type::Date => 1,
        Type::Timestamp => 2,
        Type::Timestamptz => 3,
        _ => return None,
    })
}

/// The common type two operands are compared (or unioned) as, or None if incompatible.
pub fn common_type(l: &Type, r: &Type) -> Option<Type> {
    // Values of different types meet at their domains' base types.
    if l != r && (l.is_domain() || r.is_domain()) {
        return common_type(&l.base(), &r.base());
    }
    match (l, r) {
        (Type::Unknown, Type::Unknown) => Some(Type::Text),
        (Type::Unknown, t) | (t, Type::Unknown) => Some(t.clone()),
        _ if l == r => Some(l.clone()),
        _ => {
            if let Some(t) = numeric_common(l, r) {
                return Some(t);
            }
            if let (Some(a), Some(b)) = (datetime_rank(l), datetime_rank(r)) {
                return Some(if a >= b { l.clone() } else { r.clone() });
            }
            match (l, r) {
                // Different string types meet at text, their preferred type (citext too).
                _ if l.is_string() && r.is_string() => Some(Type::Text),
                (Type::CiText, t) | (t, Type::CiText) if t.is_string() => Some(Type::Text),
                // oid and each reg* type convert to the other implicitly, so the first stays. Two
                // reg* types do not, unless they name the same kind of object.
                (Type::Oid, Type::Reg(_)) | (Type::Reg(_), Type::Oid) => Some(l.clone()),
                (Type::Reg(_), Type::Reg(_)) => can_coerce(l, r, CoercionContext::Implicit).then(|| l.clone()),
                (o @ (Type::Oid | Type::Reg(_)), t) | (t, o @ (Type::Oid | Type::Reg(_))) if t.is_integer() => Some(o.clone()),
                (Type::Time, Type::TimeTz) | (Type::TimeTz, Type::Time) => Some(Type::TimeTz),
                (Type::Inet, Type::Cidr) | (Type::Cidr, Type::Inet) => Some(Type::Inet),
                // Rows convert to their parent's type, arrays of them do not.
                (Type::Array(a), Type::Array(b)) if matches!((a.base(), b.base()), (Type::Composite(a), Type::Composite(b)) if a != b) => {
                    None
                }
                (Type::Array(a), Type::Array(b)) => common_type(a, b).map(Type::array_of),
                _ if crate::cast::converts_row(l, r) => Some(r.clone()),
                _ if crate::cast::converts_row(r, l) => Some(l.clone()),
                // A row constructor meets a named composite at the composite.
                (Type::Composite(_), Type::Record) => Some(l.clone()),
                (Type::Record, Type::Composite(_)) => Some(r.clone()),
                _ => None,
            }
        }
    }
}

/// The type two expressions of one set have in common (`select_common_type`). `real` takes integers
/// and numerics, which convert to it implicitly and not back; the operators, which [`common_type`] is
/// about, compare and compute with both as double precision. Of two string types the first stays,
/// unless only it converts to the other implicitly: varchar and text convert both ways.
pub fn selected_type(l: &Type, r: &Type) -> Option<Type> {
    let one_way = |l: &Type, r: &Type| {
        let implicit = |from: &Type, to: &Type| match (from, to) {
            (Type::CiText, _) | (_, Type::CiText) => can_coerce(from, to, CoercionContext::Implicit),
            _ => crate::catalog_views::builtin_implicit_cast(from.oid(), to.oid()),
        };
        implicit(l, r) && !implicit(r, l)
    };
    match (l.base(), r.base()) {
        (a, b) if a != b && a.is_string() && b.is_string() => Some(if a != Type::Text && one_way(&a, &b) { b } else { a }),
        (Type::Array(a), Type::Array(b)) if a != b && a.base().is_string() && b.base().is_string() => {
            selected_type(&a, &b).map(Type::array_of)
        }
        (Type::Float4, t) | (t, Type::Float4) if t.is_integer() || t == Type::Numeric => Some(Type::Float4),
        // Each converts to the other implicitly, so the first stays.
        (a @ Type::Bit, Type::VarBit) | (a @ Type::VarBit, Type::Bit) => Some(a),
        (a @ Type::MacAddr, Type::MacAddr8) | (a @ Type::MacAddr8, Type::MacAddr) => Some(a),
        // citext converts to varchar implicitly and not back.
        (Type::CiText, Type::Varchar) | (Type::Varchar, Type::CiText) => Some(Type::Varchar),
        _ => common_type(l, r),
    }
}

/// Whether a foreign key column of type `fk` can reference a key of type `pk`.
pub fn key_comparable(fk: &Type, pk: &Type) -> bool {
    foreign_key_type(fk, pk).is_some()
}

/// The type a foreign key column of type `fk` and the key of type `pk` it references are compared as: what the
/// two meet at when the key's index has an equality operator for them, or else that of the key, if `fk` converts
/// to it implicitly (`ATAddForeignKeyConstraint`).
pub fn foreign_key_type(fk: &Type, pk: &Type) -> Option<Type> {
    let (fk, pk) = (fk.base(), pk.base());
    let one_family = |in_it: fn(&Type) -> bool| in_it(&fk) && in_it(&pk);
    if fk == pk {
        return Some(pk);
    }
    if one_family(Type::is_integer)
        || one_family(|t| matches!(t, Type::Float4 | Type::Float8))
        || one_family(|t| matches!(t, Type::Date | Type::Timestamp | Type::Timestamptz))
        || one_family(|t| matches!(t, Type::Text | Type::Varchar | Type::Name))
    {
        return common_type(&fk, &pk);
    }
    // One operator serves all arrays, but only for two of the same type.
    (fk.element().is_none() && pk.element().is_none() && can_coerce(&fk, &pk, CoercionContext::Implicit)).then_some(pk)
}

/// The type the operands of a comparison operator are compared as. A `reg*` type has no
/// comparison operators, so it is compared as an `oid`: an untyped literal opposite it is one too
/// (`r = 'name'` fails, `r = 'name'::regclass` does not). Rows of two different composite types, and
/// one and a `record`, are compared as records, which converts no field. No operator takes a `varchar`, so next
/// to one a `char(n)` keeps its own, which ignores trailing spaces; next to a `text` both are compared as `text`.
pub fn comparison_type(l: &Type, r: &Type) -> Option<Type> {
    let (lb, rb) = (l.base(), r.base());
    let oid = |t: &Type| matches!(t, Type::Oid | Type::Reg(_) | Type::Unknown) || t.is_integer();
    if (matches!(lb, Type::Reg(_)) || matches!(rb, Type::Reg(_))) && oid(&lb) && oid(&rb) {
        return Some(Type::Oid);
    }
    let row = |t: &Type| matches!(t, Type::Composite(_) | Type::Record);
    if lb != rb && row(&lb) && row(&rb) {
        return Some(Type::Record);
    }
    if matches!((&lb, &rb), (Type::Bpchar, Type::Varchar) | (Type::Varchar, Type::Bpchar)) {
        return Some(Type::Bpchar);
    }
    common_type(l, r)
}

/// The type an untyped literal or parameter is read as when an operator compares it as a `t`: `varchar`
/// and `cidr` have no operators of their own, so theirs take `text` and `inet`. The values are the same,
/// so the other operand needs no conversion.
pub fn untyped_operand(t: &Type) -> Type {
    match t.base() {
        Type::Varchar => Type::Text,
        Type::Cidr => Type::Inet,
        _ => t.clone(),
    }
}

// ---------------------------------------------------------------------------------------------
// Comparison
// ---------------------------------------------------------------------------------------------

fn cmp_args(a: &[Value]) -> SqlResult<Ordering> {
    compare_values(&a[0], &a[1])
}

fn op_eq(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(cmp_args(a)?.is_eq()))
}
fn op_ne(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(!cmp_args(a)?.is_eq()))
}
fn op_lt(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(cmp_args(a)?.is_lt()))
}
fn op_le(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(cmp_args(a)?.is_le()))
}
fn op_gt(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(cmp_args(a)?.is_gt()))
}
fn op_ge(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(cmp_args(a)?.is_ge()))
}

pub const EQ: Func = strict("=", op_eq);

/// `(a, b) = (c, d)` on two rows as records: their fields are compared one by one with three-valued
/// logic. [`EQ`] compares the records as wholes (`record_eq`), where NULL equals NULL.
pub const ROW_EQ: Func = strict("=", row_eq);

fn row_eq(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let (Value::Record(_, l), Value::Record(_, r)) = (&a[0], &a[1]) else {
        return Err(SqlError::internal("row comparison of values that are not rows"));
    };
    let mut null = false;
    for (l, r) in l.iter().zip(r) {
        if l.is_null() || r.is_null() {
            null = true;
        } else if !compare_values(l, r)?.is_eq() {
            return Ok(Value::Bool(false));
        }
    }
    Ok(if null { Value::Null } else { Value::Bool(true) })
}

/// The comparison implementation for an operator name, if it is one.
pub fn comparison(op: &str) -> Option<Func> {
    Some(match op {
        "=" => EQ,
        "<>" | "!=" => strict("<>", op_ne),
        "<" => strict("<", op_lt),
        "<=" => strict("<=", op_le),
        ">" => strict(">", op_gt),
        ">=" => strict(">=", op_ge),
        _ => return None,
    })
}

/// The comparison implementation for an operator on operands of type `t` (bpchar ignores
/// trailing spaces, also as the base type of a domain or of an array's elements).
pub fn comparison_for(op: &str, t: &Type) -> Option<Func> {
    if crate::cast::is_padded(t) { bpchar_comparison(op) } else { comparison(op) }
}

fn comparable(t: &Type, op: &str) -> bool {
    // json has no equality or ordering operators (jsonb does); aclitem has `=` alone. A domain has
    // its base type's.
    let t = t.base();
    !matches!(t, Type::Unknown | Type::Json) && (t != Type::AclItem || op == "=")
}

/// bpchar comparisons ignore trailing spaces (`bpchareq`, `bpcharlt`, ...), and `array_cmp` those of
/// each element.
fn bpchar_cmp(a: &[Value]) -> SqlResult<Ordering> {
    match (&a[0], &a[1]) {
        (Value::Text(x), Value::Text(y)) => Ok(x.trim_end_matches(' ').cmp(y.trim_end_matches(' '))),
        (x, y) => compare_values(&crate::cast::bpchar_trim(x.clone()), &crate::cast::bpchar_trim(y.clone())),
    }
}

macro_rules! bpchar_op {
    ($name:ident, $test:ident) => {
        fn $name(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            Ok(Value::Bool(bpchar_cmp(a)?.$test()))
        }
    };
}
bpchar_op!(bp_eq, is_eq);
bpchar_op!(bp_ne, is_ne);
bpchar_op!(bp_lt, is_lt);
bpchar_op!(bp_le, is_le);
bpchar_op!(bp_gt, is_gt);
bpchar_op!(bp_ge, is_ge);

fn bpchar_comparison(op: &str) -> Option<Func> {
    Some(match op {
        "=" => strict("=", bp_eq),
        "<>" | "!=" => strict("<>", bp_ne),
        "<" => strict("<", bp_lt),
        "<=" => strict("<=", bp_le),
        ">" => strict(">", bp_gt),
        ">=" => strict(">=", bp_ge),
        _ => return None,
    })
}

// ---------------------------------------------------------------------------------------------
// Arithmetic
// ---------------------------------------------------------------------------------------------

fn overflow(v: &Value) -> SqlError {
    match v {
        Value::Int2(_) => SqlError::out_of_range("smallint"),
        Value::Int4(_) => SqlError::out_of_range("integer"),
        Value::Int8(_) => SqlError::out_of_range("bigint"),
        _ => SqlError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"),
    }
}

fn float_check(r: f64, a: f64, b: f64) -> SqlResult<f64> {
    if r.is_infinite() && a.is_finite() && b.is_finite() {
        return Err(SqlError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
    }
    Ok(r)
}

macro_rules! int_arith {
    ($name:ident, $checked:ident, $fop:tt, $nfn:ident) => {
        fn $name(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            use Value as V;
            Ok(match (&a[0], &a[1]) {
                (V::Int2(x), V::Int2(y)) => V::Int2(x.$checked(*y).ok_or_else(|| overflow(&a[0]))?),
                (V::Int4(x), V::Int4(y)) => V::Int4(x.$checked(*y).ok_or_else(|| overflow(&a[0]))?),
                (V::Int8(x), V::Int8(y)) => V::Int8(x.$checked(*y).ok_or_else(|| overflow(&a[0]))?),
                (V::Float4(x), V::Float4(y)) => {
                    let r = f64::from(*x) $fop f64::from(*y);
                    #[allow(clippy::cast_possible_truncation)]
                    V::Float4(float_check(r, f64::from(*x), f64::from(*y))? as f32)
                }
                (V::Float8(x), V::Float8(y)) => V::Float8(float_check(x $fop y, *x, *y)?),
                (V::Numeric(x), V::Numeric(y)) => V::Numeric(x.$nfn(y)),
                (x, y) => return Err(SqlError::internal(format!("arithmetic on {} and {}", x.kind(), y.kind()))),
            })
        }
    };
}

int_arith!(op_add, checked_add, +, add);
int_arith!(op_sub, checked_sub, -, sub);
int_arith!(op_mul, checked_mul, *, mul);

fn op_div(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    use Value as V;
    let zero = match &a[1] {
        V::Int2(0) | V::Int4(0) | V::Int8(0) => true,
        V::Float4(f) => *f == 0.0,
        V::Float8(f) => *f == 0.0,
        V::Numeric(n) => n.is_zero(),
        _ => false,
    };
    if zero {
        return Err(SqlError::division_by_zero());
    }
    Ok(match (&a[0], &a[1]) {
        (V::Int2(x), V::Int2(y)) => V::Int2(x.checked_div(*y).ok_or_else(|| overflow(&a[0]))?),
        (V::Int4(x), V::Int4(y)) => V::Int4(x.checked_div(*y).ok_or_else(|| overflow(&a[0]))?),
        (V::Int8(x), V::Int8(y)) => V::Int8(x.checked_div(*y).ok_or_else(|| overflow(&a[0]))?),
        #[allow(clippy::cast_possible_truncation)]
        (V::Float4(x), V::Float4(y)) => V::Float4((f64::from(*x) / f64::from(*y)) as f32),
        (V::Float8(x), V::Float8(y)) => V::Float8(float_check(x / y, *x, *y)?),
        (V::Numeric(x), V::Numeric(y)) => V::Numeric(x.div(y)?),
        (x, y) => return Err(SqlError::internal(format!("division of {} by {}", x.kind(), y.kind()))),
    })
}

fn op_mod(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    use Value as V;
    Ok(match (&a[0], &a[1]) {
        (_, V::Int2(0) | V::Int4(0) | V::Int8(0)) => return Err(SqlError::division_by_zero()),
        // i32::MIN % -1 overflows in Rust; Postgres returns 0.
        (V::Int2(x), V::Int2(y)) => V::Int2(x.checked_rem(*y).unwrap_or(0)),
        (V::Int4(x), V::Int4(y)) => V::Int4(x.checked_rem(*y).unwrap_or(0)),
        (V::Int8(x), V::Int8(y)) => V::Int8(x.checked_rem(*y).unwrap_or(0)),
        (V::Numeric(x), V::Numeric(y)) => V::Numeric(x.rem(y)?),
        (x, y) => return Err(SqlError::internal(format!("modulo of {} by {}", x.kind(), y.kind()))),
    })
}

fn op_pow(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    math::power_values(&a[0], &a[1])
}

fn op_neg(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    use Value as V;
    Ok(match &a[0] {
        V::Int2(x) => V::Int2(x.checked_neg().ok_or_else(|| overflow(&a[0]))?),
        V::Int4(x) => V::Int4(x.checked_neg().ok_or_else(|| overflow(&a[0]))?),
        V::Int8(x) => V::Int8(x.checked_neg().ok_or_else(|| overflow(&a[0]))?),
        V::Float4(x) => V::Float4(-x),
        V::Float8(x) => V::Float8(-x),
        V::Numeric(n) => V::Numeric(n.neg()),
        V::Interval(iv) => V::Interval(iv.negate()?),
        other => return Err(SqlError::internal(format!("negation of {}", other.kind()))),
    })
}

fn op_identity(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(a[0].clone())
}

macro_rules! bit_op {
    ($name:ident, $op:tt) => {
        fn $name(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            use Value as V;
            Ok(match (&a[0], &a[1]) {
                (V::Int2(x), V::Int2(y)) => V::Int2(x $op y),
                (V::Int4(x), V::Int4(y)) => V::Int4(x $op y),
                (V::Int8(x), V::Int8(y)) => V::Int8(x $op y),
                (x, y) => return Err(SqlError::internal(format!("bit op on {} and {}", x.kind(), y.kind()))),
            })
        }
    };
}
bit_op!(op_bitand, &);
bit_op!(op_bitor, |);
bit_op!(op_bitxor, ^);

fn op_shift(a: &[Value], left: bool) -> SqlResult<Value> {
    use Value as V;
    let n = u32::try_from(a[1].as_i64().unwrap_or(0).rem_euclid(64)).unwrap_or(0);
    Ok(match &a[0] {
        V::Int2(x) => V::Int2(if left { x.wrapping_shl(n) } else { x.wrapping_shr(n) }),
        V::Int4(x) => V::Int4(if left { x.wrapping_shl(n) } else { x.wrapping_shr(n) }),
        V::Int8(x) => V::Int8(if left { x.wrapping_shl(n) } else { x.wrapping_shr(n) }),
        other => return Err(SqlError::internal(format!("shift of {}", other.kind()))),
    })
}
fn op_shl(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    op_shift(a, true)
}
fn op_shr(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    op_shift(a, false)
}
fn op_bitnot(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    use Value as V;
    Ok(match &a[0] {
        V::Int2(x) => V::Int2(!x),
        V::Int4(x) => V::Int4(!x),
        V::Int8(x) => V::Int8(!x),
        other => return Err(SqlError::internal(format!("bitwise not of {}", other.kind()))),
    })
}

fn op_concat(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    match (&a[0], &a[1]) {
        (Value::Text(x), Value::Text(y)) => Ok(Value::Text(format!("{x}{y}"))),
        (Value::Bytea(x), Value::Bytea(y)) => Ok(Value::Bytea([x.as_slice(), y.as_slice()].concat())),
        (x, y) => Err(SqlError::internal(format!("concat of {} and {}", x.kind(), y.kind()))),
    }
}

/// Resolves a unary (prefix) operator. An error names the operand's declared type, such as a domain.
pub fn resolve_unary(op: &str, t: &Type) -> SqlResult<Resolved> {
    resolve_base_unary(op, t).map_err(|e| if e.code == code::UNDEFINED_FUNCTION && t.is_domain() { no_operator(op, None, t) } else { e })
}

fn resolve_base_unary(op: &str, t: &Type) -> SqlResult<Resolved> {
    if op == "!!" {
        return tsearch::resolve_not(&t.base());
    }
    // `-` takes numbers and intervals, `~` integers, bit strings, inet and macaddr: none of them preferred.
    // Of the numeric types that the others take, PostgreSQL prefers double precision.
    if *t == Type::Unknown && matches!(op, "-" | "~") {
        return Err(ambiguous_operator(op, None, t));
    }
    let t = if *t == Type::Unknown { Type::Float8 } else { t.base() };
    let ok = |func: Func| Ok(Resolved { func, args: vec![t.clone()], ret: t.clone() });
    match op {
        "-" if t.is_numeric() || t == Type::Interval => ok(strict("-", op_neg)),
        "+" if t.is_numeric() || t == Type::Interval => ok(strict("+", op_identity)),
        "~" if t.is_integer() => ok(strict("~", op_bitnot)),
        "@" if t.is_numeric() => Ok(Resolved { func: strict("abs", math::abs_fn), args: vec![t.clone()], ret: t }),
        "|/" if t.is_numeric() => Ok(Resolved { func: strict("sqrt", math::sqrt_fn), args: vec![Type::Float8], ret: Type::Float8 }),
        "||/" if t.is_numeric() => Ok(Resolved { func: strict("cbrt", math::cbrt_fn), args: vec![Type::Float8], ret: Type::Float8 }),
        _ => Err(no_operator(op, None, &t)),
    }
}

/// Resolves a binary operator for the given operand types. Unknown-typed operands (string
/// literals, untyped parameters) are assigned the type the chosen operator wants. An error names
/// the operator and the types as declared (a domain, `varchar`), not what they are looked up as.
pub fn resolve_binary(op: &str, l: &Type, r: &Type) -> SqlResult<Resolved> {
    resolve_base_binary(op, l, r).map_err(|e| match e.code {
        code::UNDEFINED_FUNCTION => no_operator(op, Some(l), r),
        code::AMBIGUOUS_FUNCTION => ambiguous_operator(op, Some(l), r),
        _ => e,
    })
}

fn resolve_base_binary(op: &str, l: &Type, r: &Type) -> SqlResult<Resolved> {
    use Type::*;
    let res = |func: Func, lt: Type, rt: Type, ret: Type| Ok(Resolved { func, args: vec![lt, rt], ret });
    if let Some(func) = comparison(op) {
        // `xid = int4` / `xid <> int4` (`xideqint4`, `xidneqint4`): `RETURNING (xmax = 0)`.
        if matches!(op, "=" | "<>" | "!=") && matches!((l, r), (Xid | Cid, Int4 | Int2) | (Int4 | Int2, Xid | Cid)) {
            return res(func, l.clone(), r.clone(), Bool);
        }
        if let Some(t) = comparison_type(l, r)
            && comparable(&t, op)
        {
            let func = comparison_for(op, &t).unwrap_or(func);
            let operand = |given: &Type| if *given == Unknown { untyped_operand(&t) } else { t.clone() };
            return res(func, operand(l), operand(r), Bool);
        }
        return Err(no_operator(op, Some(l), r));
    }
    // citext's pattern operators are case-insensitive. Next to a `bpchar`, its own `bpchar ~~ text` is chosen.
    if *l == Type::CiText || *r == Type::CiText && l.base() != Type::Bpchar {
        let ci = match op {
            "~~" => Some("~~*"),
            "!~~" => Some("!~~*"),
            "~" => Some("~*"),
            "!~" => Some("!~*"),
            _ => None,
        };
        if let Some(ci) = ci {
            return resolve_binary(ci, &Type::Text, &Type::Text);
        }
    }
    if op == "||"
        && let Some(r) = array::resolve_element_concat(l, r)
    {
        return Ok(r);
    }
    let (declared_l, declared_r) = (l.base(), r.base());
    let (l, r) = (&lookup_type(l), &lookup_type(r));
    if let Some(r) = range::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(r) = hstore::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(r) = tsearch::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(r) = trgm::resolve_operator(op, l, r)? {
        return Ok(r);
    }

    if let Some(r) = netbits::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    // Date/time arithmetic first: those operators mix types on purpose.
    if let Some(r) = datetime::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(r) = json::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(r) = array::resolve_operator(op, l, r)? {
        return Ok(r);
    }
    if let Some(mut r) = string::resolve_operator(op, l, r)? {
        // `^@` has no `bpchar` form.
        if op != "^@" {
            r.args[0] = string::matched_type(&declared_l);
        }
        return Ok(r);
    }
    match op {
        "+" | "-" | "*" | "/" | "%" => {
            let t = match (l, r) {
                (Unknown, Unknown) => {
                    return Err(ambiguous_operator(op, Some(l), r));
                }
                (Unknown, t) | (t, Unknown) if t.is_numeric() => t.clone(),
                _ => numeric_common(l, r).ok_or_else(|| no_operator(op, Some(l), r))?,
            };
            if op == "%" && t.is_float() {
                return Err(no_operator(op, Some(&t), &t));
            }
            let func = match op {
                "+" => strict("+", op_add),
                "-" => strict("-", op_sub),
                "*" => strict("*", op_mul),
                "/" => strict("/", op_div),
                _ => strict("%", op_mod),
            };
            res(func, t.clone(), t.clone(), t)
        }
        "^" => {
            let t = match numeric_common(&if *l == Unknown { Float8 } else { l.clone() }, &if *r == Unknown { Float8 } else { r.clone() }) {
                Some(Numeric) => Numeric,
                Some(_) => Float8,
                None => return Err(no_operator(op, Some(l), r)),
            };
            res(strict("^", op_pow), t.clone(), t.clone(), t)
        }
        "&" | "|" | "#" | "<<" | ">>" => {
            let t = match (l, r) {
                (Unknown, t) | (t, Unknown) if t.is_integer() => t.clone(),
                _ if l.is_integer() && r.is_integer() => {
                    if op == "<<" || op == ">>" {
                        l.clone()
                    } else {
                        numeric_common(l, r).unwrap_or(Int8)
                    }
                }
                _ => return Err(no_operator(op, Some(l), r)),
            };
            let func = match op {
                "&" => strict("&", op_bitand),
                "|" => strict("|", op_bitor),
                "#" => strict("#", op_bitxor),
                "<<" => return res(strict("<<", op_shl), t.clone(), Int4, t),
                _ => return res(strict(">>", op_shr), t.clone(), Int4, t),
            };
            res(func, t.clone(), t.clone(), t)
        }
        "||" if concat_is_ambiguous(&declared_l, &declared_r) => Err(ambiguous_operator(op, Some(&declared_l), &declared_r)),
        "||" => match (l, r) {
            (Bytea, Bytea) => res(strict("||", op_concat), Bytea, Bytea, Bytea),
            (Array(_), _) | (_, Array(_)) => Err(no_operator(op, Some(l), r)),
            // anynonarray || text and text || anynonarray: the other side goes through text.
            _ if *l == Text || *r == Text || (*l == Unknown && *r == Unknown) => res(strict("||", op_concat), Text, Text, Text),
            (Unknown, _) | (_, Unknown) => res(strict("||", op_concat), Text, Text, Text),
            _ => Err(no_operator(op, Some(l), r)),
        },
        _ => Err(no_operator(op, Some(l), r)),
    }
}

/// `||` with a `"char"` operand and a string, `"char"` or unknown operand. `"char"` casts implicitly
/// to `text`, so `textcat` and `textanycat` (or `anytextcat`) both fit, and `"char"` belongs to no
/// category with a preferred type to break the tie (`func_select_candidate`). Another type with an
/// implicit cast to `text` (`name`, `varchar`, `citext`) is in the string category, where `text` is
/// preferred.
fn concat_is_ambiguous(l: &Type, r: &Type) -> bool {
    let fits = |t: &Type| matches!(t, Type::Char | Type::Unknown | Type::Text | Type::Varchar | Type::Bpchar | Type::Name | Type::CiText);
    (*l == Type::Char && fits(r)) || (*r == Type::Char && fits(l))
}

/// True if a value of type `from` may be passed where `to` is expected without a cast.
pub fn implicit_ok(from: &Type, to: &Type) -> bool {
    can_coerce(from, to, CoercionContext::Implicit)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn numeric_promotion_matches_postgres() {
        assert_eq!(numeric_common(&Type::Int4, &Type::Float4), Some(Type::Float8));
        assert_eq!(numeric_common(&Type::Int8, &Type::Float4), Some(Type::Float8));
        assert_eq!(numeric_common(&Type::Int2, &Type::Int2), Some(Type::Int2));
        assert_eq!(numeric_common(&Type::Int4, &Type::Numeric), Some(Type::Numeric));
        assert_eq!(numeric_common(&Type::Int8, &Type::Int4), Some(Type::Int8));
    }

    #[test]
    fn operator_resolution() {
        let r = resolve_binary("+", &Type::Unknown, &Type::Int4).expect("resolve");
        assert_eq!(r.ret, Type::Int4);
        let r = resolve_binary("||", &Type::Text, &Type::Int4).expect("resolve");
        assert_eq!(r.ret, Type::Text);
        assert_eq!(resolve_binary("=", &Type::Text, &Type::Int4).expect_err("mismatch").message, "operator does not exist: text = integer");
    }
}
