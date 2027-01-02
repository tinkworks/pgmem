//! Roles and privileges: CREATE / ALTER / DROP ROLE, GRANT / REVOKE (objects and roles),
//! default privileges, ownership, DROP / REASSIGN OWNED, privilege checks (`aclchk.c`), and
//! the `has_*_privilege` functions. The session user is a superuser; so are roles created
//! SUPERUSER.

use crate::privilege_uses::Need;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, DefaultPrivilege, Grant, GrantObject, Oid, Relation, RoleDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

/// The role privileges are checked for: the owner of the SECURITY DEFINER function running,
/// else `SET ROLE`'s, else the session user.
pub fn current_role(env: &SessionEnv) -> String {
    if let Some(owner) = &env.security_definer {
        return owner.clone();
    }
    match env.settings.get("role") {
        Some(r) if !r.is_empty() && r != "none" => r.clone(),
        _ => env.user.clone(),
    }
}

pub fn role_exists(catalog: &Catalog, env: &SessionEnv, name: &str) -> bool {
    name == env.user
        || catalog.role(name).is_some()
        || crate::catalog_views::predefined_role(name).is_some()
        || is_other_bootstrap(catalog, env, name)
}

/// Whether `name` is the bootstrap superuser, in a session of a role that has a row. The bootstrap
/// superuser's own session knows it by its login name alone: a client that logged in under a name
/// before `CREATE ROLE` made it one did not take the name.
fn is_other_bootstrap(catalog: &Catalog, env: &SessionEnv, name: &str) -> bool {
    env.superuser_logins.contains(name) && is_bootstrap(catalog, name) && !is_bootstrap(catalog, &env.user)
}

fn missing_role(name: &str) -> SqlError {
    SqlError::new(code::UNDEFINED_OBJECT, format!("role \"{name}\" does not exist"))
}

/// Resolves CURRENT_USER / SESSION_USER / CURRENT_ROLE and checks the role exists.
pub(crate) fn resolve_role(catalog: &Catalog, env: &SessionEnv, name: &str) -> SqlResult<String> {
    let n = match name {
        "current_user" | "current_role" => current_role(env),
        "session_user" => env.user.clone(),
        other => other.to_owned(),
    };
    // The owner of the SECURITY DEFINER function running exists, also when it is the bootstrap
    // superuser, which has no role row, and another role is logged in.
    if env.security_definer.as_deref() != Some(n.as_str()) && !role_exists(catalog, env, &n) {
        return Err(missing_role(&n));
    }
    Ok(n)
}

pub fn is_superuser(catalog: &Catalog, env: &SessionEnv, role: &str) -> bool {
    match catalog.role(role) {
        Some(r) => r.superuser,
        // The bootstrap superuser has no role row: it is the session user, a name it logged in with, or
        // the owner of the SECURITY DEFINER function a session of another role runs.
        None => {
            role == env.user
                || is_other_bootstrap(catalog, env, role)
                || (env.security_definer.as_deref() == Some(role) && is_bootstrap(catalog, role))
        }
    }
}

/// Whether `role`, which exists, is the bootstrap superuser: a login name without a role row.
pub(crate) fn is_bootstrap(catalog: &Catalog, role: &str) -> bool {
    catalog.role(role).is_none() && crate::catalog_views::predefined_role(role).is_none()
}

/// The existing schemas `role` may not use (none for superusers).
pub fn schemas_without_usage(catalog: &Catalog, env: &SessionEnv, role: &str) -> Vec<String> {
    if is_superuser(catalog, env, role) {
        return Vec::new();
    }
    catalog
        .schemas()
        .filter(|s| !has_privilege(catalog, env, role, &GrantObject::Schema(s.name.clone()), 'U'))
        .map(|s| s.name.clone())
        .collect()
}

/// The privilege letters an object kind has, for ALL and validation.
fn object_privileges(object: &GrantObject, sequence: bool) -> &'static str {
    match object {
        GrantObject::Relation(_) if sequence => "rwU",
        GrantObject::Relation(_) => "arwdDxtm",
        GrantObject::Schema(_) => "UC",
        GrantObject::Database => "CTc",
        GrantObject::Function(_) => "X",
        GrantObject::Type(_) => "U",
        GrantObject::Column(..) => "arwx",
        GrantObject::Parameter(_) => "sA",
    }
}

/// `aclitem` letter of a privilege keyword.
fn privilege_letter(word: &str) -> Option<char> {
    Some(match word {
        "select" => 'r',
        "insert" => 'a',
        "update" => 'w',
        "delete" => 'd',
        "truncate" => 'D',
        "references" => 'x',
        "trigger" => 't',
        "maintain" => 'm',
        "usage" => 'U',
        "create" => 'C',
        "connect" => 'c',
        "temporary" | "temp" => 'T',
        "execute" => 'X',
        "set" => 's',
        "alter system" => 'A',
        _ => return None,
    })
}

pub fn privilege_name(c: char) -> &'static str {
    match c {
        'r' => "SELECT",
        'a' => "INSERT",
        'w' => "UPDATE",
        'd' => "DELETE",
        'D' => "TRUNCATE",
        'x' => "REFERENCES",
        't' => "TRIGGER",
        'm' => "MAINTAIN",
        'U' => "USAGE",
        'C' => "CREATE",
        'c' => "CONNECT",
        'T' => "TEMPORARY",
        _ => "EXECUTE",
    }
}

fn kind_name(object: &GrantObject, sequence: bool) -> &'static str {
    match object {
        GrantObject::Relation(_) if sequence => "sequence",
        GrantObject::Relation(_) => "table",
        GrantObject::Schema(_) => "schema",
        GrantObject::Database => "database",
        GrantObject::Function(_) => "function",
        GrantObject::Type(_) => "type",
        GrantObject::Column(..) => "column",
        GrantObject::Parameter(_) => "parameter",
    }
}

/// The letters a GRANT names on an object (ALL: every privilege of the kind).
fn letters(privs: Option<&[String]>, object: &GrantObject, sequence: bool) -> SqlResult<Vec<char>> {
    let valid = object_privileges(object, sequence);
    match privs {
        None => Ok(valid.chars().collect()),
        Some(ws) => ws
            .iter()
            .map(|w| {
                let c = privilege_letter(w).ok_or_else(|| SqlError::syntax(format!("unrecognized privilege type \"{w}\"")))?;
                if !valid.contains(c) {
                    return Err(SqlError::new(
                        code::INVALID_GRANT_OPERATION,
                        format!("invalid privilege type {} for {}", w.to_uppercase(), kind_name(object, sequence)),
                    ));
                }
                Ok(c)
            })
            .collect(),
    }
}

/// The role that owns `object`: a column's is its relation's. The database, parameters, system schemas
/// and builtin types are the bootstrap superuser's; in a session of another role that has no name, so
/// `pg_database_owner`, which has no members, stands for it.
fn object_owner(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> String {
    match object {
        GrantObject::Relation(o) | GrantObject::Function(o) | GrantObject::Column(o, _) => owner_of(catalog, env, *o),
        GrantObject::Type(o) if !is_builtin(catalog, env, object) => type_owner(catalog, env, *o),
        GrantObject::Schema(s) if let Some(schema) = catalog.schema(s) => schema.owner.clone(),
        GrantObject::Database if let Some(owner) = catalog.database_owner(&env.database) => owner.to_owned(),
        _ if is_superuser(catalog, env, &env.user) => env.user.clone(),
        _ => DATABASE_OWNER.to_owned(),
    }
}

/// The predefined role whose one implicit member is the owner of the database.
const DATABASE_OWNER: &str = "pg_database_owner";

/// Whether `object` belongs to the bootstrap superuser and has no recorded owner: [`object_owner`]
/// names the superuser of the session, so its ACL can have entries by several names of one grantor.
fn is_builtin(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> bool {
    match object {
        GrantObject::Type(o) => crate::catalog_views::rowtype_relid(*o).is_none() && catalog.type_by_oid(*o).is_none(),
        GrantObject::Schema(s) => catalog.schema(s).is_none(),
        GrantObject::Database => catalog.database_owner(&env.database).is_none(),
        GrantObject::Parameter(_) => true,
        GrantObject::Relation(_) | GrantObject::Function(_) | GrantObject::Column(..) => false,
    }
}

/// The name of `object` in the messages of GRANT and REVOKE, without its schema.
fn object_name(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> String {
    let relation = |oid: Oid| catalog.relation_by_oid(oid).map(|r| r.name().to_owned()).unwrap_or_default();
    match object {
        GrantObject::Relation(o) | GrantObject::Column(o, _) => relation(*o),
        GrantObject::Function(o) => catalog.function_by_oid(*o).map(|f| f.name.clone()).unwrap_or_default(),
        GrantObject::Type(o) => match (crate::catalog_views::rowtype_relid(*o), catalog.type_by_oid(*o)) {
            (Some((rel, _)), _) => relation(rel),
            (None, Some(t)) => t.name.clone(),
            (None, None) => pgmem_types::Type::from_oid(*o).map(|t| t.typname()).unwrap_or_default(),
        },
        GrantObject::Schema(s) => s.clone(),
        GrantObject::Database => env.database.clone(),
        GrantObject::Parameter(p) => p.clone(),
    }
}

/// The owner of a type: an array's is its element type's, a row type's its relation's.
pub fn type_owner(catalog: &Catalog, env: &SessionEnv, oid: Oid) -> String {
    if let Some((relation, _)) = crate::catalog_views::rowtype_relid(oid) {
        return owner_of(catalog, env, relation);
    }
    let elem = match pgmem_types::Type::from_oid(oid) {
        Some(pgmem_types::Type::Array(e)) => e.oid(),
        _ => oid,
    };
    owner_of(catalog, env, elem)
}

/// The privileges on an object without an ACL of its own (`acldefault`), PUBLIC's first; for
/// the system schemas, the ones initdb granted.
fn default_acl(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> Vec<pgmem_catalog::DefaultItem> {
    let kind = match object {
        GrantObject::Relation(o) if matches!(catalog.relation_by_oid(*o), Some(Relation::Sequence(_))) => 'S',
        GrantObject::Relation(_) => 'r',
        GrantObject::Column(..) => return Vec::new(),
        GrantObject::Schema(_) => 'n',
        GrantObject::Function(_) => 'f',
        GrantObject::Type(_) => 'T',
        GrantObject::Database => 'd',
        GrantObject::Parameter(_) => 'p',
    };
    let mut items = DefaultPrivilege::hardwired(&object_owner(catalog, env, object), kind);
    if let GrantObject::Schema(s) = object
        && (pgmem_catalog::is_system_schema(s) || s.starts_with("pg_temp"))
    {
        items.push(pgmem_catalog::DefaultItem { grantee: String::new(), privileges: vec!['U'], grantable: Vec::new() });
    }
    items
}

/// The entries of `object`'s ACL, its default privileges when it has none.
pub fn effective_acl(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> Vec<Grant> {
    if catalog.has_acl(object) {
        return catalog.acl(object).cloned().collect();
    }
    let owner = object_owner(catalog, env, object);
    default_acl(catalog, env, object)
        .into_iter()
        .map(|x| Grant {
            object: object.clone(),
            grantee: x.grantee,
            grantor: owner.clone(),
            privileges: x.privileges,
            grantable: x.grantable,
        })
        .collect()
}

/// An object's ACL (`relacl`, `proacl`, `typacl`, `nspacl`, ...) as `aclitem[]`: NULL until a
/// GRANT, a REVOKE or the creator's default privileges changed it.
pub fn acl_value(catalog: &Catalog, env: &SessionEnv, object: &GrantObject) -> pgmem_types::Value {
    use pgmem_types::Value;
    let system = matches!(object, GrantObject::Schema(s) if pgmem_catalog::is_system_schema(s));
    if !system && !catalog.has_acl(object) {
        return Value::Null;
    }
    Value::Array(effective_acl(catalog, env, object).iter().map(|g| Value::Text(acl_item(g).to_string())).collect())
}

/// One `aclitem`: `grantee=letters/grantor`.
fn acl_item(g: &Grant) -> pgmem_types::acl::AclItem {
    pgmem_types::acl::AclItem {
        grantee: g.grantee.clone(),
        grantor: Some(g.grantor.clone()),
        privileges: g.privileges.clone(),
        grantable: g.grantable.clone(),
    }
}

/// A column's `attacl`: NULL while nothing is granted on the column itself (column ACLs
/// carry no owner entry; the owner's rights come from the table's ACL).
pub fn column_acl(catalog: &Catalog, rel: Oid, attnum: i16) -> pgmem_types::Value {
    use pgmem_types::Value;
    let object = GrantObject::Column(rel, attnum);
    let items: Vec<Value> = catalog.acl(&object).map(|g| Value::Text(acl_item(g).to_string())).collect();
    if items.is_empty() { Value::Null } else { Value::Array(items) }
}

/// The live columns of a table or view, as (attnum, name).
pub fn relation_columns(catalog: &Catalog, rel: Oid) -> Vec<(i16, String)> {
    let attnum = |i: usize| i16::try_from(i + 1).unwrap_or(i16::MAX);
    match catalog.relation_by_oid(rel) {
        Some(Relation::Table(t)) => t.live_columns().map(|(i, c)| (attnum(i), c.name.clone())).collect(),
        Some(Relation::View(v)) => v.columns.iter().enumerate().map(|(i, n)| (attnum(i), n.clone())).collect(),
        _ => Vec::new(),
    }
}

/// Whether `role` holds privilege `p` on the table `rel` or on at least one of its columns
/// (`has_any_column_privilege`, and the check for a statement that reads no column).
pub fn has_any_column_privilege(catalog: &Catalog, env: &SessionEnv, role: &str, rel: Oid, p: char) -> bool {
    has_privilege(catalog, env, role, &GrantObject::Relation(rel), p)
        || relation_columns(catalog, rel).iter().any(|(a, _)| column_granted(catalog, role, rel, *a, p))
}

/// Whether a column-level grant (to `role`, a role it belongs to, or PUBLIC) gives `p`.
fn column_granted(catalog: &Catalog, role: &str, rel: Oid, attnum: i16, p: char) -> bool {
    let roles = catalog.roles_of(role);
    let object = GrantObject::Column(rel, attnum);
    catalog.grants().iter().any(|g| g.object == object && (g.grantee.is_empty() || roles.contains(&g.grantee)) && g.privileges.contains(&p))
}

/// The owner of an object (the session user for builtin ones, which have none recorded).
pub fn owner_of(catalog: &Catalog, env: &SessionEnv, oid: Oid) -> String {
    catalog.owner(oid).map_or_else(|| env.user.clone(), str::to_owned)
}

/// Whether `role` holds privilege `p` on `object`: superusers hold everything; anyone else
/// (the owner too, who may have revoked its own) what the ACL, or the default privileges
/// without one, gives the role, a role it belongs to, or PUBLIC.
pub fn has_privilege(catalog: &Catalog, env: &SessionEnv, role: &str, object: &GrantObject, p: char) -> bool {
    if is_superuser(catalog, env, role) {
        return true;
    }
    let roles = catalog.roles_of(role);
    let mine = |grantee: &str| grantee.is_empty() || roles.iter().any(|r| r == grantee);
    let held = |object: &GrantObject| {
        if catalog.has_acl(object) {
            catalog.acl(object).any(|g| mine(&g.grantee) && g.privileges.contains(&p))
        } else {
            default_acl(catalog, env, object).iter().any(|x| mine(&x.grantee) && x.privileges.contains(&p))
        }
    };
    match object {
        // A table-level privilege covers every column.
        GrantObject::Column(rel, _) => held(&GrantObject::Relation(*rel)) || held(object),
        // `pg_class_aclmask_ext`: a member of pg_maintain may maintain every relation.
        GrantObject::Relation(_) if p == 'm' && roles.iter().any(|r| r == "pg_maintain") => true,
        _ => held(object),
    }
}

/// Whether `role` holds privilege `p` on `object` WITH GRANT OPTION (`... WITH GRANT OPTION`
/// in the privilege-inquiry functions): owners and superusers do; otherwise a grantable
/// grant, on the table itself also for a column.
pub fn has_grant_option(catalog: &Catalog, env: &SessionEnv, role: &str, object: &GrantObject, p: char) -> bool {
    if is_superuser(catalog, env, role) {
        return true;
    }
    let roles = catalog.roles_of(role);
    // An owner may always grant, whatever its own privileges.
    if roles.contains(&object_owner(catalog, env, object)) {
        return true;
    }
    let held = |object: &GrantObject| {
        catalog.grants().iter().any(|g| {
            g.object == *object
                && (g.grantee.is_empty() || roles.contains(&g.grantee))
                && g.privileges.contains(&p)
                && g.grantable.contains(&p)
        })
    };
    match object {
        GrantObject::Column(rel, _) => held(&GrantObject::Relation(*rel)) || held(object),
        _ => held(object),
    }
}

// ---------------------------------------------------------------------------------------------
// Statements
// ---------------------------------------------------------------------------------------------

fn apply_options(r: &mut RoleDef, o: &ir::RoleOptions) {
    if let Some(v) = o.superuser {
        r.superuser = v;
    }
    if let Some(v) = o.createdb {
        r.createdb = v;
    }
    if let Some(v) = o.createrole {
        r.createrole = v;
    }
    if let Some(v) = o.inherit {
        r.inherit = v;
    }
    if let Some(v) = o.login {
        r.login = v;
    }
    if let Some(v) = o.replication {
        r.replication = v;
    }
    if let Some(v) = o.bypassrls {
        r.bypassrls = v;
    }
    if let Some(v) = o.connlimit {
        r.connlimit = v;
    }
    if let Some(p) = &o.password {
        r.password.clone_from(p);
    }
    if let Some(v) = &o.valid_until {
        r.valid_until = Some(v.clone());
    }
}

fn require_createrole(txn: &Txn, env: &SessionEnv) -> SqlResult<()> {
    let me = current_role(env);
    if is_superuser(txn.catalog(), env, &me) || txn.catalog().role(&me).is_some_and(|r| r.createrole) {
        return Ok(());
    }
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to create role")
        .with_detail("Only roles with the CREATEROLE attribute may create roles."))
}

pub(crate) fn create_role(name: &str, o: &ir::RoleOptions, if_not_exists: bool, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    require_createrole(txn, env)?;
    if name.starts_with("pg_") {
        return Err(SqlError::new(code::RESERVED_NAME, format!("role name \"{name}\" is reserved"))
            .with_detail("Role names starting with \"pg_\" are reserved."));
    }
    if role_exists(txn.catalog(), env, name) {
        if if_not_exists {
            return Ok(QueryResult {
                tag: "CREATE ROLE".into(),
                notices: vec![Notice { severity: "NOTICE", code: "00000", message: format!("role \"{name}\" already exists, skipping") }],
                ..Default::default()
            });
        }
        return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("role \"{name}\" already exists")));
    }
    for r in o.in_roles.iter().chain(&o.members).chain(&o.admins) {
        if !role_exists(txn.catalog(), env, r) {
            return Err(missing_role(r));
        }
    }
    // Any login name connects, also one whose role is yet to be created: only a session that creates a
    // role shows that its name is the bootstrap superuser's.
    if is_bootstrap(txn.catalog(), &env.user) {
        txn.set_superuser_login(&env.user);
    }
    let oid = txn.catalog_mut().alloc_oid();
    let mut role = RoleDef::new(oid, name);
    apply_options(&mut role, o);
    let cat = txn.catalog_mut();
    cat.put_role(role);
    for r in &o.in_roles {
        cat.add_member(r, name, false);
    }
    for m in &o.members {
        cat.add_member(name, m, false);
    }
    for m in &o.admins {
        cat.add_member(name, m, true);
    }
    Ok(tag("CREATE ROLE"))
}

pub(crate) fn alter_role(name: &str, action: &ir::AlterRoleAction, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let name = resolve_role(txn.catalog(), env, name)?;
    let existing = txn.catalog().role(&name).cloned();
    let mut role = match existing {
        Some(r) => (*r).clone(),
        // The session user and predefined roles: altering them is accepted.
        None => return Ok(tag("ALTER ROLE")),
    };
    match action {
        ir::AlterRoleAction::Options(o) => apply_options(&mut role, o),
        ir::AlterRoleAction::Rename(new) => {
            if role_exists(txn.catalog(), env, new) {
                return Err(SqlError::new(code::DUPLICATE_OBJECT, format!("role \"{new}\" already exists")));
            }
            if current_role(env) == name {
                return Err(SqlError::new(code::FEATURE_NOT_SUPPORTED, "current user cannot be renamed"));
            }
            txn.catalog_mut().rename_role(&name, new);
            let notice = role.password.is_some().then(|| Notice {
                severity: "NOTICE",
                code: "00000",
                message: "MD5 password cleared because of role rename".into(),
            });
            return Ok(QueryResult { tag: "ALTER ROLE".into(), notices: notice.into_iter().collect(), ..Default::default() });
        }
    }
    txn.catalog_mut().put_role(role);
    Ok(tag("ALTER ROLE"))
}

/// The OID `pg_db_role_setting.setrole` records for a role: a created role's, a predefined
/// role's, else the bootstrap superuser's (the session user).
pub fn setting_role_oid(catalog: &Catalog, name: &str) -> Oid {
    catalog.role(name).map(|r| r.oid).or_else(|| crate::catalog_views::predefined_role(name)).unwrap_or(crate::catalog_views::SUPERUSER_OID)
}

/// Whether a database of that name exists: the current one and the templates.
fn database_exists(env: &SessionEnv, name: &str) -> bool {
    name == env.database || name == "template0" || name == "template1"
}

/// `ALTER ROLE {name | ALL} [IN DATABASE db] SET / RESET` and `ALTER DATABASE db SET / RESET`
/// (`AlterRoleSet`, `AlterDatabaseSet`): validates the parameter and value as `SET` would
/// (`validate_option_array_item`) and edits the `pg_db_role_setting` entry (`GUCArrayAdd`,
/// `GUCArrayDelete`), keeping the value as written.
pub(crate) fn alter_role_config(
    role: Option<&str>,
    database: Option<&str>,
    action: &ir::ConfigAction,
    is_database: bool,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    let what = if is_database { "ALTER DATABASE" } else { "ALTER ROLE" };
    let role_oid = match role {
        Some(r) => {
            let name = resolve_role(txn.catalog(), env, r)?;
            check_alter_role_settings(txn.catalog(), env, &name)?;
            setting_role_oid(txn.catalog(), &name)
        }
        None => 0,
    };
    let database = database.unwrap_or("");
    if !database.is_empty() && !database_exists(env, database) {
        return Err(SqlError::new(code::INVALID_CATALOG_NAME, format!("database \"{database}\" does not exist")));
    }
    if role.is_none() && !owns_database(txn.catalog(), env, database) {
        return Err(if database.is_empty() {
            SqlError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to alter setting")
                .with_detail("Only roles with the SUPERUSER attribute may alter settings globally.")
        } else {
            not_database_owner(database)
        });
    }
    let mut config = txn.catalog().db_role_setting(database, role_oid).to_vec();
    let mut notices = Vec::new();
    // Entries keep the spelling of a custom parameter's name, and are told apart by it.
    let key_of = |entry: &str| entry.split_once('=').map_or(entry, |(k, _)| k).to_owned();
    let may_set = |name: &str| check_store_parameter(txn.catalog(), env, name);
    let item = match action {
        // What the current role may not set stays.
        ir::ConfigAction::Reset(None) => {
            config.retain(|c| may_set(&key_of(c)).is_err());
            None
        }
        ir::ConfigAction::Set { name, value } if !(value.len() == 1 && value[0].eq_ignore_ascii_case("default")) => {
            let canonical = config_name(name)?;
            Some((crate::settings::flatten_values(&canonical, value)?, canonical))
        }
        ir::ConfigAction::FromCurrent(name) => {
            let canonical = if name.eq_ignore_ascii_case("is_superuser") { name.clone() } else { config_name(name)? };
            Some((current_value(&canonical, env)?, canonical))
        }
        ir::ConfigAction::Set { name, .. } | ir::ConfigAction::Reset(Some(name)) => {
            // Without settings to look through, PostgreSQL does not look at the name either.
            if !config.is_empty() {
                let canonical = config_name(name)?;
                may_set(&canonical)?;
                config.retain(|c| key_of(c) != canonical);
            }
            None
        }
    };
    if let Some((value, canonical)) = item {
        may_set(&canonical)?;
        validate_config_item(&canonical, &value, txn.catalog(), env, &mut notices)?;
        let entry = format!("{canonical}={value}");
        match config.iter_mut().find(|c| key_of(c) == canonical) {
            Some(slot) => *slot = entry,
            None => config.push(entry),
        }
    }
    txn.catalog_mut().set_db_role_setting(database, role_oid, config);
    Ok(QueryResult { tag: what.into(), notices, ..Default::default() })
}

/// A parameter's canonical name (`DateStyle`), or a custom one as written; unknown names fail.
fn config_name(name: &str) -> SqlResult<String> {
    let name = match name.to_ascii_lowercase().as_str() {
        "time zone" => "timezone".to_owned(),
        _ => name.to_owned(),
    };
    match crate::settings::lookup(&name) {
        Some(def) => Ok(def.name.to_owned()),
        None if crate::settings::is_custom(&name) => Ok(name),
        None if name.eq_ignore_ascii_case("role") || name.eq_ignore_ascii_case("session_authorization") => Ok(name.to_ascii_lowercase()),
        None => Err(crate::settings::unrecognized(&name)),
    }
}

/// Whether the current role may change a role's settings (`AlterRoleSet`): its own, or with
/// CREATEROLE another's, but a superuser's only as a superuser. (PostgreSQL also asks for the
/// ADMIN option on the role, which it gives a role's creator; pgmem does not record that.)
fn check_alter_role_settings(catalog: &Catalog, env: &SessionEnv, role: &str) -> SqlResult<()> {
    if crate::catalog_views::predefined_role(role).is_some() {
        return Err(
            SqlError::new(code::RESERVED_NAME, format!("role name \"{role}\" is reserved")).with_detail("Cannot alter reserved roles.")
        );
    }
    let me = current_role(env);
    if is_superuser(catalog, env, &me) {
        return Ok(());
    }
    let detail = if is_bootstrap(catalog, role) || catalog.role(role).is_some_and(|r| r.superuser) {
        "Only roles with the SUPERUSER attribute may alter roles with the SUPERUSER attribute.".to_owned()
    } else if me == role || catalog.role(&me).is_some_and(|r| r.createrole) {
        return Ok(());
    } else {
        format!("Only roles with the CREATEROLE attribute and the ADMIN option on role \"{role}\" may alter this role.")
    };
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to alter role").with_detail(detail))
}

/// The session's value of a parameter as SHOW prints it (`SET name FROM CURRENT`).
fn current_value(name: &str, env: &SessionEnv) -> SqlResult<String> {
    let key = name.to_ascii_lowercase();
    if key == "session_authorization" {
        return Ok(env.user.clone());
    }
    let def = crate::settings::lookup(&key);
    let stored = env.setting(&key).or_else(|| def.and_then(|d| d.boot).map(str::to_owned));
    stored.map(|v| crate::settings::show(def, &v)).ok_or_else(|| crate::settings::unrecognized(name))
}

/// Whether the current role is a superuser or the owner of `database` ("": of none).
pub(crate) fn owns_database(catalog: &Catalog, env: &SessionEnv, database: &str) -> bool {
    let me = current_role(env);
    is_superuser(catalog, env, &me) || catalog.database_owner(database).is_some_and(|o| catalog.roles_of(&me).iter().any(|r| r == o))
}

fn not_database_owner(database: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("must be owner of database {database}"))
}

/// Validates one `SET name = value` of ALTER ROLE / DATABASE.
fn validate_config_item(name: &str, flat: &str, catalog: &Catalog, env: &SessionEnv, notices: &mut Vec<Notice>) -> SqlResult<()> {
    let key = name.to_ascii_lowercase();
    match key.as_str() {
        // check_role / check_session_authorization at PGC_S_TEST: a missing role is a NOTICE.
        "role" | "session_authorization" => {
            if flat != "none" && !role_exists(catalog, env, flat) {
                notices.push(Notice {
                    severity: "NOTICE",
                    code: code::UNDEFINED_OBJECT,
                    message: format!("role \"{flat}\" does not exist"),
                });
            }
        }
        "is_superuser" => return Err(crate::session::startup::is_superuser_fixed()),
        "transaction_isolation" if env.setting(&key).is_none_or(|v| !v.eq_ignore_ascii_case(flat)) => {
            return Err(SqlError::new(code::ACTIVE_SQL_TRANSACTION, "SET TRANSACTION ISOLATION LEVEL must be called before any query"));
        }
        _ => {
            crate::session::validate_setting(&key, flat, None)?;
        }
    }
    Ok(())
}

/// A relation, function or type as DROP ROLE's DETAIL names it (`table s.t`, `function f(integer)`).
fn object_description(catalog: &Catalog, oid: Oid) -> Option<String> {
    if let Some(r) = catalog.relation_by_oid(oid) {
        return Some(format!("{} {}", relation_kind(&r), crate::deparse::relation_name(catalog, r.schema(), r.name())));
    }
    if let Some(f) = catalog.function_by_oid(oid) {
        let signature = crate::functions::signature(&f.name, &f.input_types());
        let visible = catalog.function_visible(f, &crate::catalog_views::builtin_function_exists);
        let schema = if visible { String::new() } else { format!("{}.", crate::funcs::string::quote_ident(&f.schema)) };
        return Some(format!("function {schema}{signature}"));
    }
    if let Some(t) = catalog.event_trigger_by_oid(oid) {
        return Some(crate::event_triggers::describe(t));
    }
    if catalog.collation_by_oid(oid).is_some() {
        return crate::collation::display(catalog, oid).map(|n| format!("collation {n}"));
    }
    if let Some(e) = catalog.extensions().find(|e| e.oid == oid) {
        return Some(format!("extension {}", e.name));
    }
    let ty = pgmem_types::Type::from_oid(oid)?;
    Some(format!("type {}", crate::catalog_views::type_name_text(catalog, &ty, false)))
}

/// What depends on a role (DROP ROLE's DETAIL lines).
fn role_dependencies(txn: &Txn, env: &SessionEnv, role: &str) -> Vec<String> {
    let catalog = txn.catalog();
    let mut out = Vec::new();
    // PostgreSQL lists the objects by OID.
    let mut found: Vec<(Oid, String)> = Vec::new();
    for oid in catalog.owned_by(role) {
        if let Some(shown) = object_description(catalog, oid) {
            found.push((oid, format!("owner of {shown}")));
        }
    }
    // One dropped from a session of another database is still recorded here.
    let registered = |d: &String| *d == env.database || txn.database().database_by_name(d).is_some();
    found.extend(catalog.databases_owned_by(role).into_iter().filter(registered).map(|d| (0, format!("owner of database {d}"))));
    found.extend(catalog.schemas().filter(|s| s.owner == role).map(|s| (s.oid, format!("owner of schema {}", s.name))));
    for g in catalog.grants().iter().filter(|g| g.grantee == role) {
        // The owner's own ACL entry is not a dependency.
        let (oid, owner, shown) = match &g.object {
            GrantObject::Relation(o) | GrantObject::Function(o) => (*o, catalog.owner(*o), object_description(catalog, *o)),
            GrantObject::Type(o) => {
                let owner = crate::catalog_views::rowtype_relid(*o).map_or(*o, |(relation, _)| relation);
                (*o, catalog.owner(owner), object_description(catalog, *o))
            }
            GrantObject::Schema(s) => {
                let def = catalog.schema(s);
                (def.map_or(0, |d| d.oid), def.map(|d| d.owner.as_str()), Some(format!("schema {s}")))
            }
            GrantObject::Database => (0, None, Some("database".to_owned())),
            GrantObject::Parameter(p) => (0, None, Some(format!("parameter {p}"))),
            GrantObject::Column(o, attnum) => {
                let column = relation_columns(catalog, *o).into_iter().find(|(a, _)| a == attnum);
                let relation = object_description(catalog, *o);
                (*o, catalog.owner(*o), column.zip(relation).map(|((_, c), r)| format!("column {c} of {r}")))
            }
        };
        if let Some(shown) = shown.filter(|_| owner != Some(role)) {
            found.push((oid, format!("privileges for {shown}")));
        }
    }
    found.sort_by_key(|(oid, _)| *oid);
    out.extend(found.into_iter().map(|(_, line)| line));
    for d in catalog.default_privileges() {
        let what = match d.kind {
            'S' => "sequences",
            'f' => "functions",
            'T' => "types",
            'n' => "schemas",
            _ => "relations",
        };
        let in_schema = d.schema.as_ref().map_or(String::new(), |s| format!(" in schema {s}"));
        let on = format!("default privileges on new {what} belonging to role {}{in_schema}", d.role);
        if d.role == role {
            out.push(format!("owner of {on}"));
        } else if d.items.iter().any(|x| x.grantee == role) {
            out.push(format!("privileges for {on}"));
        }
    }
    out.extend(crate::rls::role_dependencies(catalog, role));
    out
}

pub(crate) fn drop_role(names: &[String], if_exists: bool, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    require_createrole(txn, env)?;
    let mut notices = Vec::new();
    for name in names {
        if name == &env.user || name == &current_role(env) {
            return Err(SqlError::new(
                code::OBJECT_IN_USE,
                format!("{} user cannot be dropped", if name == &env.user { "session" } else { "current" }),
            ));
        }
        if crate::catalog_views::predefined_role(name).is_some() {
            return Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("cannot drop role {name}"))
                .with_detail("Roles with the pg_ prefix are reserved."));
        }
        if txn.catalog().role(name).is_none() {
            if if_exists {
                notices.push(Notice { severity: "NOTICE", code: "00000", message: format!("role \"{name}\" does not exist, skipping") });
                continue;
            }
            return Err(missing_role(name));
        }
        let deps = role_dependencies(txn, env, name);
        if !deps.is_empty() {
            return Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("role \"{name}\" cannot be dropped because some objects depend on it"),
            )
            .with_detail(deps.join("\n")));
        }
        txn.catalog_mut().drop_role(name);
    }
    Ok(QueryResult { tag: "DROP ROLE".into(), notices, ..Default::default() })
}

/// The objects a GRANT target names: (object, is sequence).
fn target_objects(catalog: &Catalog, target: &ir::GrantTarget) -> SqlResult<Vec<(GrantObject, bool)>> {
    let rel = |n: &ir::ObjectName, want_seq: Option<bool>| -> SqlResult<(GrantObject, bool)> {
        let r = match (catalog.lookup_relation(n)?, catalog.find_composite_relation(n)?) {
            (Some(r), _) => r,
            (None, Some(t)) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is a composite type", t.name))),
            (None, None) => return Err(SqlError::undefined_table(&n.to_string())),
        };
        let seq = matches!(r, Relation::Sequence(_));
        if want_seq == Some(true) && !seq {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a sequence", n.base())));
        }
        Ok((GrantObject::Relation(r.oid()), seq))
    };
    let schema_exists = |s: &str| -> SqlResult<()> {
        if catalog.schema(s).is_none() && !pgmem_catalog::is_system_schema(s) {
            return Err(pgmem_catalog::undefined_schema(s));
        }
        Ok(())
    };
    Ok(match target {
        ir::GrantTarget::Tables(ns) => ns.iter().map(|n| rel(n, None)).collect::<SqlResult<_>>()?,
        ir::GrantTarget::Sequences(ns) => ns.iter().map(|n| rel(n, Some(true))).collect::<SqlResult<_>>()?,
        ir::GrantTarget::AllTablesInSchema(ss) => {
            let mut out = Vec::new();
            for s in ss {
                schema_exists(s)?;
                out.extend(catalog.tables().filter(|t| &t.schema == s).map(|t| (GrantObject::Relation(t.oid), false)));
                out.extend(catalog.views().filter(|v| &v.schema == s).map(|v| (GrantObject::Relation(v.oid), false)));
            }
            out
        }
        ir::GrantTarget::AllSequencesInSchema(ss) => {
            let mut out = Vec::new();
            for s in ss {
                schema_exists(s)?;
                out.extend(catalog.sequences().filter(|q| &q.schema == s).map(|q| (GrantObject::Relation(q.oid), true)));
            }
            out
        }
        ir::GrantTarget::Schemas(ss) => {
            for s in ss {
                schema_exists(s)?;
            }
            ss.iter().map(|s| (GrantObject::Schema(s.clone()), false)).collect()
        }
        ir::GrantTarget::Databases(_) => vec![(GrantObject::Database, false)],
        ir::GrantTarget::Functions(fs) => fs
            .iter()
            .map(|(n, ts)| Ok((GrantObject::Function(crate::functions::find_routine(catalog, n, ts.as_deref())?.oid), false)))
            .collect::<SqlResult<_>>()?,
        ir::GrantTarget::AllFunctionsInSchema(ss) => {
            let mut out = Vec::new();
            for s in ss {
                schema_exists(s)?;
                out.extend(catalog.functions().filter(|f| &f.schema == s).map(|f| (GrantObject::Function(f.oid), false)));
            }
            out
        }
        ir::GrantTarget::Types(ns) => {
            ns.iter().map(|n| Ok((GrantObject::Type(grantable_type(catalog, n)?.oid()), false))).collect::<SqlResult<_>>()?
        }
        ir::GrantTarget::Domains(ns) => ns
            .iter()
            .map(|n| match grantable_type(catalog, n)? {
                pgmem_types::Type::Domain(o) => Ok((GrantObject::Type(o), false)),
                _ => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{n}\" is not a domain"))),
            })
            .collect::<SqlResult<_>>()?,
        ir::GrantTarget::Parameters(ps) => ps
            .iter()
            .map(|p| match crate::settings::lookup(p) {
                None if !crate::settings::is_custom(p) => Err(crate::settings::unrecognized(p)),
                _ => Ok((GrantObject::Parameter(p.to_ascii_lowercase()), false)),
            })
            .collect::<SqlResult<_>>()?,
        ir::GrantTarget::Other => Vec::new(),
    })
}

/// The type GRANT ... ON TYPE names: a user type, a relation's row type or a builtin type,
/// not an array type.
fn grantable_type(catalog: &Catalog, name: &ir::ObjectName) -> SqlResult<pgmem_types::Type> {
    let user = crate::usertypes::lookup_type(catalog, name)?;
    let builtin = || match name.0.as_slice() {
        [n] => pgmem_types::Type::from_sql_name(n),
        [schema, n] if schema == pgmem_catalog::PG_CATALOG => pgmem_types::Type::from_sql_name(n),
        _ => None,
    };
    let ty = user.or_else(builtin).ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{name}\" does not exist")))?;
    if matches!(ty, pgmem_types::Type::Array(_)) {
        return Err(SqlError::new(code::INVALID_GRANT_OPERATION, "cannot set privileges of array types")
            .with_hint("Set the privileges of the element type instead."));
    }
    Ok(ty)
}

/// The role a GRANT or REVOKE of `privs` is made by, and those of them it has a grant option on
/// (`select_best_grantor`): the owner for a superuser; else, of the current role and the roles it
/// belongs to, the first that may grant them all, or the one that may grant the most.
fn best_grantor(catalog: &Catalog, env: &SessionEnv, object: &GrantObject, privs: &[char]) -> (String, Vec<char>) {
    let me = current_role(env);
    let owner = object_owner(catalog, env, object);
    if me == owner || is_superuser(catalog, env, &me) {
        return (owner, privs.to_vec());
    }
    let mut roles = catalog.roles_of(&me);
    // The owner of the database is the member of the role that owns the schema public. For a system
    // schema that role only stands for the bootstrap superuser ([`object_owner`]).
    if matches!(object, GrantObject::Schema(_))
        && !is_builtin(catalog, env, object)
        && catalog.database_owner(&env.database).is_some_and(|o| roles.iter().any(|r| r == o))
    {
        roles.push(DATABASE_OWNER.to_owned());
    }
    // A grant option on a table is one on each of its columns.
    let table = match object {
        GrantObject::Column(rel, _) => Some(GrantObject::Relation(*rel)),
        _ => None,
    };
    let grants: Vec<&Grant> = catalog.grants().iter().filter(|g| g.object == *object || Some(&g.object) == table.as_ref()).collect();
    let mut best = (me, Vec::new());
    for role in roles {
        let may_grant = |p: &char| role == owner || grants.iter().any(|g| g.grantee == role && g.grantable.contains(p));
        let options: Vec<char> = privs.iter().copied().filter(may_grant).collect();
        if options.len() == privs.len() {
            return (role, options);
        }
        if options.len() > best.1.len() {
            best = (role, options);
        }
    }
    best
}

/// The changes a GRANT or REVOKE makes to the ACL of one object: `privileges` given or taken by `grantor`.
struct AclChange {
    object: GrantObject,
    grantor: String,
    privileges: Vec<char>,
}

/// Keeps the privileges on `object` that the current role may grant or revoke
/// (`restrict_and_check_grant`): a role with a grant option on only some of them gets a warning, as
/// does one with none but some privilege on the object; one without any privilege gets an error.
/// `all`: the statement says ALL, which means those the role may grant.
fn restrict_grant(
    catalog: &Catalog,
    env: &SessionEnv,
    object: GrantObject,
    privs: &[char],
    (revoke, all, sequence): (bool, bool, bool),
    notices: &mut Vec<Notice>,
) -> SqlResult<AclChange> {
    let (grantor, privileges) = best_grantor(catalog, env, &object, privs);
    if privileges.len() == privs.len() {
        return Ok(AclChange { object, grantor, privileges });
    }
    let name = object_name(catalog, env, &object);
    let column = match &object {
        GrantObject::Column(rel, attnum) => Some(column_name(catalog, *rel, *attnum)),
        _ => None,
    };
    if privileges.is_empty() && !object_privileges(&object, sequence).chars().any(|p| has_privilege(catalog, env, &grantor, &object, p)) {
        return Err(match column {
            Some(c) => SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for column \"{c}\" of relation \"{name}\"")),
            None => permission_denied(kind_name(&object, sequence), &name),
        });
    }
    if privileges.is_empty() || !all {
        let how_many = if privileges.is_empty() { "no" } else { "not all" };
        let (code, done) = if revoke { ("01006", "could be revoked") } else { ("01007", "were granted") };
        let target = match column {
            Some(c) => format!("column \"{c}\" of relation \"{name}\""),
            None => format!("\"{name}\""),
        };
        notices.push(Notice { severity: "WARNING", code, message: format!("{how_many} privileges {done} for {target}") });
    }
    Ok(AclChange { object, grantor, privileges })
}

/// The columns GRANT and REVOKE know, by `attnum`: [`relation_columns`], and a sequence's.
fn acl_columns(catalog: &Catalog, rel: Oid) -> Vec<(i16, String)> {
    match catalog.relation_by_oid(rel) {
        Some(Relation::Sequence(_)) => (1..).zip(["last_value", "log_cnt", "is_called"]).map(|(n, c)| (n, c.to_owned())).collect(),
        _ => relation_columns(catalog, rel),
    }
}

/// The system columns a relation has by `attnum`, from -6; a view has none.
fn system_columns(catalog: &Catalog, rel: Oid) -> Vec<(i16, String)> {
    match catalog.relation_by_oid(rel) {
        Some(Relation::Table(_) | Relation::Sequence(_)) => {
            (-6..).zip(crate::ddl_attrs::SYSTEM_COLUMNS).map(|(n, c)| (n, c.to_owned())).collect()
        }
        _ => Vec::new(),
    }
}

fn column_name(catalog: &Catalog, rel: Oid, attnum: i16) -> String {
    let columns = if attnum < 0 { system_columns(catalog, rel) } else { acl_columns(catalog, rel) };
    columns.into_iter().find(|(n, _)| *n == attnum).map(|(_, c)| c).unwrap_or_default()
}

pub(crate) fn grant(g: &ir::GrantStmt, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let grantees: Vec<String> = g
        .grantees
        .iter()
        .map(|r| if r == "public" { Ok(String::new()) } else { resolve_role(&catalog, env, r) })
        .collect::<SqlResult<_>>()?;
    if !g.columns.is_empty() && !matches!(g.target, ir::GrantTarget::Tables(_) | ir::GrantTarget::AllTablesInSchema(_)) {
        return Err(SqlError::new(code::INVALID_GRANT_OPERATION, "column privileges are only valid for relations"));
    }
    // Privileges with a column list: (letter, columns).
    let mut column_privs: Vec<(char, &[String])> = Vec::new();
    let table_words: Option<Vec<String>> = match (&g.privileges, g.columns.first()) {
        (None, Some(cols)) => {
            column_privs.extend(object_privileges(&GrantObject::Column(0, 0), false).chars().map(|c| (c, cols.as_slice())));
            Some(Vec::new())
        }
        (Some(ws), Some(_)) => {
            let mut table = Vec::new();
            for (w, cols) in ws.iter().zip(&g.columns) {
                if cols.is_empty() {
                    table.push(w.clone());
                    continue;
                }
                let c = privilege_letter(w).ok_or_else(|| SqlError::syntax(format!("unrecognized privilege type \"{w}\"")))?;
                if !object_privileges(&GrantObject::Column(0, 0), false).contains(c) {
                    return Err(SqlError::new(
                        code::INVALID_GRANT_OPERATION,
                        format!("invalid privilege type {} for column", w.to_uppercase()),
                    ));
                }
                column_privs.push((c, cols));
            }
            Some(table)
        }
        (privs, None) => privs.clone(),
    };
    let mut notices = Vec::new();
    for (object, sequence) in target_objects(&catalog, &g.target)? {
        let privs = match &table_words {
            Some(ws) if ws.is_empty() => Vec::new(),
            ws => distinct(letters(ws.as_deref(), &object, sequence)?),
        };
        // Every check sees the ACLs as they were before this object's changes.
        let catalog = txn.catalog();
        let mut changes = Vec::new();
        if !privs.is_empty() {
            let how = (g.revoke, table_words.is_none(), sequence);
            changes.push(restrict_grant(catalog, env, object.clone(), &privs, how, &mut notices)?);
        }
        for (column, ls) in column_changes(catalog, &object, &privs, &column_privs, g.revoke)? {
            let how = (g.revoke, ls.len() == object_privileges(&column, false).len(), false);
            changes.push(restrict_grant(catalog, env, column, &ls, how, &mut notices)?);
        }
        for AclChange { object, grantor, privileges } in changes {
            // initdb gave the system schemas an ACL: a role that may grant none leaves it as it is.
            if privileges.is_empty() && matches!(&object, GrantObject::Schema(s) if pgmem_catalog::is_system_schema(s)) {
                continue;
            }
            // The object's default privileges become the entries GRANT and REVOKE change, also when the
            // role may grant none.
            if !matches!(object, GrantObject::Column(..)) && !txn.catalog().has_acl(&object) {
                let items = default_acl(txn.catalog(), env, &object);
                let owner = object_owner(txn.catalog(), env, &object);
                txn.catalog_mut().set_acl(&object, &owner, items);
            }
            if privileges.is_empty() {
                continue;
            }
            // A REVOKE takes only what the same grantor gave. The bootstrap superuser is one, whatever its name.
            let as_owner = is_builtin(txn.catalog(), env, &object) && grantor == object_owner(txn.catalog(), env, &object);
            let superusers: Vec<String> = if as_owner && g.revoke {
                let grantors = txn.catalog().acl(&object).map(|x| x.grantor.clone());
                grantors.filter(|r| txn.catalog().role(r).is_none_or(|r| r.superuser)).collect()
            } else {
                Vec::new()
            };
            let cat = txn.catalog_mut();
            for grantee in &grantees {
                if g.revoke {
                    cat.revoke(&object, grantee, |by| by == grantor || superusers.iter().any(|s| s == by), &privileges, g.grant_option);
                } else {
                    cat.grant(object.clone(), grantee, &grantor, &privileges, g.grant_option);
                }
            }
        }
    }
    drop_default_parameter_acls(txn.catalog_mut());
    Ok(QueryResult { tag: if g.revoke { "REVOKE" } else { "GRANT" }.into(), notices, ..Default::default() })
}

fn distinct(letters: Vec<char>) -> Vec<char> {
    let mut out = Vec::with_capacity(letters.len());
    for c in letters {
        if !out.contains(&c) {
            out.push(c);
        }
    }
    out
}

/// The columns of `object` a GRANT or REVOKE changes, by `attnum`, with the privileges: those of its
/// column lists (`column_privs`), and for a REVOKE of table privileges (`privs`) every column.
fn column_changes(
    catalog: &Catalog,
    object: &GrantObject,
    privs: &[char],
    column_privs: &[(char, &[String])],
    revoke: bool,
) -> SqlResult<Vec<(GrantObject, Vec<char>)>> {
    let GrantObject::Relation(rel) = object else { return Ok(Vec::new()) };
    let implied: Vec<char> = privs.iter().copied().filter(|c| revoke && "arwx".contains(*c)).collect();
    if implied.is_empty() && column_privs.is_empty() {
        return Ok(Vec::new());
    }
    let system = if implied.is_empty() { Vec::new() } else { system_columns(catalog, *rel) };
    let mut columns: Vec<(i16, String, Vec<char>)> =
        system.into_iter().chain(acl_columns(catalog, *rel)).map(|(n, name)| (n, name, implied.clone())).collect();
    for (c, names) in column_privs {
        for name in *names {
            let Some((_, _, ls)) = columns.iter_mut().find(|(n, cn, _)| *n > 0 && cn == name) else {
                let relation = catalog.relation_by_oid(*rel).map(|r| r.name().to_owned()).unwrap_or_default();
                return Err(SqlError::new(code::UNDEFINED_COLUMN, format!("column \"{name}\" of relation \"{relation}\" does not exist")));
            };
            if !ls.contains(c) {
                ls.push(*c);
            }
        }
    }
    Ok(columns.into_iter().filter(|(_, _, ls)| !ls.is_empty()).map(|(n, _, ls)| (GrantObject::Column(*rel, n), ls)).collect())
}

/// Removes the parameter ACLs that hold only the owner's entry: PostgreSQL deletes the
/// `pg_parameter_acl` row of a parameter whose ACL is its default again.
fn drop_default_parameter_acls(catalog: &mut Catalog) {
    let parameters: Vec<GrantObject> =
        catalog.grants().iter().map(|g| &g.object).filter(|o| matches!(o, GrantObject::Parameter(_))).cloned().collect();
    for object in parameters {
        let is_default = catalog.acl(&object).all(|g| g.grantee == g.grantor && g.privileges.len() == 2 && g.grantable.is_empty());
        if is_default {
            catalog.drop_grants(|g| g.object == object);
        }
    }
}

/// Refuses a superuser-only parameter to a role that is not a superuser and holds no SET
/// privilege on it (`pg_parameter_aclcheck`).
pub(crate) fn check_set_parameter(catalog: &Catalog, env: &SessionEnv, def: &crate::settings::Def) -> SqlResult<()> {
    if !matches!(def.context, "superuser" | "superuser-backend") {
        return Ok(());
    }
    check_parameter_privilege(catalog, env, def.name)
}

/// Whether the current role may store a setting for a role, database or function
/// (`validate_option_array_item`): as in [`check_set_parameter`], and a custom parameter, which
/// anyone may SET, needs a superuser or the SET privilege too.
pub(crate) fn check_store_parameter(catalog: &Catalog, env: &SessionEnv, name: &str) -> SqlResult<()> {
    match crate::settings::lookup(name) {
        Some(def) => check_set_parameter(catalog, env, def),
        None if crate::settings::is_custom(name) => check_parameter_privilege(catalog, env, name),
        None => Ok(()),
    }
}

fn check_parameter_privilege(catalog: &Catalog, env: &SessionEnv, name: &str) -> SqlResult<()> {
    if has_privilege(catalog, env, &current_role(env), &GrantObject::Parameter(name.to_ascii_lowercase()), 's') {
        return Ok(());
    }
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to set parameter \"{name}\"")))
}

pub(crate) fn grant_role(
    roles: &[String],
    members: &[String],
    admin: bool,
    revoke: bool,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let roles: Vec<String> = roles.iter().map(|r| resolve_role(&catalog, env, r)).collect::<SqlResult<_>>()?;
    let members: Vec<String> = members.iter().map(|r| resolve_role(&catalog, env, r)).collect::<SqlResult<_>>()?;
    let mut notices = Vec::new();
    for r in &roles {
        for m in &members {
            if revoke {
                if !txn.catalog_mut().remove_member(r, m) {
                    notices.push(Notice {
                        severity: "WARNING",
                        code: "01000",
                        message: format!("role \"{m}\" has not been granted membership in role \"{r}\" by role \"{}\"", current_role(env)),
                    });
                }
                continue;
            }
            if r == m || catalog.roles_of(r).contains(m) {
                return Err(SqlError::new(code::INVALID_GRANT_OPERATION, format!("role \"{r}\" is a member of role \"{m}\"")));
            }
            if catalog.memberships().iter().any(|(gr, gm, _)| gr == r && gm == m) {
                notices.push(Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("role \"{m}\" has already been granted membership in role \"{r}\" by role \"{}\"", current_role(env)),
                });
            }
            txn.catalog_mut().add_member(r, m, admin);
        }
    }
    Ok(QueryResult { tag: if revoke { "REVOKE ROLE" } else { "GRANT ROLE" }.into(), notices, ..Default::default() })
}

pub(crate) fn alter_default_privileges(
    roles: &[String],
    schemas: &[String],
    kind: char,
    g: &ir::GrantStmt,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    if g.columns.iter().any(|c| !c.is_empty()) {
        return Err(SqlError::new(code::INVALID_GRANT_OPERATION, "default privileges cannot be set for columns"));
    }
    let catalog = txn.catalog().clone();
    let probe = match kind {
        'S' => (GrantObject::Relation(0), true),
        'f' => (GrantObject::Function(0), false),
        'T' => (GrantObject::Type(0), false),
        'n' => (GrantObject::Schema(String::new()), false),
        _ => (GrantObject::Relation(0), false),
    };
    let privs = letters(g.privileges.as_deref(), &probe.0, probe.1)?;
    let schema_list: Vec<Option<String>> = if schemas.is_empty() { vec![None] } else { schemas.iter().cloned().map(Some).collect() };
    let me = current_role(env);
    let owners: Vec<String> =
        if roles.is_empty() { vec![me.clone()] } else { roles.iter().map(|r| resolve_role(&catalog, env, r)).collect::<SqlResult<_>>()? };
    for owner in &owners {
        if !is_superuser(&catalog, env, &me) && !catalog.roles_of(&me).contains(owner) {
            return Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, "permission denied to change default privileges"));
        }
    }
    for grantee in &g.grantees {
        let grantee = if grantee == "public" { String::new() } else { resolve_role(&catalog, env, grantee)? };
        for owner in &owners {
            for s in &schema_list {
                let mut entry = txn
                    .catalog()
                    .default_privilege(owner, s.as_deref(), kind)
                    .cloned()
                    .unwrap_or_else(|| DefaultPrivilege::new(owner, s.as_deref(), kind));
                if g.revoke {
                    entry.revoke(&grantee, &privs, g.grant_option);
                } else {
                    entry.grant(&grantee, &privs, g.grant_option);
                }
                txn.catalog_mut().put_default_privilege(entry);
            }
        }
    }
    Ok(tag("ALTER DEFAULT PRIVILEGES"))
}

/// Gives the new `object` its owner's default privileges for objects of `kind` (`r` tables, `S`
/// sequences, `f` functions, `T` types, `n` schemas): the owner's global entry and its entry for
/// `schema`, merged (`get_user_default_acl`). The ACL stays NULL when they add up to the
/// hard-wired defaults.
pub(crate) fn apply_defaults(txn: &mut Txn, env: &SessionEnv, object: &GrantObject, schema: Option<&str>, kind: char) {
    let owner = object_owner(txn.catalog(), env, object);
    let cat = txn.catalog();
    let global = cat.default_privilege(&owner, None, kind);
    let local = schema.and_then(|s| cat.default_privilege(&owner, Some(s), kind));
    if global.is_none() && local.is_none() {
        return;
    }
    let mut merged = global.cloned().unwrap_or_else(|| DefaultPrivilege::new(&owner, None, kind));
    for x in local.iter().flat_map(|d| &d.items) {
        let plain: Vec<char> = x.privileges.iter().filter(|p| !x.grantable.contains(p)).copied().collect();
        for (privileges, grantable) in [(&plain, false), (&x.grantable, true)] {
            if !privileges.is_empty() {
                merged.grant(&x.grantee, privileges, grantable);
            }
        }
    }
    if merged.is_default() {
        return;
    }
    // Postgres sorts a merged default ACL by grantee OID (PUBLIC first).
    merged
        .items
        .sort_by_key(|x| if x.grantee.is_empty() { 0 } else { crate::reg::role_oid(cat, &env.user, &x.grantee).unwrap_or(u32::MAX) });
    txn.catalog_mut().set_acl(object, &owner, merged.items);
}

/// Records that the current role owns the object `oid` it just created. The session user is
/// recorded too: another login must not take the object for its own.
pub(crate) fn own_new(txn: &mut Txn, env: &SessionEnv, oid: Oid) {
    let role = current_role(env);
    txn.catalog_mut().set_owner(oid, Some(&role));
}

/// The owner and default privileges of the relation `stmt` created and of the sequences created
/// with it (`before`: the catalog without them).
pub(crate) fn record_new_relation(stmt: &ir::Statement, before: &Catalog, txn: &mut Txn, env: &SessionEnv) {
    let (name, kind) = match stmt {
        ir::Statement::AlterTable(at) => return record_new_sequences(&at.name, before, txn, env),
        ir::Statement::CreateTable(ct) => (&ct.name, 'r'),
        ir::Statement::CreateView(cv) => (&cv.name, 'r'),
        ir::Statement::CreateSequence(cs) => (&cs.name, 'S'),
        _ => return,
    };
    // Not through the search path, where a temporary relation of the same name comes first.
    let Ok(schema) = before.creation_schema(name) else { return };
    let Some(rel) = txn.catalog().relation(&schema, name.base()) else { return };
    if before.relation(rel.schema(), rel.name()).is_some_and(|r| r.oid() == rel.oid()) {
        return;
    }
    own_new(txn, env, rel.oid());
    apply_defaults(txn, env, &GrantObject::Relation(rel.oid()), Some(rel.schema()), kind);
    // Serial / identity sequences are created with their table.
    if let Relation::Table(t) = &rel {
        let sequences: Vec<(Oid, String)> = txn.catalog().owned_sequences(t).map(|q| (q.oid, q.schema.clone())).collect();
        for (oid, schema) in sequences {
            own_new(txn, env, oid);
            apply_defaults(txn, env, &GrantObject::Relation(oid), Some(&schema), 'S');
        }
    }
}

/// The owner and default privileges of the sequences ALTER TABLE made for `table`: they belong
/// to the table's owner.
fn record_new_sequences(table: &ir::ObjectName, before: &Catalog, txn: &mut Txn, env: &SessionEnv) {
    let Ok(Some(Relation::Table(t))) = before.lookup_relation(table) else { return };
    let Some(t) = txn.catalog().table_by_oid(t.oid) else { return };
    let owner = owner_of(txn.catalog(), env, t.oid);
    let sequences: Vec<(Oid, String)> = txn.catalog().owned_sequences(t).map(|q| (q.oid, q.schema.clone())).collect();
    for (oid, schema) in sequences {
        if before.relation_by_oid(oid).is_none() {
            txn.catalog_mut().set_owner(oid, Some(&owner));
            apply_defaults(txn, env, &GrantObject::Relation(oid), Some(&schema), 'S');
        }
    }
}

/// `DROP OWNED` and `REASSIGN OWNED` refuse the roles initdb made (`IsPinnedObject`).
fn refuse_pinned(catalog: &Catalog, role: &str, what: &str) -> SqlResult<()> {
    if catalog.role(role).is_some() {
        return Ok(());
    }
    Err(SqlError::new(
        code::DEPENDENT_OBJECTS_STILL_EXIST,
        format!("cannot {what} objects owned by role {role} because they are required by the database system"),
    ))
}

/// What `roles` own in this database, as class and OID, the newest first (`sort_object_addresses`).
fn owned_objects(cat: &Catalog, roles: &[String]) -> Vec<(Oid, Oid)> {
    use crate::catalog_views as views;
    let class = |oid: Oid| {
        if cat.relation_by_oid(oid).is_some() {
            views::CLASS_CLASS_OID
        } else if cat.types().any(|t| t.oid == oid) {
            views::TYPE_CLASS_OID
        } else if cat.collation_by_oid(oid).is_some() {
            views::COLLATION_CLASS_OID
        } else if cat.statistics_by_oid(oid).is_some() {
            crate::statistics::STATISTIC_EXT_CLASS_OID
        } else if cat.event_trigger_by_oid(oid).is_some() {
            views::EVENT_TRIGGER_CLASS_OID
        } else if cat.extensions().any(|e| e.oid == oid) {
            views::EXTENSION_CLASS_OID
        } else {
            views::PROC_CLASS_OID
        }
    };
    let mut out: Vec<(Oid, Oid)> = roles.iter().flat_map(|r| cat.owned_by(r)).map(|oid| (class(oid), oid)).collect();
    out.extend(cat.schemas().filter(|s| roles.contains(&s.owner)).map(|s| (views::NAMESPACE_CLASS_OID, s.oid)));
    out.sort_unstable_by_key(|(_, oid)| std::cmp::Reverse(*oid));
    out.dedup();
    out
}

/// [`owned_objects`] of the roles a statement names. One that does not exist fails later.
pub(crate) fn owned_by_named(cat: &Catalog, env: &SessionEnv, roles: &[String]) -> Vec<(Oid, Oid)> {
    owned_objects(cat, &roles.iter().filter_map(|r| resolve_role(cat, env, r).ok()).collect::<Vec<_>>())
}

/// `DROP OWNED`: revokes what the roles were granted and drops what they own, with everything that depends on it
/// (`pg_depend`) if `cascade`.
pub(crate) fn drop_owned(
    roles: &[String],
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &crate::eval::StatementState,
) -> SqlResult<QueryResult> {
    let roles: Vec<String> = roles.iter().map(|r| resolve_role(txn.catalog(), env, r)).collect::<SqlResult<_>>()?;
    for r in &roles {
        refuse_pinned(txn.catalog(), r, "drop")?;
    }
    // Policies for these roles alone go first: what they use can go too, and nothing reports them.
    let policies = txn.catalog().policies().count();
    for r in &roles {
        crate::rls::drop_owned(txn.catalog_mut(), r);
    }
    let policies = policies - txn.catalog().policies().count();
    let catalog = txn.catalog().clone();
    let owned = owned_objects(&catalog, &roles);
    let dependencies = crate::catalog_views::Dependencies::new(&catalog, env);
    if let Some(((class, oid), ext)) = dependencies.kept_by_extension(&owned) {
        return Err(crate::ext_alter::required(&dependencies.describe(class, oid), &catalog, ext));
    }
    let users = if owned.is_empty() { Vec::new() } else { dependencies.of_objects(&owned) };
    if let Some((class, oid)) = owned.first().filter(|_| !users.is_empty() && !cascade) {
        // The error names the object only when there is no other to drop.
        let count = owned.len() + policies + catalog.default_privileges().iter().filter(|d| roles.contains(&d.role)).count();
        return Err(crate::functions::still_used_by(&dependencies.describe(*class, *oid), count, &users));
    }
    let cascaded: Vec<String> = users.iter().map(|u| u.label.clone()).collect();
    // Before the schemas they are in.
    for e in catalog.extensions().filter(|e| owned.contains(&(crate::catalog_views::EXTENSION_CLASS_OID, e.oid))) {
        crate::extensions::drop_cascade(&e.name, txn, env, state)?;
    }
    let schemas: Vec<&str> = catalog.schemas().filter(|s| roles.contains(&s.owner)).map(|s| s.name.as_str()).collect();
    crate::ddl::drop_schemas_with(&schemas, users, txn, env, state)?;
    for r in &roles {
        let cat = txn.catalog_mut();
        cat.revoke_all_from(r);
        drop_default_parameter_acls(cat);
        cat.drop_default_privileges_of(r);
    }
    // Only what else is owned uses these now.
    for (class, oid) in &owned {
        drop_owned_object(txn.catalog_mut(), *class, *oid);
        txn.catalog_mut().set_owner(*oid, None);
    }
    let types: Vec<Oid> = owned.iter().map(|(_, oid)| *oid).filter(|o| txn.catalog().types().any(|t| t.oid == *o)).collect();
    crate::typeddl::drop_together(txn, types, env, state)?;
    let notices = if cascaded.is_empty() { Vec::new() } else { vec![crate::ddl::cascade_notice(&cascaded)] };
    Ok(QueryResult { tag: "DROP OWNED".into(), notices, ..Default::default() })
}

/// Drops an owned object that is left, but for types: they go together.
fn drop_owned_object(cat: &mut Catalog, class: Oid, oid: Oid) {
    use crate::catalog_views as views;
    let relation = cat.relation_by_oid(oid);
    let commented = relation.as_ref().map_or_else(|| vec![oid], crate::ddl::commented_parts);
    if class != views::TYPE_CLASS_OID {
        commented.into_iter().for_each(|oid| cat.drop_comments(oid));
    }
    match (class, relation) {
        (_, Some(Relation::Table(t))) => {
            crate::ddl::drop_partitions(cat, t.oid);
            cat.drop_table(&t.qualified());
        }
        (_, Some(Relation::View(v))) => {
            cat.drop_view(&pgmem_catalog::QualName::new(&v.schema, &v.name));
        }
        (_, Some(Relation::Sequence(s))) => {
            cat.drop_sequence(&pgmem_catalog::QualName::new(&s.schema, &s.name));
        }
        (views::COLLATION_CLASS_OID, _) => {
            cat.drop_collation(oid);
        }
        (crate::statistics::STATISTIC_EXT_CLASS_OID, _) => {
            cat.drop_statistics(oid);
        }
        (views::EVENT_TRIGGER_CLASS_OID, _) => {
            cat.drop_event_trigger(oid);
        }
        (views::PROC_CLASS_OID, _) => {
            cat.drop_function(oid);
        }
        _ => {}
    }
}

pub(crate) fn reassign_owned(roles: &[String], to: &str, txn: &mut Txn, env: &SessionEnv) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let to = resolve_role(&catalog, env, to)?;
    for r in roles {
        let r = resolve_role(&catalog, env, r)?;
        refuse_pinned(&catalog, &r, "reassign ownership of")?;
        for oid in catalog.owned_by(&r) {
            change_owner(txn, env, oid, &to);
        }
        for s in catalog.schemas().filter(|s| s.owner == r) {
            change_schema_owner(txn, &s.name, &to);
        }
        for d in catalog.databases_owned_by(&r) {
            change_database_owner(txn, env, &d, &to);
        }
    }
    Ok(tag("REASSIGN OWNED"))
}

/// `OWNER TO owner` of the relation, function, type, ... `oid`; a table's sequences follow it.
pub(crate) fn set_owner(txn: &mut Txn, env: &SessionEnv, oid: Oid, owner: &str) -> SqlResult<()> {
    let owner = resolve_role(txn.catalog(), env, owner)?;
    let mut changed = vec![oid];
    if let Some(t) = txn.catalog().table_by_oid(oid) {
        changed.extend(txn.catalog().owned_sequences(t).map(|q| q.oid));
    }
    for oid in changed {
        change_owner(txn, env, oid, &owner);
    }
    Ok(())
}

/// Records the new owner of `oid`, which takes the old one's place in the ACLs of the object, its columns and its row type.
fn change_owner(txn: &mut Txn, env: &SessionEnv, oid: Oid, owner: &str) {
    let old = owner_of(txn.catalog(), env, oid);
    let row_type = crate::catalog_views::rowtype_oid_of(oid);
    let cat = txn.catalog_mut();
    cat.set_owner(oid, Some(owner));
    let on = |object: &GrantObject| match object {
        GrantObject::Relation(o) | GrantObject::Column(o, _) | GrantObject::Function(o) => *o == oid,
        GrantObject::Type(o) => *o == oid || *o == row_type,
        GrantObject::Schema(_) | GrantObject::Database | GrantObject::Parameter(_) => false,
    };
    cat.change_acl_owner(on, &old, owner);
}

/// Records a database's new owner; the session's database has an ACL to rewrite.
fn change_database_owner(txn: &mut Txn, env: &SessionEnv, database: &str, owner: &str) {
    let old = object_owner(txn.catalog(), env, &GrantObject::Database);
    let cat = txn.catalog_mut();
    cat.set_database_owner(database, Some(owner));
    if database == env.database {
        cat.change_acl_owner(|object| matches!(object, GrantObject::Database), &old, owner);
    }
}

/// `ALTER DATABASE name OWNER TO owner` (`AlterDatabaseOwner`): for the owner, to a role it
/// belongs to, and only with CREATEDB.
fn alter_database_owner(txn: &mut Txn, env: &SessionEnv, database: &str, owner: &str) -> SqlResult<()> {
    let catalog = txn.catalog();
    let owner = resolve_role(catalog, env, owner)?;
    if !database_exists(env, database) && txn.database().database_by_name(database).is_none() {
        return Err(SqlError::new(code::INVALID_CATALOG_NAME, format!("database \"{database}\" does not exist")));
    }
    let me = current_role(env);
    if catalog.database_owner(database) != Some(&owner) && !is_superuser(catalog, env, &me) {
        let denied = |message: String| Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, message));
        if !owns_database(catalog, env, database) {
            return Err(not_database_owner(database));
        }
        if !catalog.roles_of(&me).contains(&owner) {
            return denied(format!("must be able to SET ROLE \"{owner}\""));
        }
        if !catalog.role(&me).is_some_and(|r| r.createdb) {
            return denied("permission denied to change owner of database".to_owned());
        }
    }
    change_database_owner(txn, env, database, &owner);
    Ok(())
}

fn change_schema_owner(txn: &mut Txn, schema: &str, owner: &str) {
    let Some(old) = txn.catalog().schema(schema).map(|s| s.owner.clone()) else { return };
    let cat = txn.catalog_mut();
    cat.set_schema_owner(schema, owner);
    cat.change_acl_owner(|object| matches!(object, GrantObject::Schema(s) if s == schema), &old, owner);
}

pub(crate) fn alter_owner(
    object: ir::OwnedObject,
    name: &ir::ObjectName,
    owner: &str,
    txn: &mut Txn,
    env: &SessionEnv,
) -> SqlResult<QueryResult> {
    let catalog = txn.catalog().clone();
    let (oid, what) = match object {
        ir::OwnedObject::Schema => {
            let s = catalog.schema(name.base()).ok_or_else(|| pgmem_catalog::undefined_schema(name.base()))?;
            change_schema_owner(txn, &s.name, &resolve_role(&catalog, env, owner)?);
            return Ok(tag("ALTER SCHEMA"));
        }
        ir::OwnedObject::Sequence | ir::OwnedObject::View | ir::OwnedObject::MaterializedView => {
            let r = catalog.lookup_relation(name)?.ok_or_else(|| SqlError::undefined_table(&name.to_string()))?;
            (r.oid(), if object == ir::OwnedObject::Sequence { "ALTER SEQUENCE" } else { "ALTER VIEW" })
        }
        ir::OwnedObject::Function | ir::OwnedObject::Procedure => {
            let f = crate::functions::find_routine(&catalog, name, None)?;
            (f.oid, if f.procedure { "ALTER PROCEDURE" } else { "ALTER FUNCTION" })
        }
        ir::OwnedObject::Type | ir::OwnedObject::Domain => {
            let t = catalog
                .lookup_type(name)?
                .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", name.base())))?;
            if let pgmem_catalog::TypeDefKind::Multirange { range, .. } = &t.kind {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("cannot alter multirange type {}", t.as_type().name()))
                    .with_hint(format!(
                        "You can alter type {}, which will alter the multirange type as well.",
                        pgmem_types::Type::Range(*range).name()
                    )));
            }
            (t.oid, if object == ir::OwnedObject::Type { "ALTER TYPE" } else { "ALTER DOMAIN" })
        }
        ir::OwnedObject::Database => {
            alter_database_owner(txn, env, name.base(), owner)?;
            return Ok(tag("ALTER DATABASE"));
        }
    };
    set_owner(txn, env, oid, owner)?;
    Ok(tag(what))
}

// ---------------------------------------------------------------------------------------------
// Enforcement
// ---------------------------------------------------------------------------------------------

fn permission_denied(kind: &str, name: &str) -> SqlError {
    SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied for {kind} {name}"))
}

/// A foreign key to the columns (slots) `columns` of `table`: REFERENCES on the table, or on each of
/// them (`checkFkeyPermissions`).
pub(crate) fn check_references(catalog: &Catalog, env: &SessionEnv, table: &pgmem_catalog::TableDef, columns: &[usize]) -> SqlResult<()> {
    let role = current_role(env);
    let granted = |slot: &usize| {
        let attnum = i16::try_from(slot + 1).unwrap_or(i16::MAX);
        has_privilege(catalog, env, &role, &GrantObject::Column(table.oid, attnum), 'x')
    };
    if columns.iter().all(granted) { Ok(()) } else { Err(permission_denied("table", &table.name)) }
}

/// `table`, `view`, `materialized view` or `sequence`, as privilege errors name a relation.
fn relation_kind(rel: &Relation) -> &'static str {
    match rel {
        Relation::Table(t) if t.matview.is_some() => "materialized view",
        other => other.kind_name(),
    }
}

/// A relation privilege the role lacks at table level but may hold on the columns the
/// statement uses (Postgres' `ExecCheckOneRelPerms`).
struct ColumnCheck {
    rel: Oid,
    kind: &'static str,
    name: String,
    privilege: char,
    /// The DML target's own columns read by WHERE / RETURNING / ON CONFLICT: SELECT is
    /// needed only when some column is read.
    only_if_used: bool,
}

/// Checks the current role may run `stmt`: SELECT on every relation it reads (FROM / USING,
/// subqueries, the INSERT or MERGE source, WITH queries), the DML privileges on each target.
/// Superusers skip the checks. Without the table-level privilege, column privileges decide:
/// the statement is bound (not run) to find the columns it reads, inserts and updates, and
/// each needs the privilege (a statement that reads no column needs it on some column).
pub(crate) fn check_statement(
    stmt: &ir::Statement,
    catalog: &Catalog,
    env: &SessionEnv,
    param_types: &[pgmem_types::Type],
) -> SqlResult<()> {
    crate::ownership::check_ddl(stmt, catalog, env)?;
    if let Some(q) = stored_result(stmt, catalog) {
        return check_statement(&ir::Statement::Query(Box::new(q.clone())), catalog, env, param_types);
    }
    let role = current_role(env);
    let superuser = is_superuser(catalog, env, &role);
    // A superuser may use everything, but a view it reads can apply its owner's policies.
    if superuser && catalog.policies().next().is_none() {
        return Ok(());
    }
    let mut uses = if superuser { Vec::new() } else { crate::privilege_uses::statement_uses(stmt) };
    // A trigger function may read its transition tables, whatever table has the same name. TRUNCATE
    // never means one, but that table.
    uses.retain(|(name, need)| *need == crate::privilege_uses::Need::Privilege('D') || !crate::transition::is_visible(name));
    // A view target written by INSTEAD OF triggers (or not automatically updatable) is not
    // bound onto a base table: its columns come from the statement's column names.
    let trigger_view = target_view_columns(stmt, catalog);
    let written: Vec<(ir::ObjectName, char, bool)> = uses
        .iter()
        .filter_map(|(name, need)| match need {
            Need::Below { privilege, rows } => Some((name.clone(), *privilege, *rows)),
            _ => None,
        })
        .collect();
    let mut columns = relation_checks(catalog, env, &role, uses)?;
    let binder = crate::bind::Binder::new(catalog, param_types);
    binder.record_column_use();
    binder.set_rls(crate::rls::RlsUser::from_env(catalog, env));
    let bound = bind_for_columns(stmt, &binder, trigger_view.as_deref());
    if columns.is_empty() {
        // Policies and EXECUTE remain to check; a statement that does not bind reports that
        // when it runs.
        if bound.is_err() {
            return Ok(());
        }
    } else {
        // A statement that fails to bind reports that, as Postgres reports parse-analysis errors
        // before permission errors.
        bound?;
    }
    let mut used = binder.column_use();
    let below = crate::invoker_writes::uses_below(catalog, &written, &used)?;
    used.extend(below.columns);
    for c in columns.iter_mut().filter(|c| c.privilege == 'r' && below.no_column.contains(&c.rel)) {
        c.only_if_used = false;
    }
    column_checks(catalog, env, &role, &columns, &used)?;
    let read = below.reads.into_iter().map(|name| (name, Need::Privilege('r'))).collect();
    column_checks(catalog, env, &role, &relation_checks(catalog, env, &role, read)?, &used)?;
    // What the policies use, after the statement's own: relations as the role they apply to
    // (inside a view, its owner), functions as the current role, whoever owns the view.
    let policies = binder.policy_uses();
    for p in &policies {
        p.expr.in_context(|| {
            let query = ir::Statement::Query(Box::new(crate::rls::query_of(&p.expr.expr)));
            let columns = relation_checks(catalog, env, &p.role, crate::privilege_uses::statement_uses(&query))?;
            column_checks(catalog, env, &p.role, &columns, &p.columns)
        })?;
    }
    if !superuser {
        check_function_use(&binder, catalog, env)?;
        for def in policies.iter().flat_map(|p| &p.functions).filter_map(|oid| catalog.function_by_oid(*oid)) {
            if !has_privilege(catalog, env, &role, &GrantObject::Function(def.oid), 'X') {
                return Err(permission_denied("function", &def.name));
            }
        }
    }
    Ok(())
}

/// The query that `CREATE TABLE ... AS` or `CREATE MATERIALIZED VIEW` runs. Not `WITH NO DATA`, which only analyzes
/// it, nor with `IF NOT EXISTS` when the schema it would be created in has such a relation: one that is elsewhere in the
/// search path does not stop it.
fn stored_result<'s>(stmt: &'s ir::Statement, catalog: &Catalog) -> Option<&'s ir::Query> {
    match stmt {
        ir::Statement::CreateTable(ct) if ct.options.with_data => {
            let query = ct.as_query.as_deref()?;
            let in_schema = |schema: String| catalog.relation(&schema, ct.name.base()).is_some();
            let exists = ct.if_not_exists && catalog.creation_schema(&ct.name).is_ok_and(in_schema);
            (!exists).then_some(query)
        }
        ir::Statement::CreateView(cv) if cv.materialized && cv.with_data => Some(&cv.query),
        _ => None,
    }
}

/// Checks what `uses` need of `role` on whole relations; returns what is left to check on the
/// columns used.
fn relation_checks(
    catalog: &Catalog,
    env: &SessionEnv,
    role: &str,
    uses: Vec<(ir::ObjectName, crate::privilege_uses::Need)>,
) -> SqlResult<Vec<ColumnCheck>> {
    let mut columns: Vec<ColumnCheck> = Vec::new();
    for (name, need) in &with_invoker_uses(catalog, uses) {
        let Ok(Some(rel)) = catalog.find_relation(name) else { continue };
        if let Some(c) = relation_check(catalog, env, role, &rel, *need)? {
            match columns.iter_mut().find(|x| x.rel == c.rel && x.privilege == c.privilege) {
                Some(x) => x.only_if_used &= c.only_if_used,
                None => columns.push(c),
            }
        }
    }
    Ok(columns)
}

/// Checks that `role` holds each privilege of `columns` on the columns `used` with it.
fn column_checks(catalog: &Catalog, env: &SessionEnv, role: &str, columns: &[ColumnCheck], used: &[(Oid, i16, char)]) -> SqlResult<()> {
    for c in columns {
        let mut cols: Vec<i16> = used.iter().filter(|(rel, _, p)| *rel == c.rel && *p == c.privilege).map(|(_, a, _)| *a).collect();
        cols.sort_unstable();
        cols.dedup();
        let granted = if cols.is_empty() {
            c.only_if_used || has_any_column_privilege(catalog, env, role, c.rel, c.privilege)
        } else {
            // System columns (attnum < 0) have no column grants here: table-level only.
            cols.iter().all(|&a| a > 0 && column_granted(catalog, role, c.rel, a, c.privilege))
        };
        if !granted {
            return Err(permission_denied(c.kind, &c.name));
        }
    }
    Ok(())
}

/// `uses` plus, after each read of a `security_invoker` view, the reads of the relations its
/// query uses, and what a write needs below such views: the invoker needs privileges on those too.
fn with_invoker_uses(
    catalog: &Catalog,
    uses: Vec<(ir::ObjectName, crate::privilege_uses::Need)>,
) -> Vec<(ir::ObjectName, crate::privilege_uses::Need)> {
    use crate::privilege_uses::Need;
    let mut out = Vec::with_capacity(uses.len());
    for (name, need) in uses {
        match need {
            Need::Privilege('r') => {
                let expanded = crate::views::with_invoker_reads(catalog, vec![name]);
                out.extend(expanded.into_iter().map(|n| (n, need)));
            }
            Need::Below { privilege, rows } => out.extend(crate::invoker_writes::needs_below(catalog, &name, privilege, rows)),
            _ => out.push((name, need)),
        }
    }
    out
}

/// What `need` on `rel` requires of `role`: nothing (Ok(None)), a check of the columns the
/// statement uses, or a permission error.
fn relation_check(catalog: &Catalog, env: &SessionEnv, role: &str, rel: &Relation, need: Need) -> SqlResult<Option<ColumnCheck>> {
    if matches!(rel, Relation::Index { .. }) {
        return Ok(None);
    }
    let (kind, oid) = (relation_kind(rel), rel.oid());
    let column_check =
        |privilege: char, only_if_used: bool| ColumnCheck { rel: oid, kind, name: rel.name().to_owned(), privilege, only_if_used };
    match need {
        Need::Below { .. } => Ok(None),
        Need::TargetRead => Ok((matches!(rel, Relation::Table(_) | Relation::View(_))
            && !has_privilege(catalog, env, role, &GrantObject::Relation(oid), 'r'))
        .then(|| column_check('r', true))),
        Need::Privilege(p) => {
            if has_privilege(catalog, env, role, &GrantObject::Relation(oid), p) {
                return Ok(None);
            }
            if "rawx".contains(p) && !matches!(rel, Relation::Sequence(_)) && has_any_column_privilege(catalog, env, role, oid, p) {
                return Ok(Some(column_check(p, false)));
            }
            Err(permission_denied(kind, rel.name()))
        }
    }
}

/// Binds `stmt` to record the columns it uses. A view target with INSTEAD OF triggers
/// (`trigger_view`: the view columns inserted or updated) is bound as the query its trigger
/// rows come from.
fn bind_for_columns(stmt: &ir::Statement, binder: &crate::bind::Binder, trigger_view: Option<&[(Oid, i16, char)]>) -> SqlResult<()> {
    let top = crate::bind::Level::new(crate::bind::Scope::default());
    let ctx = binder.statement_ctx(&top);
    if let Some(uses) = trigger_view {
        for &(rel, attnum, p) in uses {
            binder.note_use(rel, attnum, p);
        }
        if let ir::Statement::Insert(i) = stmt
            && let ir::InsertSource::Query(q) = &i.source
        {
            binder.bind_query(q, &ctx)?;
        }
        return match trigger_view_reads(stmt) {
            Some(q) => binder.bind_query(&q, &ctx).map(drop),
            None => Ok(()),
        };
    }
    if crate::statement::leading_with(stmt).is_some() {
        return crate::statement::describe_with(stmt, binder, &ctx).map(drop);
    }
    match stmt {
        ir::Statement::Query(q) => binder.bind_query(q, &ctx).map(drop),
        ir::Statement::Insert(i) => crate::bind::bind_insert(binder, i, &ctx).map(drop),
        ir::Statement::Update(u) => crate::bind::bind_update(binder, u, &ctx).map(drop),
        ir::Statement::Delete(d) => crate::bind::bind_delete(binder, d, &ctx).map(drop),
        ir::Statement::Merge(m) => crate::bind::merge::bind_merge(binder, m, &ctx).map(drop),
        _ => Ok(()),
    }
}

/// What an INSERT / UPDATE / DELETE on a view with INSTEAD OF triggers reads of the view, as
/// a query over it: SET expressions, WHERE and RETURNING.
fn trigger_view_reads(stmt: &ir::Statement) -> Option<ir::Query> {
    let (table, alias, from, values, selection, returning) = match stmt {
        ir::Statement::Insert(i) if !i.returning.is_empty() => (&i.table, &i.alias, &[][..], Vec::new(), None, &i.returning),
        ir::Statement::Update(u) => (&u.table, &u.alias, &u.from[..], set_sources(&u.assignments), u.selection.clone(), &u.returning),
        ir::Statement::Delete(d) => (&d.table, &d.alias, &d.using[..], Vec::new(), d.selection.clone(), &d.returning),
        _ => return None,
    };
    let alias = alias.as_ref().map(|a| ir::TableAlias { name: a.clone(), columns: Vec::new(), column_types: Vec::new() });
    let mut projection: Vec<ir::SelectItem> = values.into_iter().map(|expr| ir::SelectItem::Expr { expr, alias: None }).collect();
    projection.extend(returning.iter().cloned());
    let mut tables = vec![ir::TableRef::Table { name: table.clone(), alias, only: false, sample: None }];
    tables.extend(from.iter().cloned());
    Some(ir::Query::from_body(ir::SetExpr::Select(Box::new(ir::Select { projection, from: tables, selection, ..Default::default() }))))
}

/// The expressions an UPDATE's SET list reads: DEFAULT (alone or in a row) reads nothing.
fn set_sources(assignments: &[ir::Assignment]) -> Vec<ir::Expr> {
    let mut out = Vec::new();
    for a in assignments {
        match &a.value {
            ir::Expr::Default => {}
            ir::Expr::Row(items) => out.extend(items.iter().filter(|e| !matches!(e, ir::Expr::Default)).cloned()),
            e => out.push(e.clone()),
        }
    }
    out
}

/// COPY of relation `rel`: SELECT (COPY TO) or INSERT (COPY FROM) on the table, or on each
/// copied column (`columns`, or every column but generated ones). Checked before the copy
/// starts and before the relation kind; an unknown column is left to the caller to report.
pub(crate) fn check_copy(catalog: &Catalog, env: &SessionEnv, rel: &Relation, columns: &[String], from: bool) -> SqlResult<()> {
    let role = current_role(env);
    let p = if from { 'a' } else { 'r' };
    let oid = rel.oid();
    if has_privilege(catalog, env, &role, &GrantObject::Relation(oid), p) {
        return Ok(());
    }
    let generated = |a: i16| match rel {
        Relation::Table(t) => usize::try_from(a - 1).ok().and_then(|i| t.columns.get(i)).is_some_and(|c| c.generated.is_some()),
        _ => false,
    };
    let all = relation_columns(catalog, oid);
    let mut copied: Vec<i16> = Vec::new();
    if columns.is_empty() {
        copied.extend(all.iter().map(|(a, _)| *a).filter(|a| !generated(*a)));
    } else {
        for name in columns {
            let Some((a, _)) = all.iter().find(|(_, n)| n == name) else { return Ok(()) };
            copied.push(*a);
        }
    }
    let columnar = matches!(rel, Relation::Table(_) | Relation::View(_));
    if columnar && !copied.is_empty() && copied.iter().all(|&a| column_granted(catalog, &role, oid, a, p)) {
        return Ok(());
    }
    Err(permission_denied(relation_kind(rel), rel.name()))
}

/// For INSERT / UPDATE / DELETE on a view with an INSTEAD OF trigger for it, or one that is
/// not automatically updatable: the view columns it inserts or updates, by name (Postgres' insertedCols / updatedCols on the view).
fn target_view_columns(stmt: &ir::Statement, catalog: &Catalog) -> Option<Vec<(Oid, i16, char)>> {
    let name = match stmt {
        ir::Statement::Insert(i) => &i.table,
        ir::Statement::Update(u) => &u.table,
        ir::Statement::Delete(d) => &d.table,
        _ => return None,
    };
    let Ok(Some(Relation::View(v))) = catalog.find_relation(name) else { return None };
    // The executor runs INSTEAD OF row triggers rather than writing the base table.
    let instead = catalog.table_triggers(v.oid).iter().any(|t| {
        t.enabled != 'D'
            && t.timing == pgmem_catalog::TriggerTiming::InsteadOf
            && match stmt {
                ir::Statement::Insert(_) => t.insert,
                ir::Statement::Update(_) => t.update.is_some(),
                _ => t.delete,
            }
    });
    if !instead && !matches!(crate::views::resolve(catalog, &v), Ok(Err(_))) {
        return None;
    }
    let columns = relation_columns(catalog, v.oid);
    let attnum = |n: &str| columns.iter().find(|(_, c)| c == n).map(|(a, _)| *a);
    let uses = match stmt {
        ir::Statement::Insert(i) => {
            let names: Vec<i16> = if i.columns.is_empty() {
                let n = match &i.source {
                    ir::InsertSource::Values(rows) => rows.first().map_or(0, Vec::len),
                    ir::InsertSource::Query(_) => columns.len(),
                    ir::InsertSource::DefaultValues => 0,
                };
                columns.iter().take(n).map(|(a, _)| *a).collect()
            } else {
                i.columns.iter().filter_map(|c| attnum(c)).collect()
            };
            names.into_iter().map(|a| (v.oid, a, 'a')).collect()
        }
        ir::Statement::Update(u) => u
            .assignments
            .iter()
            .flat_map(|a| a.columns.iter())
            .filter_map(|c| c.first().and_then(|n| attnum(n)))
            .map(|a| (v.oid, a, 'w'))
            .collect(),
        _ => Vec::new(),
    };
    Some(uses)
}

/// Checks the current role may execute user function `def` (42501 `permission denied for
/// function f`, or `procedure p`).
pub(crate) fn check_execute(catalog: &Catalog, env: &SessionEnv, def: &pgmem_catalog::FunctionDef) -> SqlResult<()> {
    let role = current_role(env);
    // A function in a schema the role may not use was named qualified (the search path
    // skips such schemas): USAGE is checked first, as name lookup does.
    if catalog.schema(&def.schema).is_some() && !has_privilege(catalog, env, &role, &GrantObject::Schema(def.schema.clone()), 'U') {
        return Err(permission_denied("schema", &def.schema));
    }
    if has_privilege(catalog, env, &role, &GrantObject::Function(def.oid), 'X') {
        return Ok(());
    }
    Err(permission_denied(if def.procedure { "procedure" } else { "function" }, &def.name))
}

/// EXECUTE on every user function a bound statement calls, checked before it runs (as
/// Postgres checks when the executor starts, whether or not a row reaches the call).
fn check_function_use(binder: &crate::bind::Binder, catalog: &Catalog, env: &SessionEnv) -> SqlResult<()> {
    for oid in binder.function_use() {
        if let Some(def) = catalog.function_by_oid(oid) {
            check_execute(catalog, env, def)?;
        }
    }
    Ok(())
}

/// Validates a `session_authorization` given at session start or stored for the role: another
/// role's is for superusers.
pub(crate) fn check_session_authorization(catalog: &Catalog, env: &SessionEnv, name: &str) -> SqlResult<()> {
    if !role_exists(catalog, env, name) {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("role \"{name}\" does not exist")));
    }
    if name == env.user || is_superuser(catalog, env, &env.user) {
        return Ok(());
    }
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to set session authorization \"{name}\"")))
}

/// Validates `SET ROLE name` (22023 for an unknown role, 42501 without membership).
pub(crate) fn check_set_role(catalog: &Catalog, env: &SessionEnv, name: &str) -> SqlResult<()> {
    if name == "none" {
        return Ok(());
    }
    if !role_exists(catalog, env, name) {
        return Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("role \"{name}\" does not exist")));
    }
    if is_superuser(catalog, env, &env.user) || catalog.roles_of(&env.user).iter().any(|r| r == name) {
        return Ok(());
    }
    Err(SqlError::new(code::INSUFFICIENT_PRIVILEGE, format!("permission denied to set role \"{name}\"")))
}
