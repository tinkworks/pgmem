//! CREATE / DROP EXTENSION. Every extension Postgres 18 ships can be installed (recorded in
//! `pg_extension`); pgmem implements the functions and types of pgcrypto, uuid-ossp, citext,
//! pg_trgm, hstore and btree_gist, which are available whether or not they are installed.

use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::ExtensionDef;
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Type, code};

fn notice(tag: &str, message: String) -> QueryResult {
    QueryResult { tag: tag.to_owned(), notices: vec![Notice { severity: "NOTICE", code: "00000", message }], ..Default::default() }
}

/// The types an extension provides (its columns depend on it).
pub(crate) fn extension_types(name: &str) -> &'static [Type] {
    match name {
        "citext" => &[Type::CiText],
        "hstore" => &[Type::HStore],
        _ => &[],
    }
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
    let version = version.unwrap_or(default_version).to_owned();
    crate::ext_alter::check_installable(name, &version)?;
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
            for (_, c) in t.live_columns() {
                if types.contains(&c.ty) || c.ty.element().is_some_and(|e| types.contains(e)) {
                    users.push((c.name.clone(), t.name.clone(), c.ty.name()));
                }
            }
        }
        if !users.is_empty() && !cascade {
            let lines: Vec<String> = users.iter().map(|(c, t, ty)| format!("column {c} of table {t} depends on type {ty}")).collect();
            return Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop extension {name} because other objects depend on it"),
            )
            .with_detail(lines.join("\n"))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
        }
        // Everything that goes with the extension is reported by one notice.
        let mut cascaded: Vec<String> = Vec::new();
        if let Some(oid) = txn.catalog().extension(name).map(|e| e.oid) {
            let users = cascade.then(|| crate::catalog_views::dropwalk::extension_users(txn.catalog(), env, oid));
            let members = txn.catalog().members_of_extension(oid);
            // No longer members, so dropping what they depend on does not come back here.
            txn.catalog_mut().clear_extension_members(oid);
            let reported = state.notices.borrow().len();
            if let Some(users) = users {
                crate::ext_alter::drop_users(&users.relations, &members, txn, env, state)?;
                cascaded = users.reported;
            }
            crate::ext_alter::drop_members(members, cascade, txn, env, state)?;
            if cascade {
                state.notices.borrow_mut().truncate(reported);
            }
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
        deps.drop(txn, &mut dropped, env, state)?;
        for n in &dropped {
            let what = n.message.trim_start_matches("drop cascades to ");
            if !cascaded.iter().any(|c| c == what) {
                cascaded.push(what.to_owned());
            }
        }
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
