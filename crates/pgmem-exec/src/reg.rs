//! The `reg*` OID alias types: name ↔ OID resolution against the catalog (`regclassin`,
//! `regtypein`, ... and their output functions).

use crate::funcs::string::quote_ident;
use pgmem_catalog::{Catalog, PG_CATALOG, PG_CATALOG_NAMESPACE_OID, PUBLIC_NAMESPACE_OID, PathEntry};
use pgmem_types::context::{RegCatalog, RegNames};
use pgmem_types::{RegKind, SqlError, SqlResult, Type, Value, code, text};
use std::any::Any;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};

/// Namespaces pgmem knows, with Postgres' fixed OIDs (information_schema's varies per
/// cluster; any stable value will do).
const NAMESPACES: &[(&str, u32)] = &[
    ("pg_catalog", PG_CATALOG_NAMESPACE_OID),
    ("public", PUBLIC_NAMESPACE_OID),
    ("pg_toast", 99),
    ("information_schema", crate::catalog_views::INFORMATION_SCHEMA_NAMESPACE_OID),
];

/// The session user's OID (the bootstrap superuser).
const BOOTSTRAP_ROLE_OID: u32 = 10;

/// A row of `pg_operator`. pgmem has no user-defined operators.
struct Operator {
    oid: u32,
    name: &'static str,
    /// The operand types; 0 for the missing left one of a prefix operator.
    left: u32,
    right: u32,
    /// `oprcode`.
    function: &'static str,
}

/// The built-in operators (recorded from PostgreSQL 18).
fn operators() -> &'static [Operator] {
    static ROWS: OnceLock<Vec<Operator>> = OnceLock::new();
    ROWS.get_or_init(|| {
        let row = |l: &'static str| {
            let mut f = l.split('\t');
            let mut next = || f.next().unwrap_or_default();
            let (oid, name, left, right, function) = (next(), next(), next(), next(), next());
            let number = |s: &str| s.parse().unwrap_or(0);
            Operator { oid: number(oid), name, left: number(left), right: number(right), function }
        };
        include_str!("catalog_views/pg_operator.tsv").lines().map(row).collect()
    })
}

fn operators_named(name: &str) -> impl Iterator<Item = &'static Operator> {
    operators().iter().filter(move |o| o.name == name)
}

/// The operand types of the built-in operators `name` (left 0: a prefix operator).
pub(crate) fn operator_operands(name: &str) -> impl Iterator<Item = (u32, u32)> {
    operators_named(name).map(|o| (o.left, o.right))
}

/// The function of the binary operator on types `left` and `right`.
pub(crate) fn binary_operator_function(name: &str, left: u32, right: u32) -> Option<&'static str> {
    operators_named(name).find(|o| o.left == left && o.right == right).map(|o| o.function)
}

/// The binary operator on types `left` and `right`.
pub(crate) fn binary_operator(name: &str, left: u32, right: u32) -> Option<u32> {
    operators_named(name).find(|o| o.left == left && o.right == right).map(|o| o.oid)
}

/// Whether PostgreSQL has a built-in operator `name` that takes operands of these types, as they
/// are or implicitly cast. Operators on polymorphic types are left out: pgmem has those.
pub(crate) fn operator_taking(name: &str, left: Option<&Type>, right: &Type) -> bool {
    operators_named(name).any(|o| {
        let left = match left {
            None => o.left == 0,
            Some(t) => Type::from_oid(o.left).is_some_and(|to| takes(&to, t)),
        };
        left && Type::from_oid(o.right).is_some_and(|to| takes(&to, right))
    })
}

/// Whether an operand of type `to` can be given as `from`.
pub(crate) fn takes(to: &Type, from: &Type) -> bool {
    crate::cast::cast_context(from, to) == Some(crate::cast::CoercionContext::Implicit)
}

/// The schema, operator and operand types in `integer + text`, `- text` or `integer pg_catalog.+ text`, as errors
/// write them. A domain of
/// `catalog` counts as its base type.
pub(crate) fn written_operator<'t>(catalog: &Catalog, text: &'t str) -> Option<WrittenOperator<'t>> {
    let is_operator = |w: &&str| !w.is_empty() && w.chars().all(|c| "+-*/<>=~!@#%^&|`?".contains(c));
    let parts = |w: &'t str| w.rsplit_once('.').map_or((None, w), |(schema, op)| (Some(schema), op));
    let written = text.split(' ').find(|w| is_operator(&parts(w).1))?;
    let (schema, op) = parts(written);
    let operand = |name: &str| {
        written_type(name).or_else(|| {
            let parts = parse_qualified(name).ok()?;
            Some(catalog.lookup_type(&pgmem_ir::ObjectName(parts)).ok()??.as_type().base())
        })
    };
    let (left, right) = match text.strip_prefix(written) {
        Some(right) => (None, right),
        None => {
            let (left, right) = text.split_once(&format!(" {written} "))?;
            (Some(operand(left)?), right)
        }
    };
    Some((schema, op, left, operand(right.trim_start())?))
}

/// The built-in type (or `citext`, `hstore`) an error names `text`.
pub(crate) fn written_type(text: &str) -> Option<Type> {
    match crate::catalog_views::builtin_type_shown_as(text) {
        Some(oid) => Type::from_oid(oid),
        None => Type::from_sql_name(text),
    }
}

/// The binary operator that runs `function`.
pub(crate) fn operator_calling(function: &str) -> Option<&'static str> {
    operators().iter().find(|o| o.function == function && o.left != 0).map(|o| o.name)
}

fn operator_by_oid(oid: u32) -> Option<&'static Operator> {
    operators().iter().find(|o| o.oid == oid)
}

/// (OID, name) of the built-in text search configurations or dictionaries (recorded from
/// PostgreSQL 18).
fn ts_objects(kind: RegKind) -> impl Iterator<Item = (u32, &'static str)> {
    let wanted = if kind == RegKind::Config { "config" } else { "dictionary" };
    include_str!("catalog_views/pg_ts_objects.tsv").lines().filter_map(move |l| {
        let rest = l.strip_prefix(wanted)?.strip_prefix('\t')?;
        let (oid, name) = rest.split_once('\t')?;
        Some((oid.parse().ok()?, name))
    })
}

/// The name of a built-in text search configuration or dictionary.
pub fn text_search_name(kind: RegKind, oid: u32) -> Option<&'static str> {
    ts_objects(kind).find(|(o, _)| *o == oid).map(|(_, name)| name)
}

/// The text search configuration or dictionary a (possibly qualified) name stands for.
pub fn text_search_object(name: &str, kind: RegKind) -> SqlResult<Value> {
    lookup_builtin(name, kind)
}

struct SessionCatalog {
    catalog: Mutex<Arc<Catalog>>,
    user: String,
}

impl SessionCatalog {
    fn catalog(&self) -> Arc<Catalog> {
        Arc::clone(&self.catalog.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl RegCatalog for SessionCatalog {
    fn name(&self, kind: RegKind, oid: u32) -> String {
        reg_name(kind, oid, &self.catalog(), &self.user)
    }

    fn read(&self, kind: RegKind, text: &str) -> SqlResult<Value> {
        to_reg(Value::Text(text.to_owned()), kind, &self.catalog(), &self.user)
    }
}

/// The input and output functions of the `reg*` types for a session of `user` reading `catalog`.
pub fn names(catalog: Arc<Catalog>, user: String) -> RegNames {
    RegNames(Arc::new(SessionCatalog { catalog: Mutex::new(catalog), user }))
}

/// Runs `f` with the running statement's [`SessionCatalog`], if it is in a session.
fn with_session<R>(f: impl FnOnce(&SessionCatalog) -> R) -> Option<R> {
    let names = pgmem_types::context::reg_names()?;
    let names: &dyn Any = &*names.0;
    names.downcast_ref::<SessionCatalog>().map(f)
}

/// The catalog the `reg*` input and output functions of the running statement read. A
/// subtransaction that rolls back gives it back to [`refresh_names`].
pub fn names_catalog() -> Option<Arc<Catalog>> {
    with_session(SessionCatalog::catalog)
}

/// Makes the `reg*` input and output functions of the running statement read `catalog`: a
/// statement in a function body changed it, or its change was undone.
pub fn refresh_names(catalog: Arc<Catalog>) {
    with_session(|s| *s.catalog.lock().unwrap_or_else(PoisonError::into_inner) = catalog);
}

/// Splits a possibly qualified, possibly quoted name (`public."My Table"`) into folded parts.
pub fn parse_qualified(s: &str) -> SqlResult<Vec<String>> {
    let invalid = || SqlError::new(code::INVALID_NAME, "invalid name syntax");
    let mut parts = Vec::new();
    let mut chars = s.trim().chars().peekable();
    loop {
        let mut part = String::new();
        if chars.peek() == Some(&'"') {
            chars.next();
            loop {
                match chars.next() {
                    Some('"') if chars.peek() == Some(&'"') => {
                        chars.next();
                        part.push('"');
                    }
                    Some('"') => break,
                    Some(c) => part.push(c),
                    None => return Err(invalid()),
                }
            }
        } else {
            while let Some(&c) = chars.peek() {
                if c == '.' {
                    break;
                }
                part.extend(c.to_lowercase());
                chars.next();
            }
            part = part.trim().to_owned();
        }
        if part.is_empty() {
            return Err(invalid());
        }
        parts.push(part);
        match chars.next() {
            Some('.') => {}
            None => return Ok(parts),
            Some(_) => return Err(invalid()),
        }
    }
}

/// The schema, if any, and name of an object's written name (`DeconstructQualifiedName`): a
/// database before them must be the session's.
pub(crate) fn schema_and_name(mut parts: Vec<String>) -> SqlResult<Vec<String>> {
    match parts.as_slice() {
        [_] | [_, _] => {}
        [database, _, _] if pgmem_types::context::is_current_database(database) => {
            parts.remove(0);
        }
        [_, _, _] => {
            return Err(SqlError::feature_not_supported(format!("cross-database references are not implemented: {}", parts.join("."))));
        }
        _ => return Err(SqlError::syntax(format!("improper qualified name (too many dotted names): {}", parts.join(".")))),
    }
    Ok(parts)
}

/// [`schema_and_name`] of a relation (`makeRangeVarFromNameList`, `RangeVarGetRelid`), whose errors
/// are worded otherwise.
fn relation_schema_and_name(s: &str) -> SqlResult<Vec<String>> {
    let parts = parse_qualified(s)?;
    let written = parts.join(".");
    schema_and_name(parts).map_err(|e| match e.code {
        code::FEATURE_NOT_SUPPORTED => {
            SqlError::feature_not_supported(format!("cross-database references are not implemented: \"{written}\""))
        }
        _ => SqlError::syntax(format!("improper relation name (too many dotted names): {written}")),
    })
}

/// Resolves a relation named in a string (`'app."My T"'`) through the search path.
pub fn relation_from_text(s: &str, catalog: &Catalog) -> SqlResult<Option<pgmem_catalog::Relation>> {
    let parts = relation_schema_and_name(s)?;
    catalog.lookup_relation(&pgmem_ir::ObjectName(parts))
}

fn namespace_name(oid: u32) -> Option<&'static str> {
    NAMESPACES.iter().find(|(_, o)| *o == oid).map(|(n, _)| *n)
}

/// The output text of a reg* OID: the object's name, or the number when there is none.
pub fn reg_name(kind: RegKind, oid: u32, catalog: &Catalog, user: &str) -> String {
    if oid == 0 {
        return if matches!(kind, RegKind::Oper | RegKind::Operator) { "0" } else { "-" }.to_owned();
    }
    let name = match kind {
        RegKind::Class => catalog
            .relation_by_oid(oid)
            .map(|r| class_display(catalog, &r))
            .or_else(|| catalog.composite_by_relid(oid).map(|t| composite_display(catalog, t)))
            .or_else(|| crate::catalog_views::system_relation_by_oid(oid).map(|d| system_display(catalog, d))),
        // `format_type` also knows the types pgmem has no values of (`anyelement`, `tsvector`).
        RegKind::Type => Type::from_oid(oid).map(|t| t.name()).or_else(|| crate::funcs::catalog::format_type(oid, -1, catalog)),
        // `public` can be renamed or dropped, the other built-in ones can't.
        RegKind::Namespace => {
            let built_in = || namespace_name(oid).filter(|_| oid != PUBLIC_NAMESPACE_OID);
            catalog.schema_by_oid(oid).map(|s| s.name.as_str()).or_else(built_in).map(quote_ident)
        }
        RegKind::Role => role_name(catalog, oid, user),
        RegKind::Proc => proc_name(catalog, oid),
        RegKind::Procedure => procedure_name(catalog, oid),
        RegKind::Oper => operator_by_oid(oid)
            .map(|o| if operators_named(o.name).count() == 1 { o.name.to_owned() } else { format!("pg_catalog.{}", o.name) }),
        RegKind::Operator => operator_by_oid(oid).map(|o| {
            let ty = |t: u32| {
                if t == 0 { "NONE".to_owned() } else { crate::funcs::catalog::format_type(t, -1, catalog).unwrap_or_else(|| t.to_string()) }
            };
            format!("{}({},{})", o.name, ty(o.left), ty(o.right))
        }),
        RegKind::Collation => crate::collation::display(catalog, oid),
        RegKind::Config | RegKind::Dictionary => ts_objects(kind).find(|(o, _)| *o == oid).map(|(_, n)| quote_ident(n)),
    };
    name.unwrap_or_else(|| oid.to_string())
}

fn lookup_class(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let parts = relation_schema_and_name(s)?;
    let missing = || SqlError::undefined_table(s.trim());
    let system = |d: &crate::catalog_views::Def| Value::Reg(RegKind::Class, d.oid, system_display(catalog, d));
    let user = |rel: &pgmem_catalog::Relation| Value::Reg(RegKind::Class, rel.oid(), class_display(catalog, rel));
    let composite = |t: &pgmem_catalog::TypeDef| match &t.kind {
        pgmem_catalog::TypeDefKind::Composite { relid, .. } => Value::Reg(RegKind::Class, *relid, composite_display(catalog, t)),
        _ => unreachable!("composite_relation returns composite types"),
    };
    match parts.as_slice() {
        // An unqualified name takes the first match along the effective search path
        // (pg_catalog implicitly first), system relations included.
        [n] => {
            for e in catalog.search_path() {
                let schema = match &e {
                    PathEntry::System => PG_CATALOG,
                    PathEntry::Schema(s) => s.as_str(),
                };
                if let Some(d) = crate::catalog_views::system_relation(Some(schema), n) {
                    return Ok(system(d));
                }
                if let Some(rel) = catalog.relation(schema, n) {
                    return Ok(user(&rel));
                }
                if let Some(t) = catalog.composite_relation(schema, n) {
                    return Ok(composite(t));
                }
            }
            Err(missing())
        }
        [schema, n] if schema == "pg_catalog" || schema == "information_schema" => {
            crate::catalog_views::system_relation(Some(schema), n).map(system).ok_or_else(missing)
        }
        _ => {
            let name = pgmem_ir::ObjectName(parts);
            match catalog.find_relation(&name)? {
                Some(rel) => Ok(user(&rel)),
                None => catalog.find_composite_relation(&name)?.map(|t| composite(&t)).ok_or_else(missing),
            }
        }
    }
}

/// `RelationIsVisible`: whether an unqualified name finds the relation `schema.name`, user
/// or system, along the effective search path.
pub fn relation_visible(catalog: &Catalog, schema: &str, name: &str) -> bool {
    catalog.relation_visible(schema, name, |s, n| crate::catalog_views::system_relation(Some(s), n).is_some())
}

/// `regclassout`: the name, schema-qualified unless the search path finds it by name.
fn class_display(catalog: &Catalog, rel: &pgmem_catalog::Relation) -> String {
    crate::deparse::relation_name(catalog, rel.schema(), rel.name())
}

/// `regclassout` of a composite type's relation.
fn composite_display(catalog: &Catalog, t: &pgmem_catalog::TypeDef) -> String {
    crate::deparse::relation_name(catalog, &t.schema, &t.name)
}

/// How a system relation prints as regclass.
fn system_display(catalog: &Catalog, d: &crate::catalog_views::Def) -> String {
    crate::deparse::relation_name(catalog, d.schema, d.name)
}

/// `regtypein`: a type name as `format_type` or SQL writes it (`integer`, `int4`,
/// `character varying(10)`, `text[]`, `pg_catalog.int8`).
fn lookup_type(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let missing = || SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", s.trim()));
    let mut name = s.trim().to_ascii_lowercase();
    let mut dims = 0;
    while let Some(base) = name.strip_suffix("[]") {
        name = base.trim_end().to_owned();
        dims += 1;
    }
    if let Some(open) = name.find('(') {
        let close = name.rfind(')').ok_or_else(missing)?;
        name = format!("{}{}", name[..open].trim_end(), &name[close + 1..]);
    }
    let name = name.strip_prefix("pg_catalog.").unwrap_or(&name);
    let mut ty = match Type::from_sql_name(name) {
        Some(t) => t,
        // A user type: the name as written (quoted names keep their case), optionally public.
        None => {
            let mut written = s.trim();
            while let Some(base) = written.strip_suffix("[]") {
                written = base.trim_end();
            }
            let parts = schema_and_name(parse_qualified(written)?)?;
            let builtin = match parts.as_slice() {
                [schema, n] if schema == PG_CATALOG => Type::from_sql_name(n),
                // In quotes it is the catalog's name, not SQL's: `"int4"`, but not `"integer"`.
                [n] => Type::from_sql_name(n).filter(|t| t.typname() == *n),
                _ => None,
            };
            match builtin {
                Some(t) => t,
                None => crate::usertypes::lookup_type(catalog, &pgmem_ir::ObjectName(parts))?.ok_or_else(missing)?,
            }
        }
    };
    for _ in 0..dims {
        ty = Type::array_of(ty);
    }
    Ok(Value::Reg(RegKind::Type, ty.oid(), ty.name()))
}

fn lookup_namespace(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let parts = parse_qualified(s)?;
    let [name] = parts.as_slice() else {
        return Err(SqlError::new(code::INVALID_NAME, "invalid name syntax"));
    };
    let oid = catalog.namespace_oid(name).ok_or_else(|| pgmem_catalog::undefined_schema(name))?;
    Ok(Value::Reg(RegKind::Namespace, oid, quote_ident(name)))
}

/// `regrolein`: a role name (one part; quoting preserves case).
fn lookup_role(s: &str, catalog: &Catalog, user: &str) -> SqlResult<Value> {
    let parts = parse_qualified(s)?;
    let [name] = parts.as_slice() else {
        return Err(SqlError::new(code::INVALID_NAME, "invalid name syntax"));
    };
    let oid = role_oid(catalog, user, name);
    let oid = oid.ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist")))?;
    Ok(Value::Reg(RegKind::Role, oid, quote_ident(name)))
}

/// A role's OID by name (the session user is the bootstrap superuser).
pub fn role_oid(catalog: &Catalog, user: &str, name: &str) -> Option<u32> {
    if name == user {
        return Some(BOOTSTRAP_ROLE_OID);
    }
    catalog.role(name).map(|r| r.oid).or_else(|| crate::catalog_views::predefined_role(name))
}

/// `regroleout`: the role's name, or its number once it is gone.
fn role_name(catalog: &Catalog, oid: u32, user: &str) -> Option<String> {
    if oid == BOOTSTRAP_ROLE_OID {
        return Some(quote_ident(user));
    }
    let name = catalog
        .roles()
        .find(|r| r.oid == oid)
        .map(|r| r.name.clone())
        .or_else(|| crate::catalog_views::predefined_role_name(oid).map(str::to_owned))?;
    Some(quote_ident(&name))
}

/// The functions (user ones and builtins) a possibly qualified name finds: (oid, argument
/// type OIDs).
fn functions_named(parts: &[String], catalog: &Catalog) -> Vec<(u32, Vec<u32>)> {
    // Along the search path one function hides another with the same arguments.
    if let [name] = parts {
        return path_candidates(catalog, name);
    }
    let mut out: Vec<(u32, Vec<u32>)> = catalog
        .find_functions(&pgmem_ir::ObjectName(parts.to_vec()))
        .iter()
        .map(|f| (f.oid, f.input_types().iter().map(Type::oid).collect()))
        .collect();
    if let [schema, n] = parts {
        let of_schema = crate::extensions::installed_procs(catalog, n).filter(|(_, s)| s == schema);
        out.extend(of_schema.map(|(p, _)| (p.oid, p.args.clone())));
    }
    if let [schema, n] = parts
        && schema == PG_CATALOG
    {
        out.extend(crate::catalog_views::builtin_procs().iter().filter(|p| p.name == n).map(|p| (p.oid, p.args.clone())));
    }
    out
}

fn no_function(s: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_FUNCTION, format!("function \"{}\" does not exist", s.trim()))
}

/// `regprocin`: a function name that must find exactly one function.
fn lookup_proc(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let parts = schema_and_name(parse_qualified(s)?)?;
    match functions_named(&parts, catalog).as_slice() {
        [] => Err(no_function(s)),
        [(oid, _)] => Ok(Value::Reg(RegKind::Proc, *oid, reg_name(RegKind::Proc, *oid, catalog, ""))),
        _ => Err(SqlError::new(code::AMBIGUOUS_FUNCTION, format!("more than one function named \"{}\"", s.trim()))),
    }
}

/// Whether the built-in object a (possibly qualified) name stands for can be looked up by its
/// last part: the name has no schema or `pg_catalog`.
fn names_builtin(parts: Vec<String>) -> SqlResult<bool> {
    Ok(match schema_and_name(parts)?.as_slice() {
        [schema, _] => schema == PG_CATALOG,
        _ => true,
    })
}

/// `regcollationin`.
fn lookup_collation(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let oid = crate::collation::lookup(catalog, &pgmem_ir::ObjectName(schema_and_name(parse_qualified(s)?)?))?;
    Ok(Value::Reg(RegKind::Collation, oid, crate::collation::display(catalog, oid).unwrap_or_default()))
}

/// `regconfigin`, `regdictionaryin`: one of the built-in objects by name.
fn lookup_builtin(s: &str, kind: RegKind) -> SqlResult<Value> {
    let parts = parse_qualified(s)?;
    let written = parts.join(".");
    let name = parts.last().map_or("", String::as_str);
    let found = names_builtin(parts.clone())?.then(|| ts_objects(kind).find(|(_, n)| *n == name).map(|(oid, _)| oid)).flatten();
    let oid = found.ok_or_else(|| {
        let missing = match kind {
            RegKind::Config => format!("text search configuration \"{written}\" does not exist"),
            _ => format!("text search dictionary \"{written}\" does not exist"),
        };
        SqlError::new(code::UNDEFINED_OBJECT, missing)
    })?;
    Ok(Value::Reg(kind, oid, quote_ident(name)))
}

/// What [`written_operator`] reads.
pub(crate) type WrittenOperator<'t> = (Option<&'t str>, &'t str, Option<Type>, Type);

fn no_operator(s: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_FUNCTION, format!("operator does not exist: {s}"))
}

/// `regoperin`: an operator name that must find exactly one operator.
fn lookup_oper(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let parts = parse_qualified(s)?;
    let name = parts.last().map_or("", String::as_str);
    let mut found = names_builtin(parts.clone())?.then(|| operators_named(name)).into_iter().flatten();
    let Some(op) = found.next() else { return Err(no_operator(s)) };
    if found.next().is_some() {
        return Err(SqlError::new(code::AMBIGUOUS_FUNCTION, format!("more than one operator named {s}")));
    }
    Ok(Value::Reg(RegKind::Oper, op.oid, reg_name(RegKind::Oper, op.oid, catalog, "")))
}

/// `regoperatorin`: `name(left, right)`, `NONE` standing for a prefix operator's left operand.
fn lookup_operator(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let (parts, args) = name_and_args(s, catalog, true)?;
    let (left, right) = match args.as_slice() {
        [_] => {
            return Err(SqlError::new(code::UNDEFINED_PARAMETER, "missing argument")
                .with_hint("Use NONE to denote the missing argument of a unary operator."));
        }
        [l, r] => (*l, *r),
        _ => return Err(SqlError::new("54023", "too many arguments").with_hint("Provide two argument types for operator.")),
    };
    let name = parts.last().map_or("", String::as_str);
    let op = names_builtin(parts.clone())?
        .then(|| operators_named(name).find(|o| o.left == left && o.right == right))
        .flatten()
        .ok_or_else(|| no_operator(s))?;
    Ok(Value::Reg(RegKind::Operator, op.oid, reg_name(RegKind::Operator, op.oid, catalog, "")))
}

/// `regprocedurein`: `name(type, ...)`.
fn lookup_procedure(s: &str, catalog: &Catalog) -> SqlResult<Value> {
    let (parts, args) = name_and_args(s, catalog, false)?;
    let found = functions_named(&schema_and_name(parts)?, catalog).into_iter().find(|(_, a)| *a == args).ok_or_else(|| no_function(s))?;
    Ok(Value::Reg(RegKind::Procedure, found.0, reg_name(RegKind::Procedure, found.0, catalog, "")))
}

/// `parseNameAndArgTypes`: the name and argument type OIDs of `name(type, ...)`; with
/// `allow_none`, `NONE` is 0.
fn name_and_args(s: &str, catalog: &Catalog, allow_none: bool) -> SqlResult<(Vec<String>, Vec<u32>)> {
    let text = s.trim();
    let open = text.find('(').ok_or_else(|| SqlError::new(code::INVALID_TEXT_REPRESENTATION, "expected a left parenthesis"))?;
    let close = text
        .rfind(')')
        .filter(|c| *c > open)
        .ok_or_else(|| SqlError::new(code::INVALID_TEXT_REPRESENTATION, "expected a right parenthesis"))?;
    let parts = parse_qualified(&text[..open])?;
    let inner = text[open + 1..close].trim();
    let mut args = Vec::new();
    if !inner.is_empty() {
        let mut depth = 0i32;
        let mut start = 0;
        let mut pieces = Vec::new();
        for (i, c) in inner.char_indices() {
            match c {
                '(' => depth += 1,
                ')' => depth -= 1,
                ',' if depth == 0 => {
                    pieces.push(&inner[start..i]);
                    start = i + 1;
                }
                _ => {}
            }
        }
        pieces.push(&inner[start..]);
        for p in pieces {
            let p = p.trim();
            if allow_none && p.eq_ignore_ascii_case("none") {
                args.push(0);
                continue;
            }
            // Pseudo-types (`"any"`, `anyelement`, `internal`) by their pg_type name. The types of
            // information_schema, which print qualified, have no bare name.
            let pseudo = p.trim_matches('"').to_ascii_lowercase();
            let oid = match lookup_type(p, catalog) {
                Ok(Value::Reg(_, oid, _)) => oid,
                Ok(_) => 0,
                Err(e) => crate::catalog_views::builtin_type_name(|_, n| n == pseudo)
                    .filter(|(_, _, formatted)| !formatted.starts_with("information_schema."))
                    .map(|(oid, _, _)| oid)
                    .ok_or(e)?,
            };
            args.push(oid);
        }
    }
    Ok((parts, args))
}

/// `generate_function_name`: how a call of the function prints. `args` are the types it is
/// called with, `user` the function when it is not a built-in one. The name is qualified
/// unless a call by that name alone, with those types, finds the same function.
pub fn call_name(catalog: &Catalog, user: Option<&pgmem_catalog::FunctionDef>, name: &str, args: &[Type]) -> String {
    let types: Vec<u32> = args.iter().map(Type::oid).collect();
    let Some(f) = user else {
        let shadowed = !builtin_visible(catalog, PG_CATALOG, name, &types);
        return if shadowed { format!("{PG_CATALOG}.{}", quote_ident(name)) } else { quote_ident(name) };
    };
    let candidates = path_candidates(catalog, &f.name);
    let found = match candidates.iter().find(|(_, a)| *a == types) {
        Some((oid, _)) => *oid == f.oid,
        // A call that converts arguments or leaves some out.
        None => candidates.iter().any(|(oid, _)| *oid == f.oid),
    };
    if found { quote_ident(&f.name) } else { format!("{}.{}", quote_ident(&f.schema), quote_ident(&f.name)) }
}

/// `regprocout`: the function's name, schema-qualified unless that name alone finds exactly
/// this function (`FuncnameGetCandidates`).
fn proc_name(catalog: &Catalog, oid: u32) -> Option<String> {
    let (schema, name) = match catalog.function_by_oid(oid) {
        Some(f) => (f.schema.clone(), f.name.clone()),
        None if let Some((p, schema)) = crate::extensions::proc_by_oid(catalog, oid) => (schema, p.name.to_owned()),
        None => {
            let p = crate::catalog_views::builtin_proc(oid)?;
            (p.schema().to_owned(), p.name.to_owned())
        }
    };
    let unique = matches!(path_candidates(catalog, &name).as_slice(), [(only, _)] if *only == oid);
    Some(if unique { quote_ident(&name) } else { format!("{}.{}", quote_ident(&schema), quote_ident(&name)) })
}

/// `FuncnameGetCandidates` for an unqualified name: (oid, argument type OIDs) of the functions
/// along the search path, a function hiding any later one with the same arguments.
fn path_candidates(catalog: &Catalog, name: &str) -> Vec<(u32, Vec<u32>)> {
    let temp = pgmem_types::context::search_path().temp_schema;
    let mut out: Vec<(u32, Vec<u32>)> = Vec::new();
    for e in catalog.search_path() {
        let found: Vec<(u32, Vec<u32>)> = match e {
            PathEntry::System => {
                crate::catalog_views::builtin_procs().iter().filter(|p| p.name == name).map(|p| (p.oid, p.args.clone())).collect()
            }
            PathEntry::Schema(s) if temp.as_deref() == Some(s.as_str()) => continue,
            PathEntry::Schema(s) => catalog
                .functions()
                .filter(|f| f.schema == s && f.name == name)
                .map(|f| (f.oid, f.input_types().iter().map(Type::oid).collect()))
                .chain(
                    crate::extensions::installed_procs(catalog, name)
                        .filter(|(_, schema)| *schema == s)
                        .map(|(p, _)| (p.oid, p.args.clone())),
                )
                .collect(),
        };
        for c in found {
            if !out.iter().any(|(_, args)| *args == c.1) {
                out.push(c);
            }
        }
    }
    out
}

/// `regprocedureout` (`format_procedure`): `name(type,type)`, the name qualified unless
/// `FunctionIsVisible`.
fn procedure_name(catalog: &Catalog, oid: u32) -> Option<String> {
    let (name, args) = match catalog.function_by_oid(oid) {
        Some(f) => {
            let visible = catalog.function_visible(f, &crate::catalog_views::builtin_function_exists);
            let name = if visible { quote_ident(&f.name) } else { format!("{}.{}", quote_ident(&f.schema), quote_ident(&f.name)) };
            (name, f.input_types().iter().map(Type::oid).collect::<Vec<_>>())
        }
        None if let Some((p, schema)) = crate::extensions::proc_by_oid(catalog, oid) => {
            let name = if crate::extensions::schema_visible(catalog, &schema) {
                quote_ident(p.name)
            } else {
                format!("{}.{}", quote_ident(&schema), quote_ident(p.name))
            };
            (name, p.args.clone())
        }
        None => {
            let p = crate::catalog_views::builtin_proc(oid)?;
            let name = if builtin_visible(catalog, p.schema(), p.name, &p.args) {
                quote_ident(p.name)
            } else {
                format!("{}.{}", p.schema(), quote_ident(p.name))
            };
            (name, p.args.clone())
        }
    };
    let types: Vec<String> =
        args.iter().map(|a| crate::funcs::catalog::format_type(*a, -1, catalog).unwrap_or_else(|| a.to_string())).collect();
    Some(format!("{name}({})", types.join(",")))
}

/// `FunctionIsVisible` for the function `oid`; `None` when there is none.
pub fn function_visible(catalog: &Catalog, oid: u32) -> Option<bool> {
    if let Some(f) = catalog.function_by_oid(oid) {
        return Some(catalog.function_visible(f, &crate::catalog_views::builtin_function_exists));
    }
    if let Some((_, schema)) = crate::extensions::proc_by_oid(catalog, oid) {
        return Some(crate::extensions::schema_visible(catalog, &schema));
    }
    let p = crate::catalog_views::builtin_proc(oid)?;
    Some(builtin_visible(catalog, p.schema(), p.name, &p.args))
}

/// `FunctionIsVisible` for a builtin function: its schema is searched (`pg_catalog` always is,
/// first unless listed later), and no function with the same signature sits in one before it.
fn builtin_visible(catalog: &Catalog, schema: &str, name: &str, args: &[u32]) -> bool {
    let temp = pgmem_types::context::search_path().temp_schema;
    for e in catalog.search_path() {
        match e {
            PathEntry::System if schema == PG_CATALOG => return true,
            PathEntry::System => {}
            PathEntry::Schema(s) if s == schema => return true,
            PathEntry::Schema(s) if temp.as_deref() == Some(s.as_str()) => {}
            PathEntry::Schema(s) => {
                let shadows = catalog
                    .functions()
                    .any(|f| f.schema == s && f.name == name && f.input_types().iter().map(Type::oid).eq(args.iter().copied()));
                if shadows {
                    return false;
                }
            }
        }
    }
    schema == PG_CATALOG
}

/// The text a `reg*` constant written `text` prints as in a deparsed expression. Postgres
/// stores the constant as an OID and prints it with the type's output function, so the name
/// follows the session's search path, not the one the text was written under: `text`
/// resolves under `def_path` (the path of the definition, when it is not the session's) and
/// prints under the session's. `None` when it names nothing (printed as written).
pub fn const_display(ty: &Type, text: &str, catalog: &Catalog, user: &str, def_path: Option<&[String]>) -> Option<String> {
    let resolve = || const_oids(ty, text, catalog, user);
    let oids = match def_path {
        Some(path) => pgmem_types::context::with_search_path(path, resolve),
        None => resolve(),
    }?;
    match ty {
        Type::Reg(kind) => Some(reg_name(*kind, oids.parse().ok()?, catalog, user)),
        Type::Array(e) => {
            let Type::Reg(kind) = **e else { return None };
            let named = to_reg_array(Value::Text(oids), kind, catalog, user).ok()?;
            text::encode(&named, ty).ok()
        }
        _ => None,
    }
}

/// Converts an array, or the text of one, to an array of a reg* type (`'{a,b}'::regclass[]`).
pub fn to_reg_array(v: Value, kind: RegKind, catalog: &Catalog, user: &str) -> SqlResult<Value> {
    let v = match v {
        Value::Text(s) => text::decode(&s, &Type::array_of(Type::Text))?,
        other => other,
    };
    let items = |items: Vec<Value>| -> SqlResult<Vec<Value>> {
        items
            .into_iter()
            .map(|i| if matches!(i, Value::Array(_)) { to_reg_array(i, kind, catalog, user) } else { to_reg(i, kind, catalog, user) })
            .collect()
    };
    Ok(match v {
        Value::Null => Value::Null,
        Value::Array(a) => Value::Array(items(a)?),
        Value::BoundedArray(lower, a) => Value::BoundedArray(lower, items(a)?),
        other => return Err(SqlError::cannot_coerce(&other.natural_type().name(), &Type::array_of(Type::Reg(kind)).name())),
    })
}

/// The constant `text` of type `ty` (a `reg*` type or an array of one) with every name replaced
/// by its OID, which is what Postgres stores: it keeps meaning the same object whatever the
/// search path is and whatever the object is renamed to. `None` when a name finds nothing.
pub fn const_oids(ty: &Type, text: &str, catalog: &Catalog, user: &str) -> Option<String> {
    let v = Value::Text(text.to_owned());
    match ty {
        Type::Reg(kind) => match to_reg(v, *kind, catalog, user).ok()? {
            Value::Reg(_, oid, _) => Some(oid.to_string()),
            _ => None,
        },
        Type::Array(e) => {
            let Type::Reg(kind) = **e else { return None };
            let names = to_reg_array(v, kind, catalog, user).ok()?;
            text::encode(&oids(names), &Type::array_of(Type::Oid)).ok()
        }
        _ => None,
    }
}

/// The user functions that the constant `text` of type `ty` names.
pub(crate) fn user_functions(ty: &Type, text: &str, catalog: &Catalog) -> Vec<u32> {
    if catalog.functions().next().is_none() {
        return Vec::new();
    }
    let oids = const_oids(ty, text, catalog, "").unwrap_or_default();
    let oids = oids.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse().ok());
    oids.filter(|o| catalog.function_by_oid(*o).is_some()).collect()
}

/// Whether a string constant could name a user function as a `regproc` or `regprocedure` constant.
pub(crate) fn names_user_function(text: &str, catalog: &Catalog) -> bool {
    [RegKind::Proc, RegKind::Procedure].into_iter().map(Type::Reg).any(|ty| {
        let array = text.contains('{').then(|| Type::array_of(ty.clone()));
        [Some(ty), array].into_iter().flatten().any(|ty| !user_functions(&ty, text, catalog).is_empty())
    })
}

/// Whether a string constant could name a user relation as a `regclass` constant, or several as an array.
pub(crate) fn names_user_relation(text: &str, catalog: &Catalog) -> bool {
    let class = Type::Reg(RegKind::Class);
    let array = text.contains('{').then(|| Type::array_of(class.clone()));
    [Some(class), array].into_iter().flatten().filter_map(|ty| const_oids(&ty, text, catalog, "")).any(|oids| {
        let mut oids = oids.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<u32>().ok());
        oids.any(is_user_object)
    })
}

/// How a definition stores a `regtype`, `regcollation` or `regnamespace` constant of a user object: its OID,
/// marked so that it can't be taken for a string or number. What looks for the uses of an object finds it
/// without binding the expression.
pub(crate) fn stored_object(oid: u32) -> String {
    format!("\u{1}{oid}")
}

/// The object that the constant `text` is [`stored_object`] of.
pub(crate) fn stored_oid(text: &str) -> Option<u32> {
    text.strip_prefix('\u{1}')?.parse().ok()
}

/// Whether definitions store constants of this type as [`stored_object`].
pub(crate) fn is_marked(kind: RegKind) -> bool {
    matches!(kind, RegKind::Type | RegKind::Collation | RegKind::Namespace)
}

/// Whether `oid` is an object that can be dropped or renamed. The schema `public` is one, with a fixed OID.
pub(crate) fn is_user_object(oid: u32) -> bool {
    oid >= pgmem_catalog::FIRST_USER_OID || oid == PUBLIC_NAMESPACE_OID
}

/// Whether a string constant could name a user type (or a relation's row type), collation or schema as a
/// constant that is stored as [`stored_object`], or any role as a `regrole` constant, which is refused.
pub(crate) fn names_marked_object(text: &str, catalog: &Catalog, user: &str) -> bool {
    let kinds = [RegKind::Type, RegKind::Collation, RegKind::Namespace].map(Type::Reg);
    let arrays = kinds.clone().map(Type::array_of);
    let arrays = arrays.iter().filter(|_| text.contains('{'));
    kinds.iter().chain(arrays).filter_map(|ty| const_oids(ty, text, catalog, user)).any(|oids| {
        let mut oids = oids.split(|c: char| !c.is_ascii_digit()).filter_map(|n| n.parse::<u32>().ok());
        oids.any(is_user_object)
    }) || names_role(text, catalog, user)
}

/// Whether a string constant is one that `regrole` takes.
pub(crate) fn names_role(text: &str, catalog: &Catalog, user: &str) -> bool {
    const_oids(&Type::Reg(RegKind::Role), text, catalog, user).is_some()
}

/// Whether a string constant could name an object as a constant of some `reg*` type.
pub fn names_object(text: &str, catalog: &Catalog, user: &str) -> bool {
    use RegKind::{Class, Collation, Config, Dictionary, Namespace, Oper, Operator, Proc, Procedure, Role, Type as TypeName};
    let kinds = [Class, TypeName, Proc, Procedure, Namespace, Role, Oper, Operator, Collation, Config, Dictionary];
    kinds.into_iter().any(|k| {
        let ty = Type::Reg(k);
        const_oids(&ty, text, catalog, user).is_some()
            || (text.contains('{') && const_oids(&Type::array_of(ty), text, catalog, user).is_some())
    })
}

fn oids(v: Value) -> Value {
    match v {
        Value::Reg(_, oid, _) => Value::Oid(oid),
        Value::Array(a) => Value::Array(a.into_iter().map(oids).collect()),
        Value::BoundedArray(lower, a) => Value::BoundedArray(lower, a.into_iter().map(oids).collect()),
        Value::ArrayElement(a) => Value::ArrayElement(Box::new(oids(*a))),
        other => other,
    }
}

/// The `to_reg*` functions: [`to_reg`], NULL for a name that finds nothing or is not a name. A name
/// of too many parts or in another database is an error, as PostgreSQL raises those hard.
pub fn to_reg_or_null(v: Value, kind: RegKind, catalog: &Catalog, user: &str) -> SqlResult<Value> {
    match to_reg(v, kind, catalog, user) {
        Err(e) if !matches!(e.code, code::SYNTAX_ERROR | code::FEATURE_NOT_SUPPORTED) => Ok(Value::Null),
        found => found,
    }
}

/// Converts a value to a reg* type (`'t'::regclass`, `16384::regclass`, `oid::regtype`).
pub fn to_reg(v: Value, kind: RegKind, catalog: &Catalog, user: &str) -> SqlResult<Value> {
    let from_oid = |oid: u32| Value::Reg(kind, oid, reg_name(kind, oid, catalog, user));
    match v {
        Value::Null => Ok(Value::Null),
        Value::Oid(o) | Value::Reg(_, o, _) => Ok(from_oid(o)),
        Value::Int2(_) | Value::Int4(_) | Value::Int8(_) => {
            let n = v.as_i64().unwrap_or_default();
            let oid = u32::try_from(n).or_else(|_| i32::try_from(n).map(i32::cast_unsigned)).map_err(|_| SqlError::out_of_range("OID"))?;
            Ok(from_oid(oid))
        }
        Value::Text(s) | Value::CiText(s) => {
            if let Some(oid) = stored_oid(&s).filter(|_| is_marked(kind)) {
                return Ok(from_oid(oid));
            }
            // All-digit input is an OID.
            if !s.trim().is_empty() && s.trim().bytes().all(|b| b.is_ascii_digit()) {
                return Ok(from_oid(text::parse_oid(&s)?));
            }
            if s.trim() == "-" && !matches!(kind, RegKind::Oper | RegKind::Operator) {
                return Ok(Value::Reg(kind, 0, "-".to_owned()));
            }
            match kind {
                RegKind::Class => lookup_class(&s, catalog),
                RegKind::Type => lookup_type(&s, catalog),
                RegKind::Namespace => lookup_namespace(&s, catalog),
                RegKind::Role => lookup_role(&s, catalog, user),
                RegKind::Proc => lookup_proc(&s, catalog),
                RegKind::Procedure => lookup_procedure(&s, catalog),
                RegKind::Oper => lookup_oper(&s, catalog),
                RegKind::Operator => lookup_operator(&s, catalog),
                RegKind::Collation => lookup_collation(&s, catalog),
                RegKind::Config | RegKind::Dictionary => lookup_builtin(&s, kind),
            }
        }
        other => Err(SqlError::cannot_coerce(&other.natural_type().name(), &Type::Reg(kind).name())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qualified_names_fold_and_unquote() {
        assert_eq!(parse_qualified("Public.\"My T\"").ok(), Some(vec!["public".to_owned(), "My T".to_owned()]));
        assert_eq!(parse_qualified("t").ok(), Some(vec!["t".to_owned()]));
        assert!(parse_qualified("a..b").is_err());
    }

    #[test]
    fn regtype_names() {
        let catalog = Catalog::new();
        let name = |s: &str| match lookup_type(s, &catalog) {
            Ok(Value::Reg(_, _, n)) => n,
            other => format!("{other:?}"),
        };
        assert_eq!(name("int4"), "integer");
        assert_eq!(name("character varying(10)"), "character varying");
        assert_eq!(name("text[]"), "text[]");
        assert_eq!(name("pg_catalog.int8"), "bigint");
        assert!(lookup_type("nope", &catalog).is_err());
    }
}
