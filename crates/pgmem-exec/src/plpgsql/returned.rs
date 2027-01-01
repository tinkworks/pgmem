//! What a `RETURN QUERY`, `RETURN` or `RETURN NEXT` must return: the columns of the function's result.

use crate::deparse::pg::format_type;
use crate::plan::OutCol;
use pgmem_catalog::FuncReturn;
use pgmem_types::{SqlError, SqlResult, Type, Value, usertype};

/// A column of a function's result. PostgreSQL has no name for the only one of a scalar type.
struct Expected {
    name: String,
    ty: Type,
    typmod: i32,
}

/// The columns of the rows that a function with the result `ret` returns. None if pgmem can't tell: a
/// `record` has the columns that the call gives it.
fn expected(ret: &FuncReturn) -> Option<Vec<Expected>> {
    let column = |name: &str, ty: &Type| Expected { name: name.to_owned(), ty: ty.clone(), typmod: -1 };
    match ret {
        FuncReturn::SetOf(t) => match t.base() {
            Type::Record => None,
            Type::Composite(oid) => Some(attributes(oid)),
            _ => Some(vec![column("", t)]),
        },
        FuncReturn::Table(columns) => match columns.as_slice() {
            // PostgreSQL returns the attributes of a composite type here, pgmem the value.
            [(_, t)] if matches!(t.base(), Type::Composite(_) | Type::Record) => None,
            [(_, t)] => Some(vec![column("", t)]),
            _ => Some(columns.iter().map(|(name, t)| column(name, t)).collect()),
        },
        FuncReturn::Scalar(_) | FuncReturn::EventTrigger | FuncReturn::None => None,
    }
}

/// The attributes of a composite type.
fn attributes(oid: u32) -> Vec<Expected> {
    let fields = crate::usertypes::composite_fields(oid);
    fields.into_iter().map(|f| Expected { name: f.name, ty: f.ty, typmod: f.typmod }).collect()
}

/// Checks the columns that a `RETURN QUERY` returns against the result `ret` of its function
/// (`convert_tuples_by_position`): nothing is converted, not even an `integer` to a `bigint`. `variables` are
/// the types of the PL/pgSQL variables in the query.
pub(super) fn check(ret: &FuncReturn, returned: &[OutCol], variables: &[Type]) -> SqlResult<()> {
    let Some(expected) = expected(ret) else { return Ok(()) };
    // An untyped literal in the list of a SELECT is a text.
    let ty = |col: &OutCol| if col.ty == Type::Unknown { Type::Text } else { col.ty.clone() };
    let returned: Vec<_> = returned.iter().map(|col| (ty(col), known_typmod(col, variables))).collect();
    same_columns(&expected, &returned, "structure of query does not match function result type")
}

/// The row `value` as one of the composite type `to`, which its function returns. It must have the attributes of
/// `to`, by position: nothing is converted, and an untyped literal in a `ROW(...)` is an `unknown`. `message` is the
/// error's. A row whose fields pgmem has no types of, or not all modifiers that `to` has, is a `record`.
pub(super) fn row(value: Value, to: u32, message: &str) -> SqlResult<Value> {
    let Value::Record(from, items) = value else { return Ok(value) };
    let Some(shape) = usertype::lookup(from).filter(|ty| ty.fields().len() == items.len()) else {
        return Ok(Value::Record(usertype::RECORD_OID, items));
    };
    if from != to {
        // A modifier of -1 can also be one that pgmem doesn't know.
        let returned: Vec<_> = shape.fields().iter().map(|f| (f.ty.clone(), Some(f.typmod).filter(|m| *m >= 0))).collect();
        let wanted = attributes(to);
        same_columns(&wanted, &returned, message)?;
        // Left as a `record`, so that its conversion to `to` applies the modifiers that weren't compared.
        if wanted.iter().zip(&returned).any(|(want, (_, typmod))| want.typmod >= 0 && typmod.is_none()) {
            return Ok(Value::Record(usertype::RECORD_OID, items));
        }
    }
    Ok(Value::Record(to, items))
}

/// Checks the type and modifier (None: not known) of each column `returned` against the one `expected` at its place.
fn same_columns(expected: &[Expected], returned: &[(Type, Option<i32>)], message: &str) -> SqlResult<()> {
    let mismatch = |detail: String| Err(SqlError::datatype_mismatch(message.to_owned()).with_detail(detail));
    for (i, (want, (ty, typmod))) in expected.iter().zip(returned).enumerate() {
        if *ty != want.ty || (want.typmod >= 0 && typmod.is_some_and(|m| m != want.typmod)) {
            return mismatch(format!(
                "Returned type {} does not match expected type {} in column \"{}\" (position {}).",
                format_type(ty, typmod.unwrap_or(-1)),
                format_type(&want.ty, want.typmod),
                want.name,
                i + 1
            ));
        }
    }
    if returned.len() != expected.len() {
        return mismatch(format!(
            "Number of returned columns ({}) does not match expected column count ({}).",
            returned.len(),
            expected.len()
        ));
    }
    Ok(())
}

/// The type modifier of a returned column (-1: none). None if pgmem doesn't know it: a variable has one in
/// PostgreSQL (`v varchar(5)`), and is a parameter without one here.
fn known_typmod(col: &OutCol, variables: &[Type]) -> Option<i32> {
    let from_variable = || variables.iter().any(|v| *v == col.ty || v.element() == Some(&col.ty));
    col.described().found().filter(|typmod| *typmod >= 0 || !from_variable())
}
