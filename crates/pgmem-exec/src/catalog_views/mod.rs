//! Virtual `pg_catalog` / `information_schema` relations, computed from the running
//! transaction's catalog and the session when a query reads them. No copy outlives the query
//! ([`cache`]), so none can drift.
//!
//! Each relation is a column spec (`"oid:oid, relname:name, relpages:int4=0"`, the column list
//! of the Postgres 18 relation with the value columns default to) and a function producing its
//! rows. Builtin data that never changes (builtin types, predefined roles) is recorded from
//! Postgres 18 in the `*.tsv` files next to this module.

mod aggregates;
mod builtin;
pub mod cache;
mod depend;
mod information_schema;
#[cfg(test)]
pub(crate) mod keyed;
mod model;
mod pg_catalog;
mod policies;
pub mod routines;
mod rowtypes;
mod table_stats;

use crate::eval::EvalCtx;
use crate::plan::{KeyedRowsFn, Row, VirtualRows, VirtualRowsFn};
use pgmem_catalog::{Catalog, PG_CATALOG, Relation};
use pgmem_types::{SqlResult, Type, Value, code, text};
use std::collections::{HashMap, HashSet};
use std::sync::OnceLock;

pub use builtin::{BuiltinProc, builtin_proc, builtin_procs};
pub(crate) use depend::{
    COLLATION_CLASS_OID, Dependencies, Dependent, EVENT_TRIGGER_CLASS_OID, EXTENSION_CLASS_OID, REWRITE_CLASS_OID, TYPE_CLASS_OID,
    default_column, dependents_of, dependents_of_attribute,
};
pub use depend::{PLPGSQL_EXTENSION_OID, describe_object_fn, identify_object_as_address_fn, identify_object_fn, rule_oid, ruledef};
pub(crate) use depend::{functions_of_function, functions_of_query, functions_of_statistics, functions_of_table, functions_of_type};
pub(crate) use depend::{
    matview_reads_column, policy_reads_column, relations_of_body, rowtype_relation, rule_objects, rule_reads_column,
    trigger_when_relations, trigger_when_users, type_name_text, view_reads_column,
};
pub(crate) use depend::{reads_column, type_text};
pub(crate) use model::attrdef_oid;
pub use model::rowtype_oid as rowtype_oid_of;
pub use model::{
    ATTRDEF_CLASS_OID, CLASS_CLASS_OID, CONSTRAINT_CLASS_OID, INFORMATION_SCHEMA_NAMESPACE_OID, Model, NAMESPACE_CLASS_OID, PROC_CLASS_OID,
    SUPERUSER_OID, TRIGGER_CLASS_OID, constraint_def, index_def, not_null_constraint_name, sequence_type,
};
pub use model::{rowtype_array_oid as rowtype_array_oid_of, rowtype_relid};
pub use pg_catalog::{
    DomainCon, available_extension, builtin_cast_exists, builtin_cast_function, builtin_cast_method, builtin_implicit_cast, builtin_type,
    builtin_types, domain_constraints, predefined_role, predefined_role_name, provided_cast_oid, type_storage,
};
pub(crate) use pg_catalog::{index_collations, index_opclasses, toast_oid};
pub use rowtypes::system_row_types;

pub struct VirtualTable {
    pub columns: Vec<(String, Type)>,
    pub rows: VirtualRows,
}

/// The names of an index's columns (`attname` of its `pg_attribute` rows), INCLUDE ones last.
pub(crate) fn index_column_names(table: &pgmem_catalog::TableDef, index: &pgmem_catalog::IndexDef) -> Vec<String> {
    Model::index_atts(table, index).into_iter().map(|a| a.name).collect()
}

/// A relation's columns with the value each takes when a row doesn't set it.
pub struct Spec(Vec<(String, Type, Value)>);

/// For each column of `spec`, whether pgmem gives it a simpler type than Postgres does.
pub fn simplified_columns(spec: &str) -> impl Iterator<Item = bool> + '_ {
    spec.split(',').map(|col| {
        let decl = col.split_once('=').map_or(col, |(d, _)| d);
        decl.split_once(':').is_some_and(|(_, ty)| spec_type(ty.trim()).1)
    })
}

/// The type pgmem gives a column the spec strings declare as `name`, and whether it is something
/// simpler than the type Postgres has there.
fn spec_type(name: &str) -> (Type, bool) {
    let (base, array) = match name.strip_suffix("[]") {
        Some(b) => (b, true),
        None => (name, false),
    };
    let (t, simplified) = match base {
        "pg_node_tree" | "anyarray" | "pg_lsn" => (Type::Text, true),
        "xid" | "cid" => (Type::Oid, true),
        other => Type::from_sql_name(other).map_or((Type::Text, true), |t| (t, false)),
    };
    (if array { Type::array_of(t) } else { t }, simplified)
}

impl Spec {
    pub fn parse(spec: &str) -> Spec {
        Spec(
            spec.split(',')
                .map(|col| {
                    let col = col.trim();
                    let (decl, default) = match col.split_once('=') {
                        Some((d, v)) => (d, Some(v)),
                        None => (col, None),
                    };
                    let (name, ty) = decl.split_once(':').unwrap_or((decl, "text"));
                    let ty = spec_type(ty.trim()).0;
                    let value = match default {
                        Some("~") => Value::Text(String::new()),
                        Some(v) => text::decode(v, &ty).unwrap_or(Value::Null),
                        None => Value::Null,
                    };
                    (name.trim().to_owned(), ty, value)
                })
                .collect(),
        )
    }

    pub fn columns(&self) -> Vec<(String, Type)> {
        self.0.iter().map(|(n, t, _)| (n.clone(), t.clone())).collect()
    }

    /// Where column `name` is.
    pub fn position(&self, name: &str) -> Option<usize> {
        self.0.iter().position(|(n, _, _)| n == name)
    }

    /// A row with the given columns set and every other column at its default.
    pub fn row(&self, values: Vec<(&str, Value)>) -> Row {
        let mut row: Row = self.0.iter().map(|(_, _, d)| d.clone()).collect();
        // Values mostly come in the order of the columns: look on from the last one.
        let mut next = 0;
        for (name, v) in values {
            let at = |from: usize, to: usize| self.0[from..to].iter().position(|(n, _, _)| n == name).map(|i| from + i);
            if let Some(i) = at(next, self.0.len()).or_else(|| at(0, next)) {
                row[i] = v;
                next = i + 1;
            } else {
                debug_assert!(false, "no column {name} in spec");
            }
        }
        row
    }
}

/// A virtual relation: schema, name, `pg_class` OID and kind, column spec, rows.
pub struct Def {
    pub schema: &'static str,
    pub name: &'static str,
    pub oid: u32,
    /// `pg_class.relkind`: `r` for catalog tables, `v` for views.
    pub kind: char,
    pub spec: &'static str,
    pub rows: VirtualRowsFn,
    /// The rows are a function of the transaction's catalog and the session's environment alone,
    /// so a query may compute them once ([`cache`]). Not so for what another session or the query
    /// itself changes meanwhile: locks, activity, sequence values, settings, databases.
    pub fixed: bool,
    /// The rows by OID ([`KeyedRowsFn`]), for a fixed relation whose first column is an OID that is
    /// never NULL.
    pub keyed: Option<KeyedRowsFn>,
}

fn all_defs() -> impl Iterator<Item = &'static Def> {
    pg_catalog::DEFS.iter().chain(table_stats::DEFS).chain(information_schema::DEFS.iter())
}

/// The columns of the system relation `relid`, whose [`Spec`] is `spec`. A spec has the base type of a column
/// whose type is a domain of `information_schema`.
fn column_types(relid: u32, spec: &str) -> Vec<(String, Type)> {
    let mut columns = Spec::parse(spec).columns();
    for ((_, ty), recorded) in columns.iter_mut().zip(builtin::system_columns(relid)) {
        if pg_catalog::builtin_type(recorded.type_oid).is_some_and(|t| t.domain_base().is_some()) {
            *ty = Type::Domain(recorded.type_oid);
        }
    }
    columns
}

/// Looks up a virtual relation by schema and name.
pub fn lookup(schema: &str, name: &str) -> Option<VirtualTable> {
    all_defs()
        .find(|d| d.schema == schema && d.name == name)
        .map(|d| VirtualTable { columns: column_types(d.oid, d.spec), rows: VirtualRows { rows: d.rows, fixed: d.fixed, keyed: d.keyed } })
}

/// What a relation name in FROM means.
pub(crate) enum FromRelation {
    /// A virtual relation of this schema.
    System(&'static str),
    User(Relation),
}

/// Finds the relation `name` in FROM names, when it isn't a CTE.
pub(crate) fn from_relation(catalog: &Catalog, name: &pgmem_ir::ObjectName) -> SqlResult<Option<FromRelation>> {
    match name.schema() {
        Some("pg_catalog") => return Ok(Some(FromRelation::System("pg_catalog"))),
        Some("information_schema") => return Ok(Some(FromRelation::System("information_schema"))),
        _ => {}
    }
    // A policy's subqueries read the relations resolved when it was created.
    if let Some(r) = catalog.pinned_relation(name) {
        return Ok(Some(FromRelation::User(r)));
    }
    // The search path puts pg_catalog's (virtual) relations first unless it is listed later.
    let found = catalog.resolve(name, |schema, n| {
        if schema == PG_CATALOG {
            lookup(PG_CATALOG, n).map(|_| FromRelation::System(PG_CATALOG))
        } else {
            catalog.relation(schema, n).map(FromRelation::User)
        }
    });
    found.or_else(|e| if e.code == code::INVALID_SCHEMA_NAME { Ok(None) } else { Err(e) })
}

/// A virtual relation by name in `pg_catalog` (what an unqualified catalog name resolves to)
/// or with an explicit schema.
pub fn system_relation(schema: Option<&str>, name: &str) -> Option<&'static Def> {
    all_defs().find(|d| d.name == name && schema.is_none_or(|s| s == d.schema) && (schema.is_some() || d.schema == "pg_catalog"))
}

pub fn system_relation_by_oid(oid: u32) -> Option<&'static Def> {
    all_defs().find(|d| d.oid == oid)
}

pub fn defs() -> impl Iterator<Item = &'static Def> {
    all_defs()
}

/// Whether Postgres has the system relation `name` (as written, parts joined with `.`), modeled
/// here or not.
pub fn builtin_relation_named(name: &str) -> bool {
    let (schema, relation) = name.split_once('.').unwrap_or((PG_CATALOG, name));
    system_row_types().iter().any(|t| t.schema == schema && t.name == relation)
}

/// Whether Postgres has the builtin type `name` (as written, perhaps an array of it), modeled
/// here or not.
pub fn builtin_type_named(name: &str) -> bool {
    let name = name.trim_end_matches("[]");
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    builtin_type_name(|_, n| n == name).is_some()
}

/// Whether pg_catalog has a builtin function `name` taking exactly these argument types.
pub fn builtin_function_exists(name: &str, args: &[pgmem_types::Type]) -> bool {
    builtin_procs().iter().any(|p| p.name == name && p.args.iter().copied().eq(args.iter().map(Type::oid)))
}

/// Whether PostgreSQL has a built-in function `name` (as written), whatever its arguments.
pub fn builtin_function_named(name: &str) -> bool {
    let name = name.strip_prefix("pg_catalog.").unwrap_or(name);
    builtin_procs().iter().any(|p| p.name == name)
}

/// Whether PostgreSQL has a built-in aggregate function `name` (as written).
pub fn builtin_aggregate_named(name: &str) -> bool {
    static NAMES: OnceLock<HashSet<&'static str>> = OnceLock::new();
    let names = NAMES.get_or_init(|| builtin_procs().iter().filter(|p| p.is_aggregate()).map(|p| p.name).collect());
    names.contains(name.strip_prefix("pg_catalog.").unwrap_or(name))
}

/// Whether argument `i` of a call of the builtin function `name` with `n` arguments can be a
/// value of any type as it is (`"any"`, `anyelement`, `anynonarray`).
pub fn builtin_takes_any(name: &str, n: usize, i: usize) -> bool {
    const ANY: u32 = 2276;
    const ANYELEMENT: u32 = 2283;
    const ANYNONARRAY: u32 = 2776;
    builtin_procs().iter().filter(|p| p.name == name).any(|p| {
        // Only `VARIADIC "any"` takes more arguments than are declared.
        let variadic = p.args.last() == Some(&ANY) && n >= p.args.len();
        let declared = if variadic { p.args.get(i).or(p.args.last()) } else { p.args.get(i).filter(|_| p.args.len() == n) };
        declared.is_some_and(|t| matches!(*t, ANY | ANYELEMENT | ANYNONARRAY))
    })
}

/// The overloads of pg_catalog's `name`.
fn procs_named(name: &str) -> impl Iterator<Item = &'static BuiltinProc> {
    static BY_NAME: OnceLock<HashMap<&'static str, Vec<&'static BuiltinProc>>> = OnceLock::new();
    let by_name = BY_NAME.get_or_init(|| {
        let mut names: HashMap<_, Vec<_>> = HashMap::new();
        for p in builtin_procs() {
            names.entry(p.name).or_default().push(p);
        }
        names
    });
    by_name.get(name).into_iter().flatten().copied()
}

/// Whether every pg_catalog overload named `name` is immutable (`provolatile = 'i'`).
/// Functions missing from the recorded data are not assumed immutable.
pub fn builtin_function_immutable(name: &str) -> bool {
    static IMMUTABLE: OnceLock<HashMap<&'static str, bool>> = OnceLock::new();
    let immutable = IMMUTABLE.get_or_init(|| {
        let mut names = HashMap::new();
        for p in builtin_procs() {
            *names.entry(p.name).or_insert(true) &= p.volatility() == 'i';
        }
        names
    });
    immutable.get(name).copied().unwrap_or(false)
}

/// Whether a call of pg_catalog's `name` with arguments of types `args` (`Unknown`: an untyped
/// literal) is immutable, whichever overload it is resolved to: the one of these very types, or any
/// they can be coerced to. None when no overload takes them.
pub fn builtin_call_immutable(name: &str, args: &[Type]) -> Option<bool> {
    let takes = |p: &&BuiltinProc, fits: &dyn Fn(&Type, u32) -> bool| {
        let declared = p.args_for(args.len());
        declared.len() == args.len() && args.iter().zip(declared).all(|(a, want)| *a == Type::Unknown || fits(a, want))
    };
    let implicit = crate::cast::CoercionContext::Implicit;
    let coerced = |a: &Type, want: u32| Type::from_oid(want).is_none_or(|t| crate::cast::can_coerce(a, &t, implicit));
    let mut volatility = procs_named(name).filter(|p| takes(p, &|a, want| a.oid() == want)).map(BuiltinProc::volatility).peekable();
    if volatility.peek().is_some() {
        return Some(volatility.all(|v| v == 'i'));
    }
    let mut volatility = procs_named(name).filter(|p| takes(p, &coerced)).map(BuiltinProc::volatility).peekable();
    volatility.peek()?;
    Some(volatility.all(|v| v == 'i'))
}

/// Whether the operator `op` of pg_catalog on exactly these operand types is immutable; None when there
/// is no such operator.
pub fn operator_immutable(op: &str, left: &Type, right: &Type) -> Option<bool> {
    let (left, right) = (left.oid(), right.oid());
    let function = crate::reg::binary_operator_function(op, left, right)?;
    procs_named(function).find(|p| p.args == [left, right]).map(|p| p.volatility() == 'i')
}

/// Whether converting a value from one type to another reads no setting: the cast's function is
/// immutable, or for a conversion through text the output and the input function are. The casts of
/// users are not looked at ([`cast_immutable_in`] does).
pub fn cast_immutable(from: &Type, to: &Type) -> bool {
    conversion_immutable(None, from, to)
}

/// [`cast_immutable`], where the casts created in `catalog` come before the builtin ones.
pub fn cast_immutable_in(catalog: &Catalog, from: &Type, to: &Type) -> bool {
    conversion_immutable(Some(catalog), from, to)
}

fn conversion_immutable(catalog: Option<&Catalog>, from: &Type, to: &Type) -> bool {
    let (from, to) = (from.base(), to.base());
    if from == to || from == Type::Unknown {
        return true;
    }
    if let Some((catalog, cast)) = catalog.and_then(|c| Some((c, c.cast_in_effect(&from, &to)?))) {
        return match (cast.function, cast.method) {
            (Some(function), _) => catalog.function_by_oid(function).is_some_and(|f| f.volatility == 'i'),
            // WITH INOUT.
            (None, 'i') => io_immutable(&from, &to),
            // WITHOUT FUNCTION: the types are stored alike.
            (None, _) => true,
        };
    }
    if let (Some(a), Some(b)) = (from.element(), to.element()) {
        return conversion_immutable(catalog, a, b);
    }
    // The functions of these are immutable.
    if crate::extensions::provided_cast(from.oid(), to.oid()).is_some() {
        return true;
    }
    // citext is stored as text is, has its input and output functions, and casts like it.
    let as_text = |t: Type| if t == Type::CiText { Type::Text } else { t };
    let (from, to) = (as_text(from), as_text(to));
    if from == to {
        return true;
    }
    match pg_catalog::builtin_cast_function(from.oid(), to.oid()) {
        // The types are stored alike.
        Some(0) => true,
        Some(function) => builtin_proc(function).is_none_or(|p| p.volatility() == 'i'),
        None => io_immutable(&from, &to),
    }
}

/// Whether the output function of `from` and the input function of `to` are immutable. Those of an enum,
/// a composite, a range and an array are not (`enum_out`, `record_out`, `range_out`, `array_out`).
fn io_immutable(from: &Type, to: &Type) -> bool {
    let io = |t: &Type, f: for<'t> fn(&'t pg_catalog::BuiltinType) -> &'t str| {
        // Those of both extension types are (`citextin`, `hstore_in`, ...).
        matches!(t, Type::CiText | Type::HStore) || pg_catalog::builtin_type(t.oid()).is_some_and(|t| builtin_function_immutable(f(t)))
    };
    io(from, |t| t.output_function()) && io(to, |t| t.input_function())
}

/// Whether pg_catalog has functions `name` of `args` arguments, and all of them are strict
/// (`proisstrict`).
pub fn builtin_call_strict(name: &str, args: usize) -> bool {
    let mut calls = procs_named(name).filter(|p| p.args.len() == args).peekable();
    calls.peek().is_some() && calls.all(BuiltinProc::is_strict)
}

/// Whether some pg_catalog overload named `name` is volatile (`provolatile = 'v'`).
pub fn builtin_function_volatile(name: &str) -> bool {
    procs_named(name).any(|p| p.volatility() == 'v')
}

/// Every builtin type's name and `format_type` text, recorded from Postgres 18 (`oid`,
/// `typname`, `format_type(oid, NULL)`), for the types pgmem does not model.
const PG_TYPE_NAMES: &str = include_str!("pg_type_names.tsv");

/// (oid, typname, format_type) of a builtin type.
pub fn builtin_type_name(f: impl Fn(u32, &str) -> bool) -> Option<(u32, &'static str, &'static str)> {
    PG_TYPE_NAMES.lines().find_map(|l| {
        let mut it = l.split('\t');
        let oid = it.next()?.parse().ok()?;
        let name = it.next()?;
        let formatted = it.next()?;
        f(oid, name).then_some((oid, name, formatted))
    })
}

/// The OID of the builtin type `format_type` shows as `text`.
pub fn builtin_type_shown_as(text: &str) -> Option<u32> {
    PG_TYPE_NAMES.lines().find_map(|l| {
        let mut it = l.split('\t');
        let oid = it.next()?.parse().ok()?;
        (it.nth(1)? == text).then_some(oid)
    })
}

/// The OID of the first builtin function with this name.
pub fn builtin_proc_oid(name: &str) -> Option<u32> {
    static OIDS: OnceLock<HashMap<&'static str, u32>> = OnceLock::new();
    let oids = OIDS.get_or_init(|| builtin_procs().iter().rev().map(|p| (p.name, p.oid)).collect());
    oids.get(name).copied()
}

/// `pg_get_viewdef` of the system views, recorded from Postgres 18: `schema.name`, the
/// definition, the pretty definition (`\n`, `\t` and `\\` escaped).
const SYSTEM_VIEWDEFS: &str = include_str!("system_viewdefs.tsv");

fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c != '\\' {
            out.push(c);
            continue;
        }
        match chars.next() {
            Some('n') => out.push('\n'),
            Some('t') => out.push('\t'),
            Some(other) => out.push(other),
            None => out.push('\\'),
        }
    }
    out
}

/// The definition of a system view (`pg_get_viewdef`), by OID.
pub fn system_viewdef(oid: u32, pretty: bool) -> Option<String> {
    let d = system_relation_by_oid(oid).filter(|d| d.kind == 'v')?;
    let key = format!("{}.{}", d.schema, d.name);
    let line = SYSTEM_VIEWDEFS.lines().find(|l| l.split('\t').next() == Some(key.as_str()))?;
    let mut fields = line.split('\t').skip(1);
    let plain = fields.next()?;
    Some(unescape(if pretty { fields.next().unwrap_or(plain) } else { plain }))
}

// Value helpers for row builders.

pub(crate) fn oid(o: u32) -> Value {
    Value::Oid(o)
}

pub(crate) fn name(s: &str) -> Value {
    Value::Text(text::truncate_name(s))
}

pub(crate) fn txt(s: impl Into<String>) -> Value {
    Value::Text(s.into())
}

pub(crate) fn ch(c: char) -> Value {
    if c == '\0' { Value::Text(String::new()) } else { Value::Text(c.to_string()) }
}

pub(crate) fn int2(n: usize) -> Value {
    Value::Int2(i16::try_from(n).unwrap_or(i16::MAX))
}

pub(crate) fn int4(n: i64) -> Value {
    Value::Int4(i32::try_from(n).unwrap_or(i32::MAX))
}

pub(crate) fn int8(n: usize) -> Value {
    Value::Int8(i64::try_from(n).unwrap_or(i64::MAX))
}

pub(crate) fn boolean(b: bool) -> Value {
    Value::Bool(b)
}

pub(crate) fn yes_no(b: bool) -> Value {
    txt(if b { "YES" } else { "NO" })
}

pub(crate) fn rows_of(spec: &str, f: impl FnOnce(&Spec) -> Vec<Row>) -> Vec<Row> {
    f(&Spec::parse(spec))
}

/// The model of the catalog whose rows the running transaction sees.
pub(crate) fn snapshot<'a>(ctx: &'a EvalCtx) -> Model<'a> {
    Model::new(ctx.txn.catalog_rows(), ctx.env)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spec_defaults_and_types() {
        let s = Spec::parse("oid:oid, relname:name, relpages:int4=0, relkind:\"char\"=r, relacl:aclitem[], x:\"char\"=~");
        assert_eq!(s.columns()[3], ("relkind".to_owned(), Type::Char));
        let row = s.row(vec![("relname", name("t"))]);
        assert_eq!(row, vec![Value::Null, name("t"), Value::Int4(0), txt("r"), Value::Null, txt("")]);
    }

    #[test]
    fn every_relation_spec_parses_and_names_are_unique() {
        let mut seen = std::collections::HashSet::new();
        for d in defs() {
            assert!(seen.insert((d.schema, d.name)), "duplicate {}.{}", d.schema, d.name);
            assert!(!Spec::parse(d.spec).columns().is_empty());
        }
    }
}
