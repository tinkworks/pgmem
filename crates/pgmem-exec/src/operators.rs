//! `pg_operator`: the built-in operators (recorded from PostgreSQL 18 in `catalog_views/pg_operator.tsv`)
//! and those of the installed extensions. pgmem has no user-defined operators.

use crate::extensions::{extension_procs, schema_visible};
use pgmem_catalog::{Catalog, EXTENSION_OPERATOR_OID_BASE, EXTENSION_OPERATORS, ExtensionDef, PG_CATALOG};
use pgmem_types::{CITEXT_OID, HSTORE_OID, Type};
use std::sync::OnceLock;

pub const OPERATOR_CLASS_OID: u32 = 2617;

pub struct Operator {
    pub oid: u32,
    pub name: &'static str,
    /// The operand types; 0 for the missing left one of a prefix operator.
    pub left: u32,
    pub right: u32,
    /// `oprcode`: the function's name and OID.
    pub function: &'static str,
    pub code: u32,
    pub result: u32,
    pub merges: bool,
    pub hashes: bool,
    pub commutator: u32,
    pub negator: u32,
    /// `oprrest` and `oprjoin`: the names of the functions, empty for none.
    pub restriction: &'static str,
    pub join: &'static str,
    /// The extension that provides it.
    pub extension: Option<&'static str>,
    /// How many of the functions in `extension_procs` its extension creates before it.
    pub after: u32,
}

/// The built-in operators.
pub fn builtin() -> &'static [Operator] {
    static ROWS: OnceLock<Vec<Operator>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let row = |l: &'static str| {
            let mut f = l.split('\t');
            let mut next = || f.next().unwrap_or_default();
            let number = |s: &str| s.parse().unwrap_or(0);
            let (oid, name, left, right, function) = (number(next()), next(), number(next()), number(next()), next());
            let (code, result, flags) = (number(next()), number(next()), next());
            Operator {
                oid,
                name,
                left,
                right,
                function,
                code,
                result,
                merges: flags.contains('m'),
                hashes: flags.contains('h'),
                commutator: number(next()),
                negator: number(next()),
                restriction: next(),
                join: next(),
                extension: None,
                after: 0,
            }
        };
        include_str!("catalog_views/pg_operator.tsv").lines().map(row).collect()
    })
}

/// The operators extensions provide, installed or not, on the types pgmem has.
pub fn provided() -> &'static [Operator] {
    static ROWS: OnceLock<Vec<Operator>> = OnceLock::new();
    ROWS.get_or_init(|| {
        // The commutator and the negator are names until all are read.
        let row = |(oid, l): (u32, &'static str)| {
            let mut f = l.split('\t');
            let mut next = || f.next().unwrap_or_default();
            let number = |s: &str| s.parse().unwrap_or(0);
            let (extension, name, left, right, function) = (next(), next(), number(next()), number(next()), next());
            let (result, flags, commutator, negator) = (number(next()), next(), next(), next());
            let args: Vec<u32> = [left, right].into_iter().filter(|t| *t != 0).collect();
            let code = extension_procs().iter().find(|p| p.extension == extension && p.name == function && p.args == args);
            let operator = Operator {
                oid,
                name,
                left,
                right,
                function,
                code: code.map_or(0, |p| p.oid),
                result,
                merges: flags.contains('m'),
                hashes: flags.contains('h'),
                commutator: 0,
                negator: 0,
                restriction: next(),
                join: next(),
                extension: Some(extension),
                after: number(next()),
            };
            (operator, commutator, negator)
        };
        let rows: Vec<(Operator, &str, &str)> = (EXTENSION_OPERATOR_OID_BASE..).zip(EXTENSION_OPERATORS.lines()).map(row).collect();
        let find = |extension, name: &str, left, right| {
            let found = rows.iter().find(|(o, ..)| o.extension == extension && o.name == name && o.left == left && o.right == right);
            found.map_or(0, |(o, ..)| o.oid)
        };
        let others: Vec<(u32, u32)> =
            rows.iter().map(|(o, c, n)| (find(o.extension, c, o.right, o.left), find(o.extension, n, o.left, o.right))).collect();
        rows.into_iter().zip(others).map(|((o, ..), (commutator, negator))| Operator { commutator, negator, ..o }).collect()
    })
}

/// The OID of the estimator of `o` called `name` that its extension provides.
pub fn own_estimator(o: &Operator, name: &str) -> Option<u32> {
    extension_procs().iter().find(|p| Some(p.extension) == o.extension && p.name == name).map(|p| p.oid)
}

/// The OID of the function called `name` that is an estimator of `o`, 0 for none.
pub fn estimator(o: &Operator, name: &str) -> u32 {
    own_estimator(o, name).or_else(|| crate::catalog_views::builtin_procs().iter().find(|p| p.name == name).map(|p| p.oid)).unwrap_or(0)
}

fn extension<'a>(catalog: &'a Catalog, o: &Operator) -> Option<&'a ExtensionDef> {
    catalog.extension(o.extension?)
}

/// The operators of the installed extensions, each with its extension.
pub fn installed(catalog: &Catalog) -> impl Iterator<Item = (&ExtensionDef, &'static Operator)> {
    provided().iter().filter_map(|o| Some((extension(catalog, o)?, o)))
}

/// The rows of `pg_operator`.
pub fn operators(catalog: &Catalog) -> impl Iterator<Item = &'static Operator> {
    builtin().iter().chain(installed(catalog).map(|(_, o)| o))
}

/// Whether `oid` is that of an operator an extension provides.
pub fn is_provided(oid: u32) -> bool {
    provided_by_oid(oid).is_some()
}

/// The operator an extension provides with this OID, whether or not the extension is installed.
pub fn provided_by_oid(oid: u32) -> Option<&'static Operator> {
    provided().get(usize::try_from(oid.checked_sub(EXTENSION_OPERATOR_OID_BASE)?).ok()?)
}

/// The operator with this OID, if it is there.
pub fn by_oid(catalog: &Catalog, oid: u32) -> Option<&'static Operator> {
    match provided_by_oid(oid) {
        Some(o) => extension(catalog, o).map(|_| o),
        None => builtin().iter().find(|o| o.oid == oid),
    }
}

/// The schema of operator `o`, whose extension is installed.
pub fn schema<'a>(catalog: &'a Catalog, o: &Operator) -> &'a str {
    extension(catalog, o).map_or(PG_CATALOG, |e| e.schema.as_str())
}

/// `OperatorIsVisible`. No two operators that pgmem knows differ in the schema only.
pub fn visible(catalog: &Catalog, o: &Operator) -> bool {
    extension(catalog, o).is_none_or(|e| schema_visible(catalog, &e.schema))
}

/// The operators called `name` that the name alone can mean (`schema` none) or that are in `schema`.
pub fn named<'a>(catalog: &'a Catalog, schema: Option<&'a str>, name: &'a str) -> impl Iterator<Item = &'static Operator> + 'a {
    operators(catalog).filter(move |o| o.name == name).filter(move |o| match schema {
        Some(s) => self::schema(catalog, o) == s,
        None => visible(catalog, o),
    })
}

/// Whether a built-in operator `name` takes operands of types `left` and `right`, arrays also as `anyarray`.
fn builtin_takes(name: &str, left: &Type, right: &Type) -> bool {
    const ANYARRAY: u32 = 2277;
    let takes = |to: u32, from: &Type| {
        to == ANYARRAY && matches!(from, Type::Array(_)) || Type::from_oid(to).is_some_and(|to| to == *from || crate::reg::takes(&to, from))
    };
    builtin().iter().any(|o| o.name == name && o.left != 0 && takes(o.left, left) && takes(o.right, right))
}

/// The operator `name` that the installed extensions chosen by `from` provide for operands of types `l` and `r`.
pub(crate) fn chosen(catalog: &Catalog, from: impl Fn(&ExtensionDef) -> bool, name: &str, l: &Type, r: &Type) -> Option<&'static Operator> {
    let name = if name == "!=" { "<>" } else { name };
    let (left, right) = crate::extensions::operator_from(catalog, &from, name, l, r)?;
    let (left, right) = (left.oid(), right.oid());
    installed(catalog).find(|(e, o)| from(e) && o.name == name && o.left == left && o.right == right).map(|(_, o)| o)
}

/// The operator of an installed extension that `l name r` means in a stored expression, if it means one. Its
/// name has no schema. An operator that is not on the search path is meant only if PostgreSQL has none of its
/// own: an expression of a table is read with another path than it was written with. Two untyped operands are
/// `text` where PostgreSQL has an operator for that (`func_select_candidate` prefers it).
pub(crate) fn meant(catalog: &Catalog, name: &str, l: &Type, r: &Type) -> Option<&'static Operator> {
    // The usual case: no extension is installed.
    catalog.extensions().next()?;
    let name = if name == "!=" { "<>" } else { name };
    let text = Type::Text.oid();
    if (l.base(), r.base()) == (Type::Unknown, Type::Unknown)
        && builtin().iter().any(|o| o.name == name && o.left == text && o.right == text)
    {
        return None;
    }
    let of = |on_path: bool| chosen(catalog, |e| schema_visible(catalog, &e.schema) == on_path, name, l, r);
    of(true).or_else(|| of(false).filter(|_| !builtin_takes(name, &l.base(), &r.base())))
}

/// The operator `name` on two values of type `ty`, if an installed extension provides it.
fn on_type(catalog: &Catalog, name: &str, ty: &Type) -> Option<&'static Operator> {
    let ty = ty.base().oid();
    installed(catalog).map(|(_, o)| o).find(|o| o.name == name && o.left == ty && o.right == ty)
}

/// The operators that sort values of type `ty` and tell equal ones, if an extension provides them
/// (`get_sort_group_operators`).
pub(crate) fn sorting(catalog: &Catalog, ty: &Type, desc: bool) -> impl Iterator<Item = &'static Operator> {
    let order = match (ty.base().oid(), desc) {
        (CITEXT_OID, false) => Some("<"),
        (CITEXT_OID, true) => Some(">"),
        (HSTORE_OID, false) => Some("#<#"),
        (HSTORE_OID, true) => Some("#>#"),
        _ => None,
    };
    order.into_iter().flat_map(|order| [order, "="]).filter_map(|name| on_type(catalog, name, ty)).collect::<Vec<_>>().into_iter()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_operator_has_its_function_and_partners() {
        assert_eq!(provided().len(), EXTENSION_OPERATORS.lines().count());
        for (o, line) in provided().iter().zip(EXTENSION_OPERATORS.lines()) {
            let fields: Vec<&str> = line.split('\t').collect();
            assert_ne!(o.code, 0, "{line}");
            assert_ne!(o.result, 0, "{line}");
            assert_eq!((o.commutator != 0, o.negator != 0), (!fields[7].is_empty(), !fields[8].is_empty()), "{line}");
            assert_eq!(provided_by_oid(o.oid).map(|o| o.name), Some(o.name));
        }
        assert!(builtin().iter().all(|o| o.code != 0 && o.result != 0));
        assert!(!is_provided(EXTENSION_OPERATOR_OID_BASE - 1) && !is_provided(96));
    }
}
