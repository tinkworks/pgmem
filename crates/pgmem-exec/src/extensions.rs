//! CREATE / DROP EXTENSION. Every extension Postgres 18 ships can be installed (recorded in
//! `pg_extension`); pgmem implements the functions and types of pgcrypto, uuid-ossp, citext,
//! pg_trgm, hstore and btree_gist, which are available whether or not they are installed.

use crate::eval::StatementState;
use crate::operators;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{ArgMode, Catalog, EXTENSION_PROC_OID_BASE, ExtensionDef, FuncArg, FuncReturn, FunctionDef, Oid};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{CITEXT_OID, HSTORE_OID, SqlError, SqlResult, Type, code};

/// The builtin types extensions provide: (extension, `pg_type.typname`, OID). Their array types
/// are `_typname` with the OID after it.
pub(crate) const EXTENSION_TYPES: &[(&str, &str, u32)] = &[("citext", "citext", CITEXT_OID), ("hstore", "hstore", HSTORE_OID)];

/// The extension's type `name` of `schema` (`citext`, `_citext`), when the extension is installed there.
pub(crate) fn type_in_schema(cat: &Catalog, schema: &str, name: &str) -> Option<Type> {
    EXTENSION_TYPES.iter().find_map(|(ext, typname, _)| {
        if cat.extension(ext)?.schema != schema {
            return None;
        }
        let ty = Type::from_sql_name(typname)?;
        match name.strip_prefix('_') {
            _ if name == *typname => Some(ty),
            // A type of that name takes it over.
            Some(elem) if elem == *typname && !cat.type_exists(schema, name) => Some(Type::array_of(ty)),
            _ => None,
        }
    })
}

/// The types that the installed extension with OID `ext` provides.
pub(crate) fn types_of(cat: &Catalog, ext: Oid) -> Vec<Type> {
    let of_ext = |name: &str| cat.extension(name).is_some_and(|e| e.oid == ext);
    EXTENSION_TYPES.iter().filter(|(name, ..)| of_ext(name)).filter_map(|(_, _, oid)| Type::from_oid(*oid)).collect()
}

/// Whether pgmem provides type, function, cast, operator, operator class or family `oid` for an extension. These have fixed OIDs.
pub(crate) fn is_provided(oid: Oid) -> bool {
    EXTENSION_TYPES.iter().any(|(_, _, o)| oid == *o || oid == o + 1)
        || is_extension_proc(oid)
        || extension_casts().iter().any(|c| c.oid == oid)
        || operators::is_provided(oid)
        || crate::opclass::is_provided(oid)
}

/// How late its extension creates the provided object `oid`, compared with the others of that extension.
pub(crate) fn creation_rank(oid: Oid) -> u32 {
    if let Some(c) = crate::opclass::provided_as(oid) {
        return 4 * c.after + 2;
    }
    // hstore's last script gives the type a function, so the type goes when that does.
    if oid == HSTORE_OID || oid == HSTORE_OID + 1 {
        return u32::MAX;
    }
    if let Some(o) = operators::provided_by_oid(oid) {
        return 4 * o.after;
    }
    let Some(p) = extension_procs().iter().find(|p| p.oid == oid) else { return 0 };
    let before = extension_procs().iter().filter(|q| q.extension == p.extension && q.oid < oid).count();
    4 * u32::try_from(before).unwrap_or(0) + 3
}

/// The OID of the first cast in [`EXTENSION_CASTS`]; each has the next one.
const EXTENSION_CAST_OID_BASE: Oid = 90_110;

/// The casts citext and hstore create, in the order of their scripts: extension, OIDs of the source and
/// target types, function (none for types stored alike) and `castcontext`. Every function is immutable and
/// takes the source type only.
const EXTENSION_CASTS: &[(&str, Oid, Oid, Option<&str>, char)] = &[
    ("citext", CITEXT_OID, 25, None, 'i'),
    ("citext", CITEXT_OID, 1043, None, 'i'),
    ("citext", CITEXT_OID, 1042, None, 'a'),
    ("citext", 25, CITEXT_OID, None, 'a'),
    ("citext", 1043, CITEXT_OID, None, 'a'),
    ("citext", 1042, CITEXT_OID, Some("citext"), 'a'),
    ("citext", 16, CITEXT_OID, Some("citext"), 'a'),
    ("citext", 869, CITEXT_OID, Some("citext"), 'a'),
    ("hstore", 1009, HSTORE_OID, Some("hstore"), 'e'),
    ("hstore", HSTORE_OID, 114, Some("hstore_to_json"), 'e'),
    ("hstore", HSTORE_OID, 3802, Some("hstore_to_jsonb"), 'e'),
];

/// One cast an extension provides, as its `pg_cast` row reports it.
pub(crate) struct ExtensionCast {
    pub oid: Oid,
    pub extension: &'static str,
    pub source: Oid,
    pub target: Oid,
    /// `castfunc`: 0 for types stored alike.
    pub function: Oid,
    /// `castcontext`.
    pub context: char,
}

impl ExtensionCast {
    /// `castmethod`: `f` (function) or `b` (binary).
    pub(crate) fn method(&self) -> char {
        if self.function == 0 { 'b' } else { 'f' }
    }
}

pub(crate) fn extension_casts() -> &'static [ExtensionCast] {
    static CASTS: std::sync::OnceLock<Vec<ExtensionCast>> = std::sync::OnceLock::new();
    CASTS.get_or_init(|| {
        let cast = |(oid, (extension, source, target, function, context)): (Oid, &(&'static str, Oid, Oid, Option<&str>, char))| {
            let own = |p: &&ExtensionProc| p.extension == *extension && Some(p.name) == *function && p.args == [*source];
            let function = extension_procs().iter().find(own).map_or(0, |p| p.oid);
            ExtensionCast { oid, extension, source: *source, target: *target, function, context: *context }
        };
        (EXTENSION_CAST_OID_BASE..).zip(EXTENSION_CASTS).map(cast).collect()
    })
}

/// The cast an extension provides from type OID `source` to `target`. An extension's type is there only
/// while it is installed, so its casts are too.
pub(crate) fn provided_cast(source: Oid, target: Oid) -> Option<&'static ExtensionCast> {
    extension_casts().iter().find(|c| c.source == source && c.target == target)
}

/// The extension type with this OID (or array OID): its `typname`, schema and whether `oid`
/// is the array type. Types of extensions that are not installed are not found.
pub(crate) fn type_by_oid(cat: &Catalog, oid: u32) -> Option<(&'static str, String, bool)> {
    EXTENSION_TYPES.iter().find_map(|(ext, typname, o)| {
        let schema = &cat.extension(ext)?.schema;
        (oid == *o || oid == o + 1).then(|| (*typname, schema.clone(), oid != *o))
    })
}

/// The functions of the extensions pgmem has something of, as `scripts/record-catalog.sh` records them from
/// Postgres 18 in the order they are created: extension, name, kind, volatility, parallel safety, strict, leakproof,
/// returns-set, language OID, cost, rows, return type OID, argument type OIDs, all-argument type OIDs,
/// argument modes, argument names, source, library. Those with a type pgmem lacks (`gtrgm`, `query_int`) are
/// left out. The citext and hstore types carry pgmem's fixed OIDs. pgmem does not run all of them.
const EXTENSION_PROCS: &str = pgmem_catalog::EXTENSION_PROCS;

/// One function an extension provides, as its `pg_proc` row reports it.
pub(crate) struct ExtensionProc {
    pub oid: u32,
    pub extension: &'static str,
    pub name: &'static str,
    pub kind: char,
    pub volatility: char,
    pub parallel: char,
    pub strict: bool,
    pub leakproof: bool,
    pub returns_set: bool,
    pub language: u32,
    pub cost: f32,
    pub rows: f32,
    pub ret: u32,
    /// The input argument types.
    pub args: Vec<u32>,
    /// `proallargtypes` (empty without OUT arguments), `proargmodes` and `proargnames`.
    pub all_args: Vec<u32>,
    pub modes: &'static str,
    pub names: Vec<&'static str>,
    pub src: &'static str,
    pub bin: &'static str,
}

impl ExtensionProc {
    /// The function as if a user had defined it in `schema`, to compare another definition with.
    pub(crate) fn definition(&self, schema: &str) -> FunctionDef {
        let ty = |oid: &u32| Type::from_oid(*oid).unwrap_or(Type::Unknown);
        let types = if self.all_args.is_empty() { &self.args } else { &self.all_args };
        let mode = |i: usize| match self.modes.chars().nth(i) {
            Some('o' | 't') => ArgMode::Out,
            Some('b') => ArgMode::InOut,
            Some('v') => ArgMode::Variadic,
            _ => ArgMode::In,
        };
        let name = |i: usize| self.names.get(i).map(|n| (*n).to_owned());
        let args: Vec<FuncArg> =
            types.iter().enumerate().map(|(i, t)| FuncArg { name: name(i), ty: ty(t), mode: mode(i), default: None }).collect();
        let outs = args.iter().filter(|a| matches!(a.mode, ArgMode::Out | ArgMode::InOut));
        let outs: Vec<(String, Type)> = outs.map(|a| (a.name.clone().unwrap_or_default(), a.ty.clone())).collect();
        let ret = match (self.returns_set, outs.is_empty()) {
            (true, false) => FuncReturn::Table(outs),
            (true, true) => FuncReturn::SetOf(ty(&self.ret)),
            (false, _) => FuncReturn::Scalar(ty(&self.ret)),
        };
        FunctionDef {
            oid: self.oid,
            schema: schema.to_owned(),
            name: self.name.to_owned(),
            procedure: false,
            args,
            ret,
            language: "c".to_owned(),
            body: self.src.to_owned(),
            sql_body: None,
            volatility: self.volatility,
            strict: self.strict,
            security_definer: false,
            leakproof: self.leakproof,
            parallel: self.parallel,
            cost: f64::from(self.cost),
            rows: f64::from(self.rows),
            config: Vec::new(),
            extensions: Vec::new(),
            aggregate: None,
        }
    }
}

/// What the extensions PostgreSQL ships provide (`scripts/record-catalog.sh`), of the ones
/// installed: the extension, then the fields of the line after its name.
fn provided<'a>(catalog: &'a Catalog, kind: &'a str) -> impl Iterator<Item = (&'a ExtensionDef, &'static str)> {
    include_str!("catalog_views/pg_extension_objects.tsv").lines().filter_map(move |l| {
        let (extension, rest) = l.split_once('\t')?;
        let rest = rest.strip_prefix(kind)?.strip_prefix('\t')?;
        Some((catalog.extension(extension)?, rest))
    })
}

/// Whether an installed extension provides the `kind` (`function`, `aggregate`, `type`, `relation`,
/// `dictionary`) `name`, as written, whether or not pgmem has it.
pub(crate) fn provides(catalog: &Catalog, kind: &str, name: &str) -> bool {
    let (schema, name) = name.rsplit_once('.').map_or((None, name), |(s, n)| (Some(s), n));
    provided(catalog, kind).any(|(e, names)| schema.is_none_or(|s| s == e.schema) && names.split(' ').any(|n| n == name))
}

/// Whether an installed extension, one in `schema` if given, provides an operator `name` for operands of
/// these types.
pub(crate) fn provides_operator(catalog: &Catalog, schema: Option<&str>, name: &str, left: Option<&Type>, right: &Type) -> bool {
    let takes = |to: u32, from: &Type| Type::from_oid(to).is_some_and(|to| crate::reg::takes(&to, from));
    operators::installed(catalog)
        .filter(|(e, o)| o.name == name && schema.is_none_or(|s| s == e.schema))
        .any(|(_, o)| takes(o.right, right) && left.map_or(o.left == 0, |left| takes(o.left, left)))
}

/// The operand types of the operators `op` that the installed extensions chosen by `from` provide.
fn operators_of<'a>(
    catalog: &'a Catalog,
    op: &'a str,
    from: impl Fn(&ExtensionDef) -> bool + 'a,
) -> impl Iterator<Item = (&'a ExtensionDef, Option<Type>, Type)> + 'a {
    operators::installed(catalog)
        .filter(move |(e, o)| o.name == op && from(e))
        .filter_map(|(e, o)| Some((e, if o.left == 0 { None } else { Some(Type::from_oid(o.left)?) }, Type::from_oid(o.right)?)))
}

/// The names of the extensions installed in `schema` that provide an operator `op`.
pub(crate) fn extensions_with_operator(catalog: &Catalog, schema: &str, op: &str) -> Vec<String> {
    let mut names: Vec<String> = operators_of(catalog, op, |e| e.schema == schema).map(|(e, ..)| e.name.clone()).collect();
    names.dedup();
    names
}

/// The operand types of the operator `op` that an installed extension chosen by `from` provides for operands
/// of types `l` and `r` (`oper_select_candidate`).
pub(crate) fn operator_from(catalog: &Catalog, from: impl Fn(&ExtensionDef) -> bool, op: &str, l: &Type, r: &Type) -> Option<(Type, Type)> {
    let (l, r) = (l.base(), r.base());
    let takes = |to: &Type, from: &Type| *from == Type::Unknown || to == from || crate::reg::takes(to, from);
    let fitting: Vec<(Type, Type)> = operators_of(catalog, op, from)
        .filter_map(|(_, lt, rt)| Some((lt?, rt)))
        .filter(|(lt, rt)| takes(lt, &l) && takes(rt, &r))
        .collect();
    // An untyped operand is first taken to be of the other one's type, then a string.
    let peer = |a: &Type, b: &Type| if *a == Type::Unknown { b.clone() } else { a.clone() };
    let same = (peer(&l, &r), peer(&r, &l));
    let exact = |given: &Type, to: &Type| given == to || *given == Type::Unknown && matches!(to, Type::Text | Type::CiText);
    let best = fitting.iter().find(|c| **c == same).or_else(|| fitting.iter().find(|(lt, rt)| exact(&l, lt) && exact(&r, rt)));
    best.or(fitting.first()).cloned()
}

/// Whether `oid` is that of a function an extension provides.
pub(crate) fn is_extension_proc(oid: Oid) -> bool {
    extension_procs().iter().any(|p| p.oid == oid)
}

pub(crate) fn extension_procs() -> &'static [ExtensionProc] {
    static PROCS: std::sync::OnceLock<Vec<ExtensionProc>> = std::sync::OnceLock::new();
    PROCS.get_or_init(|| {
        let oids = |s: &'static str| -> Vec<u32> { s.split(' ').filter_map(|o| o.parse().ok()).collect() };
        let ch = |s: &str| s.chars().next().unwrap_or(' ');
        EXTENSION_PROCS
            .lines()
            .enumerate()
            .filter_map(|(i, l)| {
                let mut f = l.split('\t');
                // Empty fields at the end are left out.
                let fields: [&'static str; 18] = std::array::from_fn(|_| f.next().unwrap_or_default());
                let [ext, name, kind, vol, par, strict, leak, set, lang, cost, rows, ret, args, all, modes, names, src, bin] = fields;
                Some(ExtensionProc {
                    oid: EXTENSION_PROC_OID_BASE + u32::try_from(i).ok()?,
                    extension: ext,
                    name,
                    kind: ch(kind),
                    volatility: ch(vol),
                    parallel: ch(par),
                    strict: strict == "true",
                    leakproof: leak == "true",
                    returns_set: set == "true",
                    language: lang.parse().ok()?,
                    cost: cost.parse().ok()?,
                    rows: rows.parse().ok()?,
                    ret: ret.parse().ok()?,
                    args: oids(args),
                    all_args: oids(all),
                    modes,
                    names: names.split(' ').filter(|n| !n.is_empty()).collect(),
                    src,
                    bin,
                })
            })
            .collect()
    })
}

/// The installed extensions' functions called `name`, with the schema each lives in. Those a user
/// redefined are among the catalog's functions instead.
pub(crate) fn installed_procs<'a>(cat: &'a Catalog, name: &'a str) -> impl Iterator<Item = (&'static ExtensionProc, String)> + 'a {
    extension_procs()
        .iter()
        .filter(move |p| p.name == name && cat.function_by_oid(p.oid).is_none())
        .filter_map(|p| Some((p, cat.extension(p.extension)?.schema.clone())))
}

/// The function `schema.name` with these argument types, when an installed extension provides it.
pub(crate) fn provided_function(cat: &Catalog, schema: &str, name: &str, inputs: &[Type]) -> Option<&'static ExtensionProc> {
    let oids: Vec<u32> = inputs.iter().map(Type::oid).collect();
    installed_procs(cat, name).find(|(p, s)| s == schema && p.args == oids).map(|(p, _)| p)
}

/// Fails when `schema` has a type or function that extension `name` brings: 42710 or 42723.
/// `moving` is `ALTER EXTENSION ... SET SCHEMA`.
pub(crate) fn check_names_free(cat: &Catalog, name: &str, schema: &str, moving: bool) -> SqlResult<()> {
    for (_, typname, _) in EXTENSION_TYPES.iter().filter(|(ext, ..)| *ext == name) {
        if !moving {
            cat.ensure_type_name_free(schema, typname)?;
            continue;
        }
        // A new array type gets another name when its own is taken; one that moves keeps it.
        let array = pgmem_catalog::default_array_name(typname);
        let taken = |n: &str| cat.type_exists(schema, n) || cat.array_type_owner(schema, n).is_some();
        if let Some(n) = [*typname, array.as_str()].into_iter().find(|n| taken(n)) {
            return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("type \"{n}\" already exists in schema \"{schema}\"")));
        }
    }
    for p in extension_procs().iter().filter(|p| p.extension == name) {
        let same =
            |f: &FunctionDef| f.schema == schema && f.name == p.name && f.input_types().iter().map(Type::oid).eq(p.args.iter().copied());
        if let Some(f) = cat.functions().find(|f| same(f)) {
            return Err(if moving {
                crate::functions::exists_in_schema(p.name, &f.input_types(), schema)
            } else {
                crate::functions::already_exists(f)
            });
        }
    }
    Ok(())
}

/// The installed extension function with this OID and its schema.
pub(crate) fn proc_by_oid(cat: &Catalog, oid: u32) -> Option<(&'static ExtensionProc, String)> {
    let p = extension_procs().iter().find(|p| p.oid == oid)?;
    Some((p, cat.extension(p.extension)?.schema.clone()))
}

/// True when an unqualified reference finds objects of `schema`.
pub(crate) fn schema_visible(cat: &Catalog, schema: &str) -> bool {
    cat.search_path().iter().any(|e| matches!(e, pgmem_catalog::PathEntry::Schema(s) if s == schema))
}

fn names_extension_type(t: &Type) -> bool {
    matches!(t.element().unwrap_or(t), Type::CiText | Type::HStore)
}

/// The installed extension whose function `name` a call with these argument types reaches, and
/// its schema. A name Postgres' own functions share (`replace`, `delete`) is the extension's
/// only for its own types.
fn extension_function(cat: &Catalog, name: &str, args: &[Type]) -> Option<pgmem_catalog::ExtensionDef> {
    let overloads = || extension_procs().iter().filter(|p| p.name == name);
    let own = overloads().next().is_some();
    let shared = crate::catalog_views::builtin_procs().iter().any(|p| p.name == name);
    if !own || (shared && !args.iter().any(names_extension_type)) {
        return None;
    }
    overloads().find_map(|p| cat.extension(p.extension).cloned())
}

/// The function of an installed extension that a call `name(args)` means, if it means one. A name with a schema
/// means only that schema's. Without one, a function that is not on the search path is meant only if PostgreSQL has
/// none of that name and no user's function takes the call: an expression of a table is read with another path than
/// it was written with.
pub(crate) fn function_meant(cat: &Catalog, call: &pgmem_ir::ObjectName, args: &[Type]) -> Option<&'static ExtensionProc> {
    let (written, name) = (call.schema(), call.base());
    let shared = || crate::catalog_views::builtin_procs().iter().any(|p| p.name == name);
    if cat.extensions().next().is_none() || written.is_none() && !args.iter().any(names_extension_type) && shared() {
        return None;
    }
    // Untyped arguments are first taken to be of the type of the others.
    let known = args.iter().map(Type::base).find(|t| *t != Type::Unknown);
    let exact = |to: u32, from: &Type| if *from == Type::Unknown { known.as_ref() } else { Some(from) }.is_some_and(|t| t.oid() == to);
    let takes = |to: u32, from: &Type| match Type::from_oid(to) {
        _ if *from == Type::Unknown || exact(to, from) => true,
        Some(to) => crate::reg::takes(&to, from),
        // A polymorphic one.
        None => true,
    };
    let users = || matches!(crate::functions::resolve(name, &cat.find_functions(call), args, false, false), Ok(Some(_)));
    let bases: Vec<Type> = args.iter().map(Type::base).collect();
    let fits = |p: &ExtensionProc| p.args.len() == bases.len() && p.args.iter().zip(&bases).all(|(to, from)| takes(*to, from));
    let in_schema = |schema: &str| written.is_none_or(|w| w == schema);
    let found: Vec<(&ExtensionProc, String)> = installed_procs(cat, name).filter(|(p, s)| in_schema(s) && fits(p)).collect();
    let rank = |(p, schema): &&(&ExtensionProc, String)| {
        (schema_visible(cat, schema), p.args.iter().zip(&bases).filter(|(to, from)| exact(**to, from)).count(), std::cmp::Reverse(p.oid))
    };
    let (best, schema) = found.iter().max_by_key(rank)?;
    (written.is_some() || schema_visible(cat, schema) || !shared() && !users()).then_some(*best)
}

/// Whether the extension installed in `schema` provides function `name` for these arguments, so
/// that `schema.name(...)` calls it.
pub(crate) fn function_in_schema(cat: &Catalog, schema: &str, name: &str, args: &[Type]) -> bool {
    if extension_function(cat, name, args).is_some_and(|e| e.schema == schema) {
        return true;
    }
    // An extension that declares a copy of a core function (pgcrypto's `gen_random_uuid`)
    // has it in its own schema too; `pg_catalog`'s stays the one unqualified calls find.
    extension_procs().iter().any(|p| {
        p.name == name
            && p.args.len() == args.len()
            && !p.args.iter().any(|a| [CITEXT_OID, HSTORE_OID].contains(a))
            && cat.extension(p.extension).is_some_and(|e| e.schema == schema)
    })
}

/// The schema to print before an extension function's name: the extension's, when it is not
/// on the search path (`format_type`'s counterpart for functions, `FunctionIsVisible`).
pub(crate) fn hidden_function_schema(cat: &Catalog, name: &str, args: &[Type]) -> Option<String> {
    let e = extension_function(cat, name, args)?;
    (!schema_visible(cat, &e.schema)).then_some(e.schema)
}

/// `CREATE EXTENSION`. With `cascade` the extensions it requires are installed first, in the schema given.
pub(crate) fn create_extension(
    name: &str,
    if_not_exists: bool,
    schema: Option<&str>,
    version: Option<&str>,
    cascade: bool,
    txn: &mut Txn,
) -> SqlResult<QueryResult> {
    if installed(txn.catalog(), name).is_some() {
        if if_not_exists {
            return Ok(crate::ddl::notice(
                "CREATE EXTENSION",
                code::DUPLICATE_OBJECT,
                format!("extension \"{name}\" already exists, skipping"),
            ));
        }
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("extension \"{name}\" already exists")));
    }
    let mut notices = Vec::new();
    install(name, schema, version, cascade, txn, &mut notices)?;
    Ok(QueryResult { tag: "CREATE EXTENSION".into(), notices, ..Default::default() })
}

/// The OID of extension `name`, when it is installed.
fn installed(cat: &Catalog, name: &str) -> Option<Oid> {
    if name == "plpgsql" {
        return Some(crate::catalog_views::PLPGSQL_EXTENSION_OID);
    }
    cat.extension(name).map(|e| e.oid)
}

/// Installs one extension and returns its OID (`CreateExtensionInternal`).
fn install(
    name: &str,
    schema: Option<&str>,
    version: Option<&str>,
    cascade: bool,
    txn: &mut Txn,
    notices: &mut Vec<Notice>,
) -> SqlResult<Oid> {
    let Some((_, default_version)) = crate::catalog_views::available_extension(name) else {
        return Err(SqlError::feature_not_supported(format!("extension \"{name}\" is not available"))
            .with_hint("The extension must first be installed on the system where PostgreSQL is running."));
    };
    let version = version.unwrap_or(default_version).to_owned();
    crate::ext_alter::check_installable(name, &version)?;
    let given = schema;
    let schema = match given {
        Some(s) => {
            if txn.catalog().schema(s).is_none() {
                return Err(pgmem_catalog::undefined_schema(s));
            }
            s.to_owned()
        }
        None => txn.catalog().creation_schema(&ir::ObjectName(vec![name.to_owned()]))?,
    };
    let mut requires = Vec::new();
    for required in crate::ext_alter::required_by(name, &version) {
        requires.push(match installed(txn.catalog(), required) {
            Some(oid) => oid,
            None if cascade => {
                notices.push(Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("installing required extension \"{required}\""),
                });
                install(required, given, None, cascade, txn, notices)?
            }
            None => {
                return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("required extension \"{required}\" is not installed"))
                    .with_hint("Use CREATE EXTENSION ... CASCADE to install required extensions too."));
            }
        });
    }
    check_names_free(txn.catalog(), name, &schema, false)?;
    let oid = txn.catalog_mut().alloc_oid();
    txn.catalog_mut().put_extension(ExtensionDef { oid, name: name.to_owned(), schema, version, requires });
    Ok(oid)
}

pub(crate) fn drop_extension(
    names: &[String],
    if_exists: bool,
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let mut notices = Vec::new();
    let mut going: Vec<Oid> = Vec::new();
    for name in names {
        match txn.catalog().extension(name) {
            Some(e) => going.push(e.oid),
            None if if_exists => notices.push(Notice {
                severity: "NOTICE",
                code: "00000",
                message: format!("extension \"{name}\" does not exist, skipping"),
            }),
            None => return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist"))),
        }
    }
    // Everything that goes with the extensions is reported by one notice.
    let cascaded = drop_together(&going, cascade, txn, env, state)?;
    if !cascaded.is_empty() {
        notices.push(crate::ddl::cascade_notice(&cascaded));
    }
    Ok(QueryResult { tag: "DROP EXTENSION".into(), notices, ..Default::default() })
}

/// Drops extension `name`, if it is still there, with what depends on it.
pub(crate) fn drop_cascade(name: &str, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(oid) = txn.catalog().extension(name).map(|e| e.oid) else { return Ok(()) };
    drop_together(&[oid], true, txn, env, state).map(|_| ())
}

/// Drops the extensions `named` and, with CASCADE, what depends on them; returns the descriptions of the
/// latter. One named twice counts twice.
fn drop_together(named: &[Oid], cascade: bool, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<Vec<String>> {
    use crate::catalog_views::{EXTENSION_CLASS_OID, dependents_of};
    let Some(first) = named.first() else { return Ok(Vec::new()) };
    let cat = txn.catalog().clone();
    let extensions: Vec<&ExtensionDef> = cat.extensions().filter(|e| named.contains(&e.oid)).collect();
    let users = dependents_of(&cat, env, EXTENSION_CLASS_OID, named);
    if !users.is_empty() && !cascade {
        let name = extensions.iter().find(|e| e.oid == *first).map_or("", |e| e.name.as_str());
        return Err(crate::functions::still_used_by(&format!("extension {name}"), named.len(), &users));
    }
    // No longer members, so a user that is an extension itself does not come back to these.
    for e in &extensions {
        txn.catalog_mut().clear_extension_members(e.oid);
    }
    crate::typeddl::with_extension(*first, || crate::collation::drop_with_users(&[], &users, txn, env, state))?;
    for e in extensions {
        crate::typeddl::with_extension(e.oid, || drop_alone(e, &cat, txn, env, state))?;
    }
    Ok(users.into_iter().map(|u| u.label).collect())
}

/// Drops an extension of `cat` that nothing uses any more, with its members.
fn drop_alone(e: &ExtensionDef, cat: &Catalog, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let notices = state.notices.borrow().len();
    crate::ext_alter::drop_members(cat.members_of_extension(e.oid), txn, env, state)?;
    state.notices.borrow_mut().truncate(notices);
    // Functions marked DEPENDS ON EXTENSION go with it (no CASCADE needed). What depends on them is
    // among the users.
    let marked: Vec<Oid> = cat.functions().filter(|f| f.extensions.contains(&e.name)).map(|f| f.oid).collect();
    crate::functions::drop_all(txn, &marked);
    // The casts have the same OIDs when the extension is created again, so their comments go here.
    extension_casts().iter().filter(|c| c.extension == e.name).for_each(|c| txn.catalog_mut().drop_comments(c.oid));
    txn.catalog_mut().drop_extension(&e.name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_catalog_crate_names_the_same_extension_types() {
        let ours: Vec<(&str, &str)> = EXTENSION_TYPES.iter().map(|(e, n, _)| (*e, *n)).collect();
        assert_eq!(ours, pgmem_catalog::EXTENSION_TYPE_NAMES);
    }

    #[test]
    fn casts_with_a_function_have_its_oid() {
        for (c, (_, _, _, function, _)) in extension_casts().iter().zip(EXTENSION_CASTS) {
            assert_eq!(c.function != 0, function.is_some(), "{} to {}", c.source, c.target);
        }
    }

    #[test]
    fn every_recorded_function_row_parses_with_a_distinct_oid() {
        let procs = extension_procs();
        assert_eq!(procs.len(), EXTENSION_PROCS.lines().count());
        let mut oids: Vec<u32> = procs.iter().map(|p| p.oid).collect();
        oids.dedup();
        assert_eq!(oids.len(), procs.len());
        assert!(procs.iter().any(|p| p.extension == "pgcrypto" && p.name == "digest" && p.args == [25, 25]));
    }
}
