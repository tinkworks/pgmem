//! How the two sides of a foreign key compare (`ri_triggers.c`, `ri_CompareWithCast`): their columns may have
//! different types, such as `date` and `timestamp`, or `char(n)` and `text`.

use crate::cast::{bpchar_trim, cast_operand, cast_value_ctx, is_padded};
use pgmem_catalog::TableDef;
use pgmem_types::{SqlResult, Type, Value};

/// A key converted to the types its foreign key compares. None equals no key.
pub(crate) type ComparedKey = Option<Vec<Value>>;

/// A foreign key's column and the one it references.
struct Pair {
    fk: Type,
    fk_typmod: i32,
    pk: Type,
    pk_typmod: i32,
    /// What both are compared as (`funcs::foreign_key_type`).
    to: Type,
}

/// The types of a foreign key's columns, on both sides.
pub(crate) struct KeyTypes(Vec<Pair>);

impl KeyTypes {
    /// Those of foreign key `name`, from `columns` of `child` to `ref_columns` of `parent`.
    pub(crate) fn new(
        name: &str,
        (child, columns): (&TableDef, &[usize]),
        (parent, ref_columns): (&TableDef, &[usize]),
    ) -> SqlResult<KeyTypes> {
        let pair = |(c, rc): (&usize, &usize)| {
            let (fk, pk) = (&child.columns[*c], &parent.columns[*rc]);
            // Between two columns of one table, only one of which got a new type.
            let to = crate::funcs::foreign_key_type(&fk.ty, &pk.ty).ok_or_else(|| crate::bind::ddl::incompatible_keys(name, fk, pk))?;
            Ok(Pair { fk: fk.ty.base(), fk_typmod: fk.typmod, pk: pk.ty.base(), pk_typmod: pk.typmod, to })
        };
        columns.iter().zip(ref_columns).map(pair).collect::<SqlResult<_>>().map(KeyTypes)
    }

    /// The key `key` of a referencing row.
    pub(crate) fn child(&self, key: Vec<Value>) -> SqlResult<ComparedKey> {
        self.0.iter().zip(key).map(|(p, v)| compared(v, &p.fk, &p.to)).collect()
    }

    /// The key `key` of a referenced row.
    pub(crate) fn parent(&self, key: Vec<Value>) -> SqlResult<ComparedKey> {
        self.0.iter().zip(key).map(|(p, v)| compared(v, &p.pk, &p.to)).collect()
    }

    /// The key to look up in the referenced table's index for `key` of a referencing row, which is `compared` when
    /// converted: as a value of that table's column. What it finds may still differ, where the conversion rounds.
    pub(crate) fn probe(&self, key: &[Value], compared: &[Value]) -> Vec<Value> {
        let part = |((p, v), c): ((&Pair, &Value), &Value)| {
            if p.fk == p.pk && p.pk != Type::Bpchar {
                return v.clone();
            }
            cast_value_ctx(c.clone(), &p.pk, p.pk_typmod, true).unwrap_or_else(|_| c.clone())
        };
        self.0.iter().zip(key).zip(compared).map(part).collect()
    }

    /// The key to look up among the referencing rows for `key` of a referenced row: as values of their
    /// columns. None when that could miss a row, as several values there may equal one key: then every row
    /// has to be compared. What it finds may still differ, where the conversion rounds.
    pub(crate) fn child_probe(&self, key: &[Value]) -> Option<Vec<Value>> {
        self.0.iter().zip(key).map(|(p, v)| p.child_value(v)).collect()
    }
}

impl Pair {
    fn child_value(&self, v: &Value) -> Option<Value> {
        let both = |in_it: fn(&Type) -> bool| in_it(&self.fk) && in_it(&self.pk);
        let same_lookup = self.fk == self.pk && self.fk != Type::Bpchar
            || both(Type::is_integer)
            || both(|t| matches!(t, Type::Float4 | Type::Float8))
            || both(|t| matches!(t, Type::Text | Type::Varchar | Type::Name));
        if same_lookup {
            return Some(v.clone());
        }
        // Each value of these types equals one key at most, and is what that key converts to.
        let one_to_one = self.fk.is_integer() && self.pk == Type::Numeric
            || both(|t| matches!(t, Type::Date | Type::Timestamp))
            || self.fk == Type::Bpchar && self.fk_typmod >= 0;
        if !one_to_one {
            return None;
        }
        cast_value_ctx(v.clone(), &self.fk, self.fk_typmod, true).ok()
    }
}

/// `v`, of a column of type `from` on either side, as the key compares it. None equals no key: NULL, and a date past
/// the last timestamp, which compares without an error.
fn compared(v: Value, from: &Type, to: &Type) -> SqlResult<Option<Value>> {
    if v.is_null() {
        return Ok(None);
    }
    // The padding of a `char(n)` or of an array's elements does not count, nor do spaces at the end of a text that
    // is compared as one.
    let v = if is_padded(from) || is_padded(to) { bpchar_trim(v) } else { v };
    if from == to {
        return Ok(Some(v));
    }
    let date = matches!(v, Value::Date(_));
    match cast_operand(v, to, -1, true) {
        Ok(v) => Ok(Some(v)),
        Err(_) if date => Ok(None),
        Err(e) => Err(e),
    }
}
