//! CREATE / DROP EXTENSION. Every extension Postgres 18 ships can be installed (recorded in
//! `pg_extension`); pgmem implements the functions and types of pgcrypto, uuid-ossp, citext,
//! pg_trgm, hstore and btree_gist, which are available whether or not they are installed.

use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{
    ArgMode, Catalog, EXTENSION_PROC_OID_BASE, ExtMemberClass, ExtensionDef, FuncArg, FuncReturn, FunctionDef, Oid, QualName,
};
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

/// Whether pgmem provides type, function or cast `oid` for an extension. These have fixed OIDs.
pub(crate) fn is_provided(oid: Oid) -> bool {
    EXTENSION_TYPES.iter().any(|(_, _, o)| oid == *o || oid == o + 1)
        || is_extension_proc(oid)
        || extension_casts().iter().any(|c| c.oid == oid)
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

/// The functions of pgcrypto, uuid-ossp, citext, pg_trgm and hstore as recorded from Postgres 18
/// (`pg_proc` rows with a `pg_depend` deptype `e` row on the extension): extension, name, kind,
/// volatility, parallel safety, strict, leakproof, returns-set, language OID, cost, rows,
/// return type OID, argument type OIDs, all-argument type OIDs, argument modes, argument names,
/// source, library. The functions of the gist support types (`ghstore`, `gtrgm`) are left out,
/// as are btree_gist's. The citext and hstore types carry pgmem's fixed OIDs.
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
    let takes = |to: &str, from: &Type| crate::reg::written_type(to).is_some_and(|to| crate::reg::takes(&to, from));
    provided(catalog, "operator").filter(|(e, _)| schema.is_none_or(|s| s == e.schema)).any(|(_, line)| {
        let mut fields = line.split('\t');
        let (Some(n), Some(l), Some(r)) = (fields.next(), fields.next(), fields.next()) else { return false };
        n == name && takes(r, right) && left.map_or(l.is_empty(), |left| takes(l, left))
    })
}

/// The operand types of the operators `op` that extensions installed in `schema` provide.
fn operators_in<'a>(catalog: &'a Catalog, schema: &'a str, op: &'a str) -> impl Iterator<Item = (Option<Type>, Type)> + 'a {
    provided(catalog, "operator").filter(move |(e, _)| e.schema == schema).filter_map(move |(_, line)| {
        let mut fields = line.split('\t');
        let (name, left, right) = (fields.next()?, fields.next()?, fields.next()?);
        let written = crate::reg::written_type;
        (name == op).then_some(())?;
        Some((if left.is_empty() { None } else { Some(written(left)?) }, written(right)?))
    })
}

/// Whether an extension installed in `schema` provides an operator `op`.
pub(crate) fn provides_named_operator(catalog: &Catalog, schema: &str, op: &str) -> bool {
    operators_in(catalog, schema, op).next().is_some()
}

/// The operand types of the operator `op` that an extension installed in `schema` provides for operands of
/// types `l` and `r` (`oper_select_candidate`).
pub(crate) fn operator_in_schema(catalog: &Catalog, schema: &str, op: &str, l: &Type, r: &Type) -> Option<(Type, Type)> {
    let (l, r) = (l.base(), r.base());
    let takes = |to: &Type, from: &Type| *from == Type::Unknown || to == from || crate::reg::takes(to, from);
    let fitting: Vec<(Type, Type)> = operators_in(catalog, schema, op)
        .filter_map(|(lt, rt)| Some((lt?, rt)))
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
                let f: Vec<&'static str> = l.split('\t').collect();
                let [ext, name, kind, vol, par, strict, leak, set, lang, cost, rows, ret, args, all, modes, names, src, bin] = f[..] else {
                    return None;
                };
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

pub(crate) fn create_extension(
    name: &str,
    if_not_exists: bool,
    schema: Option<&str>,
    version: Option<&str>,
    txn: &mut Txn,
) -> SqlResult<QueryResult> {
    let Some((_, default_version)) = crate::catalog_views::available_extension(name) else {
        return Err(SqlError::feature_not_supported(format!("extension \"{name}\" is not available"))
            .with_detail(format!(
                "Could not open extension control file \"/usr/share/postgresql/18/extension/{name}.control\": No such file or directory."
            ))
            .with_hint("The extension must first be installed on the system where PostgreSQL is running."));
    };
    if name == "plpgsql" || txn.catalog().extension(name).is_some() {
        if if_not_exists {
            return Ok(crate::ddl::notice(
                "CREATE EXTENSION",
                code::DUPLICATE_OBJECT,
                format!("extension \"{name}\" already exists, skipping"),
            ));
        }
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("extension \"{name}\" already exists")));
    }
    let schema = match schema {
        Some(s) => {
            if txn.catalog().schema(s).is_none() {
                return Err(pgmem_catalog::undefined_schema(s));
            }
            s.to_owned()
        }
        None => txn.catalog().creation_schema(&ir::ObjectName(vec![name.to_owned()]))?,
    };
    check_names_free(txn.catalog(), name, &schema, false)?;
    let oid = txn.catalog_mut().alloc_oid();
    let version = version.map_or_else(|| default_version.to_owned(), str::to_owned);
    txn.catalog_mut().put_extension(ExtensionDef { oid, name: name.to_owned(), schema, version });
    Ok(QueryResult { tag: "CREATE EXTENSION".into(), ..Default::default() })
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
    for name in names {
        if txn.catalog().extension(name).is_none() {
            if if_exists {
                notices.push(Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("extension \"{name}\" does not exist, skipping"),
                });
                continue;
            }
            return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")));
        }
        // Everything that goes with the extension is reported by one notice.
        let cascaded = drop_one(name, cascade, &[], txn, env, state)?;
        if !cascaded.is_empty() {
            notices.push(crate::ddl::cascade_notice(&cascaded));
        }
    }
    Ok(QueryResult { tag: "DROP EXTENSION".into(), notices, ..Default::default() })
}

/// Drops extension `name` and, with CASCADE, what depends on it; returns the descriptions of the
/// latter. `dropping` are the relations and types the same statement drops itself.
pub(crate) fn drop_one(
    name: &str,
    cascade: bool,
    dropping: &[QualName],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    let Some(oid) = txn.catalog().extension(name).map(|e| e.oid) else { return Ok(Vec::new()) };
    crate::typeddl::with_extension(oid, || drop_with_dependents(name, oid, cascade, dropping, txn, env, state))
}

fn drop_with_dependents(
    name: &str,
    oid: Oid,
    cascade: bool,
    dropping: &[QualName],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    // Its member relations and types go with it.
    let cat = txn.catalog();
    let mut dropping = dropping.to_vec();
    dropping.extend(cat.members_of_extension(oid).iter().filter_map(|m| match m.class {
        ExtMemberClass::Relation => cat.relation_by_oid(m.oid).map(|r| QualName::new(r.schema(), r.name())),
        ExtMemberClass::Type => cat.type_by_oid(m.oid).map(|t| QualName::new(&t.schema, &t.name)),
        ExtMemberClass::Function | ExtMemberClass::Schema => None,
    }));
    if !cascade {
        let lines = crate::readers::user_lines(cat, oid, &dropping);
        if !lines.is_empty() {
            return Err(crate::ddl::dependents_error("extension", name, lines));
        }
    }
    let mut cascaded: Vec<String> = Vec::new();
    for ty in types_of(cat, oid) {
        crate::typeddl::drop_dependents(txn, ty.oid(), &dropping, &mut cascaded, env, state)?;
    }
    crate::ext_alter::drop_members(oid, cascade, txn, env, state)?;
    // Functions marked DEPENDS ON EXTENSION go with it (no CASCADE needed), but what
    // depends on them (column defaults, triggers, casts) needs CASCADE. Members were
    // dropped above, so each is dropped once.
    let cat = txn.catalog().clone();
    let mut marked: Vec<Oid> = cat.functions().filter(|f| f.extensions.iter().any(|e| e == name)).map(|f| f.oid).collect();
    // The extension's dependents are visited from the newest.
    marked.sort_unstable_by_key(|oid| std::cmp::Reverse(*oid));
    let mut users = crate::catalog_views::dependents_of(&cat, env, crate::catalog_views::PROC_CLASS_OID, &marked);
    users.retain(|u| crate::ddl::container(&cat, env, u.class, u.oid).is_none_or(|c| !dropping.contains(&c)));
    if !users.is_empty() && !cascade {
        return Err(crate::functions::still_used(&format!("extension {name}"), &users));
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    crate::functions::drop_all(txn, &marked);
    cascaded.extend(users.into_iter().map(|u| u.label));
    // The casts have the same OIDs when the extension is created again, so their comments go here.
    extension_casts().iter().filter(|c| c.extension == name).for_each(|c| txn.catalog_mut().drop_comments(c.oid));
    txn.catalog_mut().drop_extension(name);
    Ok(cascaded)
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
