//! Casts and coercion rules (`pg_cast`).

use pgmem_types::datetime::{DATE_INFINITY, DATE_NEG_INFINITY, END_TIMESTAMP, MIN_TIMESTAMP, TS_INFINITY, TS_NEG_INFINITY, USECS_PER_DAY};
use pgmem_types::typmod::apply_typmod;
pub use pgmem_types::typmod::{numeric_typmod, numeric_typmod_parts, varchar_typmod};
use pgmem_types::{Numeric, RegKind, SqlError, SqlResult, Type, Value, code, text, zone};

/// Midnight of a date (`date2timestamp`): dates go further than timestamps do.
pub fn date_to_micros(d: i32) -> SqlResult<i64> {
    match d {
        DATE_INFINITY => Ok(TS_INFINITY),
        DATE_NEG_INFINITY => Ok(TS_NEG_INFINITY),
        _ => i64::from(d).checked_mul(USECS_PER_DAY).filter(|t| in_range(*t)).ok_or_else(date_out_of_range),
    }
}

/// Midnight of a date in the session's time zone (`date2timestamptz`).
fn date_to_utc(d: i32) -> SqlResult<i64> {
    let local = date_to_micros(d)?;
    if matches!(local, TS_INFINITY | TS_NEG_INFINITY) {
        return Ok(local);
    }
    Some(zone::from_local(local)).filter(|t| in_range(*t)).ok_or_else(date_out_of_range)
}

fn in_range(t: i64) -> bool {
    (MIN_TIMESTAMP..END_TIMESTAMP).contains(&t)
}

fn date_out_of_range() -> SqlError {
    SqlError::new(code::DATETIME_FIELD_OVERFLOW, "date out of range for timestamp")
}

pub fn micros_to_date(t: i64) -> i32 {
    match t {
        TS_INFINITY => DATE_INFINITY,
        TS_NEG_INFINITY => DATE_NEG_INFINITY,
        _ => i32::try_from(t.div_euclid(USECS_PER_DAY)).unwrap_or(DATE_INFINITY),
    }
}

/// When a conversion may be applied without an explicit cast (`pg_cast.castcontext`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum CoercionContext {
    Implicit,
    Assignment,
    Explicit,
}

/// The weakest context in which `from` converts to `to`, or None if no cast exists.
pub fn cast_context(from: &Type, to: &Type) -> Option<CoercionContext> {
    use CoercionContext::{Assignment, Explicit, Implicit};
    use Type::*;
    if from == to || *from == Unknown {
        return Some(Implicit);
    }
    // A domain converts like its base type, in either direction.
    if from.is_domain() || to.is_domain() {
        let (from, base) = (from.base(), to.base());
        return if converts_row(&from, &base) && to.is_domain() { None } else { cast_context(&from, &base) };
    }
    Some(match (from, to) {
        (Int2, Int4 | Int8 | Float4 | Float8 | Numeric) | (Int4, Int8 | Float4 | Float8 | Numeric) | (Int8, Float4 | Float8 | Numeric) => {
            Implicit
        }
        (Float4, Float8) | (Numeric, Float4 | Float8) => Implicit,
        (Int8 | Int4, Int2) | (Int8, Int4) => Assignment,
        (Float4 | Float8 | Numeric, Int2 | Int4 | Int8) | (Float8, Float4) | (Float4 | Float8, Numeric) => Assignment,
        (Bool, Int4) | (Int4, Bool) => Explicit,
        (Date, Timestamp | Timestamptz) | (Timestamp, Timestamptz) | (Time, TimeTz | Interval) => Implicit,
        (Timestamptz, Timestamp | Date | Time | TimeTz) | (Timestamp, Date | Time) | (TimeTz, Time) | (Interval, Time) => Assignment,
        (Jsonb, Bool | Int2 | Int4 | Int8 | Float4 | Float8 | Numeric) => Explicit,
        // The string types (pg_cast): text, varchar, bpchar and name convert among themselves
        // implicitly; "char" converts to text implicitly and to the others by assignment.
        (Text | Varchar | Bpchar | Name, Text | Varchar | Bpchar | Name) | (Char, Text) => Implicit,
        // citext converts to text implicitly, and back by assignment (below).
        (CiText, Text | Varchar) => Implicit,
        (Char, Varchar | Bpchar) | (Text | Varchar | Bpchar, Char) => Assignment,
        (Char, Int4) | (Int4, Char) => Explicit,
        (Json, Jsonb) | (Jsonb, Json) => Assignment,
        // Of the reg* types, only two that name the same kind of object convert to each other.
        (Reg(a), Reg(b)) => match (a, b) {
            (RegKind::Proc, RegKind::Procedure)
            | (RegKind::Procedure, RegKind::Proc)
            | (RegKind::Oper, RegKind::Operator)
            | (RegKind::Operator, RegKind::Oper) => Implicit,
            _ => return None,
        },
        // OIDs: integers and oid convert to the reg* aliases implicitly, and back by
        // assignment; text and varchar name a relation implicitly (`'t'::regclass`).
        (Int2 | Int4 | Int8 | Oid | Reg(_), Oid | Reg(_)) => Implicit,
        (Oid | Reg(_), Int4 | Int8) => Assignment,
        // Every type converts to a string type via its output function in assignment context,
        // and from one via its input function only when asked explicitly. citext is one of them
        // (`typcategory` S).
        (_, Text | Varchar | Bpchar | Name | CiText) => Assignment,
        (Text | Varchar | Bpchar | Name | CiText, _) => Explicit,
        // The casts of the hstore extension.
        (HStore, Json | Jsonb) => Explicit,
        (Array(a), HStore) if **a == Text => Explicit,
        // A child table's row is a row of its parent, and a typed table's one of its type, but not so
        // arrays of them, nor (above) a domain over the parent or type.
        _ if converts_row(from, to) => Implicit,
        (Array(a), Array(b)) if matches!((a.base(), b.base()), (Composite(a), Composite(b)) if a != b) => return None,
        (Array(a), Array(b)) => cast_context(a, b)?,
        (Int2Vector, Array(b)) => cast_context(&Int2, b)?,
        (OidVector, Array(b)) => cast_context(&Oid, b)?,
        (Bit, VarBit) | (VarBit, Bit) | (Cidr, Inet) | (MacAddr, MacAddr8) | (MacAddr8, MacAddr) => Implicit,
        (Int4 | Int8, Bit) | (Bit, Int4 | Int8) => Explicit,
        (Int4 | Int8 | Numeric, Money) | (Money, Numeric) | (Inet, Cidr) => Assignment,
        // Row constructors convert to any composite type; every composite is a record.
        (Record, Composite(_)) | (Composite(_), Record) => Implicit,
        // A range converts to its multirange (`int4multirange(int4range)`) when asked.
        (Range(a), Multirange(b)) if pgmem_types::range::multirange_of(*a) == *b => Explicit,
        _ => return None,
    })
}

/// Whether `from` is the row type of a table and `to` that of a table it inherits from, or the type it is `OF`.
pub(crate) fn converts_row(from: &Type, to: &Type) -> bool {
    matches!((from, to), (Type::Composite(a), Type::Composite(b)) if pgmem_types::usertype::row_converts(*a, *b))
}

/// Whether every value of `from` converts to `to` (without a type modifier): a wider integer, an
/// OID out of a `reg*` value, text out of another string type.
pub fn is_total(from: &Type, to: &Type) -> bool {
    use Type::*;
    matches!((from, to), (Int2, Int4 | Int8) | (Int4, Int8) | (Reg(_), Oid) | (Oid | Reg(_), Int8) | (Varchar | Bpchar | Name | Char, Text))
}

pub fn can_coerce(from: &Type, to: &Type, ctx: CoercionContext) -> bool {
    cast_context(from, to).is_some_and(|c| c <= ctx)
}

/// Converts a value to `to`, applying a type modifier (`varchar(n)` length, `numeric(p,s)`).
/// `explicit` controls varchar truncation: explicit casts truncate, assignments error.
pub fn cast_value(v: Value, to: &Type, typmod: i32) -> SqlResult<Value> {
    cast_value_ctx(v, to, typmod, true)
}

/// Whether [`cast_operand`] converts `from` to `to`: a `timestamp` compared with a `timestamptz`, or an
/// array of them.
pub fn is_operand_cast(from: &Type, to: &Type) -> bool {
    match (from.base(), to.base()) {
        (Type::Timestamp, Type::Timestamptz) => true,
        (Type::Array(from), Type::Array(to)) => is_operand_cast(&from, &to),
        _ => false,
    }
}

/// The value of a `plan::Expr::Cast` that is `total`. A comparison reads a `timestamp` as a `timestamptz`
/// without an error, also when the result is past the first or last one: it is then before or after all
/// the finite ones (`timestamp_cmp_timestamptz_internal`).
pub fn cast_operand(v: Value, to: &Type, typmod: i32, explicit: bool) -> SqlResult<Value> {
    match (v, to) {
        (Value::Timestamp(t), Type::Timestamptz) => Ok(Value::Timestamptz(zone::from_local(t))),
        (Value::BoundedArray(lb, items), Type::Array(_)) => match cast_operand(Value::Array(items), to, typmod, explicit)? {
            Value::Array(items) => Ok(rebound(lb, items, to)),
            other => Ok(other),
        },
        (Value::Array(items), Type::Array(elem)) => {
            // Inner dimensions are nested arrays of the same type.
            let element = |i| match i {
                Value::Array(_) => cast_operand(i, to, typmod, explicit),
                i => cast_operand(i.into_item(), elem, typmod, explicit).map(Value::into_element),
            };
            Ok(Value::Array(items.into_iter().map(element).collect::<SqlResult<_>>()?))
        }
        (v, _) => cast_value_ctx(v, to, typmod, explicit),
    }
}

/// The value of the untyped literal `s` for a type with this modifier. Like `coerce_type`, only `interval`
/// gets the modifier as it is read, not an array of them. A value of type `text` never does: it is read as
/// a plain `interval`, and `cast_value_ctx` cuts that. The literal of a domain is read as its base type.
pub fn decode(s: &str, to: &Type, typmod: i32) -> SqlResult<Value> {
    if let Type::Domain(oid) = to
        && let Some((base, own)) = pgmem_types::usertype::domain_base(*oid)
    {
        return decode(s, &base, if typmod >= 0 { typmod } else { own });
    }
    text::decode_typmod(s, to, if *to == Type::Interval { typmod } else { -1 })
}

/// The array of type `to` that a cast made from one with these lower bounds. One without elements loses its
/// dimensions when a function converts the elements (`array_map`), and keeps them when they stay as they
/// are. The value doesn't say what it was cast from, so the new type decides: arrays without elements that
/// have dimensions come from an `int2vector` or `oidvector`, whose elements stay as they are only as these.
/// The one exception is `oid[]` to `int4[]`, which loses them here and not in PostgreSQL.
fn rebound(lower: Vec<i32>, items: Vec<Value>, to: &Type) -> Value {
    let unconverted = to.element().is_some_and(|e| matches!(e.base(), Type::Int2 | Type::Oid | Type::Reg(_)));
    if unconverted { Value::BoundedArray(lower, items) } else { Value::array_with_bounds(lower, items) }
}

pub fn cast_value_ctx(v: Value, to: &Type, typmod: i32, explicit: bool) -> SqlResult<Value> {
    if v.is_null() {
        return Ok(Value::Null);
    }
    // The binder checks domain constraints (CoerceToDomain); the value is a base-type value.
    if let Type::Domain(oid) = to {
        let (base, dmod) = pgmem_types::usertype::domain_base(*oid).unwrap_or((Type::Unknown, -1));
        return cast_value_ctx(v, &base, if typmod >= 0 { typmod } else { dmod }, explicit);
    }
    // A bounded array keeps its bounds through element conversions.
    if let (Value::BoundedArray(lb, items), Type::Array(_)) = (&v, to) {
        let lb = lb.clone();
        let out = cast_value_ctx(Value::Array(items.clone()), to, typmod, explicit)?;
        return Ok(match out {
            Value::Array(items) => rebound(lb, items, to),
            other => other,
        });
    }
    // A bounded array prints with its bounds (`[0:1]={1,2}`).
    if matches!(v, Value::BoundedArray(..)) && (to.is_string() || *to == Type::CiText) {
        return convert(Value::Text(text::encode(&v, &v.natural_type())?), to);
    }
    // An integer becomes its low n bits (`bitfromint4(int, n)`).
    if *to == Type::Bit
        && let Some(n) = v.as_i64()
    {
        let width = usize::try_from(typmod.max(1)).unwrap_or(1);
        let bits: String = (0..width).rev().map(|i| if i < 64 && (n >> i) & 1 == 1 { '1' } else { '0' }).collect();
        return Ok(Value::Bit(bits));
    }
    // `ArrayCoerceExpr`: every element is converted, with the array's typmod. Inner dimensions
    // are nested arrays of the same type.
    let out = match (v.unbounded(), to) {
        (Value::Array(items), Type::Array(elem)) => {
            let element = |i| match i {
                Value::Array(_) => cast_value_ctx(i, to, typmod, explicit),
                i => cast_value_ctx(i.into_item(), elem, typmod, explicit).map(Value::into_element),
            };
            return Ok(Value::Array(items.into_iter().map(element).collect::<SqlResult<_>>()?));
        }
        (v, _) => convert(v, to)?,
    };
    match (out, to) {
        // An array read from text.
        (v @ (Value::Array(_) | Value::BoundedArray(..)), Type::Array(_)) if typmod >= 0 => cast_value_ctx(v, to, typmod, explicit),
        (v, _) => apply_typmod(v, to, typmod, explicit),
    }
}

fn int_out_of_range(to: &Type) -> SqlError {
    match to {
        Type::Int2 => SqlError::out_of_range("smallint"),
        Type::Int8 => SqlError::out_of_range("bigint"),
        _ => SqlError::out_of_range("integer"),
    }
}

fn make_int(n: i64, to: &Type) -> SqlResult<Value> {
    Ok(match to {
        Type::Int2 => Value::Int2(i16::try_from(n).map_err(|_| int_out_of_range(to))?),
        Type::Int4 => Value::Int4(i32::try_from(n).map_err(|_| int_out_of_range(to))?),
        _ => Value::Int8(n),
    })
}

/// float → integer rounds half to even (`rint`), as Postgres does.
fn float_to_int(f: f64, to: &Type) -> SqlResult<Value> {
    if f.is_nan() || f.is_infinite() {
        return Err(int_out_of_range(to));
    }
    let r = f.round_ties_even();
    if r < -9.223_372_036_854_776e18 || r >= 9.223_372_036_854_776e18 {
        return Err(int_out_of_range(to));
    }
    #[allow(clippy::cast_possible_truncation)]
    make_int(r as i64, to)
}

/// [`Type::is_padded`].
pub fn is_padded(t: &Type) -> bool {
    t.is_padded()
}

/// Strips a bpchar value's padding (Postgres' `rtrim1`, used by bpchar → text); in an array, each element's.
pub fn bpchar_trim(v: Value) -> Value {
    v.without_padding()
}

/// Whether the conversion of `from` to `to` drops the padding of a `char(n)` (`rtrim1`): it is one, and `to`
/// another string type, or they are arrays of such types. Not to `"char"`, which takes the first character,
/// also a space. [`cast_value_ctx`] can't tell, as it knows only the value.
pub(crate) fn drops_padding(from: &Type, to: &Type) -> bool {
    match (from.base(), to.base()) {
        (Type::Bpchar, to) => matches!(to, Type::Text | Type::Varchar | Type::Name | Type::CiText),
        (Type::Array(from), Type::Array(to)) => from.base() == Type::Bpchar && drops_padding(&from, &to),
        _ => false,
    }
}

/// [`cast_value_ctx`] of a value of type `from`, as an assignment converts it.
pub(crate) fn assign_value(v: Value, from: &Type, to: &Type, typmod: i32) -> SqlResult<Value> {
    let v = if drops_padding(from, to) { bpchar_trim(v) } else { v };
    cast_value_ctx(v, to, typmod, false)
}

/// The name of [`bpchar_trim_fn`] where it makes a value to compare, not one of type `text`.
pub(crate) const UNPADDED: &str = "__pgmem_unpadded";

pub fn bpchar_trim_fn(a: &[Value], _: &crate::eval::EvalCtx) -> SqlResult<Value> {
    Ok(bpchar_trim(a[0].clone()))
}

/// `int2vector` / `oidvector` → text: space-separated, no braces.
pub fn vector_text_fn(a: &[Value], _: &crate::eval::EvalCtx) -> SqlResult<Value> {
    let Value::Array(items) = a[0].clone().unbounded() else { return Ok(a[0].clone()) };
    Ok(Value::Text(items.iter().map(|i| text::encode(i, &i.natural_type())).collect::<SqlResult<Vec<_>>>()?.join(" ")))
}

/// `int2vector` / `oidvector` → array: the same elements with lower bound 0, in one dimension also when
/// there are none.
pub fn vector_array_fn(a: &[Value], _: &crate::eval::EvalCtx) -> SqlResult<Value> {
    Ok(match a[0].clone().unbounded() {
        Value::Array(items) => Value::BoundedArray(vec![0], items),
        other => other,
    })
}

/// `int8` → `oid`: the value must fit in 32 bits (negative values wrap, as in Postgres).
fn int_to_oid(n: i64) -> SqlResult<u32> {
    if !(-2_147_483_648..=4_294_967_295).contains(&n) {
        return Err(SqlError::out_of_range("OID"));
    }
    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    Ok(n as u32)
}

fn convert(v: Value, to: &Type) -> SqlResult<Value> {
    use Value as V;
    let from_ty = v.natural_type();
    if from_ty == *to && !matches!(v, V::Array(_)) {
        return Ok(v);
    }
    Ok(match (v, to) {
        (V::Text(s) | V::Json(s) | V::CiText(s), t) => text::decode(&s, t)?,
        (v, Type::CiText) => match convert(v, &Type::Text)? {
            V::Text(s) => V::CiText(s),
            other => other,
        },
        (V::HStore(pairs), t @ (Type::Json | Type::Jsonb)) => crate::funcs::hstore::json_value(&pairs, t)?,
        (v @ V::Array(_), Type::HStore) => crate::funcs::hstore::from_pairs(&v)?,
        (V::Range(r), Type::Multirange(o)) => V::Multirange(*o, pgmem_types::range::normalize(vec![*r])?),
        (V::Bit(b), Type::Bit | Type::VarBit) => V::Bit(b),
        (V::Bit(b), t @ (Type::Int4 | Type::Int8)) => {
            let width = if *t == Type::Int4 { 32 } else { 64 };
            if b.len() > width {
                return Err(int_out_of_range(t));
            }
            let n = u64::from_str_radix(if b.is_empty() { "0" } else { &b }, 2).unwrap_or(0);
            #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
            if width == 32 { V::Int4(n as u32 as i32) } else { V::Int8(n as i64) }
        }
        (V::Inet(ip, bits), Type::Cidr) => V::Inet(pgmem_types::netbits::masked(&ip, bits, false), bits),
        (V::Inet(ip, bits), Type::Inet) => V::Inet(ip, bits),
        (V::Inet(ip, bits), Type::Text | Type::Varchar) => V::Text(format!("{ip}/{bits}")),
        (V::MacAddr(b), Type::MacAddr8) if b.len() == 6 => V::MacAddr([&b[..3], &[0xff, 0xfe], &b[3..]].concat()),
        (V::MacAddr(b), Type::MacAddr) if b.len() == 8 => {
            if b[3] != 0xff || b[4] != 0xfe {
                return Err(SqlError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "macaddr8 data out of range to convert to macaddr")
                    .with_hint("Only addresses that have FF and FE as values in the 4th and 5th bytes from the left, for example xx:xx:xx:ff:fe:xx:xx:xx, are eligible to be converted from macaddr8 to macaddr."));
            }
            V::MacAddr([&b[..3], &b[5..]].concat())
        }
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Money) => {
            V::Money(v.as_i64().unwrap_or_default().checked_mul(100).ok_or_else(|| SqlError::out_of_range("money"))?)
        }
        (V::Numeric(n), Type::Money) => {
            let cents = n.mul(&Numeric::from_i64(100)).round(0);
            V::Money(cents.to_i64().ok_or_else(|| SqlError::out_of_range("money"))?)
        }
        (V::Money(c), Type::Numeric) => V::Numeric(Numeric::from_i64(c).div(&Numeric::from_i64(100))?.round(2)),
        (V::Oid(o) | V::Reg(_, o, _), Type::Oid) => V::Oid(o),
        (V::Oid(o) | V::Reg(_, o, _), Type::Int8) => V::Int8(i64::from(o)),
        #[allow(clippy::cast_possible_wrap)]
        (V::Oid(o) | V::Reg(_, o, _), Type::Int4) => V::Int4(o as i32),
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Oid) => V::Oid(int_to_oid(v.as_i64().unwrap_or_default())?),
        // `text::decode` reads both as an `Int8`, which reads back as itself. PL/pgSQL also passes
        // integers no binder has checked: PostgreSQL converts them through the type's text input.
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), t @ (Type::Xid | Type::Cid)) => {
            text::decode(&v.as_i64().unwrap_or_default().to_string(), t)?
        }
        (v, t @ (Type::Varchar | Type::Bpchar | Type::Name | Type::Char | Type::Json)) => {
            let s = match &v {
                V::Bool(b) => (if *b { "true" } else { "false" }).to_owned(),
                other => text::encode(other, &other.natural_type())?,
            };
            text::decode(&s, t)?
        }
        (v, Type::Text) => V::Text(match &v {
            V::Bool(b) => (if *b { "true" } else { "false" }).to_owned(),
            other => text::encode(other, &other.natural_type())?,
        }),
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), t @ (Type::Int2 | Type::Int4 | Type::Int8)) => {
            make_int(v.as_i64().unwrap_or_default(), t)?
        }
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Float8) =>
        {
            #[allow(clippy::cast_precision_loss)]
            V::Float8(v.as_i64().unwrap_or_default() as f64)
        }
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Float4) =>
        {
            #[allow(clippy::cast_precision_loss)]
            V::Float4(v.as_i64().unwrap_or_default() as f32)
        }
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Numeric) => V::Numeric(Numeric::from_i64(v.as_i64().unwrap_or_default())),
        (v @ (V::Int2(_) | V::Int4(_) | V::Int8(_)), Type::Bool) => V::Bool(v.as_i64().unwrap_or_default() != 0),
        (V::Float4(f), Type::Float8) => V::Float8(f64::from(f)),
        #[allow(clippy::cast_possible_truncation)]
        (V::Float8(f), Type::Float4) => {
            let r = f as f32;
            if r.is_infinite() && !f.is_infinite() {
                return Err(SqlError::new(code::NUMERIC_VALUE_OUT_OF_RANGE, "value out of range: overflow"));
            }
            V::Float4(r)
        }
        (v @ (V::Float4(_) | V::Float8(_)), t @ (Type::Int2 | Type::Int4 | Type::Int8)) => float_to_int(v.as_f64().unwrap_or_default(), t)?,
        (v @ (V::Float4(_) | V::Float8(_)), Type::Numeric) => V::Numeric(Numeric::from_f64(v.as_f64().unwrap_or_default())?),
        (V::Numeric(n), t @ (Type::Int2 | Type::Int4 | Type::Int8)) => {
            if n.is_nan() {
                return Err(SqlError::feature_not_supported(format!("cannot convert NaN to {}", t.name())));
            }
            if n.is_infinite() {
                return Err(SqlError::feature_not_supported(format!("cannot convert infinity to {}", t.name())));
            }
            make_int(n.to_i64().ok_or_else(|| int_out_of_range(t))?, t)?
        }
        (V::Numeric(n), Type::Float8) => V::Float8(n.to_f64()),
        #[allow(clippy::cast_possible_truncation)]
        (V::Numeric(n), Type::Float4) => V::Float4(n.to_f64() as f32),
        (V::Bool(b), Type::Int4) => V::Int4(i32::from(b)),
        (V::Date(d), Type::Timestamp) => V::Timestamp(date_to_micros(d)?),
        // timestamptz ↔ local types go through the session time zone.
        (V::Date(d), Type::Timestamptz) => V::Timestamptz(date_to_utc(d)?),
        (V::Timestamp(t), Type::Timestamptz) => V::Timestamptz(zone::try_from_local(t)?),
        (V::Timestamptz(t), Type::Timestamp) => V::Timestamp(zone::to_local(t)),
        (V::Timestamp(t), Type::Date) => V::Date(micros_to_date(t)),
        (V::Timestamptz(t), Type::Date) => V::Date(micros_to_date(zone::to_local(t))),
        (V::Timestamp(t), Type::Time) => V::Time(t.rem_euclid(USECS_PER_DAY)),
        (V::Timestamptz(t), Type::Time) => V::Time(zone::to_local(t).rem_euclid(USECS_PER_DAY)),
        (V::Timestamptz(t), Type::TimeTz) => V::TimeTz(zone::to_local(t).rem_euclid(USECS_PER_DAY), zone::session_offset(t)),
        (V::Time(t), Type::TimeTz) => V::TimeTz(t, 0),
        (V::TimeTz(t, _), Type::Time) => V::Time(t),
        (V::Time(t), Type::Interval) => V::Interval(pgmem_types::Interval::from_micros(t)),
        (V::Interval(iv), Type::Time) => V::Time(iv.micros.rem_euclid(USECS_PER_DAY)),
        (V::Jsonb(j), t) => jsonb_to_scalar(&j, t)?,
        // `ConvertRowtypeExpr`: the parent's columns, by name.
        (V::Record(from, items), Type::Composite(oid)) if pgmem_types::usertype::row_converts(from, *oid) => {
            let own = crate::usertypes::composite_fields(from);
            let value = |name: &str| own.iter().position(|f| f.name == name).and_then(|i| items.get(i).cloned()).unwrap_or(V::Null);
            V::Record(*oid, crate::usertypes::composite_fields(*oid).iter().map(|f| value(&f.name)).collect())
        }
        (V::Record(_, items), Type::Composite(oid)) => {
            let fields = crate::usertypes::composite_fields(*oid);
            if items.len() != fields.len() {
                let detail = if items.len() < fields.len() { "Input has too few columns." } else { "Input has too many columns." };
                return Err(SqlError::cannot_coerce("record", &to.name()).with_detail(detail));
            }
            V::Record(*oid, items.into_iter().zip(&fields).map(|(i, f)| cast_value(i, &f.ty, f.typmod)).collect::<SqlResult<Vec<_>>>()?)
        }
        // `int2vector` / `oidvector` hold their elements as an array.
        (V::Array(items), Type::Int2Vector | Type::OidVector) => {
            let elem = to.element().cloned().unwrap_or(Type::Int2);
            V::Array(items.into_iter().map(|i| cast_value(i, &elem, -1)).collect::<SqlResult<Vec<_>>>()?)
        }
        // Still the row of its own type, which knows its fields' types (a comparison needs them).
        (row @ V::Record(..), Type::Record) => row,
        (v, t) => return Err(SqlError::cannot_coerce(&v.natural_type().name(), &t.name())),
    })
}

/// `jsonb::int`, `jsonb::bool`, ...: only from a JSON scalar of the matching kind.
fn jsonb_to_scalar(j: &pgmem_types::Jsonb, to: &Type) -> SqlResult<Value> {
    use pgmem_types::jsonval::J;
    let wrong = |want: &str| SqlError::new(code::INVALID_PARAMETER_VALUE, format!("cannot cast jsonb {} to type {want}", j.type_name()));
    match (j.as_value(), to) {
        (J::Bool(b), Type::Bool) => Ok(Value::Bool(*b)),
        (J::Number(n), t @ (Type::Int2 | Type::Int4 | Type::Int8 | Type::Float4 | Type::Float8 | Type::Numeric)) => {
            cast_value(Value::Numeric(Numeric::parse(&n.to_string())?), t, -1)
        }
        (_, t) => Err(wrong(&t.name())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts() {
        assert_eq!(cast_context(&Type::Int4, &Type::Int8), Some(CoercionContext::Implicit));
        assert_eq!(cast_context(&Type::Int8, &Type::Int4), Some(CoercionContext::Assignment));
        assert_eq!(cast_context(&Type::Int4, &Type::Text), Some(CoercionContext::Assignment));
        assert_eq!(cast_context(&Type::Text, &Type::Int4), Some(CoercionContext::Explicit));
        assert_eq!(cast_context(&Type::Uuid, &Type::Int4), None);
        assert_eq!(cast_context(&Type::Int4, &Type::CiText), Some(CoercionContext::Assignment));
        assert_eq!(cast_context(&Type::CiText, &Type::Int4), Some(CoercionContext::Explicit));
        assert_eq!(cast_context(&Type::HStore, &Type::Int4), None);
        assert_eq!(cast_context(&Type::array_of(Type::Varchar), &Type::HStore), None);
    }

    #[test]
    fn conversions() {
        assert_eq!(cast_value(Value::Float8(2.5), &Type::Int4, -1).ok(), Some(Value::Int4(2)));
        assert_eq!(cast_value(Value::Float8(3.5), &Type::Int4, -1).ok(), Some(Value::Int4(4)));
        assert_eq!(cast_value(Value::Int8(1 << 40), &Type::Int4, -1).expect_err("range").message, "integer out of range");
        assert_eq!(cast_value(Value::Text("12".into()), &Type::Int8, -1).ok(), Some(Value::Int8(12)));
        assert_eq!(cast_value(Value::Bool(true), &Type::Text, -1).ok(), Some(Value::Text("true".into())));
        assert_eq!(cast_value(Value::Text("abcdef".into()), &Type::Text, varchar_typmod(3)).ok(), Some(Value::Text("abc".into())));
        assert_eq!(
            cast_value_ctx(Value::Text("abcdef".into()), &Type::Text, varchar_typmod(3), false).expect_err("too long").code,
            "22001"
        );
    }
}
