//! How the two sides of a foreign key compare (`ri_triggers.c`, `ri_CompareWithCast`): their columns may have
//! different types, such as `date` and `timestamp`, or `char(n)` and `text`.

use crate::cast::{bpchar_trim, cast_operand, cast_value_ctx};
use pgmem_catalog::TableDef;
use pgmem_types::{SqlResult, Type, Value};

/// A key converted to the types its foreign key compares. None equals no key.
pub(crate) type ComparedKey = Option<Vec<Value>>;

/// A foreign key's column and the one it references.
struct Pair {
    fk: Type,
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
            Ok(Pair { fk: fk.ty.base(), pk: pk.ty.base(), pk_typmod: pk.typmod, to })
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
}

/// `v`, of a column of type `from` on either side, as the key compares it. None equals no key: NULL, and a date past
/// the last timestamp, which compares without an error.
fn compared(v: Value, from: &Type, to: &Type) -> SqlResult<Option<Value>> {
    if v.is_null() {
        return Ok(None);
    }
    // The padding of a `char(n)` does not count, nor do spaces at the end of a text that is compared as one.
    let v = if *from == Type::Bpchar || *to == Type::Bpchar { bpchar_trim(v) } else { v };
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
