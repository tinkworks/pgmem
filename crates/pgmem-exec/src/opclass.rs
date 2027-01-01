//! Index access methods and operator classes: the built-in `pg_opclass` rows (recorded from
//! PostgreSQL 18 in `catalog_views/pg_opclass.tsv`), those of the installed extensions, and the
//! CREATE INDEX checks on them.

use crate::funcs::string::quote_ident;
use pgmem_catalog::{Catalog, EXTENSION_OPCLASS_OID_BASE, EXTENSION_OPCLASSES, EXTENSION_OPFAMILY_OID_BASE, IndexOpclass, PathEntry};
use pgmem_ir::ObjectName;
use pgmem_types::{CITEXT_OID, SqlError, SqlResult, Type, code};
use std::sync::OnceLock;

pub const OPCLASS_CLASS_OID: u32 = 2616;
pub const OPFAMILY_CLASS_OID: u32 = 2753;

pub struct Opclass {
    pub oid: u32,
    pub method: u32,
    pub name: &'static str,
    pub intype: u32,
    pub default: bool,
    /// `pg_opfamily.oid`.
    pub family: u32,
    /// `opckeytype`: 0 when it is the input type, and for the key types of extensions' gist classes, which pgmem
    /// does not have.
    pub key_type: u32,
    /// The extension that provides it.
    pub extension: Option<&'static str>,
    /// How many of the functions in `extension_procs` its extension creates before it.
    pub after: u32,
}

/// A row of `pg_opfamily`.
pub struct Opfamily {
    pub oid: u32,
    pub method: u32,
    pub name: &'static str,
    /// The extension that provides it.
    pub extension: Option<&'static str>,
}

fn builtin() -> &'static [Opclass] {
    static ROWS: OnceLock<Vec<Opclass>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let row = |l: &'static str| {
            let mut f = l.split('\t');
            Some(Opclass {
                oid: f.next()?.parse().ok()?,
                method: f.next()?.parse().ok()?,
                name: f.next()?,
                intype: f.next()?.parse().ok()?,
                default: f.next()? == "t",
                family: f.next()?.parse().ok()?,
                key_type: f.next().and_then(|t| t.parse().ok()).unwrap_or(0),
                extension: None,
                after: 0,
            })
        };
        include_str!("catalog_views/pg_opclass.tsv").lines().filter_map(row).collect()
    })
}

/// The classes extensions provide, installed or not.
fn provided() -> &'static [Opclass] {
    static ROWS: OnceLock<Vec<Opclass>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let row = |(n, l): (u32, &'static str)| {
            let mut f = l.split('\t');
            Some(Opclass {
                extension: Some(f.next()?),
                oid: EXTENSION_OPCLASS_OID_BASE + n,
                family: EXTENSION_OPFAMILY_OID_BASE + n,
                method: f.next()?.parse().ok()?,
                name: f.next()?,
                intype: f.next()?.parse().ok()?,
                default: f.next()? == "t",
                key_type: f.next().and_then(crate::reg::written_type).map_or(0, |t| t.oid()),
                after: f.next()?.parse().ok()?,
            })
        };
        (0..).zip(EXTENSION_OPCLASSES.lines()).filter_map(row).collect()
    })
}

/// The schema `class` is in; none when its extension is not installed.
fn schema<'a>(catalog: &'a Catalog, extension: Option<&str>) -> Option<&'a str> {
    match extension {
        None => Some(pgmem_catalog::PG_CATALOG),
        Some(e) => catalog.extension(e).map(|e| e.schema.as_str()),
    }
}

/// The rows of `pg_opclass`: the built-in classes and those of the installed extensions.
pub fn classes(catalog: &Catalog) -> impl Iterator<Item = &'static Opclass> {
    builtin().iter().chain(provided().iter().filter(|c| schema(catalog, c.extension).is_some()))
}

/// The rows of `pg_opfamily`. Each class of an extension has a family of its own, of the same name.
pub fn families(catalog: &Catalog) -> impl Iterator<Item = Opfamily> {
    let builtin = include_str!("catalog_views/pg_opfamily.tsv").lines().filter_map(|l| {
        let mut f = l.split('\t');
        Some(Opfamily { oid: f.next()?.parse().ok()?, method: f.next()?.parse().ok()?, name: f.next()?, extension: None })
    });
    let of_class = |c: &Opclass| Opfamily { oid: c.family, method: c.method, name: c.name, extension: c.extension };
    builtin.chain(provided().iter().filter(|c| schema(catalog, c.extension).is_some()).map(of_class))
}

fn by_oid(oid: u32) -> Option<&'static Opclass> {
    builtin().iter().chain(provided()).find(|o| o.oid == oid)
}

/// The class an extension provides that has the OID `oid`, or whose family has it.
pub fn provided_as(oid: u32) -> Option<&'static Opclass> {
    provided().iter().find(|c| c.oid == oid || c.family == oid)
}

/// Whether `oid` is that of a class or family an extension provides.
pub fn is_provided(oid: u32) -> bool {
    provided_as(oid).is_some()
}

/// The operator family of an operator class.
pub fn family(oid: u32) -> Option<u32> {
    by_oid(oid).map(|o| o.family)
}

/// A class or family as messages and `pg_identify_object` name it.
pub struct Named {
    pub schema: String,
    pub name: &'static str,
    pub method: &'static str,
    /// Whether its name alone finds it.
    pub visible: bool,
}

impl Named {
    /// The name, with the schema unless the search path finds it without.
    pub fn shown(&self) -> String {
        if self.visible { quote_ident(self.name) } else { self.qualified() }
    }

    pub fn qualified(&self) -> String {
        format!("{}.{}", quote_ident(&self.schema), quote_ident(self.name))
    }
}

/// The first of `rows` (name and extension) called `name` along the search path.
fn on_path<T>(catalog: &Catalog, rows: &[T], extension: impl Fn(&T) -> Option<&'static str>) -> Option<usize> {
    catalog.search_path().iter().find_map(|e| {
        let in_schema = match e {
            PathEntry::System => pgmem_catalog::PG_CATALOG,
            PathEntry::Schema(s) => s,
        };
        rows.iter().position(|r| schema(catalog, extension(r)) == Some(in_schema))
    })
}

/// The names of operator class `oid`, if it is there.
pub fn class_named(catalog: &Catalog, oid: u32) -> Option<Named> {
    let class = classes(catalog).find(|c| c.oid == oid)?;
    let same: Vec<&Opclass> = classes(catalog).filter(|c| c.method == class.method && c.name == class.name).collect();
    let visible = on_path(catalog, &same, |c| c.extension).is_some_and(|i| same[i].oid == oid);
    Some(Named { schema: schema(catalog, class.extension)?.to_owned(), name: class.name, method: method_name(class.method)?, visible })
}

/// The names of operator family `oid`, if it is there.
pub fn family_named(catalog: &Catalog, oid: u32) -> Option<Named> {
    let family = families(catalog).find(|f| f.oid == oid)?;
    let same: Vec<Opfamily> = families(catalog).filter(|f| f.method == family.method && f.name == family.name).collect();
    let visible = on_path(catalog, &same, |f| f.extension).is_some_and(|i| same[i].oid == oid);
    Some(Named { schema: schema(catalog, family.extension)?.to_owned(), name: family.name, method: method_name(family.method)?, visible })
}

const METHODS: [(&str, u32); 6] = [("btree", 403), ("hash", 405), ("gist", 783), ("gin", 2742), ("spgist", 4000), ("brin", 3580)];

/// `pg_am.amname` of an index access method.
fn method_name(oid: u32) -> Option<&'static str> {
    METHODS.iter().find(|(_, o)| *o == oid).map(|(n, _)| *n)
}

/// `pg_am.oid` of an index access method.
pub fn method_oid(name: &str) -> Option<u32> {
    METHODS.iter().find(|(n, _)| *n == name).map(|(_, o)| *o)
}

/// The `opcintype` a key of type `ty` looks up (binary-coercible and polymorphic classes).
pub fn intype_oid(ty: &Type) -> u32 {
    match ty.base() {
        Type::Varchar => 25,
        Type::Cidr => 869,
        Type::Array(_) => 2277,
        Type::Enum(_) => 3500,
        Type::Range(_) => 3831,
        Type::Multirange(_) => 4537,
        Type::Composite(_) | Type::Record => 2249,
        other => other.oid(),
    }
}

/// The input types of classes that take a key of type `ty`, the best first. `converts_as_is` has the rest.
fn accepted_intypes(ty: &Type) -> [u32; 3] {
    let own = ty.base().oid();
    // citext is stored like text and casts to it implicitly.
    [own, intype_oid(ty), if own == CITEXT_OID { Type::Text.oid() } else { own }]
}

/// Whether `pg_cast` takes a `ty` for a `target` implicitly, without converting it.
fn converts_as_is(ty: &Type, target: u32) -> bool {
    use crate::catalog_views::{builtin_cast_function, builtin_implicit_cast};
    let own = ty.base().oid();
    builtin_implicit_cast(own, target) && builtin_cast_function(own, target) == Some(0)
}

/// Whether a class with input type `intype` takes a key of type `ty` (`IsBinaryCoercible`).
fn accepts(ty: &Type, intype: u32) -> bool {
    accepted_intypes(ty).contains(&intype) || converts_as_is(ty, intype)
}

/// The default operator class of `method` (a `pg_am` oid) for a key of type `ty`, wherever it is (`GetDefaultOpClass`).
pub fn default_for(catalog: &Catalog, method: u32, ty: &Type) -> Option<&'static Opclass> {
    let defaults = || classes(catalog).filter(|r| r.method == method && r.default);
    let of = |intype: u32| defaults().find(|r| r.intype == intype);
    // `accepted_intypes` has the preferred type of those with several; for the others (`reg*`) it is the only one.
    accepted_intypes(ty).into_iter().find_map(of).or_else(|| defaults().find(|r| converts_as_is(ty, r.intype)))
}

/// What each access method supports: (unique, multicolumn, INCLUDE).
pub fn capabilities(method: &str) -> (bool, bool, bool) {
    match method {
        "btree" => (true, true, true),
        "gist" => (false, true, true),
        "spgist" => (false, false, true),
        "gin" | "brin" => (false, true, false),
        _ => (false, false, false),
    }
}

/// `OpclassnameGetOpcid` / `LookupExplicitNamespace`: the class of `method` called `name`.
fn lookup(catalog: &Catalog, method: u32, name: &ObjectName) -> SqlResult<Option<&'static Opclass>> {
    let named: Vec<&Opclass> = classes(catalog).filter(|r| r.method == method && r.name == name.base()).collect();
    let Some(given) = name.schema() else { return Ok(on_path(catalog, &named, |c| c.extension).map(|i| named[i])) };
    if catalog.namespace_oid(given).is_none() {
        return Err(pgmem_catalog::undefined_schema(given));
    }
    Ok(named.into_iter().find(|c| schema(catalog, c.extension) == Some(given)))
}

/// Resolves one index key's operator class like `ComputeIndexAttrs`.
pub fn resolve(catalog: &Catalog, method: &str, ty: &Type, explicit: Option<&ObjectName>) -> SqlResult<IndexOpclass> {
    let Some(m) = method_oid(method) else { return Ok(IndexOpclass { oid: 0, shown: None }) };
    let default = default_for(catalog, m, ty);
    let Some(name) = explicit else {
        return match default {
            Some(d) => Ok(IndexOpclass { oid: d.oid, shown: None }),
            None if matches!(method, "btree" | "hash")
                && !matches!(ty.base(), Type::Json | Type::AclItem | Type::TsVector | Type::TsQuery) =>
            {
                Ok(IndexOpclass { oid: 0, shown: None })
            }
            None => Err(no_default(method, ty)),
        };
    };
    let written = name.0.join(".");
    let Some(class) = lookup(catalog, m, name)? else {
        return Err(SqlError::new(
            code::UNDEFINED_OBJECT,
            format!("operator class \"{written}\" does not exist for access method \"{method}\""),
        ));
    };
    if !accepts(ty, class.intype) {
        return Err(SqlError::new(
            code::DATATYPE_MISMATCH,
            format!("operator class \"{written}\" does not accept data type {}", ty.name()),
        ));
    }
    let shown = (default.map(|d| d.oid) != Some(class.oid)).then(|| class.name.to_owned());
    Ok(IndexOpclass { oid: class.oid, shown })
}

/// The error for a type `method` has no default class for.
pub fn no_default(method: &str, ty: &Type) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("data type {} has no default operator class for access method \"{method}\"", ty.name()))
        .with_hint("You must specify an operator class for the index or define a default operator class for the data type.")
}

/// The class a key that had class `before` has now that it is of type `ty`: one that was written stays, as
/// the index is made again from its definition.
pub fn retyped(catalog: &Catalog, method: &str, ty: &Type, before: &IndexOpclass) -> SqlResult<IndexOpclass> {
    let written = before
        .shown
        .as_ref()
        .and_then(|_| class_named(catalog, before.oid))
        .map(|n| if n.visible { ObjectName::simple(n.name) } else { ObjectName(vec![n.schema, n.name.to_owned()]) });
    resolve(catalog, method, ty, written.as_ref())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_recorded_class_has_its_family() {
        let extensions = EXTENSION_OPCLASSES.lines().count();
        assert_eq!(provided().len(), extensions);
        // The OIDs of the classes end before those of the families begin.
        assert!(provided().iter().all(|c| c.oid < EXTENSION_OPFAMILY_OID_BASE));
        let families: Vec<Opfamily> = families(&Catalog::new()).collect();
        for c in builtin() {
            assert!(families.iter().any(|f| f.oid == c.family && f.method == c.method), "{}", c.name);
        }
    }
}
