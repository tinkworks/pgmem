//! Range and multirange functions and operators (`rangetypes.c`, `multirangetypes.c`).

use super::{Resolved, no_function, no_operator, resolved, strict};
use crate::eval::EvalCtx;
use pgmem_types::range::{self, Range};
use pgmem_types::{SqlError, SqlResult, Type, Value, code};

fn is_range(t: &Type) -> bool {
    matches!(t, Type::Range(_))
}

fn is_multi(t: &Type) -> bool {
    matches!(t, Type::Multirange(_))
}

fn subtype(t: &Type) -> Type {
    match t {
        Type::Range(o) | Type::Multirange(o) => range::subtype(*o),
        other => other.clone(),
    }
}

/// The range type a range or multirange type is over.
fn range_type(t: &Type) -> Option<u32> {
    match t {
        Type::Range(o) => Some(*o),
        Type::Multirange(o) => Some(range::range_of(*o)),
        _ => None,
    }
}

fn rng(v: &Value) -> SqlResult<&Range> {
    range::of(v)
}

fn multi(v: &Value) -> SqlResult<&[Range]> {
    match v {
        Value::Multirange(_, rs) => Ok(rs),
        _ => Err(SqlError::internal("multirange value expected")),
    }
}

fn range_value(r: Range) -> Value {
    Value::Range(Box::new(r))
}

fn bounds_flags(flags: &str) -> SqlResult<(bool, bool)> {
    let chars: Vec<char> = flags.chars().collect();
    match chars.as_slice() {
        [l @ ('[' | '('), u @ (']' | ')')] => Ok((*l == '[', *u == ']')),
        _ => Err(SqlError::syntax("invalid range bound flags").with_hint("Valid values are \"[]\", \"[)\", \"(]\", and \"()\".")),
    }
}

/// `int4range(lower, upper [, flags])` and the other constructors, of range type `ty`.
fn construct(ty: u32, a: &[Value]) -> SqlResult<Value> {
    let (li, ui) = match a.get(2) {
        Some(Value::Null) => return Err(SqlError::new(code::DATA_EXCEPTION, "range constructor flags argument must not be null")),
        Some(f) => bounds_flags(f.as_str().unwrap_or(""))?,
        None => (true, false),
    };
    Ok(range_value(range::make(ty, Some(a[0].clone()), Some(a[1].clone()), li, ui)?))
}

/// `int4multirange(range, ...)`, of multirange type `ty`.
fn construct_multi(ty: u32, a: &[Value]) -> SqlResult<Value> {
    let mut rs = Vec::new();
    for v in a {
        match v {
            Value::Null => return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "multirange values cannot contain null members")),
            Value::Array(items) => {
                for i in items {
                    if i.is_null() {
                        return Err(SqlError::new(code::NULL_VALUE_NOT_ALLOWED, "multirange values cannot contain null members"));
                    }
                    rs.push(rng(i)?.clone());
                }
            }
            other => rs.push(rng(other)?.clone()),
        }
    }
    Ok(Value::Multirange(ty, range::normalize(rs)?))
}

/// Runs a constructor function of a user-defined range type (`range_constructor2`,
/// `multirange_constructor2`, ...), which `ret` tells apart.
pub(crate) fn run_constructor(ret: &Type, a: &[Value]) -> SqlResult<Value> {
    match ret {
        Type::Range(o) => construct(*o, a),
        Type::Multirange(o) => construct_multi(*o, a),
        _ => Err(SqlError::internal("not a range constructor")),
    }
}

macro_rules! constructors {
    ($($range:ident, $multi:ident, $oid:expr;)*) => {
        $(
            fn $range(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
                construct($oid, a)
            }
            fn $multi(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
                construct_multi(range::multirange_of($oid), a)
            }
        )*
    };
}
constructors! {
    int4range, int4multirange, range::INT4RANGE;
    int8range, int8multirange, range::INT8RANGE;
    numrange, nummultirange, range::NUMRANGE;
    daterange, datemultirange, range::DATERANGE;
    tsrange, tsmultirange, range::TSRANGE;
    tstzrange, tstzmultirange, range::TSTZRANGE;
}

/// `multirange(range)`.
fn to_multirange(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    construct_multi(range::multirange_of(rng(&a[0])?.ty), a)
}

fn lower(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let r = rng(&a[0])?;
    Ok(if r.empty { Value::Null } else { r.lower.clone().unwrap_or(Value::Null) })
}

fn upper(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let r = rng(&a[0])?;
    Ok(if r.empty { Value::Null } else { r.upper.clone().unwrap_or(Value::Null) })
}

fn flag(a: &[Value], test: fn(&Range) -> bool) -> SqlResult<Value> {
    Ok(Value::Bool(test(rng(&a[0])?)))
}

fn isempty(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    flag(a, |r| r.empty)
}
fn lower_inc(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    flag(a, |r| !r.empty && r.lower_inc)
}
fn upper_inc(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    flag(a, |r| !r.empty && r.upper_inc)
}
fn lower_inf(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    flag(a, |r| !r.empty && r.lower.is_none())
}
fn upper_inf(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    flag(a, |r| !r.empty && r.upper.is_none())
}

/// `range_cmp` / `multirange_cmp`: the btree support function (-1, 0 or 1).
fn cmp(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let o = match (&a[0], &a[1]) {
        (Value::Multirange(_, x), Value::Multirange(_, y)) => range::compare_multi(x, y)?,
        (x, y) => range::compare(rng(x)?, rng(y)?)?,
    };
    Ok(Value::Int4(o as i32))
}

fn merge(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(range_value(range::union(rng(&a[0])?, rng(&a[1])?, false)?))
}

fn op_union(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(range_value(range::union(rng(&a[0])?, rng(&a[1])?, true)?))
}

fn op_intersect(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(range_value(range::intersect(rng(&a[0])?, rng(&a[1])?)?))
}

fn op_minus(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(range_value(range::canonical(range::minus(rng(&a[0])?, rng(&a[1])?)?)?))
}

macro_rules! range_pred {
    ($name:ident, $f:path) => {
        fn $name(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            Ok(Value::Bool($f(rng(&a[0])?, rng(&a[1])?)?))
        }
    };
}
range_pred!(op_contains, range::contains);
range_pred!(op_overlaps, range::overlaps);
range_pred!(op_before, range::before);
range_pred!(op_overleft, range::overleft);
range_pred!(op_overright, range::overright);
range_pred!(op_adjacent, range::adjacent);

fn op_contained(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(range::contains(rng(&a[1])?, rng(&a[0])?)?))
}

fn op_after(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(range::before(rng(&a[1])?, rng(&a[0])?)?))
}

fn op_contains_elem(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(range::contains_elem(rng(&a[0])?, &a[1])?))
}

fn op_elem_contained(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(range::contains_elem(rng(&a[1])?, &a[0])?))
}

fn any_range(rs: &[Range], f: impl Fn(&Range) -> SqlResult<bool>) -> SqlResult<bool> {
    for r in rs {
        if f(r)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn multi_contains_elem(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(any_range(multi(&a[0])?, |r| range::contains_elem(r, &a[1]))?))
}

/// A range or multirange operand as its list of (non-empty) ranges.
fn ranges_of(v: &Value) -> SqlResult<Vec<Range>> {
    match v {
        Value::Multirange(_, rs) => Ok(rs.clone()),
        Value::Range(r) if r.empty => Ok(Vec::new()),
        Value::Range(r) => Ok(vec![(**r).clone()]),
        _ => Err(SqlError::internal("range or multirange value expected")),
    }
}

/// The smallest range containing a range or multirange operand.
fn hull_of(v: &Value) -> SqlResult<Range> {
    match v {
        Value::Multirange(o, rs) => range::hull(rs, range::range_of(*o)),
        other => Ok(rng(other)?.clone()),
    }
}

macro_rules! multi_pred {
    ($name:ident, |$a:ident, $b:ident| $body:expr) => {
        fn $name(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            let ($a, $b) = (&args[0], &args[1]);
            Ok(Value::Bool($body))
        }
    };
}
multi_pred!(mr_contains, |a, b| range::multi_contains(&ranges_of(a)?, &ranges_of(b)?)?);
multi_pred!(mr_contained, |a, b| range::multi_contains(&ranges_of(b)?, &ranges_of(a)?)?);
multi_pred!(mr_overlaps, |a, b| range::multi_overlaps(&ranges_of(a)?, &ranges_of(b)?)?);
multi_pred!(mr_before, |a, b| range::before(&hull_of(a)?, &hull_of(b)?)?);
multi_pred!(mr_after, |a, b| range::before(&hull_of(b)?, &hull_of(a)?)?);
multi_pred!(mr_overleft, |a, b| range::overleft(&hull_of(a)?, &hull_of(b)?)?);
multi_pred!(mr_overright, |a, b| range::overright(&hull_of(a)?, &hull_of(b)?)?);
multi_pred!(mr_adjacent, |a, b| range::adjacent(&hull_of(a)?, &hull_of(b)?)?);
multi_pred!(elem_contained_multi, |a, b| any_range(multi(b)?, |r| range::contains_elem(r, a))?);

macro_rules! multi_setop {
    ($name:ident, $f:path) => {
        fn $name(args: &[Value], _: &EvalCtx) -> SqlResult<Value> {
            let Value::Multirange(ty, a) = &args[0] else { return Err(SqlError::internal("multirange value expected")) };
            Ok(Value::Multirange(*ty, $f(a, multi(&args[1])?)?))
        }
    };
}
multi_setop!(mr_union, range::multi_union);
multi_setop!(mr_intersect, range::multi_intersect);
multi_setop!(mr_minus, range::multi_minus);

/// An operator with a multirange on at least one side (an unknown literal already took the
/// other side's type). Position operators compare the operands' bounding ranges, as
/// `multirangetypes.c` does.
fn resolve_multi_operator(op: &str, l: Type, r: Type) -> SqlResult<Option<Resolved>> {
    let bool_op = |f, lt: Type, rt: Type| resolved(f, vec![lt, rt], Type::Bool);
    let ranged = |t: &Type| is_range(t) || is_multi(t);
    // An element on the other side of @> / <@.
    if op == "@>" && is_multi(&l) && !ranged(&r) {
        let sub = subtype(&l);
        if r != sub {
            return Err(no_operator(op, Some(&l), &r));
        }
        return bool_op(strict("@>", multi_contains_elem), l, sub);
    }
    if op == "<@" && is_multi(&r) && !ranged(&l) {
        let sub = subtype(&r);
        if l != sub {
            return Err(no_operator(op, Some(&l), &r));
        }
        return bool_op(strict("<@", elem_contained_multi), sub, r);
    }
    if !ranged(&l) || !ranged(&r) || range_type(&l) != range_type(&r) {
        return Err(no_operator(op, Some(&l), &r));
    }
    let f = match op {
        "+" | "*" | "-" if l == r => {
            let f = match op {
                "+" => strict("+", mr_union),
                "*" => strict("*", mr_intersect),
                _ => strict("-", mr_minus),
            };
            return resolved(f, vec![l.clone(), l.clone()], l);
        }
        "@>" => strict("@>", mr_contains),
        "<@" => strict("<@", mr_contained),
        "&&" => strict("&&", mr_overlaps),
        "<<" => strict("<<", mr_before),
        ">>" => strict(">>", mr_after),
        "&<" => strict("&<", mr_overleft),
        "&>" => strict("&>", mr_overright),
        "-|-" => strict("-|-", mr_adjacent),
        _ => return Err(no_operator(op, Some(&l), &r)),
    };
    bool_op(f, l, r)
}

fn multi_lower(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(multi(&a[0])?.first().and_then(|r| r.lower.clone()).unwrap_or(Value::Null))
}

fn multi_upper(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(multi(&a[0])?.last().and_then(|r| r.upper.clone()).unwrap_or(Value::Null))
}

fn multi_isempty(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    Ok(Value::Bool(multi(&a[0])?.is_empty()))
}

/// `range_merge(multirange)`: the smallest range containing it.
fn multi_merge(a: &[Value], _: &EvalCtx) -> SqlResult<Value> {
    let Value::Multirange(ty, rs) = &a[0] else { return Err(SqlError::internal("multirange value expected")) };
    Ok(range_value(range::hull(rs, range::range_of(*ty))?))
}

type Ctor = (&'static str, u32, crate::plan::ScalarFn, crate::plan::ScalarFn);

const CONSTRUCTORS: &[Ctor] = &[
    ("int4range", range::INT4RANGE, int4range, int4multirange),
    ("int8range", range::INT8RANGE, int8range, int8multirange),
    ("numrange", range::NUMRANGE, numrange, nummultirange),
    ("daterange", range::DATERANGE, daterange, datemultirange),
    ("tsrange", range::TSRANGE, tsrange, tsmultirange),
    ("tstzrange", range::TSTZRANGE, tstzrange, tstzmultirange),
];

/// The type an argument of a range function resolves to: itself, or (for an unknown literal)
/// the range type of a sibling.
fn the_range(args: &[Type]) -> Option<Type> {
    args.iter().find(|t| is_range(t)).cloned()
}

pub fn resolve(name: &str, args: &[Type]) -> SqlResult<Option<Resolved>> {
    let n = args.len();
    if let Some((_, ty, f, _)) = CONSTRUCTORS.iter().find(|(c, ..)| *c == name) {
        let sub = range::subtype(*ty);
        // The bounds take implicit casts only (int4range(numeric, ...) does not exist).
        if (n == 2 || n == 3) && args[..2].iter().all(|a| *a == Type::Unknown || super::implicit_ok(a, &sub)) {
            let mut types = vec![sub.clone(), sub.clone()];
            if n == 3 {
                types.push(Type::Text);
            }
            // Not strict: NULL bounds mean unbounded.
            return resolved(super::lenient("range constructor", *f), types, Type::Range(*ty));
        }
        return Err(no_function(name, args));
    }
    if let Some((_, ty, _, f)) = CONSTRUCTORS.iter().find(|(c, ..)| c.replace("range", "multirange") == name) {
        return resolved(super::lenient("multirange", *f), vec![Type::Range(*ty); n], Type::Multirange(range::multirange_of(*ty)));
    }
    if n == 2 && (name == "range_cmp" || name == "multirange_cmp") {
        let want: fn(&Type) -> bool = if name == "range_cmp" { is_range } else { is_multi };
        let t = args.iter().find(|t| want(t)).cloned().ok_or_else(|| no_function(name, args))?;
        return resolved(strict(if name == "range_cmp" { "range_cmp" } else { "multirange_cmp" }, cmp), vec![t.clone(), t], Type::Int4);
    }
    let [arg] = args else {
        if name == "range_merge"
            && n == 2
            && let Some(t) = the_range(args)
        {
            return resolved(strict("range_merge", merge), vec![t.clone(), t.clone()], t);
        }
        return Ok(None);
    };
    if let Type::Multirange(multi) = arg {
        let sub = subtype(arg);
        let f = match name {
            "lower" => return resolved(strict("lower", multi_lower), vec![arg.clone()], sub),
            "upper" => return resolved(strict("upper", multi_upper), vec![arg.clone()], sub),
            "isempty" => strict("isempty", multi_isempty),
            "range_merge" => return resolved(strict("range_merge", multi_merge), vec![arg.clone()], Type::Range(range::range_of(*multi))),
            _ => return Ok(None),
        };
        return resolved(f, vec![arg.clone()], Type::Bool);
    }
    let Type::Range(range_oid) = arg else { return Ok(None) };
    let f = match name {
        "lower" => return resolved(strict("lower", lower), vec![arg.clone()], subtype(arg)),
        "upper" => return resolved(strict("upper", upper), vec![arg.clone()], subtype(arg)),
        "isempty" => strict("isempty", isempty),
        "lower_inc" => strict("lower_inc", lower_inc),
        "upper_inc" => strict("upper_inc", upper_inc),
        "lower_inf" => strict("lower_inf", lower_inf),
        "upper_inf" => strict("upper_inf", upper_inf),
        "multirange" => {
            let m = Type::Multirange(range::multirange_of(*range_oid));
            return resolved(strict("multirange", to_multirange), vec![arg.clone()], m);
        }
        _ => return Ok(None),
    };
    resolved(f, vec![arg.clone()], Type::Bool)
}

pub fn resolve_operator(op: &str, l: &Type, r: &Type) -> SqlResult<Option<Resolved>> {
    // Other operators (`||`, comparisons) resolve as for any type.
    const RANGE_OPS: &[&str] = &["@>", "<@", "&&", "<<", ">>", "&<", "&>", "-|-", "+", "*", "-"];
    if !(is_range(l) || is_range(r) || is_multi(l) || is_multi(r)) || !RANGE_OPS.contains(&op) {
        return Ok(None);
    }
    let bool_op = |f, lt: Type, rt: Type| resolved(f, vec![lt, rt], Type::Bool);
    // An unknown literal on the other side is read as the same range type.
    let (l, r) = match (l, r) {
        (Type::Unknown, t) | (t, Type::Unknown) if is_multi(t) || !matches!(op, "@>" | "<@") => (t.clone(), t.clone()),
        _ => (l.clone(), r.clone()),
    };
    if is_multi(&l) || is_multi(&r) {
        return resolve_multi_operator(op, l, r);
    }
    match op {
        "@>" if is_range(&l) && !is_range(&r) && r != Type::Unknown => {
            let sub = subtype(&l);
            if r != sub {
                return Err(no_operator(op, Some(&l), &r));
            }
            bool_op(strict("@>", op_contains_elem), l.clone(), sub)
        }
        "<@" if is_range(&r) && !is_range(&l) && l != Type::Unknown => {
            let sub = subtype(&r);
            if l != sub {
                return Err(no_operator(op, Some(&l), &r));
            }
            bool_op(strict("<@", op_elem_contained), sub, r.clone())
        }
        _ => {
            let t = match (&l, &r) {
                (Type::Unknown, t) | (t, Type::Unknown) => t.clone(),
                _ if l == r => l.clone(),
                _ => return Err(no_operator(op, Some(&l), &r)),
            };
            let f = match op {
                "@>" => strict("@>", op_contains),
                "<@" => strict("<@", op_contained),
                "&&" => strict("&&", op_overlaps),
                "<<" => strict("<<", op_before),
                ">>" => strict(">>", op_after),
                "&<" => strict("&<", op_overleft),
                "&>" => strict("&>", op_overright),
                "-|-" => strict("-|-", op_adjacent),
                "+" | "*" | "-" => {
                    let f = match op {
                        "+" => strict("+", op_union),
                        "*" => strict("*", op_intersect),
                        _ => strict("-", op_minus),
                    };
                    return resolved(f, vec![t.clone(), t.clone()], t);
                }
                _ => return Err(no_operator(op, Some(&l), &r)),
            };
            bool_op(f, t.clone(), t)
        }
    }
}
