use crate::datetime::Interval;
use crate::json::Jsonb;
use crate::numeric::Numeric;
use crate::{SqlError, SqlResult, Type};
use std::cmp::Ordering;

/// A runtime SQL value. `Null` is untyped; the static type of a column or expression lives in
/// the plan, not in the value.
#[derive(Clone, Debug, PartialEq)]
pub enum Value {
    Null,
    Bool(bool),
    Int2(i16),
    Int4(i32),
    Int8(i64),
    Float4(f32),
    Float8(f64),
    Numeric(Numeric),
    Text(String),
    Bytea(Vec<u8>),
    Uuid([u8; 16]),
    /// Days since 2000-01-01.
    Date(i32),
    /// Microseconds since midnight.
    Time(i64),
    /// Microseconds since midnight and the zone offset in seconds east of UTC.
    TimeTz(i64, i32),
    /// Microseconds since 2000-01-01 00:00:00 (no time zone).
    Timestamp(i64),
    /// Microseconds since 2000-01-01 00:00:00 UTC (Postgres' internal representation).
    Timestamptz(i64),
    Interval(Interval),
    Jsonb(Jsonb),
    /// A `json` value: validated text, kept exactly as written.
    Json(String),
    Oid(u32),
    /// A `tid`: block number and item (line pointer) number.
    Tid(u32, u16),
    /// A `reg*` value: the OID and the name it had when the value was made. In a session the
    /// output functions print the name the OID has then ([`crate::context::RegNames`]).
    Reg(crate::RegKind, u32, String),
    /// A one-dimensional array; elements may be `Null`.
    Array(Vec<Value>),
    /// An array with a lower bound other than 1 in some dimension (`'[2:4]={1,2,3}'`): the
    /// lower bound of each dimension, then the elements as in `Array`. Functions that ignore
    /// bounds see it as a plain `Array`. Without elements it still has its dimensions, as an empty
    /// `int2vector` cast to `int2[]` does (`[0:-1]`); an `Array` without items has none.
    BoundedArray(Vec<i32>, Vec<Value>),
    /// An array that is one element of the array it is in, whose element type is a domain over an
    /// array (or `int2vector`, `oidvector`): `{"{1,2}"}`, where a plain `Array` would be an inner
    /// dimension, `{{1,2}}`. Only the items of `Array` and `BoundedArray` are of this kind:
    /// [`Value::into_element`] puts a value in an array, [`Value::into_item`] takes it out.
    ArrayElement(Box<Value>),
    /// An enum value: the enum type's OID and the label's OID (`pg_enum.oid`), so renaming a
    /// label changes stored values too, as in Postgres.
    Enum(u32, u32),
    /// A composite value: its type's OID (`record` for anonymous rows) and the fields.
    Record(u32, Vec<Value>),
    /// `citext`: text compared case-insensitively.
    CiText(String),
    /// `hstore`: keys in hstore order (shorter first, then bytewise), unique.
    HStore(Vec<(String, Option<String>)>),
    /// A bit string, as `0` / `1` characters.
    Bit(String),
    /// `money`, in cents.
    Money(i64),
    /// `inet` / `cidr`: address and netmask length.
    Inet(std::net::IpAddr, u8),
    /// `macaddr` (6 bytes) / `macaddr8` (8 bytes).
    MacAddr(Vec<u8>),
    Range(Box<crate::range::Range>),
    /// A multirange: its type's OID and its ranges, canonical (sorted, non-overlapping, no
    /// empty ranges).
    Multirange(u32, Vec<crate::range::Range>),
    TsVector(crate::tsvector::TsVector),
    TsQuery(crate::tsquery::TsQuery),
}

impl Value {
    pub fn is_null(&self) -> bool {
        matches!(self, Value::Null)
    }

    /// An array with the given lower bounds: `BoundedArray` unless every bound is 1. Without elements
    /// it is the array that has no dimensions (`construct_empty_array`).
    pub fn array_with_bounds(lower: Vec<i32>, items: Vec<Value>) -> Value {
        if crate::binary::no_elements(&items) {
            Value::Array(Vec::new())
        } else if lower.iter().all(|b| *b == 1) {
            Value::Array(items)
        } else {
            Value::BoundedArray(lower, items)
        }
    }

    /// A bounded array as a plain one (the bounds dropped, and without elements the dimensions too);
    /// other values unchanged.
    pub fn unbounded(self) -> Value {
        match self {
            Value::BoundedArray(_, items) if crate::binary::no_elements(&items) => Value::Array(Vec::new()),
            Value::BoundedArray(_, items) => Value::Array(items),
            other => other,
        }
    }

    /// This value as an element of an array.
    #[must_use]
    pub fn into_element(self) -> Value {
        match self {
            Value::Array(_) | Value::BoundedArray(..) => Value::ArrayElement(Box::new(self)),
            other => other,
        }
    }

    /// An element of an array as a value of its own.
    #[must_use]
    pub fn into_item(self) -> Value {
        match self {
            Value::ArrayElement(v) => *v,
            other => other,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Value::Bool(b) => Some(*b),
            _ => None,
        }
    }

    /// Integer value widened to i64, if this is an integer.
    pub fn as_i64(&self) -> Option<i64> {
        match self {
            Value::Int2(n) => Some(i64::from(*n)),
            Value::Int4(n) => Some(i64::from(*n)),
            Value::Int8(n) => Some(*n),
            _ => None,
        }
    }

    /// Numeric value widened to f64, if this is any number.
    pub fn as_f64(&self) -> Option<f64> {
        match self {
            Value::Float4(f) => Some(f64::from(*f)),
            Value::Float8(f) => Some(*f),
            Value::Numeric(n) => Some(n.to_f64()),
            #[allow(clippy::cast_precision_loss)]
            other => other.as_i64().map(|n| n as f64),
        }
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Value::Text(s) | Value::Json(s) | Value::CiText(s) => Some(s),
            _ => None,
        }
    }

    /// SQL truthiness for WHERE / ON / HAVING / CHECK: only `true` passes; NULL does not.
    pub fn is_true(&self) -> bool {
        matches!(self, Value::Bool(true))
    }

    /// A short description of the variant, for internal error messages.
    pub fn kind(&self) -> &'static str {
        match self {
            Value::Null => "null",
            Value::Bool(_) => "boolean",
            Value::Int2(_) => "smallint",
            Value::Int4(_) => "integer",
            Value::Int8(_) => "bigint",
            Value::Float4(_) => "real",
            Value::Float8(_) => "double precision",
            Value::Numeric(_) => "numeric",
            Value::Text(_) => "text",
            Value::Bytea(_) => "bytea",
            Value::Uuid(_) => "uuid",
            Value::Date(_) => "date",
            Value::Time(_) => "time without time zone",
            Value::TimeTz(..) => "time with time zone",
            Value::Timestamp(_) => "timestamp without time zone",
            Value::Timestamptz(_) => "timestamp with time zone",
            Value::Interval(_) => "interval",
            Value::Jsonb(_) => "jsonb",
            Value::Json(_) => "json",
            Value::Oid(_) => "oid",
            Value::Tid(..) => "tid",
            Value::Reg(k, ..) => k.typname(),
            Value::Array(_) | Value::BoundedArray(..) | Value::ArrayElement(_) => "array",
            Value::Enum(..) => "enum",
            Value::Record(..) => "record",
            Value::Range(_) => "range",
            Value::Bit(_) => "bit",
            Value::CiText(_) => "citext",
            Value::HStore(_) => "hstore",
            Value::Money(_) => "money",
            Value::Inet(..) => "inet",
            Value::MacAddr(_) => "macaddr",
            Value::Multirange(..) => "multirange",
            Value::TsVector(_) => "tsvector",
            Value::TsQuery(_) => "tsquery",
        }
    }

    /// A hashable, type-tagged key used for DISTINCT, GROUP BY, UNIQUE and set operations.
    /// Values that compare equal under [`compare_values`] produce equal keys within a type
    /// family (integers of different widths share a key; so do floats with integers of the
    /// same value only through explicit coercion in the binder).
    pub fn group_key(&self) -> GroupKey {
        match self {
            Value::Null => GroupKey::Null,
            Value::Bool(b) => GroupKey::Bool(*b),
            Value::Int2(_) | Value::Int4(_) | Value::Int8(_) => GroupKey::Int(self.as_i64().unwrap_or_default()),
            Value::Float4(_) | Value::Float8(_) => {
                let f = self.as_f64().unwrap_or_default();
                // Postgres treats all NaNs as equal and -0 == 0 for grouping purposes.
                let canon = if f.is_nan() {
                    f64::NAN.to_bits()
                } else if f == 0.0 {
                    0
                } else {
                    f.to_bits()
                };
                GroupKey::Float(canon)
            }
            Value::Numeric(n) => GroupKey::Text(format!("numeric:{}", n.normalized())),
            Value::Text(s) => GroupKey::Text(s.clone()),
            Value::Bytea(b) => GroupKey::Bytes(b.clone()),
            Value::Uuid(u) => GroupKey::Uuid(*u),
            Value::Timestamptz(t) | Value::Timestamp(t) | Value::Time(t) => GroupKey::Int(*t),
            Value::Date(d) => GroupKey::Int(i64::from(*d)),
            Value::TimeTz(t, z) => GroupKey::Int(*t - i64::from(*z) * 1_000_000),
            Value::Interval(iv) => GroupKey::Int128(iv.total_micros_i128()),
            Value::Jsonb(j) => GroupKey::Text(j.group_text()),
            Value::Json(s) => GroupKey::Text(s.clone()),
            Value::Oid(o) | Value::Reg(_, o, _) => GroupKey::Int(i64::from(*o)),
            Value::Tid(b, i) => GroupKey::Int((i64::from(*b) << 16) | i64::from(*i)),
            Value::Array(items) => GroupKey::Array(items.iter().map(Value::group_key).collect()),
            Value::Record(t, items) => GroupKey::Array(row_key(items, &padded_fields(&[(*t, items)]))),
            Value::BoundedArray(lb, items) => GroupKey::Array(
                lb.iter()
                    .map(|b| GroupKey::Int(i64::from(*b)))
                    .chain(std::iter::once(GroupKey::Array(items.iter().map(Value::group_key).collect())))
                    .collect(),
            ),
            // Unlike the key of an inner dimension with the same contents.
            Value::ArrayElement(v) => GroupKey::Array(vec![GroupKey::Bool(true), v.group_key()]),
            Value::Enum(_, label) => GroupKey::Int(i64::from(*label)),
            Value::Range(r) => range_key(r),
            Value::Bit(b) => GroupKey::Text(b.clone()),
            Value::CiText(s) => GroupKey::Text(s.to_lowercase()),
            Value::HStore(pairs) => GroupKey::Array(
                pairs.iter().flat_map(|(k, v)| [GroupKey::Text(k.clone()), v.clone().map_or(GroupKey::Null, GroupKey::Text)]).collect(),
            ),
            Value::Money(m) => GroupKey::Int(*m),
            Value::Inet(ip, bits) => GroupKey::Text(format!("{ip}/{bits}")),
            Value::MacAddr(b) => GroupKey::Bytes(b.clone()),
            Value::Multirange(_, rs) => GroupKey::Array(rs.iter().map(range_key).collect()),
            Value::TsVector(v) => GroupKey::Bytes(v.to_binary()),
            // Queries that differ only in weights or prefix flags are equal (`QTNodeCompare`).
            Value::TsQuery(q) => GroupKey::Bytes(q.without_modifiers().to_binary()),
        }
    }
}

impl Value {
    /// Whether both are stored alike (`datum_image_eq`): floats by their bits, so `-0` is not `0`, and a
    /// NaN is itself.
    pub fn same_image(&self, other: &Value) -> bool {
        let all = |a: &[Value], b: &[Value]| a.len() == b.len() && a.iter().zip(b).all(|(a, b)| a.same_image(b));
        let bound = |a: &Option<Value>, b: &Option<Value>| match (a, b) {
            (Some(a), Some(b)) => a.same_image(b),
            (a, b) => a.is_none() && b.is_none(),
        };
        let range = |a: &crate::range::Range, b: &crate::range::Range| {
            (a.ty, a.empty, a.lower_inc, a.upper_inc) == (b.ty, b.empty, b.lower_inc, b.upper_inc)
                && bound(&a.lower, &b.lower)
                && bound(&a.upper, &b.upper)
        };
        match (self, other) {
            (Value::Float4(a), Value::Float4(b)) => a.to_bits() == b.to_bits(),
            (Value::Float8(a), Value::Float8(b)) => a.to_bits() == b.to_bits(),
            (Value::Array(a), Value::Array(b)) => all(a, b),
            (Value::BoundedArray(at, a), Value::BoundedArray(bt, b)) => at == bt && all(a, b),
            (Value::ArrayElement(a), Value::ArrayElement(b)) => a.same_image(b),
            (Value::Record(at, a), Value::Record(bt, b)) => at == bt && all(a, b),
            (Value::Range(a), Value::Range(b)) => range(a, b),
            (Value::Multirange(at, a), Value::Multirange(bt, b)) => {
                at == bt && a.len() == b.len() && a.iter().zip(b).all(|(a, b)| range(a, b))
            }
            _ => self == other,
        }
    }
}

/// The key of each value of `row`, without the trailing spaces of those at the positions `padded`,
/// whose type is one that [`crate::Type::is_padded`].
pub fn row_key(row: &[Value], padded: &[usize]) -> Vec<GroupKey> {
    let key = |(i, v): (usize, &Value)| if padded.contains(&i) { v.group_key().without_padding() } else { v.group_key() };
    row.iter().enumerate().map(key).collect()
}

/// The places of the fields, in any of `rows` (the type's OID and the fields of each), whose type is one
/// that [`crate::Type::is_padded`]. A row that ends no string with a space has no padding to ignore, so its
/// type is not looked up. An anonymous row without a shape has no types to tell.
fn padded_fields(rows: &[(u32, &[Value])]) -> Vec<usize> {
    if !rows.iter().any(|(_, fields)| fields.iter().any(ends_with_space)) {
        return Vec::new();
    }
    let shapes: Vec<_> = rows.iter().filter_map(|(oid, _)| crate::usertype::lookup(*oid)).collect();
    let places = shapes.iter().flat_map(|t| t.fields().iter().enumerate());
    places.filter(|(_, f)| f.ty.is_padded()).map(|(i, _)| i).collect()
}

fn ends_with_space(v: &Value) -> bool {
    match v {
        Value::Text(s) => s.ends_with(' '),
        Value::Array(items) | Value::BoundedArray(_, items) => items.iter().any(ends_with_space),
        _ => false,
    }
}

fn range_key(r: &crate::range::Range) -> GroupKey {
    let bound = |b: &Option<Value>| b.as_ref().map_or(GroupKey::Null, Value::group_key);
    GroupKey::Array(vec![
        GroupKey::Bool(r.empty),
        bound(&r.lower),
        GroupKey::Bool(r.lower_inc),
        bound(&r.upper),
        GroupKey::Bool(r.upper_inc),
    ])
}

/// See [`Value::group_key`].
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum GroupKey {
    Null,
    Bool(bool),
    Int(i64),
    Int128(i128),
    Float(u64),
    Text(String),
    Bytes(Vec<u8>),
    Uuid([u8; 16]),
    Array(Vec<GroupKey>),
}

impl GroupKey {
    /// The key of a `character(n)`, or of an array of them, which are equal whatever their padding.
    #[must_use]
    pub fn without_padding(self) -> GroupKey {
        match self {
            GroupKey::Text(mut s) => {
                s.truncate(s.trim_end_matches(' ').len());
                GroupKey::Text(s)
            }
            GroupKey::Array(items) => GroupKey::Array(items.into_iter().map(GroupKey::without_padding).collect()),
            other => other,
        }
    }
}

/// Total order over two non-null values of compatible types, following Postgres' btree
/// semantics: numbers compare across widths, floats order NaN above everything, text compares
/// bytewise (the "C" collation), arrays compare elementwise with NULL elements sorting last.
pub fn compare_values(a: &Value, b: &Value) -> SqlResult<Ordering> {
    use Value::*;
    let ord = match (a, b) {
        (ArrayElement(x), ArrayElement(y)) => compare_values(x, y)?,
        (ArrayElement(x), y) if !y.is_null() => compare_values(x, y)?,
        (x, ArrayElement(y)) if !x.is_null() => compare_values(x, y)?,
        (Null, Null) => Ordering::Equal,
        (Null, _) => Ordering::Greater,
        (_, Null) => Ordering::Less,
        (Numeric(x), Numeric(y)) => x.cmp_num(y),
        (Numeric(x), Int2(_) | Int4(_) | Int8(_)) => x.cmp_num(&crate::Numeric::from_i64(b.as_i64().unwrap_or_default())),
        (Int2(_) | Int4(_) | Int8(_), Numeric(y)) => crate::Numeric::from_i64(a.as_i64().unwrap_or_default()).cmp_num(y),
        (Float4(_) | Float8(_), _) | (_, Float4(_) | Float8(_)) if a.as_f64().is_some() && b.as_f64().is_some() => {
            float_cmp(a.as_f64().unwrap_or_default(), b.as_f64().unwrap_or_default())
        }
        (Int2(_) | Int4(_) | Int8(_), Int2(_) | Int4(_) | Int8(_)) => a.as_i64().cmp(&b.as_i64()),
        (Bool(x), Bool(y)) => x.cmp(y),
        (Text(x), Text(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Bytea(x), Bytea(y)) => x.cmp(y),
        (Uuid(x), Uuid(y)) => x.cmp(y),
        (Timestamptz(x), Timestamptz(y)) | (Timestamp(x), Timestamp(y)) | (Time(x), Time(y)) => x.cmp(y),
        (Date(x), Date(y)) => x.cmp(y),
        (TimeTz(x, zx), TimeTz(y, zy)) => (*x - i64::from(*zx) * 1_000_000).cmp(&(*y - i64::from(*zy) * 1_000_000)),
        (Interval(x), Interval(y)) => x.cmp(y),
        (Jsonb(x), Jsonb(y)) => x.total_cmp(y),
        (Json(x), Json(y)) => x.as_bytes().cmp(y.as_bytes()),
        (Oid(x) | Reg(_, x, _), Oid(y) | Reg(_, y, _)) => x.cmp(y),
        (Tid(xb, xi), Tid(yb, yi)) => (xb, xi).cmp(&(yb, yi)),
        (Enum(t, x), Enum(u, y)) if t == u => crate::usertype::compare_enum(*t, *x, *y),
        (Range(x), Range(y)) => crate::range::compare(x, y)?,
        (Bit(x), Bit(y)) => x.cmp(y),
        (CiText(x), CiText(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (CiText(x), Text(y)) | (Text(x), CiText(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
        (HStore(x), HStore(y)) => x.cmp(y),
        (Money(x), Money(y)) => x.cmp(y),
        (Inet(x, xb), Inet(y, yb)) => crate::netbits::compare_inet((x, *xb), (y, *yb)),
        (MacAddr(x), MacAddr(y)) => x.cmp(y),
        (TsVector(x), TsVector(y)) => x.total_cmp(y),
        (TsQuery(x), TsQuery(y)) => x.total_cmp(y),
        (Multirange(_, x), Multirange(_, y)) => crate::range::compare_multi(x, y)?,
        // Composite values compare field by field; two NULL fields are equal and NULL sorts
        // above non-NULL (btree record_cmp semantics). What a field decides, those after it and
        // the number of fields do not change, whatever they are.
        (Record(t, x), Record(u, y)) => {
            let padded = padded_fields(&[(*t, x), (*u, y)]);
            let dissimilar = dissimilar_field(*t, *u);
            for (i, (l, r)) in x.iter().zip(y.iter()).enumerate() {
                if let Some((at, error)) = &dissimilar
                    && *at == i
                {
                    return Err(error.clone());
                }
                let o = if padded.contains(&i) {
                    compare_values(&l.clone().without_padding(), &r.clone().without_padding())?
                } else {
                    compare_values(l, r)?
                };
                if o != Ordering::Equal {
                    return Ok(o);
                }
            }
            if x.len() != y.len() {
                return Err(SqlError::new(crate::code::DATATYPE_MISMATCH, "cannot compare record types with different numbers of columns"));
            }
            Ordering::Equal
        }
        // Dimensions, then bounds, only break ties between equal contents (`array_cmp`).
        (Array(x) | BoundedArray(_, x), Array(y) | BoundedArray(_, y)) => {
            let o = compare_elements(x, y)?;
            if o != Ordering::Equal {
                return Ok(o);
            }
            let bounds = |v: &Value| match v {
                BoundedArray(lb, _) => lb.clone(),
                _ => Vec::new(),
            };
            let (lx, ly) = (bounds(a), bounds(b));
            let n = lx.len().max(ly.len());
            let pad = |l: Vec<i32>| (0..n).map(|i| l.get(i).copied().unwrap_or(1)).collect::<Vec<_>>();
            let shape = |v: &Value, items: &[Value]| {
                let dims = if matches!(v, Array(_)) && items.is_empty() { Vec::new() } else { crate::binary::array_dims(items) };
                (dims.len(), dims)
            };
            shape(a, x).cmp(&shape(b, y)).then_with(|| pad(lx).cmp(&pad(ly)))
        }
        _ => {
            return Err(SqlError::new(crate::code::UNDEFINED_FUNCTION, format!("operator does not exist: {} = {}", a.kind(), b.kind())));
        }
    };
    Ok(ord)
}

/// The first place where the fields of two row types have different types, and the error that comparing
/// them gives. None when there is none, or when either is an anonymous row without a shape.
fn dissimilar_field(t: u32, u: u32) -> Option<(usize, SqlError)> {
    if t == u {
        return None;
    }
    let (t, u) = (crate::usertype::lookup(t)?, crate::usertype::lookup(u)?);
    let mut pairs = t.fields().iter().zip(u.fields()).enumerate();
    let (i, (l, r)) = pairs.find(|(_, (l, r))| !same_type(&l.ty, &r.ty))?;
    let message = format!("cannot compare dissimilar column types {} and {} at record column {}", l.ty.name(), r.ty.name(), i + 1);
    Some((i, SqlError::new(crate::code::DATATYPE_MISMATCH, message)))
}

/// Whether the types are one in PostgreSQL, where an anonymous row is a `record` whatever its shape.
fn same_type(l: &Type, r: &Type) -> bool {
    let record = |t: &Type| match t {
        Type::Composite(oid) => crate::usertype::is_blessed(*oid),
        other => *other == Type::Record,
    };
    match (l, r) {
        (Type::Array(l), Type::Array(r)) => same_type(l, r),
        _ => l == r || (record(l) && record(r)),
    }
}

/// The elements in storage order, whatever the dimensions; then their number.
fn compare_elements(x: &[Value], y: &[Value]) -> SqlResult<Ordering> {
    let (x, y) = (crate::binary::array_flatten(x), crate::binary::array_flatten(y));
    for (l, r) in x.iter().zip(&y) {
        let o = compare_values(l, r)?;
        if o != Ordering::Equal {
            return Ok(o);
        }
    }
    Ok(x.len().cmp(&y.len()))
}

/// Postgres float ordering: NaN equals NaN and sorts above every other value.
pub fn float_cmp(a: f64, b: f64) -> Ordering {
    match (a.is_nan(), b.is_nan()) {
        (true, true) => Ordering::Equal,
        (true, false) => Ordering::Greater,
        (false, true) => Ordering::Less,
        _ => a.partial_cmp(&b).unwrap_or(Ordering::Equal),
    }
}

impl Value {
    /// A `character(n)` without its padding (Postgres' `rtrim1`, used by bpchar → text); of an array, each
    /// element's.
    #[must_use]
    pub fn without_padding(self) -> Value {
        let all = |items: Vec<Value>| items.into_iter().map(Value::without_padding).collect();
        match self {
            Value::Text(s) => Value::Text(s.trim_end_matches(' ').to_owned()),
            Value::Array(items) => Value::Array(all(items)),
            Value::BoundedArray(lower, items) => Value::BoundedArray(lower, all(items)),
            other => other,
        }
    }

    /// Returns the type a value naturally has when no static type is known (used for
    /// literals and set-returning helpers).
    pub fn natural_type(&self) -> Type {
        match self {
            Value::Null => Type::Unknown,
            Value::Bool(_) => Type::Bool,
            Value::Int2(_) => Type::Int2,
            Value::Int4(_) => Type::Int4,
            Value::Int8(_) => Type::Int8,
            Value::Float4(_) => Type::Float4,
            Value::Float8(_) => Type::Float8,
            Value::Numeric(_) => Type::Numeric,
            Value::Text(_) => Type::Text,
            Value::Bytea(_) => Type::Bytea,
            Value::Uuid(_) => Type::Uuid,
            Value::Date(_) => Type::Date,
            Value::Time(_) => Type::Time,
            Value::TimeTz(..) => Type::TimeTz,
            Value::Timestamp(_) => Type::Timestamp,
            Value::Timestamptz(_) => Type::Timestamptz,
            Value::Interval(_) => Type::Interval,
            Value::Jsonb(_) => Type::Jsonb,
            Value::Json(_) => Type::Json,
            Value::Oid(_) => Type::Oid,
            Value::Tid(..) => Type::Tid,
            Value::Reg(k, ..) => Type::Reg(*k),
            Value::Array(items) | Value::BoundedArray(_, items) => {
                match items.iter().find(|v| !v.is_null()).map_or(Type::Text, Value::natural_type) {
                    // A dimension more is no other type.
                    array @ Type::Array(_) => array,
                    elem => Type::array_of(elem),
                }
            }
            Value::ArrayElement(v) => v.natural_type(),
            Value::Enum(t, _) => Type::Enum(*t),
            Value::Record(crate::usertype::RECORD_OID, _) => Type::Record,
            Value::Record(t, _) if crate::usertype::is_blessed(*t) => Type::Record,
            Value::Record(t, _) => Type::Composite(*t),
            Value::Range(r) => Type::Range(r.ty),
            Value::Bit(_) => Type::VarBit,
            Value::CiText(_) => Type::CiText,
            Value::HStore(_) => Type::HStore,
            Value::Money(_) => Type::Money,
            Value::Inet(..) => Type::Inet,
            Value::MacAddr(b) => {
                if b.len() == 8 {
                    Type::MacAddr8
                } else {
                    Type::MacAddr
                }
            }
            Value::Multirange(t, _) => Type::Multirange(*t),
            Value::TsVector(_) => Type::TsVector,
            Value::TsQuery(_) => Type::TsQuery,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_compare_without_the_padding_of_their_char_fields() {
        let field = |name: &str, ty| crate::usertype::Field { id: 0, name: name.into(), ty, typmod: -1, collation: None, ndims: 0 };
        let shape =
            crate::usertype::bless(vec![field("c", Type::Bpchar), field("t", Type::Text), field("a", Type::array_of(Type::Bpchar))]);
        let text = |s: &str| Value::Text(s.into());
        let row = |c: &str, t: &str, a: &str| Value::Record(shape, vec![text(c), text(t), Value::Array(vec![text(a)])]);
        let same = |x: &Value, y: &Value| {
            let equal = compare_values(x, y).expect("comparable").is_eq();
            assert_eq!(x.group_key() == y.group_key(), equal, "{x:?} and {y:?}");
            equal
        };
        assert!(same(&row("a  ", "t", "e "), &row("a", "t", "e")));
        assert!(!same(&row("a", "t ", "e"), &row("a", "t", "e")));
        let nest = |v| Value::Record(crate::usertype::RECORD_OID, vec![v]);
        assert!(same(&nest(row("a  ", "t", "e")), &nest(row("a", "t", "e"))));
        assert!(!same(&nest(text("a ")), &nest(text("a"))));
    }

    #[test]
    fn cross_width_integer_compare() {
        assert_eq!(compare_values(&Value::Int4(3), &Value::Int8(3)).ok(), Some(Ordering::Equal));
        assert_eq!(compare_values(&Value::Int2(1), &Value::Int8(3)).ok(), Some(Ordering::Less));
    }

    #[test]
    fn nan_sorts_last() {
        assert_eq!(compare_values(&Value::Float8(f64::NAN), &Value::Float8(1e300)).ok(), Some(Ordering::Greater));
        assert_eq!(compare_values(&Value::Float8(f64::NAN), &Value::Float8(f64::NAN)).ok(), Some(Ordering::Equal));
    }

    #[test]
    fn mismatched_types_error() {
        assert!(compare_values(&Value::Text("a".into()), &Value::Int4(1)).is_err());
    }

    #[test]
    fn padding_counts_only_where_it_is_not_named() {
        let text = |s: &str| Value::Text(s.into());
        let (short, long) = ([text("a"), text("a")], [text("a  "), text("a  ")]);
        assert_eq!(row_key(&short, &[0, 1]), row_key(&long, &[0, 1]));
        assert_ne!(row_key(&short, &[0]), row_key(&long, &[0]));
        let bounded = |s: &str| [Value::BoundedArray(vec![0], vec![text(s), Value::Null])];
        assert_eq!(row_key(&bounded("a"), &[0]), row_key(&bounded("a "), &[0]));
        assert_ne!(row_key(&bounded("a"), &[0]), row_key(&bounded(" a"), &[0]));
    }

    #[test]
    fn group_keys_unify_integer_widths() {
        assert_eq!(Value::Int4(7).group_key(), Value::Int8(7).group_key());
        assert_eq!(Value::Float8(0.0).group_key(), Value::Float8(-0.0).group_key());
    }

    #[test]
    fn images_tell_floats_apart_by_their_bits() {
        let range = |lower: f64| {
            let (lower, upper) = (Some(Value::Float8(lower)), None);
            crate::range::Range { empty: false, lower, upper, lower_inc: true, upper_inc: false, ty: 1 }
        };
        let holders: [fn(Value) -> Value; 5] = [
            |v| v,
            |v| Value::Array(vec![Value::Null, v]),
            |v| Value::BoundedArray(vec![0], vec![v]),
            |v| Value::Array(vec![Value::Array(vec![v]).into_element()]),
            |v| Value::Record(2249, vec![v]),
        ];
        for hold in holders {
            let (zero, minus, nan) = (hold(Value::Float8(0.0)), hold(Value::Float8(-0.0)), hold(Value::Float8(f64::NAN)));
            assert!(zero.same_image(&zero) && minus.same_image(&minus) && nan.same_image(&nan));
            assert!(!zero.same_image(&minus), "{zero:?}");
        }
        assert!(!Value::Float4(0.0).same_image(&Value::Float4(-0.0)));
        assert!(!Value::Range(Box::new(range(0.0))).same_image(&Value::Range(Box::new(range(-0.0)))));
        assert!(!Value::Multirange(2, vec![range(0.0)]).same_image(&Value::Multirange(2, vec![range(-0.0)])));
        assert!(!Value::Int4(1).same_image(&Value::Int8(1)));
    }

    #[test]
    fn an_element_that_is_an_array_is_no_dimension() {
        let one = Value::Array(vec![Value::Int4(1)]);
        let dimension = Value::Array(vec![one.clone()]);
        let element = Value::Array(vec![one.clone().into_element()]);
        assert_eq!(crate::text::encode(&dimension, &element.natural_type()).ok().as_deref(), Some("{{1}}"));
        assert_eq!(crate::text::encode(&element, &element.natural_type()).ok().as_deref(), Some("{\"{1}\"}"));
        assert_ne!(dimension.group_key(), element.group_key());
        assert_eq!(compare_values(&one, &one.clone().into_element()).ok(), Some(Ordering::Equal));
        assert_eq!(one.clone().into_element().into_item(), one);
        assert_eq!(Value::Null.into_element(), Value::Null);
    }

    #[test]
    fn an_empty_array_with_a_dimension_is_not_the_one_without() {
        let (none, one) = (Value::Array(Vec::new()), Value::BoundedArray(vec![0], Vec::new()));
        assert_eq!(compare_values(&one, &none).ok(), Some(Ordering::Greater));
        assert_eq!(compare_values(&one, &one).ok(), Some(Ordering::Equal));
        assert_eq!(compare_values(&one, &Value::Array(vec![Value::Int4(1)])).ok(), Some(Ordering::Less));
        assert_ne!(one.group_key(), none.group_key());
        let stacked = Value::BoundedArray(vec![1, 0], vec![none.clone()]);
        for v in [one, stacked] {
            assert_eq!(crate::text::encode(&v, &crate::Type::array_of(crate::Type::Int4)).ok().as_deref(), Some("{}"));
            assert_eq!(v.unbounded(), none);
        }
    }
}
