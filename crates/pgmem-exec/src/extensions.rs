//! CREATE / DROP EXTENSION. Every extension Postgres 18 ships can be installed (recorded in
//! `pg_extension`); pgmem implements the functions and types of pgcrypto, uuid-ossp, citext,
//! pg_trgm, hstore and btree_gist, which are available whether or not they are installed.

use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, ExtensionDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};

fn notice(tag: &str, message: String) -> QueryResult {
    QueryResult { tag: tag.to_owned(), notices: vec![Notice { severity: "NOTICE", code: "00000", message }], ..Default::default() }
}

/// The types an extension provides (its columns depend on it).
fn extension_types(name: &str) -> &'static [Type] {
    match name {
        "citext" => &[Type::CiText],
        "hstore" => &[Type::HStore],
        _ => &[],
    }
}

/// The builtin types extensions provide: (extension, `pg_type.typname`, OID). Their array types
/// are `_typname` with the OID after it.
pub(crate) const EXTENSION_TYPES: &[(&str, &str, u32)] =
    &[("citext", "citext", pgmem_types::CITEXT_OID), ("hstore", "hstore", pgmem_types::HSTORE_OID)];

/// The extension's type `name` of `schema` (`citext`, `_citext`), when the extension is installed there.
pub(crate) fn type_in_schema(cat: &Catalog, schema: &str, name: &str) -> Option<Type> {
    EXTENSION_TYPES.iter().find_map(|(ext, typname, _)| {
        if cat.extension(ext)?.schema != schema {
            return None;
        }
        let ty = Type::from_sql_name(typname)?;
        match name.strip_prefix('_') {
            _ if name == *typname => Some(ty),
            Some(elem) if elem == *typname => Some(Type::array_of(ty)),
            _ => None,
        }
    })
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

/// The first OID of the extension functions: one per row of the table, in order.
const EXTENSION_PROC_OID_BASE: u32 = 90_200;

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

/// The installed extensions' functions called `name`, with the schema each lives in.
pub(crate) fn installed_procs<'a>(cat: &'a Catalog, name: &'a str) -> impl Iterator<Item = (&'static ExtensionProc, String)> + 'a {
    extension_procs().iter().filter(move |p| p.name == name).filter_map(|p| Some((p, cat.extension(p.extension)?.schema.clone())))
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
            && !p.args.iter().any(|a| [pgmem_types::CITEXT_OID, pgmem_types::HSTORE_OID].contains(a))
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
            return Ok(notice("CREATE EXTENSION", format!("extension \"{name}\" already exists, skipping")));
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
        // Columns of the extension's types depend on it.
        let types = extension_types(name);
        let mut users = Vec::new();
        for t in txn.catalog().tables() {
            for (slot, c) in t.live_columns() {
                if types.contains(&c.ty) || c.ty.element().is_some_and(|e| types.contains(e)) {
                    users.push((t.qualified(), slot, c.name.clone(), crate::ddl::display_name(txn.catalog(), &t.qualified()), c.ty.name()));
                }
            }
        }
        if !users.is_empty() && !cascade {
            let lines: Vec<String> = users.iter().map(|(_, _, c, t, ty)| format!("column {c} of table {t} depends on type {ty}")).collect();
            return Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop extension {name} because other objects depend on it"),
            )
            .with_detail(lines.join("\n"))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        // Everything that goes with the extension is reported by one notice.
        let mut cascaded: Vec<String> = Vec::new();
        for (table, _, column, tname, _) in users {
            let action = ir::AlterTableAction::DropColumn { name: column.clone(), if_exists: true, cascade: true };
            crate::ddl::alter_table_action(txn, &table, &action, true, env, state)?;
            cascaded.push(format!("column {column} of table {tname}"));
        }
        if let Some(oid) = txn.catalog().extension(name).map(|e| e.oid) {
            crate::ext_alter::drop_members(oid, cascade, txn, env, state)?;
        }
        // Functions marked DEPENDS ON EXTENSION go with it (no CASCADE needed), but what
        // depends on them (column defaults, triggers, casts) needs CASCADE. Members were
        // dropped above, so each is dropped once.
        let marked: Vec<_> = txn.catalog().functions().filter(|f| f.extensions.contains(name)).cloned().collect();
        let mut deps = crate::functions::FunctionDependents::default();
        for f in &marked {
            deps.extend(crate::functions::FunctionDependents::of(txn.catalog(), f));
        }
        if !deps.is_empty() && !cascade {
            return Err(deps.error(&format!("extension {name}")));
        }
        let mut dropped = Vec::new();
        deps.drop(txn, &mut dropped);
        cascaded.extend(dropped.iter().map(|n| n.message.trim_start_matches("drop cascades to ").to_owned()));
        for f in marked {
            let cat = txn.catalog_mut();
            cat.drop_comments(f.oid);
            cat.drop_function(f.oid);
        }
        txn.catalog_mut().drop_extension(name);
        if !cascaded.is_empty() {
            notices.push(crate::ddl::cascade_notice(&cascaded));
        }
    }
    Ok(QueryResult { tag: "DROP EXTENSION".into(), notices, ..Default::default() })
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
    fn every_recorded_function_row_parses_with_a_distinct_oid() {
        let procs = extension_procs();
        assert_eq!(procs.len(), EXTENSION_PROCS.lines().count());
        let mut oids: Vec<u32> = procs.iter().map(|p| p.oid).collect();
        oids.dedup();
        assert_eq!(oids.len(), procs.len());
        assert!(procs.iter().any(|p| p.extension == "pgcrypto" && p.name == "digest" && p.args == [25, 25]));
    }
}
