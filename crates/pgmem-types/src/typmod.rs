//! Type modifiers (`varchar(n)`, `numeric(p, s)`, `interval day`): their encoding, and what they do to a value.

use crate::datetime::IntervalRange;
use crate::{SqlError, SqlResult, Type, Value, code, text, usertype};

/// What the input function of `ty` makes of `s` when it is given a type modifier: the text is read with it,
/// and the value cut or refused.
pub fn input(s: &str, ty: &Type, typmod: i32) -> SqlResult<Value> {
    apply(text::decode_typmod(s, ty, typmod)?, ty, typmod)
}

/// Applies a modifier to a value just read: to each element of an array, and a domain's own when there is
/// no other.
pub fn apply(v: Value, ty: &Type, typmod: i32) -> SqlResult<Value> {
    match ty {
        Type::Domain(oid) => {
            let (base, own) = usertype::domain_base(*oid).unwrap_or((Type::Unknown, -1));
            apply(v, &base, if typmod >= 0 { typmod } else { own })
        }
        Type::Array(elem) if typmod >= 0 || elem.is_domain() => {
            // Inner dimensions are nested arrays of the same type, unless the elements are arrays themselves.
            let nested = !matches!(elem.base(), Type::Array(_) | Type::Int2Vector | Type::OidVector);
            let element = |i| {
                let inner = nested && matches!(i, Value::Array(_));
                apply(i, if inner { ty } else { elem }, typmod)
            };
            let all = |items: Vec<Value>| items.into_iter().map(element).collect::<SqlResult<_>>();
            Ok(match v {
                Value::Array(items) => Value::Array(all(items)?),
                Value::BoundedArray(lower, items) => Value::BoundedArray(lower, all(items)?),
                other => other,
            })
        }
        _ => apply_typmod(v, ty, typmod, false),
    }
}

/// Postgres typmod encodings: `varchar(n)` is `n + 4`; `numeric(p, s)` is
/// `((p << 16) | (s & 0x7ff)) + 4` (the scale may be negative, as of Postgres 15).
pub fn varchar_typmod(n: i64) -> i32 {
    i32::try_from(n + 4).unwrap_or(-1)
}

pub fn numeric_typmod(p: i64, s: i64) -> i32 {
    i32::try_from(((p << 16) | (s & 0x7ff)) + 4).unwrap_or(-1)
}

/// `(precision, scale)` of a `numeric` typmod (`numeric_typmod_precision` / `_scale`).
pub fn numeric_typmod_parts(typmod: i32) -> (i32, i32) {
    let t = typmod - 4;
    ((t >> 16) & 0xffff, ((t & 0x7ff) ^ 1024) - 1024)
}

/// Rounds microseconds to `precision` fractional digits (0..=6).
pub(crate) fn round_micros(t: i64, precision: i32) -> i64 {
    let Ok(p) = u32::try_from(precision) else { return t };
    if p >= 6 {
        return t;
    }
    let scale = 10i64.pow(6 - p);
    let half = scale / 2;
    if t >= 0 { (t + half) / scale * scale } else { -((-t + half) / scale * scale) }
}

/// Applies a modifier to a value of the scalar type `to`. `explicit` casts cut what is too long; input and
/// assignment refuse it.
pub fn apply_typmod(v: Value, to: &Type, typmod: i32, explicit: bool) -> SqlResult<Value> {
    if typmod < 0 {
        return Ok(v);
    }
    match (v, to) {
        (Value::Text(s), Type::Bpchar) => {
            let len = usize::try_from(typmod - 4).unwrap_or(usize::MAX);
            let n = s.chars().count();
            if n <= len {
                return Ok(Value::Text(format!("{s}{}", " ".repeat(len - n))));
            }
            if explicit || s.chars().skip(len).all(|c| c == ' ') {
                Ok(Value::Text(s.chars().take(len).collect()))
            } else {
                Err(SqlError::new(code::STRING_DATA_RIGHT_TRUNCATION, format!("value too long for type character({len})")))
            }
        }
        (Value::Text(s), Type::Text | Type::Varchar) => {
            let max = usize::try_from(typmod - 4).unwrap_or(usize::MAX);
            if s.chars().count() <= max {
                return Ok(Value::Text(s));
            }
            let truncated: String = s.chars().take(max).collect();
            // Trailing spaces may be dropped silently even on assignment.
            if explicit || s.chars().skip(max).all(|c| c == ' ') {
                Ok(Value::Text(truncated))
            } else {
                Err(SqlError::new(code::STRING_DATA_RIGHT_TRUNCATION, format!("value too long for type character varying({max})")))
            }
        }
        (Value::Numeric(n), Type::Numeric) => {
            let (precision, scale) = numeric_typmod_parts(typmod);
            Ok(Value::Numeric(n.apply_typmod(precision, scale)?))
        }
        // Fractional-second precision (`AdjustTimestampForTypmod`): round half away from zero.
        (Value::Timestamp(t), Type::Timestamp) if t != i64::MAX && t != i64::MIN => Ok(Value::Timestamp(round_micros(t, typmod))),
        (Value::Timestamptz(t), Type::Timestamptz) if t != i64::MAX && t != i64::MIN => Ok(Value::Timestamptz(round_micros(t, typmod))),
        (Value::Time(t), Type::Time) => Ok(Value::Time(round_micros(t, typmod))),
        (Value::TimeTz(t, z), Type::TimeTz) => Ok(Value::TimeTz(round_micros(t, typmod), z)),
        (Value::Bit(b), Type::Bit | Type::VarBit) => {
            let n = usize::try_from(typmod).unwrap_or(usize::MAX);
            let fixed = *to == Type::Bit;
            if b.len() == n || (!fixed && b.len() < n) {
                return Ok(Value::Bit(b));
            }
            if explicit {
                // Explicit casts truncate (and bit(n) pads with zeros).
                let mut out: String = b.chars().take(n).collect();
                if fixed {
                    while out.len() < n {
                        out.push('0');
                    }
                }
                return Ok(Value::Bit(out));
            }
            Err(if fixed {
                SqlError::new(code::STRING_DATA_LENGTH_MISMATCH, format!("bit string length {} does not match type bit({n})", b.len()))
            } else {
                SqlError::new(code::STRING_DATA_RIGHT_TRUNCATION, format!("bit string too long for type bit varying({n})"))
            })
        }
        (Value::Interval(iv), Type::Interval) => {
            let (fields, precision) = IntervalRange::of_typmod(typmod);
            let iv = iv.restricted(fields);
            if iv.is_infinite() {
                return Ok(Value::Interval(iv));
            }
            Ok(Value::Interval(crate::Interval { micros: round_micros(iv.micros, precision), ..iv }))
        }
        (v, _) => Ok(v),
    }
}
