//! Built-in extension members installed by `CREATE EXTENSION`: the extension types,
//! functions and casts pgmem implements, with the catalog metadata Postgres records in
//! `pg_type`, `pg_proc`, `pg_cast` and `pg_depend`.

use crate::{Catalog, Oid, QualName};
use pgmem_types::Type;

/// A base type provided by an extension (`citext`, `hstore`), with its array type.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtTypeDef {
    pub oid: Oid,
    pub array_oid: Oid,
    /// The owning extension's name.
    pub extension: String,
    pub schema: String,
    /// `pg_type.typname` of the base type (`citext`); the array is `_{name}`.
    pub name: String,
    pub ty: Type,
}

impl ExtTypeDef {
    /// The `pg_type.typname` of either the base type or its array.
    pub fn typname(&self, oid: Oid) -> String {
        if oid == self.array_oid { format!("_{}", self.name) } else { self.name.clone() }
    }
}

/// A function or procedure provided by an extension.
#[derive(Clone, Debug, PartialEq)]
pub struct ExtFunctionDef {
    pub oid: Oid,
    /// The owning extension's name.
    pub extension: String,
    pub schema: String,
    pub name: String,
    /// Input argument type OIDs (`pg_proc.proargtypes`).
    pub arg_oids: Vec<Oid>,
    pub ret_oid: Oid,
    /// `sql`, `c` or `internal`.
    pub language: String,
    /// `i`, `s` or `v`.
    pub volatility: char,
    pub strict: bool,
    /// `s` (safe), `r` (restricted) or `u` (unsafe).
    pub parallel: char,
    pub returns_set: bool,
    pub cost: f64,
    pub rows: f64,
    /// `pg_proc.prosrc`.
    pub src: String,
    /// `pg_proc.probin` (`$libdir/pgcrypto`, ...).
    pub bin: Option<String>,
}

impl ExtFunctionDef {
    pub fn input_types(&self) -> Vec<Type> {
        self.arg_oids.iter().filter_map(|o| Type::from_oid(*o)).collect()
    }
}

/// A cast provided by an extension (`pg_cast`).
#[derive(Clone, Debug, PartialEq)]
pub struct ExtCastDef {
    pub oid: Oid,
    pub extension: String,
    pub source: Type,
    pub target: Type,
    /// The conversion function, none for a binary-coercible cast.
    pub function: Option<Oid>,
    /// `castcontext`: `i`, `a` or `e`.
    pub context: char,
    /// `castmethod`: `f` or `b`.
    pub method: char,
}

impl Catalog {
    pub fn ext_types(&self) -> impl Iterator<Item = &ExtTypeDef> {
        self.ext_types.values()
    }

    pub fn ext_type_by_oid(&self, oid: Oid) -> Option<&ExtTypeDef> {
        self.ext_types.values().find(|t| t.oid == oid || t.array_oid == oid)
    }

    /// The extension type with this `pg_type.typname` in `schema` (base or array).
    pub fn ext_type_by_name(&self, schema: &str, name: &str) -> Option<&ExtTypeDef> {
        self.ext_types.values().find(|t| t.schema == schema && (t.name == name || format!("_{}", t.name) == name))
    }

    /// True when an unqualified reference to `schema.name` finds this type (Postgres'
    /// `TypeIsVisible`), considering user types, relation row types and extension types.
    pub fn any_type_visible(&self, schema: &str, name: &str) -> bool {
        for e in self.search_path() {
            let s = match &e {
                crate::PathEntry::System => crate::PG_CATALOG,
                crate::PathEntry::Schema(s) => s.as_str(),
            };
            if s == crate::PG_CATALOG && crate::Type::from_sql_name(name).is_some_and(|t| !matches!(t, Type::CiText | Type::HStore)) {
                return false;
            }
            let found = self.types.contains_key(&QualName::new(s, name))
                || self.tables.contains_key(&QualName::new(s, name))
                || self.ext_type_by_name(s, name).is_some();
            if found {
                return s == schema;
            }
        }
        false
    }

    pub fn put_ext_type(&mut self, def: ExtTypeDef) {
        self.ext_types.insert(def.oid, def);
    }

    pub fn ext_functions(&self) -> impl Iterator<Item = &ExtFunctionDef> {
        self.ext_functions.values()
    }

    pub fn ext_function_by_oid(&self, oid: Oid) -> Option<&ExtFunctionDef> {
        self.ext_functions.get(&oid)
    }

    /// Extension functions with this name along the search path (first schema with any,
    /// like user functions).
    pub fn find_ext_functions(&self, name: &pgmem_ir::ObjectName) -> Vec<&ExtFunctionDef> {
        let base = name.base();
        let in_schema =
            |s: &str| -> Vec<&ExtFunctionDef> { self.ext_functions.values().filter(|f| f.schema == s && f.name == base).collect() };
        if name.0.len() > 1 {
            return in_schema(&self.resolve_schema_name(&name.0[name.0.len() - 2]));
        }
        let temp = pgmem_types::context::search_path().temp_schema;
        for e in self.search_path() {
            if let crate::PathEntry::Schema(s) = e
                && temp.as_deref() != Some(s.as_str())
            {
                let found = in_schema(&s);
                if !found.is_empty() {
                    return found;
                }
            }
        }
        Vec::new()
    }

    pub fn put_ext_function(&mut self, def: ExtFunctionDef) {
        self.ext_functions.insert(def.oid, def);
    }

    /// `pg_cast` row OID of an extension cast from `source` to `target`.
    pub fn ext_cast_oid(&self, source: &Type, target: &Type) -> Option<Oid> {
        self.ext_casts.values().find(|c| c.source == *source && c.target == *target).map(|c| c.oid)
    }

    pub fn ext_casts(&self) -> impl Iterator<Item = &ExtCastDef> {
        self.ext_casts.values()
    }

    pub fn ext_cast_by_oid(&self, oid: Oid) -> Option<&ExtCastDef> {
        self.ext_casts.get(&oid)
    }

    pub fn put_ext_cast(&mut self, def: ExtCastDef) {
        self.ext_casts.insert(def.oid, def);
    }

    /// Removes every built-in member of extension `ext` (on DROP EXTENSION).
    pub fn clear_extension_builtins(&mut self, ext: &str) {
        self.ext_types.retain(|_, t| t.extension != ext);
        self.ext_functions.retain(|_, f| f.extension != ext);
        self.ext_casts.retain(|_, c| c.extension != ext);
    }

    /// Moves the built-in members of extension `ext` to `target` (ALTER EXTENSION SET SCHEMA).
    pub fn move_extension_builtins(&mut self, ext: &str, target: &str) {
        for t in self.ext_types.values_mut().filter(|t| t.extension == ext) {
            t.schema = target.to_owned();
        }
        for f in self.ext_functions.values_mut().filter(|f| f.extension == ext) {
            f.schema = target.to_owned();
        }
    }

    /// `ext_types`/`ext_functions`/`ext_casts` that live in a renamed schema.
    pub(crate) fn rename_schema_ext_builtins(&mut self, old: &str, new: &str) {
        for t in self.ext_types.values_mut().filter(|t| t.schema == old) {
            t.schema = new.to_owned();
        }
        for f in self.ext_functions.values_mut().filter(|f| f.schema == old) {
            f.schema = new.to_owned();
        }
        for e in self.extensions.values_mut().filter(|e| e.schema == old) {
            e.schema = new.to_owned();
        }
    }
}
