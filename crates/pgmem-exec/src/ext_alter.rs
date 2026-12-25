//! `ALTER EXTENSION`: UPDATE, SET SCHEMA, ADD / DROP of member objects, and the checks that
//! keep members from being dropped without their extension.

use crate::bind::Binder;
use crate::catalog_views::dropwalk::{DropTarget, ExtensionUsers};
use crate::eval::StatementState;
use crate::session::{Notice, QueryResult, SessionEnv};

use pgmem_catalog::{Catalog, ExtMember, ExtMemberClass, Oid, QualName, Relation, TypeDefKind};
use pgmem_ir::{self as ir, AlterExtensionAction, ExtensionMember, ObjectType};
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, code};

/// `plpgsql` is implicit: not in the catalog, with a fixed OID.
const PLPGSQL_OID: Oid = 13_558;

const VERSIONS: &str = include_str!("catalog_views/pg_extension_versions.tsv");

/// A version of an extension Postgres 18 can install, as its control file describes it.
pub(crate) struct ExtensionVersion {
    pub name: &'static str,
    pub version: &'static str,
    pub relocatable: bool,
    pub superuser: bool,
    pub trusted: bool,
    pub schema: Option<&'static str>,
    /// The extensions it needs, comma-separated.
    pub requires: Option<&'static str>,
}

/// Every version of every extension Postgres 18 ships (recorded from
/// `pg_available_extension_versions`).
pub(crate) fn all_versions() -> impl Iterator<Item = ExtensionVersion> {
    VERSIONS.lines().filter_map(|l| {
        let f: Vec<&'static str> = l.split('\t').collect();
        let [name, version, relocatable, superuser, trusted, schema, requires] = f[..] else { return None };
        let given = |s: &'static str| (!s.is_empty()).then_some(s);
        Some(ExtensionVersion {
            name,
            version,
            relocatable: relocatable == "t",
            superuser: superuser == "t",
            trusted: trusted == "t",
            schema: given(schema),
            requires: given(requires),
        })
    })
}

/// The versions of an extension Postgres 18 ships, oldest first, with whether it is relocatable.
fn versions(name: &str) -> Vec<(&'static str, bool)> {
    let mut v: Vec<_> = all_versions().filter(|v| v.name == name).map(|v| (v.version, v.relocatable)).collect();
    v.sort_by_key(|(ver, _)| version_key(ver));
    v
}

/// `check_valid_version_name`: versions are parts of script file names.
fn check_version_name(version: &str) -> SqlResult<()> {
    let detail = if version.is_empty() {
        "Version names must not be empty."
    } else if version.contains("--") {
        "Version names must not contain \"--\"."
    } else if version.starts_with('-') || version.ends_with('-') {
        "Version names must not begin or end with \"-\"."
    } else if version.contains('/') {
        "Version names must not contain directory separator characters."
    } else {
        return Ok(());
    };
    Err(SqlError::new(code::INVALID_PARAMETER_VALUE, format!("invalid extension version name: \"{version}\"")).with_detail(detail))
}

/// Fails when `CREATE EXTENSION name VERSION version` names a version that cannot be installed.
pub(crate) fn check_installable(name: &str, version: &str) -> SqlResult<()> {
    check_version_name(version)?;
    if versions(name).iter().any(|(v, _)| *v == version) {
        return Ok(());
    }
    Err(SqlError::new(
        code::INVALID_PARAMETER_VALUE,
        format!("extension \"{name}\" has no installation script nor update path for version \"{version}\""),
    ))
}

fn version_key(v: &str) -> Vec<u64> {
    v.split('.').map(|p| p.parse().unwrap_or(0)).collect()
}

/// `extrelocatable`.
pub(crate) fn relocatable(name: &str) -> bool {
    versions(name).last().is_some_and(|(_, r)| *r)
}

fn notice_result(message: String) -> QueryResult {
    QueryResult {
        tag: "ALTER EXTENSION".into(),
        notices: vec![Notice { severity: "NOTICE", code: "00000", message }],
        ..Default::default()
    }
}

fn done() -> QueryResult {
    QueryResult { tag: "ALTER EXTENSION".into(), ..Default::default() }
}

/// The extension's `(oid, schema, version)`.
fn find(txn: &Txn, name: &str) -> SqlResult<(Oid, String, String)> {
    if name == "plpgsql" {
        return Ok((PLPGSQL_OID, "pg_catalog".into(), "1.0".into()));
    }
    txn.catalog()
        .extension(name)
        .map(|e| (e.oid, e.schema.clone(), e.version.clone()))
        .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("extension \"{name}\" does not exist")))
}

fn extension_name(cat: &Catalog, oid: Oid) -> String {
    if oid == PLPGSQL_OID {
        return "plpgsql".into();
    }
    cat.extensions().find(|e| e.oid == oid).map(|e| e.name.clone()).unwrap_or_default()
}

pub(crate) fn alter_extension(name: &str, action: &AlterExtensionAction, txn: &mut Txn) -> SqlResult<QueryResult> {
    let (oid, schema, version) = find(txn, name)?;
    match action {
        AlterExtensionAction::Update { version: target } => update(name, &version, target.as_deref(), txn),
        AlterExtensionAction::SetSchema(target) => set_schema(name, oid, &schema, target, txn),
        AlterExtensionAction::Member { add, member } => alter_member(name, oid, *add, member, txn),
    }
}

fn update(name: &str, current: &str, target: Option<&str>, txn: &mut Txn) -> SqlResult<QueryResult> {
    let default = crate::catalog_views::available_extension(name).map_or(current, |(_, v)| v);
    let target = target.unwrap_or(default);
    check_version_name(target)?;
    if target == current {
        return Ok(notice_result(format!("version \"{target}\" of extension \"{name}\" is already installed")));
    }
    let known = versions(name);
    let reachable = known.iter().any(|(v, _)| *v == target) && version_key(target) > version_key(current);
    if !reachable {
        return Err(SqlError::new(
            code::INVALID_PARAMETER_VALUE,
            format!("extension \"{name}\" has no update path from version \"{current}\" to version \"{target}\""),
        ));
    }
    if let Some(mut def) = txn.catalog().extension(name).cloned() {
        def.version = target.to_owned();
        txn.catalog_mut().put_extension(def);
    }
    Ok(done())
}

/// Where a member lives: its schema, for the SET SCHEMA check.
fn member_schema(cat: &Catalog, m: &ExtMember) -> Option<String> {
    match m.class {
        ExtMemberClass::Relation => cat.relation_by_oid(m.oid).map(|r| r.schema().to_owned()),
        ExtMemberClass::Function => cat.function_by_oid(m.oid).map(|f| f.schema.clone()),
        ExtMemberClass::Type => cat.type_by_oid(m.oid).map(|t| t.schema.clone()),
        ExtMemberClass::Schema => None,
    }
}

fn set_schema(name: &str, oid: Oid, current: &str, target: &str, txn: &mut Txn) -> SqlResult<QueryResult> {
    if !relocatable(name) || oid == PLPGSQL_OID {
        return Err(SqlError::feature_not_supported(format!("extension \"{name}\" does not support SET SCHEMA")));
    }
    if txn.catalog().schema(target).is_none() {
        return Err(pgmem_catalog::undefined_schema(target));
    }
    if target == current {
        return Ok(done());
    }
    let members = txn.catalog().members_of_extension(oid);
    for m in &members {
        let Some(schema) = member_schema(txn.catalog(), m) else { continue };
        if schema != current {
            let desc = describe(txn.catalog(), m);
            return Err(SqlError::feature_not_supported(format!("extension \"{name}\" does not support SET SCHEMA"))
                .with_detail(format!("{desc} is not in the extension's schema \"{current}\"")));
        }
    }
    // Tables first: they take their owned sequences along.
    let rank = |m: &ExtMember| if m.class == ExtMemberClass::Relation { 0 } else { 1 };
    let mut members = members;
    members.sort_by_key(rank);
    for m in members {
        move_member(&m, target, txn)?;
    }
    if let Some(mut def) = txn.catalog().extension(name).cloned() {
        def.schema = target.to_owned();
        txn.catalog_mut().put_extension(def);
    }
    Ok(done())
}

fn move_member(m: &ExtMember, target: &str, txn: &mut Txn) -> SqlResult<()> {
    match m.class {
        ExtMemberClass::Relation => {
            let Some(rel) = txn.catalog().relation_by_oid(m.oid) else { return Ok(()) };
            if rel.schema() == target {
                return Ok(());
            }
            let kind = match &rel {
                Relation::Table(t) if t.matview.is_some() => ObjectType::MaterializedView,
                Relation::Table(_) => ObjectType::Table,
                Relation::View(_) => ObjectType::View,
                _ => ObjectType::Sequence,
            };
            let name = ir::ObjectName(vec![rel.schema().to_owned(), rel.name().to_owned()]);
            crate::ddl::set_schema(kind, &name, false, target, txn).map(|_| ())
        }
        ExtMemberClass::Function => {
            if let Some(f) = txn.catalog().function_by_oid(m.oid).cloned() {
                let mut moved = (*f).clone();
                moved.schema = target.to_owned();
                txn.catalog_mut().put_function(moved);
            }
            Ok(())
        }
        ExtMemberClass::Type => {
            let Some(t) = txn.catalog().type_by_oid(m.oid).cloned() else { return Ok(()) };
            let name = ir::ObjectName(vec![t.schema.clone(), t.name.clone()]);
            crate::ddl::set_schema(ObjectType::Type, &name, false, target, txn).map(|_| ())
        }
        ExtMemberClass::Schema => Ok(()),
    }
}

/// True when an unqualified reference would find objects of `schema`.
fn on_search_path(cat: &Catalog, schema: &str) -> bool {
    cat.search_path().iter().any(|e| matches!(e, pgmem_catalog::PathEntry::Schema(s) if s == schema))
}

fn qualified(cat: &Catalog, schema: &str, name: &str) -> String {
    if on_search_path(cat, schema) { name.to_owned() } else { format!("{schema}.{name}") }
}

/// ruleutils-style object description (`table t1`, `function f(integer,text)`).
fn describe(cat: &Catalog, m: &ExtMember) -> String {
    match m.class {
        ExtMemberClass::Relation => match cat.relation_by_oid(m.oid) {
            Some(Relation::Table(t)) if t.matview.is_some() => {
                format!("materialized view {}", crate::ddl::display_name(cat, &t.qualified()))
            }
            Some(r) => format!("{} {}", r.kind_name(), crate::ddl::display_name(cat, &QualName::new(r.schema(), r.name()))),
            None => String::new(),
        },
        ExtMemberClass::Function => cat.function_by_oid(m.oid).map(|f| describe_function(cat, f)).unwrap_or_default(),
        ExtMemberClass::Type => cat.type_by_oid(m.oid).map(|t| format!("type {}", qualified(cat, &t.schema, &t.name))).unwrap_or_default(),
        ExtMemberClass::Schema => cat.schema_by_oid(m.oid).map(|s| format!("schema {}", s.name)).unwrap_or_default(),
    }
}

fn describe_function(cat: &Catalog, f: &pgmem_catalog::FunctionDef) -> String {
    let types: Vec<String> = f.input_types().iter().map(pgmem_types::Type::name).collect();
    format!("function {}({})", qualified(cat, &f.schema, &f.name), types.join(","))
}

/// The object a member clause names: its class, OID and description.
fn resolve(cat: &Catalog, member: &ExtensionMember) -> SqlResult<ExtMember> {
    let make = |class, oid| ExtMember { ext: 0, class, oid };
    match member {
        ExtensionMember::Table(n) | ExtensionMember::View(n) | ExtensionMember::MaterializedView(n) | ExtensionMember::Sequence(n) => {
            let rel = cat.lookup_relation(n)?.ok_or_else(|| SqlError::undefined_table(&n.to_string()))?;
            let (ok, what) = match (member, &rel) {
                (ExtensionMember::Table(_), Relation::Table(t)) => (t.matview.is_none(), "a table"),
                (ExtensionMember::MaterializedView(_), Relation::Table(t)) => (t.matview.is_some(), "a materialized view"),
                (ExtensionMember::View(_), Relation::View(_)) => (true, "a view"),
                (ExtensionMember::Sequence(_), Relation::Sequence(_)) => (true, "a sequence"),
                (ExtensionMember::Table(_), _) => (false, "a table"),
                (ExtensionMember::View(_), _) => (false, "a view"),
                (ExtensionMember::MaterializedView(_), _) => (false, "a materialized view"),
                _ => (false, "a sequence"),
            };
            if !ok {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not {what}", n.base())));
            }
            Ok(make(ExtMemberClass::Relation, rel.oid()))
        }
        ExtensionMember::Type(n) | ExtensionMember::Domain(n) => {
            let t = cat
                .lookup_type(n)?
                .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", n.base())))?;
            if matches!(member, ExtensionMember::Domain(_)) && !matches!(t.kind, TypeDefKind::Domain { .. }) {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a domain", n.base())));
            }
            Ok(make(ExtMemberClass::Type, t.oid))
        }
        ExtensionMember::Schema(s) => {
            let schema = cat.schema(s).ok_or_else(|| pgmem_catalog::undefined_schema(s))?;
            Ok(make(ExtMemberClass::Schema, schema.oid))
        }
        ExtensionMember::Function { name, args, kind } => {
            let f = crate::functions::find_routine(cat, name, args.as_deref())?;
            let sig = crate::functions::signature(&f.name, &f.input_types());
            if *kind == ir::RoutineKind::Function && f.procedure {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("{sig} is not a function")));
            }
            if *kind == ir::RoutineKind::Procedure && !f.procedure {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("{sig} is not a procedure")));
            }
            Ok(make(ExtMemberClass::Function, f.oid))
        }
    }
}

fn alter_member(name: &str, ext: Oid, add: bool, member: &ExtensionMember, txn: &mut Txn) -> SqlResult<QueryResult> {
    let m = resolve(txn.catalog(), member)?;
    let desc = describe(txn.catalog(), &m);
    let owner = txn.catalog().extension_of(m.oid);
    if add {
        if let Some(other) = owner {
            let other = extension_name(txn.catalog(), other);
            return Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("{desc} is already a member of extension \"{other}\""),
            ));
        }
        txn.catalog_mut().add_extension_member(ext, m.class, m.oid);
    } else {
        if owner != Some(ext) {
            return Err(SqlError::new(code::OBJECT_NOT_IN_PREREQUISITE_STATE, format!("{desc} is not a member of extension \"{name}\"")));
        }
        txn.catalog_mut().remove_extension_member(m.oid);
    }
    Ok(done())
}

/// Fails like Postgres when a DROP names an extension member: the extension requires it.
pub(crate) fn check_member_drop(stmt: &ir::Statement, cat: &Catalog) -> SqlResult<()> {
    let found: Vec<ExtMember> = match stmt {
        ir::Statement::Drop(d) => d.names.iter().filter_map(|n| dropped_object(cat, d.object_type, n)).collect(),
        ir::Statement::DropFunction { items, .. } => items
            .iter()
            .filter_map(|(n, ts)| crate::functions::find_routine(cat, n, ts.as_deref()).ok())
            .map(|f| ExtMember { ext: 0, class: ExtMemberClass::Function, oid: f.oid })
            .collect(),
        _ => return Ok(()),
    };
    for m in found {
        if let Some(ext) = cat.extension_of(m.oid) {
            let ext = extension_name(cat, ext);
            return Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop {} because extension {ext} requires it", describe(cat, &m)),
            )
            .with_hint(format!("You can drop extension {ext} instead.")));
        }
    }
    Ok(())
}

/// What a statement drops, by the names it uses (`DropTarget`s of the names that resolve).
fn drop_targets(stmt: &ir::Statement, cat: &Catalog) -> Vec<DropTarget> {
    let object = |m: ExtMember| DropTarget::Object(m.class, m.oid);
    match stmt {
        ir::Statement::Drop(d) => d.names.iter().filter_map(|n| dropped_object(cat, d.object_type, n)).map(object).collect(),
        ir::Statement::DropFunction { items, .. } => items
            .iter()
            .filter_map(|(n, ts)| crate::functions::find_routine(cat, n, ts.as_deref()).ok())
            .map(|f| DropTarget::Object(ExtMemberClass::Function, f.oid))
            .collect(),
        ir::Statement::DropExtension { names, .. } => {
            names.iter().filter_map(|n| cat.extension(n)).map(|e| DropTarget::Extension(e.oid)).collect()
        }
        _ => Vec::new(),
    }
}

/// Removes from a DROP the names of objects that went with an extension.
fn forget_dropped(stmt: &mut ir::Statement, before: &Catalog, cat: &Catalog) {
    match stmt {
        ir::Statement::Drop(d) => {
            let kind = d.object_type;
            d.names.retain(|n| dropped_object(before, kind, n).is_none_or(|m| dropped_object(cat, kind, n) == Some(m)));
        }
        ir::Statement::DropFunction { items, .. } => {
            let found = |cat: &Catalog, n: &ir::ObjectName, ts: &Option<Vec<ir::TypeName>>| {
                crate::functions::find_routine(cat, n, ts.as_deref()).ok().map(|f| f.oid)
            };
            items.retain(|(n, ts)| found(before, n, ts).is_none_or(|oid| found(cat, n, ts) == Some(oid)));
        }
        ir::Statement::DropExtension { names, .. } => {
            names.retain(|n| before.extension(n).is_none() || cat.extension(n).is_some());
        }
        _ => {}
    }
}

/// Drops the cascade reports after the first `from` notices.
fn forget_cascades(notices: &mut Vec<Notice>, from: usize) {
    let mut i = 0;
    notices.retain(|n| {
        i += 1;
        i <= from || !n.message.starts_with("drop cascades to ")
    });
}

/// `ALTER TABLE ... DROP COLUMN` before the column goes: as [`drop_through_extensions`]. Returns
/// the notice that reports the whole cascade.
pub(crate) fn drop_column_extensions(
    table: &QualName,
    action: &ir::AlterTableAction,
    only: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Option<Notice>> {
    let ir::AlterTableAction::DropColumn { name, cascade, .. } = action else { return Ok(None) };
    let cat = txn.catalog();
    let Some((t, slot)) = cat.table_q(table).and_then(|t| Some((t, t.column_index(name)?))) else { return Ok(None) };
    // The children's columns go in the same deletion, before the parent's.
    let mut columns = if only { Vec::new() } else { crate::inherit::child_columns_dropped(cat, t.oid, name) };
    columns.push((t.oid, slot));
    let targets: Vec<DropTarget> = columns.into_iter().map(|(rel, slot)| DropTarget::Column(rel, slot)).collect();
    drop_reached(&targets, *cascade, txn, env, state)
}

/// Replaces the cascade reports made since `marks` (of `notices` and the statement's) by `notice`.
pub(crate) fn report_cascade(notice: Notice, notices: &mut Vec<Notice>, state: &StatementState, marks: (usize, usize)) {
    forget_cascades(notices, marks.0);
    forget_cascades(&mut state.notices.borrow_mut(), marks.1);
    notices.push(notice);
}

/// Runs a DROP. When what it drops takes a member of an extension along, the whole extension
/// goes too: refused without CASCADE, else dropped first. `None` when no extension is reached.
pub(crate) fn drop_through_extensions(
    stmt: &ir::Statement,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Option<QueryResult>> {
    let cascade = match stmt {
        ir::Statement::Drop(d) => d.cascade,
        ir::Statement::DropFunction { cascade, .. } | ir::Statement::DropExtension { cascade, .. } => *cascade,
        _ => return Ok(None),
    };
    let targets = drop_targets(stmt, txn.catalog());
    let before = txn.catalog().clone();
    let Some(notice) = drop_reached(&targets, cascade, txn, env, state)? else { return Ok(None) };
    let mut rest = stmt.clone();
    forget_dropped(&mut rest, &before, txn.catalog());
    let snapshot = txn.catalog().clone();
    let mark = state.notices.borrow().len();
    let mut result = crate::ddl::execute_ddl(&rest, txn, &Binder::new(&snapshot, &[]), env, state)?;
    // One notice reports all that went, after those about names that do not exist.
    report_cascade(notice, &mut result.notices, state, (0, mark));
    Ok(Some(result))
}

/// Drops the extensions that dropping `targets` reaches; returns the notice that reports
/// everything the statement takes along, or `None` when it reaches no extension.
fn drop_reached(
    targets: &[DropTarget],
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Option<Notice>> {
    let cat = txn.catalog();
    let holds_extension = |t: &DropTarget| match t {
        DropTarget::Object(ExtMemberClass::Schema, oid) => {
            cat.schema_by_oid(*oid).is_some_and(|s| cat.extensions().any(|e| e.schema == s.name))
        }
        _ => false,
    };
    if targets.is_empty() || (cat.extension_members().is_empty() && !targets.iter().any(holds_extension)) {
        return Ok(None);
    }
    let Some(plan) = crate::catalog_views::dropwalk::extensions_reached(cat, env, targets) else { return Ok(None) };
    if !cascade {
        let lines: Vec<String> = plan.dependents.iter().map(|(what, on)| format!("{what} depends on {on}")).collect();
        let message = match &plan.target {
            Some(t) => format!("cannot drop {t} because other objects depend on it"),
            None => "cannot drop desired object(s) because other objects depend on them".to_owned(),
        };
        return Err(SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, message)
            .with_detail(lines.join("\n"))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too."));
    }
    let reported = state.notices.borrow().len();
    for name in &plan.extensions {
        if txn.catalog().extension(name).is_some() {
            crate::extensions::drop_extension(std::slice::from_ref(name), false, true, txn, env, state)?;
        }
    }
    state.notices.borrow_mut().truncate(reported);
    let members: Vec<String> = plan.dependents.into_iter().map(|(what, _)| what).collect();
    Ok(Some(crate::ddl::cascade_notice(&members)))
}

/// The object `DROP <kind> name` would remove, when it is of that kind.
fn dropped_object(cat: &Catalog, kind: ObjectType, name: &ir::ObjectName) -> Option<ExtMember> {
    let member = |class, oid| Some(ExtMember { ext: 0, class, oid });
    match kind {
        ObjectType::Table | ObjectType::View | ObjectType::MaterializedView | ObjectType::Sequence => {
            let rel = cat.find_relation(name).ok()??;
            let matches_kind = match (&kind, &rel) {
                (ObjectType::Table, Relation::Table(t)) => t.matview.is_none(),
                (ObjectType::MaterializedView, Relation::Table(t)) => t.matview.is_some(),
                (ObjectType::View, Relation::View(_)) | (ObjectType::Sequence, Relation::Sequence(_)) => true,
                _ => false,
            };
            matches_kind.then(|| ExtMember { ext: 0, class: ExtMemberClass::Relation, oid: rel.oid() })
        }
        ObjectType::Type | ObjectType::Domain => {
            let t = cat.lookup_type(name).ok()??;
            member(ExtMemberClass::Type, t.oid)
        }
        ObjectType::Schema => member(ExtMemberClass::Schema, cat.schema(name.base())?.oid),
        _ => None,
    }
}

/// `DROP EXTENSION ... CASCADE`: drops what uses the extension `name` (see
/// `dropwalk::extension_users`). Its `members` are left to [`drop_members`].
pub(crate) fn drop_users(
    users: &ExtensionUsers,
    name: &str,
    members: &[ExtMember],
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let mut sequences = Vec::new();
    for &(oid, column) in &users.relations {
        if members.iter().any(|m| m.oid == oid) {
            continue;
        }
        let relation = ExtMember { ext: 0, class: ExtMemberClass::Relation, oid };
        match (txn.catalog().relation_by_oid(oid), column) {
            (Some(Relation::Table(t)), Some(slot)) => {
                let Some(c) = t.columns.get(slot).filter(|c| !c.dropped) else { continue };
                let action = ir::AlterTableAction::DropColumn { name: c.name.clone(), if_exists: true, cascade: true };
                crate::ddl::alter_table_action(txn, &t.qualified(), &action, true, env, state)?;
            }
            (Some(Relation::Table(_) | Relation::View(_)), None) => drop_member(&relation, true, txn, env, state)?,
            (Some(Relation::Sequence(_)), _) => sequences.push(relation),
            // An index goes with its column or table, or below.
            _ => {}
        }
    }
    // Those still there were owned by a dropped column.
    for s in sequences {
        drop_member(&s, true, txn, env, state)?;
    }
    // A type goes with the columns that use it: a domain whose default calls a member function,
    // a type over a member. A multirange type goes with its range type.
    let types: Vec<Oid> = txn
        .catalog()
        .types()
        .filter(|t| users.types.contains(&t.oid) && !matches!(t.kind, TypeDefKind::Multirange { .. }))
        .map(|t| t.oid)
        .filter(|o| members.iter().all(|m| m.oid != *o))
        .collect();
    crate::typeddl::drop_together(txn, types, &mut Vec::new(), env, state)?;
    drop_callers(users, name, members, txn);
    Ok(())
}

/// Removes the defaults, constraints, indexes, triggers, policies, statistics objects and
/// functions among `users` that are still there:
/// their expressions call a function that goes. Inherited and partition copies are users
/// themselves, so each is removed on its own.
fn drop_callers(users: &ExtensionUsers, extension: &str, members: &[ExtMember], txn: &mut Txn) {
    for oid in &users.triggers {
        crate::triggers::drop_with_clones(txn, *oid);
    }
    let cat = txn.catalog_mut();
    for oid in &users.policies {
        cat.drop_policy(*oid);
    }
    for oid in &users.statistics {
        cat.drop_statistics(*oid);
    }
    let tables: Vec<_> = cat.tables().cloned().collect();
    for t in tables {
        let defaults = || users.defaults.iter().filter(|(table, _)| *table == t.oid).map(|(_, slot)| *slot);
        let constraints: Vec<Oid> = t.constraints.iter().map(|c| c.oid).filter(|o| users.constraints.contains(o)).collect();
        let indexes: Vec<Oid> = t.indexes.iter().map(|i| i.oid).filter(|o| users.relations.contains(&(*o, None))).collect();
        if defaults().next().is_none() && constraints.is_empty() && indexes.is_empty() {
            continue;
        }
        let mut def = (*t).clone();
        for slot in defaults() {
            if let Some(c) = def.columns.get_mut(slot) {
                c.default = None;
            }
        }
        def.constraints.retain(|c| !constraints.contains(&c.oid));
        def.indexes.retain(|i| !indexes.contains(&i.oid));
        cat.replace_table(&t.qualified(), def);
        for oid in constraints {
            cat.set_constraint_inheritance(oid, pgmem_catalog::Inherited::default());
            cat.drop_comments(oid);
        }
        for oid in indexes {
            cat.forget_index(oid);
            cat.drop_comments(oid);
        }
    }
    let domains: Vec<_> = cat.types().cloned().collect();
    for d in domains {
        let mut def = (*d).clone();
        let TypeDefKind::Domain { checks, .. } = &mut def.kind else { continue };
        let gone: Vec<Oid> = checks.iter().map(|c| c.oid).filter(|o| users.constraints.contains(o)).collect();
        if gone.is_empty() {
            continue;
        }
        checks.retain(|c| !gone.contains(&c.oid));
        cat.replace_type(&QualName::new(&d.schema, &d.name), def);
        for oid in gone {
            cat.drop_comments(oid);
        }
    }
    // A range type's constructors go with the type, and functions marked DEPENDS ON EXTENSION
    // with the extension.
    let functions: Vec<Oid> = cat
        .functions()
        .filter(|f| users.functions.contains(&f.oid) && !f.extensions.iter().any(|e| e == extension))
        .map(|f| f.oid)
        .filter(|o| cat.range_constructor(*o).is_none() && members.iter().all(|m| m.oid != *o))
        .collect();
    for oid in functions {
        cat.drop_comments(oid);
        cat.drop_function(oid);
    }
}

/// DROP EXTENSION removes the extension's member objects with it.
pub(crate) fn drop_members(
    members: Vec<ExtMember>,
    cascade: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    // Views before tables, then sequences, routines, types and schemas.
    let order = |m: &ExtMember| -> u8 {
        match (m.class, txn.catalog().relation_by_oid(m.oid)) {
            (ExtMemberClass::Relation, Some(Relation::View(_))) => 0,
            (ExtMemberClass::Relation, Some(Relation::Table(t))) if t.matview.is_some() => 0,
            (ExtMemberClass::Relation, Some(Relation::Table(_))) => 1,
            (ExtMemberClass::Relation, _) => 2,
            (ExtMemberClass::Function, _) => 3,
            (ExtMemberClass::Type, _) => 4,
            (ExtMemberClass::Schema, _) => 5,
        }
    };
    let mut members: Vec<(u8, ExtMember)> = members.into_iter().map(|m| (order(&m), m)).collect();
    members.sort_by_key(|(r, _)| *r);
    for (_, m) in members {
        drop_member(&m, cascade, txn, env, state)?;
    }
    Ok(())
}

fn drop_member(m: &ExtMember, cascade: bool, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let cat = txn.catalog();
    let (object_type, name) = match m.class {
        ExtMemberClass::Relation => {
            let Some(rel) = cat.relation_by_oid(m.oid) else { return Ok(()) };
            let kind = match &rel {
                Relation::Table(t) if t.matview.is_some() => ObjectType::MaterializedView,
                Relation::Table(_) => ObjectType::Table,
                Relation::View(_) => ObjectType::View,
                _ => ObjectType::Sequence,
            };
            (kind, ir::ObjectName(vec![rel.schema().to_owned(), rel.name().to_owned()]))
        }
        ExtMemberClass::Function => {
            // What the dependency walk does not find: range types over the function, and defaults
            // that reach it through the search path.
            if cascade && let Some(f) = cat.function_by_oid(m.oid).cloned() {
                let deps = crate::functions::FunctionDependents::of(cat, &f);
                deps.drop(txn, &mut Vec::new(), env, state)?;
            }
            txn.catalog_mut().drop_comments(m.oid);
            txn.catalog_mut().drop_function(m.oid);
            return Ok(());
        }
        ExtMemberClass::Type => {
            let Some(t) = cat.type_by_oid(m.oid) else { return Ok(()) };
            (ObjectType::Type, ir::ObjectName(vec![t.schema.clone(), t.name.clone()]))
        }
        ExtMemberClass::Schema => {
            let Some(s) = cat.schema_by_oid(m.oid) else { return Ok(()) };
            (ObjectType::Schema, ir::ObjectName(vec![s.name.clone()]))
        }
    };
    let snapshot = txn.catalog().clone();
    let binder = Binder::new(&snapshot, &[]);
    let stmt = ir::Statement::Drop(Box::new(ir::Drop { object_type, names: vec![name], if_exists: true, cascade, concurrently: false }));
    crate::ddl::execute_ddl(&stmt, txn, &binder, env, state).map(|_| ())
}
