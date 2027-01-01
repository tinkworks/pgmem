//! How long a nested record's text is, without building it.
//!
//! `record_out` doubles the quotes in a field, and a record inside a record is quoted, so the
//! text of `row(row(...))` doubles with every level: 24 levels take 16 MB and 29 take 512 MB in
//! Postgres too. Postgres stops at the 1 GB a string may have. [`check`] fails where Postgres
//! does, but from the lengths alone, so a deeper record costs no more memory than its value.

use crate::usertype::{field_type, record_field_needs_quotes};
use crate::{SqlError, SqlResult, Type, Value, code, stack};

/// `MaxAllocSize`: the most memory Postgres allocates at once.
const MAX_ALLOC: u64 = 0x3fff_ffff;

/// What the text of a value adds to the record or array around it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct Size {
    /// Bytes.
    len: u64,
    /// How many of them are `"` or `\`, which a quoted field or element doubles.
    escaped: u64,
    /// Whether the text must be quoted as a field of a record.
    quoted_in_record: bool,
    /// Whether the text must be quoted as an element of an array.
    quoted_in_array: bool,
    /// Whether that is only for being the word `null`, which it no longer is inside a record.
    null_word: bool,
}

impl Size {
    fn of_text(s: &str) -> Size {
        Size {
            len: s.len() as u64,
            escaped: s.bytes().filter(|b| matches!(b, b'"' | b'\\')).count() as u64,
            quoted_in_record: record_field_needs_quotes(s),
            quoted_in_array: crate::text::array_elem_needs_quotes(s),
            null_word: s.eq_ignore_ascii_case("null"),
        }
    }

    /// Appends a quoted text: two quotes, and a character before each escaped one.
    fn push_quoted(&mut self, s: Size) {
        self.len += s.len + s.escaped + 2;
        self.escaped += 2 * s.escaped + 2;
    }

    fn push_plain(&mut self, s: Size) {
        self.len += s.len;
        self.escaped += s.escaped;
    }
}

/// Fails as Postgres does if a record in `v` (or `v` itself) has a text longer than a string may
/// be. Only records and arrays that contain records are measured: no other text multiplies.
pub(crate) fn check(v: &Value, ty: &Type) -> SqlResult<()> {
    let nested = match v {
        Value::Record(_, fields) => fields.iter().any(holds_record),
        Value::Array(items) | Value::BoundedArray(_, items) => items.iter().any(holds_record),
        _ => false,
    };
    if nested { measure(v, ty).map(|_| ()) } else { Ok(()) }
}

/// Whether `v` is a record or an array of them.
fn holds_record(v: &Value) -> bool {
    match v {
        Value::Record(..) => true,
        Value::Array(items) | Value::BoundedArray(_, items) => items.iter().any(holds_record),
        Value::ArrayElement(array) => holds_record(array),
        _ => false,
    }
}

/// The size of what [`crate::text::render`] returns.
fn measure(v: &Value, ty: &Type) -> SqlResult<Size> {
    match v {
        Value::Record(oid, fields) => measure_record(*oid, fields),
        Value::Array(items) if !matches!(ty, Type::Int2Vector | Type::OidVector) => {
            array_size(measure_items(items, &crate::text::element_type(v, ty))?)
        }
        Value::BoundedArray(_, items) if crate::binary::no_elements(items) => {
            array_size(measure_items(&[], &crate::text::element_type(v, ty))?)
        }
        Value::BoundedArray(lb, items) => {
            let mut size = measure_items(items, &crate::text::element_type(v, ty))?;
            size.len += crate::text::array_bounds(lb, items).len() as u64;
            array_size(size)
        }
        Value::ArrayElement(array) => measure(array, &ty.base()),
        _ => Ok(Size::of_text(&crate::text::render(v, ty)?)),
    }
}

fn measure_record(oid: u32, fields: &[Value]) -> SqlResult<Size> {
    stack::check()?;
    let declared = crate::usertype::lookup(oid);
    // The parentheses quote it in a record; in an array its commas and fields decide.
    let mut out = Size { len: 1, escaped: 0, quoted_in_record: true, quoted_in_array: fields.len() > 1, null_word: false };
    for (n, v) in fields.iter().enumerate() {
        out.len += u64::from(n > 0);
        if !v.is_null() {
            let field = measure(v, &field_type(declared.as_deref(), n, v))?;
            if field.quoted_in_record {
                out.push_quoted(field);
                out.quoted_in_array = true;
            } else {
                out.push_plain(field);
                out.quoted_in_array |= field.quoted_in_array && !field.null_word;
            }
        }
        check_buffer(out.len)?;
    }
    out.len += 1;
    check_buffer(out.len)?;
    Ok(out)
}

/// The elements of an array or of one of its inner dimensions, in their braces.
fn measure_items(items: &[Value], elem: &Type) -> SqlResult<Size> {
    stack::check()?;
    let mut out = Size { len: 2, escaped: 0, quoted_in_record: items.len() > 1, quoted_in_array: true, null_word: false };
    for (i, item) in items.iter().enumerate() {
        out.len += u64::from(i > 0);
        match item {
            Value::Null => out.len += 4,
            Value::Array(inner) => {
                let inner = measure_items(inner, elem)?;
                out.push_plain(inner);
                out.quoted_in_record |= inner.quoted_in_record;
            }
            _ => {
                let element = measure(item, elem)?;
                if element.quoted_in_array {
                    out.push_quoted(element);
                    out.quoted_in_record = true;
                } else {
                    out.push_plain(element);
                    out.quoted_in_record |= element.quoted_in_record;
                }
            }
        }
    }
    Ok(out)
}

/// `array_out` allocates its text, and a final NUL, at once (`palloc`).
fn array_size(size: Size) -> SqlResult<Size> {
    let request = size.len + 1;
    if request > MAX_ALLOC {
        return Err(SqlError::internal(format!("invalid memory alloc request size {request}")));
    }
    Ok(size)
}

/// `record_out` appends one character at a time to a `StringInfo` (`enlargeStringInfo`), which
/// holds one byte less than [`MAX_ALLOC`] for its final NUL.
fn check_buffer(len: u64) -> SqlResult<()> {
    if len < MAX_ALLOC {
        return Ok(());
    }
    Err(SqlError::new(code::PROGRAM_LIMIT_EXCEEDED, format!("string buffer exceeds maximum allowed length ({MAX_ALLOC} bytes)"))
        .with_detail(format!("Cannot enlarge string buffer containing {} bytes by 1 more bytes.", MAX_ALLOC - 1)))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::usertype::RECORD_OID;

    fn row(fields: Vec<Value>) -> Value {
        Value::Record(RECORD_OID, fields)
    }

    /// `wrap` applied `n` times to 1.
    fn nest(n: usize, wrap: impl Fn(Value) -> Value) -> Value {
        (0..n).fold(Value::Int4(1), |v, _| wrap(v))
    }

    fn encoded(v: &Value) -> SqlResult<String> {
        crate::text::encode(v, &v.natural_type())
    }

    #[test]
    fn the_measured_size_is_the_size_of_the_text() {
        // A linear congruential generator: the same values on every run.
        fn pick(seed: &mut u64, n: u64) -> u64 {
            *seed = seed.wrapping_mul(6_364_136_223_846_793_005).wrapping_add(1_442_695_040_888_963_407);
            (*seed >> 33) % n
        }
        fn value(seed: &mut u64, depth: u32) -> Value {
            const TEXTS: [&str; 12] = ["", "a", "null", "NULL", "a b", "a\"b", "\\", "(", "{", ",", "\u{a0}", "é\t"];
            let kind = pick(seed, if depth == 0 { 4 } else { 10 });
            let items = |seed: &mut u64| (0..pick(seed, 4)).map(|_| value(seed, depth - 1)).collect::<Vec<_>>();
            match kind {
                0 => Value::Null,
                1 => Value::Int4(7),
                2 | 3 => Value::Text(TEXTS[usize::try_from(pick(seed, 12)).expect("small")].to_owned()),
                4 => Value::Array(items(seed)),
                5 => Value::BoundedArray(vec![3], items(seed)),
                _ => row(items(seed)),
            }
        }
        let mut seed = 423;
        for n in 0..20_000 {
            let v = row(vec![value(&mut seed, 4), value(&mut seed, 3)]);
            let ty = v.natural_type();
            let text = crate::text::render(&v, &ty).expect("a short text");
            assert_eq!(measure(&v, &ty).expect("a short text"), Size::of_text(&text), "{n}: {text}");
        }
    }

    #[test]
    fn regression_a_nested_record_past_1_gb_fails_as_in_postgres() {
        let size = |v: &Value| measure(v, &v.natural_type()).map(|s| s.len);
        // Lengths and errors recorded from PostgreSQL 18.7.
        assert_eq!(size(&nest(24, |v| row(vec![v]))), Ok(16_777_263));
        assert_eq!(size(&nest(29, |v| row(vec![v]))), Ok(536_870_969));
        let too_long = |v: Value| encoded(&v).expect_err("too long");
        let in_arrays = Value::Array(vec![nest(29, |v| row(vec![v]))]);
        let mixed = nest(25, |v| row(vec![Value::Array(vec![v])]));
        for (v, request) in [(in_arrays, 1_073_741_884_u64), (mixed, 1_073_741_886)] {
            let e = too_long(v);
            assert_eq!((e.code, &*e.message), ("XX000", format!("invalid memory alloc request size {request}").as_str()));
        }
        for v in [nest(30, |v| row(vec![v])), nest(60, |v| row(vec![v]))] {
            let e = too_long(v);
            assert_eq!((e.code, &*e.message), ("54000", "string buffer exceeds maximum allowed length (1073741823 bytes)"));
            assert_eq!(e.detail(), Some("Cannot enlarge string buffer containing 1073741822 bytes by 1 more bytes."));
        }
    }
}
