//! DDL execution against the transaction's catalog.

use crate::bind::ddl::{AlterOutcome, CreateTablePlan, Validation};
use crate::bind::{self, Binder, Clause, Ctx, Level, Scope};
use crate::cast::cast_value_ctx;
use crate::catalog_views::Dependent;
use crate::eval::{EvalCtx, StatementState, eval, eval_pred};
use crate::row_checks::RowChecks;
use crate::rowtype_deps::FieldChange;
use crate::scan_counts::{count_lookups, count_table_scan, stored_anew};
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, ColumnDef, ConstraintKind, IndexDef, Oid, QualName, Relation, SchemaDef, TableDef};
use pgmem_ir::{self as ir, ObjectType, Statement};
use pgmem_storage::Txn;
use pgmem_types::{GroupKey, SqlError, SqlResult, Type, Value, code, text};
use std::sync::Arc;

/// `pg_type`'s OID, the `classoid` of comments on types.
const TYPE_CLASS_OID: u32 = 1247;

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

pub(crate) fn notice(t: &str, code: &'static str, msg: String) -> QueryResult {
    QueryResult { tag: t.to_owned(), notices: vec![Notice { severity: "NOTICE", code, message: msg }], ..Default::default() }
}

/// The `pg_description` key a `COMMENT ON` refers to, or None for object kinds pgmem keeps no
/// catalog entry for.
fn comment_target(
    catalog: &pgmem_catalog::Catalog,
    target: &ir::CommentTarget,
    name: &ir::ObjectName,
) -> SqlResult<Option<(u32, u32, i32)>> {
    use crate::catalog_views::{CLASS_CLASS_OID, NAMESPACE_CLASS_OID};
    use ir::CommentTarget as T;
    let relation = |n: &ir::ObjectName| -> SqlResult<Relation> {
        catalog.lookup_relation(n)?.ok_or_else(|| SqlError::undefined_table(&n.to_string()))
    };
    let not_a = |r: &Relation, what: &str| SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not {what}", r.name()));
    Ok(Some(match target {
        T::Table | T::View | T::MaterializedView | T::Sequence | T::Index => {
            let what = match target {
                T::Table => "a table",
                T::View => "a view",
                T::MaterializedView => "a materialized view",
                T::Sequence => "a sequence",
                _ => "an index",
            };
            // A composite type is a relation of kind `c`: none of these.
            if catalog.lookup_relation(name)?.is_none()
                && let Some(t) = catalog.find_composite_relation(name)?
            {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not {what}", t.name)));
            }
            let r = relation(name)?;
            let ok = match (target, &r) {
                (T::Table, Relation::Table(t)) => t.matview.is_none(),
                (T::MaterializedView, Relation::Table(t)) => t.matview.is_some(),
                (T::View, Relation::View(_)) | (T::Sequence, Relation::Sequence(_)) | (T::Index, Relation::Index { .. }) => true,
                _ => false,
            };
            if !ok {
                return Err(not_a(&r, what));
            }
            (CLASS_CLASS_OID, r.oid(), 0)
        }
        T::Column => {
            let (table, column) = match name.0.split_last() {
                Some((c, t)) if !t.is_empty() => (ir::ObjectName(t.to_vec()), c.clone()),
                _ => return Err(SqlError::syntax("column name must be qualified")),
            };
            if catalog.lookup_relation(&table)?.is_none()
                && let Some(t) = catalog.find_composite_relation(&table)?
                && let pgmem_catalog::TypeDefKind::Composite { relid, .. } = &t.kind
            {
                let attnum = t
                    .kind
                    .attnum(&column)
                    .ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", t.name)))?;
                return Ok(Some((CLASS_CLASS_OID, *relid, attnum)));
            }
            let r = relation(&table)?;
            let attnum = match &r {
                Relation::Table(t) => t.column_index(&column).map(|i| i + 1),
                Relation::View(v) => v.columns.iter().position(|c| *c == column).map(|i| i + 1),
                _ => None,
            }
            .ok_or_else(|| SqlError::undefined_column(&format!("\"{column}\" of relation \"{}\"", r.name())))?;
            (CLASS_CLASS_OID, r.oid(), i32::try_from(attnum).unwrap_or(i32::MAX))
        }
        T::Schema => {
            let oid = catalog.namespace_oid(name.base()).ok_or_else(|| pgmem_catalog::undefined_schema(name.base()))?;
            (NAMESPACE_CLASS_OID, oid, 0)
        }
        T::Type | T::Domain => {
            let base = name.base();
            let ty = catalog
                .lookup_type(name)?
                .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{base}\" does not exist")))?;
            if *target == T::Domain && !matches!(ty.kind, pgmem_catalog::TypeDefKind::Domain { .. }) {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a domain")));
            }
            (TYPE_CLASS_OID, ty.oid, 0)
        }
        T::Aggregate(args) => {
            let f = crate::functions::find_aggregate(catalog, name, args)?;
            (crate::catalog_views::PROC_CLASS_OID, f.oid, 0)
        }
        T::Function(args) => {
            let f = crate::functions::find_routine(catalog, name, args.as_deref())?;
            (crate::catalog_views::PROC_CLASS_OID, f.oid, 0)
        }
        T::Constraint(table) => {
            let t = catalog.lookup_table(table)?;
            let base = name.base();
            let own = t.constraints.iter().find(|c| c.name == base).map(|c| c.oid);
            // A constraint trigger's constraint keeps its name when the trigger is renamed.
            let of_trigger =
                || catalog.triggers().find(|g| g.table == t.oid && g.constraint != 0 && g.constraint_name == base).map(|g| g.constraint);
            let oid = own.or_else(of_trigger).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("constraint \"{base}\" for table \"{}\" does not exist", t.name))
            })?;
            (crate::catalog_views::CONSTRAINT_CLASS_OID, oid, 0)
        }
        T::DomainConstraint(domain) => {
            let Some(ty) = catalog.lookup_type(domain)? else {
                // A table's or view's row type is a type that is not a domain.
                return Err(if catalog.lookup_relation(domain)?.is_some() {
                    SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a domain", domain.base()))
                } else {
                    SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", domain.base()))
                });
            };
            if !matches!(ty.kind, pgmem_catalog::TypeDefKind::Domain { .. }) {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a domain", ty.name)));
            }
            let base = name.base();
            let c = crate::catalog_views::domain_constraints(catalog, &ty).into_iter().find(|c| c.name == base).ok_or_else(|| {
                SqlError::new(
                    code::UNDEFINED_OBJECT,
                    format!("constraint \"{base}\" for domain {} does not exist", pgmem_types::Type::Domain(ty.oid).name()),
                )
            })?;
            (crate::catalog_views::CONSTRAINT_CLASS_OID, c.oid, 0)
        }
        T::Trigger(table) => {
            let rel = catalog.lookup_relation(table)?.ok_or_else(|| SqlError::undefined_table(&table.to_string()))?;
            let base = name.base();
            let t = catalog.triggers().find(|t| t.table == rel.oid() && t.name == base).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("trigger \"{base}\" for table \"{}\" does not exist", rel.name()))
            })?;
            (crate::catalog_views::TRIGGER_CLASS_OID, t.oid, 0)
        }
        T::Policy(table) => {
            let t = catalog.lookup_table(table)?;
            let base = name.base();
            let p = catalog.table_policies(t.oid).into_iter().find(|p| p.name == base).ok_or_else(|| {
                SqlError::new(code::UNDEFINED_OBJECT, format!("policy \"{base}\" for table \"{}\" does not exist", t.name))
            })?;
            (crate::rls::POLICY_CLASS_OID, p.oid, 0)
        }
        T::Rule(table) => (crate::catalog_views::REWRITE_CLASS_OID, crate::rules::lookup(catalog, name.base(), table)?, 0),
        T::Statistics => {
            let st = crate::statistics::lookup(catalog, name)?.ok_or_else(|| crate::statistics::missing(name))?;
            (crate::statistics::STATISTIC_EXT_CLASS_OID, st.oid, 0)
        }
        T::Cast(source, target) => {
            let (s, _) = crate::bind::resolve_type_name(catalog, source)?;
            let (t, _) = crate::bind::resolve_type_name(catalog, target)?;
            let oid = match catalog.find_cast(&s, &t) {
                Some(c) => c.oid,
                None => crate::catalog_views::provided_cast_oid(s.oid(), t.oid())
                    .ok_or_else(|| crate::usercast::missing_cast(catalog, &s, &t))?,
            };
            (crate::usercast::CAST_CLASS_OID, oid, 0)
        }
        T::Collation => (crate::catalog_views::COLLATION_CLASS_OID, crate::collation::lookup(catalog, name)?, 0),
        T::EventTrigger => (crate::catalog_views::EVENT_TRIGGER_CLASS_OID, crate::event_triggers::lookup(catalog, name.base())?.oid, 0),
        T::Other => return Ok(None),
    }))
}

pub fn execute_ddl(stmt: &Statement, txn: &mut Txn, binder: &Binder, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let shared = crate::usertypes::calls_shared_function(&mut stmt.clone(), binder.catalog);
    let constants = crate::enum_labels::names_reg_objects(stmt, binder.catalog);
    let result = run_ddl(stmt, txn, binder, env, state)?;
    if constants {
        crate::enum_labels::store_definition_constants(binder.catalog, txn)?;
    }
    if shared {
        crate::usertypes::qualify_shared_functions(txn);
    }
    Ok(result)
}

fn run_ddl(stmt: &Statement, txn: &mut Txn, binder: &Binder, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let mut canonical = stmt.clone();
    if let Statement::CreateTable(ct) = &mut canonical {
        bind::own_type::canonicalize(ct, binder.catalog);
    }
    crate::usertypes::canonicalize_type_names(&mut canonical, binder.catalog);
    crate::usertypes::qualify_stored_functions(&mut canonical, binder.catalog);
    let stmt = &canonical;
    binder.set_ddl_role(env);
    crate::ext_alter::check_member_drop(stmt, txn.catalog())?;
    match stmt {
        Statement::Comment { target, name, text } => {
            if let Some((classoid, objoid, subid)) = comment_target(txn.catalog(), target, name)? {
                // An empty comment removes it, as in Postgres.
                let text = text.clone().filter(|t| !t.is_empty());
                txn.catalog_mut().set_comment(classoid, objoid, subid, text);
            }
            Ok(tag("COMMENT"))
        }
        Statement::CreateTable(ct) if ct.as_query.is_some() => crate::ddl_views::create_table_as(ct, txn, binder, env, state),
        Statement::CreateTable(ct) if ct.options.partition_of.is_some() => crate::partition::create_partition(ct, txn, binder, env, state),
        Statement::CreateTable(ct) => {
            let Some(CreateTablePlan { mut table, mut sequences, comments, statistics, inherit }) =
                bind::bind_create_table(binder, ct, state, true)?
            else {
                let name = ct.name.base();
                return Ok(notice("CREATE TABLE", code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists, skipping")));
            };
            let cat = txn.catalog_mut();
            sequences.iter_mut().for_each(|seq| seq.oid = cat.alloc_oid());
            bind::ddl::own_sequences(cat, &mut table, &sequences);
            for seq in sequences {
                cat.create_sequence(seq)?;
            }
            assign_oids(cat, &mut table);
            let oid = table.oid;
            for (column, text) in comments {
                if let Some(i) = table.column_index(&column) {
                    cat.set_comment(crate::catalog_views::CLASS_CLASS_OID, oid, i32::try_from(i + 1).unwrap_or(i32::MAX), Some(text));
                }
            }
            let key = ct.options.partition_by.as_ref().map(|p| crate::partition::bind_key(binder, &table, p)).transpose()?;
            if let Some(k) = &key {
                crate::partition::check_unique_keys(&table, k)?;
            }
            let cat = txn.catalog_mut();
            cat.create_table(table)?;
            cat.set_partition_key(oid, key);
            crate::inherit::apply_plan(cat, oid, inherit);
            for (def, comment) in &statistics {
                crate::statistics::clone_onto(def, comment.as_deref(), oid, txn, binder, env)?;
            }
            crate::scan_counts::created(txn, oid);
            Ok(QueryResult { tag: "CREATE TABLE".into(), ..Default::default() })
        }
        Statement::CreateView(cv) if cv.materialized => crate::ddl_views::create_matview(cv, txn, binder, env, state),
        Statement::CreateView(cv) => crate::ddl_views::create_view(cv, txn, binder, env, state),
        Statement::RefreshMatview { name, concurrently, with_data } => {
            crate::ddl_views::refresh_matview(name, *concurrently, *with_data, txn, env, state)
        }
        Statement::RenameIndex { name, new_name, if_exists } => rename_index(name, new_name, *if_exists, txn),
        Statement::AlterRelOptions { object, name, if_exists, reset, options } => {
            crate::reloptions::alter_relation(*object, name, *if_exists, *reset, options, txn)
        }
        Statement::CreateExtension { name, if_not_exists, schema, version } => {
            crate::extensions::create_extension(name, *if_not_exists, schema.as_deref(), version.as_deref(), txn)
        }
        Statement::DropExtension { names, if_exists, cascade } => {
            crate::extensions::drop_extension(names, *if_exists, *cascade, txn, env, state)
        }
        Statement::AlterExtension { name, action } => crate::ext_alter::alter_extension(name, action, txn),
        Statement::CreateRole { name, options, if_not_exists } => crate::roles::create_role(name, options, *if_not_exists, txn, env),
        Statement::AlterRole { name, action } => crate::roles::alter_role(name, action, txn, env),
        Statement::AlterRoleConfig { role, database, action, is_database } => {
            crate::roles::alter_role_config(role.as_deref(), database.as_deref(), action, *is_database, txn, env)
        }
        Statement::DropRole { names, if_exists } => crate::roles::drop_role(names, *if_exists, txn, env),
        Statement::Grant(g) => crate::roles::grant(g, txn, env),
        Statement::GrantRole { roles, members, admin, revoke } => crate::roles::grant_role(roles, members, *admin, *revoke, txn, env),
        Statement::AlterDefaultPrivileges { roles, schemas, kind, grant } => {
            crate::roles::alter_default_privileges(roles, schemas, *kind, grant, txn, env)
        }
        Statement::DropOwned { roles, cascade } => crate::roles::drop_owned(roles, *cascade, txn, env, state),
        Statement::ReassignOwned { roles, to } => crate::roles::reassign_owned(roles, to, txn, env),
        Statement::AlterOwner { object, name, owner } => crate::roles::alter_owner(*object, name, owner, txn, env),
        Statement::CreateFunction(cf) => crate::functions::create_function(cf, txn, env),
        Statement::CreateAggregate(ca) => crate::aggregates::create_aggregate(ca, txn, env),
        Statement::AlterFunction { name, types, kind, actions } => {
            crate::functions::alter_function(name, types.as_deref(), *kind, actions, txn, env)
        }
        Statement::DropFunction { items, if_exists, cascade, kind } => {
            crate::functions::drop_function(items, *if_exists, *cascade, *kind, txn, env, state)
        }
        Statement::Do { language, body } => crate::functions::do_block(language, body, txn, env, state),
        Statement::CreateStatistics(cs) => crate::statistics::create_statistics(cs, txn, binder, env),
        Statement::AlterStatistics { name, if_exists, action } => crate::statistics::alter_statistics(name, *if_exists, action, txn, env),
        Statement::DropStatistics { names, if_exists, .. } => crate::statistics::drop_statistics(names, *if_exists, txn),
        Statement::CreateCast(cc) => crate::usercast::create_cast(cc, txn, env),
        Statement::DropCast { source, target, if_exists, .. } => crate::usercast::drop_cast(source, target, *if_exists, txn),
        Statement::CreateCollation(cc) => crate::collation::create_collation(cc, txn, env),
        Statement::AlterCollation { name, action } => crate::collation::alter_collation(name, action, txn, env),
        Statement::DropCollation { names, if_exists, cascade } => {
            crate::collation::drop_collations(names, *if_exists, *cascade, txn, env, state)
        }
        Statement::CreateEventTrigger(ct) => crate::event_triggers::create_event_trigger(ct, txn, env),
        Statement::AlterEventTrigger { name, action } => crate::event_triggers::alter_event_trigger(name, action, txn, env),
        Statement::DropEventTrigger { names, if_exists } => crate::event_triggers::drop_event_triggers(names, *if_exists, txn),
        Statement::CreateRule(cr) => crate::rules::create_rule(cr, txn),
        Statement::RenameRule { name, table, new_name } => crate::rules::rename_rule(name, table, new_name, txn),
        Statement::DropRule { name, table, if_exists } => crate::rules::drop_rule(name, table, *if_exists, txn),
        Statement::CreateTrigger(ct) => crate::triggers::create_trigger(ct, txn),
        Statement::RenameTrigger { name, table, new_name } => crate::triggers::rename_trigger(name, table, new_name, txn),
        Statement::DropTrigger { name, table, if_exists, .. } => crate::triggers::drop_trigger(name, table, *if_exists, txn),
        Statement::CreatePolicy(p) => crate::rls::create_policy(p, txn, env),
        Statement::AlterPolicy(p) => crate::rls::alter_policy(p, txn, env),
        Statement::DropPolicy { name, table, if_exists } => crate::rls::drop_policy(name, table, *if_exists, txn, env),
        Statement::AlterSequence { name, if_exists, options, rename_to } => {
            crate::ddl_sequences::alter_sequence(name, *if_exists, options, rename_to.as_deref(), txn)
        }
        Statement::RenameView { name, new_name, materialized, if_exists } => {
            crate::ddl_views::rename_view(name, new_name, *materialized, *if_exists, txn)
        }
        Statement::CreateSequence(cs) => {
            let Some(mut seq) = bind::bind_create_sequence(binder, cs)? else {
                let name = cs.name.base();
                return Ok(notice("CREATE SEQUENCE", code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists, skipping")));
            };
            let cat = txn.catalog_mut();
            seq.oid = cat.alloc_oid();
            cat.create_sequence(seq)?;
            Ok(tag("CREATE SEQUENCE"))
        }
        Statement::CreateIndex(ci) => crate::partition_index::create_index(ci, txn, binder, env, state),
        Statement::Reindex(r) => crate::reindex::reindex(r, txn, env, state),
        Statement::AttachIndexPartition { index, partition } => crate::partition_index::attach_index(index, partition, txn),
        Statement::AlterTable(at) => crate::alter_table::alter_table(at, txn, env, state),
        Statement::Cluster { table, index } => crate::cluster::cluster(table, index.as_deref(), txn, env),
        Statement::CreateType(ct) => crate::typeddl::create_type(ct, txn, binder),
        Statement::CreateDomain(cd) => crate::typeddl::create_domain(cd, txn, binder),
        Statement::AlterType(at) => crate::typeddl::alter_type(at, txn, binder, env, state),
        Statement::AlterDomain(ad) => crate::typeddl::alter_domain(ad, txn, binder, env, state),
        Statement::Drop(d) if matches!(d.object_type, ObjectType::Type | ObjectType::Domain) => {
            crate::typeddl::drop_types(d, txn, env, state)
        }
        Statement::Drop(d) => drop_objects(d, txn, env, state),
        Statement::Truncate(t) => truncate(t, txn, env, state),
        Statement::SetSchema { object_type, name, if_exists, schema } => set_schema(*object_type, name, *if_exists, schema, txn),
        other => Err(SqlError::feature_not_supported(format!("statement {other:?} is not supported by pgmem"))),
    }
}

/// Applies `action`, the drop of a column or constraint of `table` (and its children) that a
/// CASCADE reached. An earlier drop of the same CASCADE may have taken it, here or in a partition:
/// that is skipped without a NOTICE.
pub(crate) fn drop_dependent(
    txn: &mut Txn,
    table: &QualName,
    action: &ir::AlterTableAction,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let outer = state.quiet_skips.replace(true);
    let result = alter_table_action(txn, table, action, true, env, state);
    state.quiet_skips.set(outer);
    result.map(drop)
}

/// Applies one ALTER TABLE action to table `current`; returns the table's name afterwards.
pub(crate) fn alter_table_action(
    txn: &mut Txn,
    current: &QualName,
    action: &ir::AlterTableAction,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QualName> {
    let table = txn.catalog().table_q(current).cloned().ok_or_else(|| SqlError::undefined_table(&current.name))?;
    match action {
        ir::AlterTableAction::AttachPartition { partition, bound } => {
            crate::partition::attach(current, partition, bound, txn, env, state)?;
            return Ok(current.clone());
        }
        ir::AlterTableAction::DetachPartition { partition } => {
            crate::partition::detach(current, partition, txn)?;
            return Ok(current.clone());
        }
        _ => {}
    }
    if crate::ddl_sequences::alter_identity(txn, &table, action, recurse, env, state)? {
        return Ok(current.clone());
    }
    if let ir::AlterTableAction::RelOptions { reset, options } = action {
        crate::reloptions::alter_table(txn, &table, *reset, options)?;
        return Ok(current.clone());
    }
    if crate::ddl_attrs::apply(txn, current, &table, action, state)? {
        return Ok(current.clone());
    }
    if let ir::AlterTableAction::OwnerTo(owner) = action {
        crate::roles::set_owner(txn, env, table.oid, owner)?;
        return Ok(current.clone());
    }
    if crate::rls::alter_row_security(txn, env, &table, action)? {
        return Ok(current.clone());
    }
    if let ir::AlterTableAction::EnableTrigger { name, mode, .. } = action {
        crate::triggers::set_enabled(&table, name.as_deref(), *mode, recurse, txn)?;
        return Ok(current.clone());
    }
    if let ir::AlterTableAction::EnableRule { name, mode } = action {
        crate::rules::set_enabled(&table, name, *mode, txn)?;
        return Ok(current.clone());
    }
    // Generated columns reading a dropped column go with it. `column_drop` has refused the drop or
    // dropped the other dependents.
    if let ir::AlterTableAction::DropColumn { name, .. } = action {
        let users: Vec<String> = table
            .live_columns()
            .filter(|(_, c)| c.name != *name && c.generated.as_ref().is_some_and(|g| g.referenced_columns().iter().any(|r| r == name)))
            .map(|(_, c)| c.name.clone())
            .collect();
        for u in users {
            let drop = ir::AlterTableAction::DropColumn { name: u, if_exists: true, cascade: true };
            alter_table_action(txn, current, &drop, recurse, env, state)?;
        }
    }
    // Foreign keys use the unique index of a primary key or unique constraint.
    if let ir::AlterTableAction::DropConstraint { name, cascade, .. } = action {
        crate::fk_deps::drop_key_constraint(txn, &table, name, *cascade, &mut state.notices.borrow_mut())?;
    }
    let table = txn.catalog().table_q(current).cloned().ok_or_else(|| SqlError::undefined_table(&current.name))?;
    // ALTER COLUMN TYPE resolves the type and collation before checking dependents.
    let retype = matches!(action, ir::AlterTableAction::AlterType { .. });
    if !retype {
        crate::rowtype_deps::check_alter(txn.catalog(), &table, action)?;
        column_view_dependencies(txn, &table, action)?;
    }
    match action {
        ir::AlterTableAction::DropColumn { name, .. } => {
            if let Some(slot) = table.column_index(name) {
                crate::statistics::drop_for_column(txn, &table, slot, name);
            }
        }
        ir::AlterTableAction::RenameColumn { old, new } if table.column_index(old).is_some() => {
            crate::statistics::rename_column(txn, &table, old, new);
        }
        _ => {}
    }
    let snapshot = txn.catalog().clone();
    let b = Binder::new(&snapshot, &[]);
    b.set_ddl_role(env);
    match bind::bind_alter_table(&b, &table, action, state)? {
        AlterOutcome::Nothing => {
            // Skipped here, but PostgreSQL still visits the partitions.
            if matches!(action, ir::AlterTableAction::DropExpression { .. }) {
                alter_partitions(txn, &table, table.oid, action, recurse, env, state)?;
            }
            Ok(current.clone())
        }
        AlterOutcome::Replace { def, rename_from, mut sequences, validate } => {
            if retype {
                crate::rowtype_deps::check_alter(txn.catalog(), &table, action)?;
                column_view_dependencies(txn, &table, action)?;
            }
            let mut def = *def;
            assign_oids(txn.catalog_mut(), &mut def);
            sequences.iter_mut().for_each(|seq| seq.oid = txn.catalog_mut().alloc_oid());
            bind::ddl::own_sequences(txn.catalog(), &mut def, &sequences);
            for seq in sequences {
                txn.catalog_mut().create_sequence(seq)?;
            }
            if let ir::AlterTableAction::RenameColumn { old, new } = action {
                // `(value).column` of the row type, bound with the catalog as it was.
                crate::fielddeps::rename(txn, crate::catalog_views::rowtype_oid_of(table.oid), old, new);
                rename_column_refs(&mut def, txn.catalog_mut(), old, new);
                crate::rls::rename_column(txn.catalog_mut(), &table, old, new);
                crate::rules::rename_column(txn.catalog_mut(), table.oid, old, new);
                crate::triggers::rename_column(txn.catalog_mut(), table.oid, &table.name, old, new);
            }
            let checks = queue_checks(txn, &table, &mut def, validate, &snapshot, env, state)?;
            if let Some(old) = &rename_from {
                rename_table_refs(txn.catalog_mut(), old, &def.name);
                crate::rls::rename_relation(txn.catalog_mut(), def.oid, &def.name);
                crate::rules::rename_relation(txn.catalog_mut(), def.oid, &def.name);
            }
            let new_name = def.qualified();
            if let Some(key) = txn.catalog().partition_key(def.oid).cloned() {
                crate::partition::check_unique_keys(&def, &key)?;
            }
            let oid = def.oid;
            // Indexes the action took (DROP COLUMN, DROP CONSTRAINT) leave the partitioned-index
            // links too, after their partition copies are gone.
            let gone: Vec<pgmem_catalog::Oid> =
                table.indexes.iter().filter(|i| def.indexes.iter().all(|n| n.oid != i.oid)).map(|i| i.oid).collect();
            let change = match action {
                ir::AlterTableAction::AddColumn { .. } => {
                    def.live_columns().count().checked_sub(table.live_columns().count()).filter(|n| *n > 0).map(|_| FieldChange::Append)
                }
                ir::AlterTableAction::DropColumn { name, .. } => {
                    table.live_columns().position(|(_, c)| c.name == *name).map(FieldChange::Remove)
                }
                _ => None,
            };
            for (_, old) in table.live_columns() {
                if old.not_null
                    && let Some((slot, new)) = def.live_columns().find(|(_, c)| c.name == old.name)
                    && !new.not_null
                {
                    txn.catalog_mut().set_not_null_inheritance(oid, slot, pgmem_catalog::Inherited::default());
                }
            }
            let table_rename = rename_from.as_ref().map(|old| (old.clone(), def.name.clone()));
            txn.catalog_mut().replace_table(rename_from.as_ref().unwrap_or(current), def);
            crate::usertypes::qualify_shared_in_table(txn, oid);
            checks.finish(txn, env, state)?;
            if let Some((old, new_name)) = table_rename {
                crate::typeddl::rewrite_type_refs(txn, &old.schema, &old.name, &old.schema, &new_name);
            }
            if let ir::AlterTableAction::AlterType { column, .. } = action
                && let Some(t) = txn.catalog().table_by_oid(oid).cloned()
            {
                crate::ddl_sequences::retype_identity(txn, &t, column)?;
            }
            // Values of the table's row type stored elsewhere gain or lose the field.
            if let Some(change) = change {
                crate::rowtype_deps::rewrite_stored(txn, crate::catalog_views::rowtype_oid_of(oid), change)?;
            }
            alter_partitions(txn, &table, oid, action, recurse, env, state)?;
            for index in gone {
                txn.catalog_mut().forget_index(index);
            }
            Ok(new_name)
        }
    }
}

/// Applies an ALTER TABLE action done on table `oid` (`table` before it) to its partitions, and
/// links what they got to the parent's.
fn alter_partitions(
    txn: &mut Txn,
    table: &TableDef,
    oid: pgmem_catalog::Oid,
    action: &ir::AlterTableAction,
    recurse: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let updated = txn.catalog().table_by_oid(oid).cloned().ok_or_else(|| SqlError::internal("table vanished"))?;
    let new_indexes: Vec<pgmem_catalog::Oid> =
        updated.indexes.iter().filter(|i| table.indexes.iter().all(|o| o.oid != i.oid)).map(|i| i.oid).collect();
    crate::partition::primary_key_not_nulls(txn, table, &updated, action, recurse, env, state)?;
    // Most actions on a partitioned table apply to its partitions too; foreign keys
    // and key constraints even with ONLY.
    if recurse || crate::partition::recurses_only(table, action) {
        let partitions: Vec<(pgmem_catalog::Oid, QualName, Arc<TableDef>, Vec<pgmem_catalog::Oid>)> = txn
            .catalog()
            .partitions(oid)
            .into_iter()
            .map(|(t, _)| (t.oid, t.qualified(), Arc::clone(&t), t.indexes.iter().map(|i| i.oid).collect()))
            .collect();
        // From ADD CONSTRAINT, or an ADD COLUMN with REFERENCES.
        let is_new = |c: &&pgmem_catalog::Constraint| table.constraints.iter().all(|o| o.oid != c.oid);
        let new_fks: Vec<_> =
            updated.constraints.iter().filter(is_new).filter(|c| matches!(c.kind, ConstraintKind::ForeignKey { .. })).collect();
        let add_constraint = matches!(action, ir::AlterTableAction::AddConstraint(_));
        for (part, p, part_def, before) in partitions {
            if add_constraint && let [con] = new_fks[..] {
                crate::partition_fk::inherit(txn, &updated, con, part, con.validated, env, state)?;
                continue;
            }
            // An exclusion constraint (WITHOUT OVERLAPS keys too), copied as ATTACH PARTITION does.
            if add_constraint
                && updated.indexes.iter().any(|i| new_indexes.contains(&i.oid) && crate::partition_index::exclusion(&updated, i).is_some())
            {
                crate::partition_index::ensure_indexes(txn, oid, part, Some(&new_indexes), env, state)?;
                continue;
            }
            if add_constraint && crate::partition_index::adopt_new_index(txn.catalog_mut(), &updated, &new_indexes, part) {
                continue;
            }
            let Some(child_action) = crate::partition::recurses(txn.catalog_mut(), table, &part_def, action) else {
                continue;
            };
            alter_table_action(txn, &p, &child_action, true, env, state)?;
            for con in &new_fks {
                crate::partition_fk::inherit(txn, &updated, con, part, con.validated, env, state)?;
            }
            if let (ir::AlterTableAction::SetNotNull { column }, ir::AlterTableAction::SetNotNull { .. }) = (action, &child_action) {
                let name = txn.catalog().table_by_oid(oid).and_then(|t| {
                    let col = t.column(column)?;
                    Some(crate::inherit::not_null_name(t, col))
                });
                if let Some(name) = name {
                    crate::partition::adopt_inherited_not_null_name(txn, part, column, &name)?;
                }
            }
            crate::partition_index::link_new_indexes(txn.catalog_mut(), oid, &new_indexes, part, &before);
        }
        if let ir::AlterTableAction::AddColumn { column, .. } = action {
            crate::ddl_sequences::share_new_identity(txn, oid, &column.name);
        }
    }
    // A partitioned table's new index is valid once every partition has one: not with ONLY.
    if txn.catalog().is_partitioned(oid) {
        for index in new_indexes {
            crate::partition_index::revalidate(txn.catalog_mut(), index);
        }
    }
    Ok(())
}

/// ALTER INDEX [IF EXISTS] name RENAME TO new_name (a constraint's index renames the
/// constraint too).
fn rename_index(name: &ir::ObjectName, new_name: &str, if_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    let rel = txn.catalog().find_relation(name)?;
    let Some(Relation::Index { table, .. }) = rel else {
        return match rel {
            None if if_exists => Ok(notice("ALTER INDEX", "00000", format!("relation \"{}\" does not exist, skipping", name.base()))),
            None => Err(SqlError::undefined_table(&name.to_string())),
            Some(r) => Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not an index", r.name()))),
        };
    };
    if txn.catalog().relation(&table.schema, new_name).is_some() {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new_name}\" already exists")));
    }
    let old = name.base();
    let Some(t) = txn.catalog().table_q(&table).cloned() else { return Err(SqlError::undefined_table(&table.name)) };
    let mut def = (*t).clone();
    for i in def.indexes.iter_mut().filter(|i| i.name == old) {
        new_name.clone_into(&mut i.name);
    }
    for c in def.constraints.iter_mut().filter(|c| {
        c.name == old && matches!(c.kind, pgmem_catalog::ConstraintKind::PrimaryKey { .. } | pgmem_catalog::ConstraintKind::Unique { .. })
    }) {
        new_name.clone_into(&mut c.name);
    }
    txn.catalog_mut().replace_table(&table, def);
    Ok(tag("ALTER INDEX"))
}

/// Views reading a column block ALTER COLUMN TYPE. A dropped column's privileges go with it.
fn column_view_dependencies(txn: &mut Txn, table: &TableDef, action: &ir::AlterTableAction) -> SqlResult<()> {
    match action {
        ir::AlterTableAction::DropColumn { name, .. } if let Some(slot) = table.column_index(name) => {
            let column = pgmem_catalog::GrantObject::Column(table.oid, i16::try_from(slot + 1).unwrap_or(i16::MAX));
            txn.catalog_mut().drop_grants(|g| g.object == column);
            Ok(())
        }
        // `RememberAllDependentForRebuilding`: also when the type stays the same.
        ir::AlterTableAction::AlterType { column, .. }
            if let Some(g) = table
                .live_columns()
                .map(|(_, c)| c)
                .find(|c| c.name != *column && c.generated.as_ref().is_some_and(|g| g.referenced_columns().contains(column))) =>
        {
            Err(SqlError::feature_not_supported("cannot alter type of a column used by a generated column")
                .with_detail(format!("Column \"{column}\" is used by generated column \"{}\".", g.name)))
        }
        ir::AlterTableAction::AlterType { column, .. }
            if let Some(p) = crate::rls::column_dependents(txn.catalog(), table, column).first() =>
        {
            Err(SqlError::feature_not_supported("cannot alter type of a column used in a policy definition")
                .with_detail(format!("{} depends on column \"{column}\"", crate::rls::describe(txn.catalog(), p))))
        }
        ir::AlterTableAction::AlterType { column, .. } if let Some(slot) = table.column_index(column) => {
            match crate::deps::views_using_column(txn.catalog(), table.oid, slot).first() {
                Some(v) => Err(SqlError::feature_not_supported("cannot alter type of a column used by a view or rule")
                    .with_detail(format!("rule _RETURN on view {} depends on column \"{column}\"", v.name))),
                None => match crate::rules::column_dependents(txn.catalog(), table.oid, slot).first() {
                    Some(r) => Err(SqlError::feature_not_supported("cannot alter type of a column used by a view or rule")
                        .with_detail(format!("{} depends on column \"{column}\"", crate::rules::describe(txn.catalog(), r)))),
                    None => match crate::triggers::column_dependents(txn.catalog(), table, column).first() {
                        Some(t) => Err(SqlError::feature_not_supported("cannot alter type of a column used in a trigger definition")
                            .with_detail(format!("trigger {} on table {} depends on column \"{column}\"", t.name, table.name))),
                        None => crate::fielddeps::check_retyped(txn.catalog(), crate::catalog_views::rowtype_oid_of(table.oid), column),
                    },
                },
            }
        }
        _ => Ok(()),
    }
}

pub(crate) fn assign_oids(cat: &mut Catalog, table: &mut TableDef) {
    if table.oid == 0 {
        table.oid = cat.alloc_oid();
    }
    let foreign = |c: &pgmem_catalog::Constraint| matches!(c.kind, ConstraintKind::ForeignKey { .. });
    for c in table.constraints.iter_mut().filter(|c| c.oid == 0 && !foreign(c)) {
        c.oid = cat.alloc_oid();
    }
    for i in table.indexes.iter_mut().filter(|i| i.oid == 0) {
        i.oid = cat.alloc_oid();
    }
    // Foreign keys are created last.
    for c in table.constraints.iter_mut().filter(|c| c.oid == 0) {
        c.oid = cat.alloc_oid();
    }
    // A foreign key on a key of the same CREATE TABLE: the index had no OID until now.
    for c in 0..table.constraints.len() {
        if let ConstraintKind::ForeignKey { ref_columns, ref_index: 0, .. } = &table.constraints[c].kind {
            let index = table.fk_index(ref_columns, false).map_or(0, |i| i.oid);
            if let ConstraintKind::ForeignKey { ref_index, .. } = &mut table.constraints[c].kind {
                *ref_index = index;
            }
        }
    }
}

fn display(v: &Value) -> String {
    if v.is_null() { "null".into() } else { text::encode(v, &v.natural_type()).unwrap_or_default() }
}

/// The rows of `def` this transaction sees, for converting them.
fn padded_rows(txn: &Txn, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    padded(txn.scan(def.oid), def)
}

/// [`newest_rows`], read by a scan that counts in the statistics.
pub(crate) fn rows_to_check(txn: &Txn, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    count_table_scan(txn, def.oid);
    newest_rows(txn, def)
}

/// The rows of `def` a new constraint, index or partition bound must hold for ([`Txn::scan_to_check`]).
pub(crate) fn newest_rows(txn: &Txn, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    txn.scan_to_check(&[def.oid]).into_iter().flat_map(|rows| padded(rows, def)).collect()
}

fn padded(mut rows: Vec<(u64, Vec<Value>)>, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    rows.iter_mut().for_each(|(_, r)| crate::dml::pad(r, def));
    rows
}

/// What building `CREATE INDEX` does to the existing rows: computes every key, so an error in an
/// expression or predicate fails the statement, and a unique index fails on duplicates.
pub(crate) fn validate_index_build(txn: &Txn, def: &TableDef, index: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(idx) = def.indexes.iter().find(|i| i.name == index) else { return Ok(()) };
    if !idx.unique && idx.exprs.is_empty() && idx.predicate.is_none() {
        count_table_scan(txn, def.oid);
        return Ok(());
    }
    scan_index_keys(txn, def, index, idx.unique, env, state)
}

fn scan_index_keys(
    txn: &Txn,
    def: &TableDef,
    index: &str,
    enforce_unique: bool,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let mut catalog = txn.catalog().clone();
    let mut def = def.clone();
    // The row rules hold a check for unique indexes only: evaluate this one as one.
    if let Some(i) = def.indexes.iter_mut().find(|i| i.name == index) {
        i.unique = true;
        i.ready = true;
    }
    let def = &def;
    catalog.replace_table(&def.qualified(), def.clone());
    let b = Binder::new(&catalog, &[]);
    let rules = b.bind_row_rules(&Arc::new(def.clone()))?;
    let Some(u) = rules.uniques.iter().find(|u| u.name == index) else { return Ok(()) };
    let ctx = EvalCtx::new(txn, &[], env, state);
    let mut seen = std::collections::HashSet::new();
    // PostgreSQL sorts the keys once it has them all: a key that fails comes before a duplicate.
    let mut duplicate = None;
    for (_, row) in rows_to_check(txn, def) {
        if let Some(p) = &u.predicate
            && !eval_pred(p, &row, &ctx)?
        {
            continue;
        }
        let vals: Vec<Value> = if u.exprs.is_empty() {
            u.columns.iter().map(|c| row[*c].clone()).collect()
        } else {
            u.exprs.iter().map(|e| eval(e, &row, &ctx)).collect::<SqlResult<_>>()?
        };
        if !u.nulls_not_distinct && vals.iter().any(Value::is_null) {
            continue;
        }
        let key: Vec<GroupKey> = vals.iter().map(Value::group_key).collect();
        if enforce_unique && !seen.insert(key) && duplicate.is_none() {
            let cols: Vec<String> =
                if u.exprs.is_empty() { u.columns.iter().map(|c| def.columns[*c].name.clone()).collect() } else { u.labels.clone() };
            let keys: Vec<Option<usize>> = if u.exprs.is_empty() { u.columns.iter().map(|c| Some(*c)).collect() } else { vec![None] };
            let detail = crate::detail_privileges::key_visible(def.oid, keys)
                .then(|| format!("Key ({})=({}) is duplicated.", cols.join(", "), vals.iter().map(display).collect::<Vec<_>>().join(", ")));
            let e = SqlError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{index}\""));
            duplicate = Some(crate::dml::with_detail(e, detail));
        }
    }
    duplicate.map_or(Ok(()), Err)
}

/// Builds the indexes on a column anew whose stored values another type of the column can use, but whose order it
/// cannot: the operator class or collation is another one (`CheckIndexCompatible`).
fn rebuild_changed_indexes(txn: &mut Txn, old: &TableDef, new: &TableDef) {
    use crate::catalog_views::{index_collations, index_opclasses};
    if txn.catalog().is_partitioned(new.oid) {
        return;
    }
    for index in &new.indexes {
        let ty = |t: &TableDef, c: usize| t.columns[c].ty.base();
        let ordered_alike = |c: &usize| ty(old, *c) == ty(new, *c) || (string(&ty(old, *c)) && string(&ty(new, *c)));
        let same = |before: &IndexDef| {
            index.columns.iter().all(ordered_alike)
                && index_opclasses(old, before) == index_opclasses(new, index)
                && index_collations(old, before) == index_collations(new, index)
        };
        if old.indexes.iter().find(|i| i.oid == index.oid).is_some_and(|before| !same(before)) {
            count_table_scan(txn, new.oid);
            txn.new_filenode(index.oid);
        }
    }
}

/// Whether PostgreSQL rewrites the table for a converted or added column (`slot` of `old`, now
/// `column`): not for a stable default, a virtual column, or a type that stores the values alike
/// ([`stored_alike`]). A default of a domain with constraints is checked for each row, so none fails in an
/// empty table.
fn rewrites_table(catalog: &Catalog, old: &TableDef, column: &ColumnDef, slot: usize, using: Option<&ir::Expr>, env: &SessionEnv) -> bool {
    if column.generated.is_some() {
        return column.generated_kind == ir::GeneratedKind::Stored;
    }
    let Some(before) = old.columns.get(slot) else {
        return crate::rowtype_deps::domain_has_constraints(catalog, &column.ty)
            || column.default.as_ref().is_some_and(|d| bind::ddl::expr_is_volatile(catalog, d));
    };
    // `USING` the column itself, or a cast of it to the new type, converts as without it.
    let own = |e: &ir::Expr| matches!(e, ir::Expr::Column(c) if c.last() == Some(&before.name));
    let plain = using.is_none_or(|e| match e {
        ir::Expr::Cast { expr, ty } => {
            own(expr) && bind::resolve_type_name(catalog, ty).is_ok_and(|(ty, typmod)| ty == column.ty && typmod == column.typmod)
        }
        e => own(e),
    });
    // The same type needs no conversion, so a domain's constraints aren't checked again.
    let same = before.ty == column.ty && before.typmod == column.typmod;
    !plain || (!same && (crate::rowtype_deps::domain_has_constraints(catalog, &column.ty) || !stored_alike(before, column, env)))
}

/// The string types whose values are the same.
fn string(t: &Type) -> bool {
    matches!(t, Type::Text | Type::Varchar)
}

/// Whether the values of a column of `from`'s type are those of `to`'s as they are stored
/// (`ATColumnChangeRequiresRewrite`, and the length coercions the planner drops). A domain converts to its
/// own length or precision; a value that has a domain's type is of no known one.
fn stored_alike(from: &ColumnDef, to: &ColumnDef, env: &SessionEnv) -> bool {
    use pgmem_types::typmod::numeric_typmod_parts;
    let (a, b) = (from.ty.base(), to.ty.base());
    let utc = || env.setting("timezone").is_some_and(|z| matches!(z.to_ascii_uppercase().as_str(), "UTC" | "GMT" | "ETC/UTC" | "ETC/GMT"));
    let alike = a == b
        || (string(&a) && string(&b))
        || crate::catalog_views::builtin_cast_function(a.oid(), b.oid()) == Some(0)
        || crate::extensions::provided_cast(a.oid(), b.oid()).is_some_and(|c| c.function == 0)
        || (matches!((&a, &b), (Type::Timestamp, Type::Timestamptz) | (Type::Timestamptz, Type::Timestamp)) && utc());
    let own_typmod = match to.ty {
        Type::Domain(oid) => pgmem_types::usertype::domain_base(oid).map_or(-1, |(_, typmod)| typmod),
        _ => -1,
    };
    let (old, new) = (from.typmod, if to.typmod == -1 { own_typmod } else { to.typmod });
    let widens = match b {
        Type::Varchar | Type::VarBit => a == b && old != -1 && old < new,
        Type::Numeric if old != -1 && new != -1 => {
            let ((p, s), (np, ns)) = (numeric_typmod_parts(old), numeric_typmod_parts(new));
            s == ns && p <= np
        }
        Type::Time | Type::TimeTz | Type::Timestamp | Type::Timestamptz => new >= 6 || (old != -1 && old < new),
        _ => false,
    };
    alike && (new == -1 || (a == b && old == new) || widens)
}

/// Converts the column an action rewrites and queues its checks on existing rows. Outside ALTER
/// TABLE (a new partition's constraints) there is no queue: they are returned, to run at once.
fn queue_checks(
    txn: &mut Txn,
    old: &TableDef,
    def: &mut TableDef,
    validate: Validation,
    snapshot: &Catalog,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<RowChecks> {
    let queue = state.row_checks.borrow_mut().take();
    let deferred = queue.is_some();
    let mut checks = queue.unwrap_or_default();
    let adds_column = def.columns.len() > old.columns.len();
    apply_validation(txn, old, def, validate, &mut checks, snapshot, env, state)?;
    if adds_column {
        for con in def.constraints.iter().filter(|c| !old.has_constraint(&c.name)) {
            checks.constraint(def, &con.name, None)?;
        }
        for (slot, c) in def.columns.iter().enumerate().skip(old.columns.len()) {
            if c.default.is_none() && c.generated.is_none() && c.identity.is_none() && !c.ty.is_domain() {
                checks.unfilled(def.oid, slot);
            }
        }
    }
    if deferred {
        *state.row_checks.borrow_mut() = Some(checks);
        return Ok(RowChecks::default());
    }
    Ok(checks)
}

/// Converts the column an ALTER TABLE action rewrites; the checks on existing rows are queued in
/// `checks`.
#[allow(clippy::too_many_arguments)]
fn apply_validation(
    txn: &mut Txn,
    old: &TableDef,
    def: &mut TableDef,
    validate: Validation,
    checks: &mut RowChecks,
    snapshot: &Catalog,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    match validate {
        Validation::None => Ok(()),
        Validation::NotNull(slot) => {
            checks.not_null(def.oid, slot);
            Ok(())
        }
        Validation::Constraint(name) => checks.constraint(def, &name, Some(old)),
        Validation::ConvertColumn { slot, using } => {
            let column = def.columns[slot].clone();
            // Compute new values with an immutable view, then rewrite.
            let mut catalog = snapshot.clone();
            catalog.replace_table(&old.qualified(), old.clone());
            let b = Binder::new(&catalog, &[]);
            let new_slot = slot >= old.columns.len();
            let rewrites = rewrites_table(snapshot, old, &column, slot, using.as_ref(), env);
            if rewrites {
                checks.rewritten(def.oid);
                stored_anew(txn, old);
            }
            let not_null = column.not_null && column.not_null_validated;
            let (using_expr, default_expr, generated_expr) = {
                let level = Level::new(bind::dml::physical_scope(old, &old.name));
                let ctx = Ctx::new(&level).with_clause(if column.generated.is_some() { Clause::Check } else { Clause::Other });
                let u = using.as_ref().map(|u| b.bind_expr(u, &ctx)).transpose()?;
                // A user's cast to the new type is part of the expression.
                let u = match u {
                    Some((e, from)) if crate::usercast::converts(&catalog, &from, &column.ty, crate::cast::CoercionContext::Assignment) => {
                        Some(bind::coerce_assignment(&b, e, &from, &column.ty, column.typmod, &column.name)?)
                    }
                    u => u.map(|(e, _)| e),
                };
                let rules_def = Arc::new(def.clone());
                let mut cat2 = snapshot.clone();
                cat2.replace_table(&def.qualified(), def.clone());
                let b2 = Binder::new(&cat2, &[]);
                let rules = b2.bind_row_rules(&rules_def)?;
                (u, rules.defaults[slot].clone(), rules.generated[slot].clone())
            };
            // PostgreSQL reads a stored `integer` as an `oid`; here that is another value, so the rows are replaced.
            let other_values =
                !new_slot && matches!((old.columns[slot].ty.base(), column.ty.base()), (a, b) if a != b && !(string(&a) && string(&b)));
            if !rewrites && column.generated.is_none() && !other_values {
                // The rows stay as they are, also for older snapshots. A stable default is evaluated once,
                // whether or not this transaction sees rows; a partitioned table has none of its own.
                if new_slot
                    && !snapshot.is_partitioned(def.oid)
                    && let Some(d) = &default_expr
                {
                    def.columns[slot].missing = eval(d, &[], &EvalCtx::new(txn, &[], env, state))?;
                }
                if new_slot && not_null && def.columns[slot].missing.is_null() {
                    checks.not_null(def.oid, slot);
                }
                if !new_slot {
                    rebuild_changed_indexes(txn, old, def);
                }
                return Ok(());
            }
            if !new_slot && column.generated_kind == ir::GeneratedKind::Virtual {
                // No row holds its values: the scan computes them. A constant that fails does so without rows too.
                if let Some(e) = &using_expr {
                    crate::eval::check_constant_errors(e, &EvalCtx::new(txn, &[], env, state))?;
                }
                if not_null {
                    checks.not_null(def.oid, slot);
                }
                return Ok(());
            }
            if not_null && (new_slot || rewrites) {
                checks.not_null(def.oid, slot);
            }
            if !new_slot && rewrites {
                checks.dependents(snapshot, def, slot);
            }
            let rows = if rewrites || other_values { padded(txn.scan_to_rewrite(old.oid), old) } else { padded_rows(txn, old) };
            let mut new_values = Vec::with_capacity(rows.len());
            // Converting into a domain checks its constraints on every value.
            let domain_check = if column.ty.is_domain() {
                Some(bind::coerce_assignment(&b, crate::plan::Expr::Col(0), &column.ty.base(), &column.ty, column.typmod, &column.name)?)
            } else {
                None
            };
            {
                let ctx = EvalCtx::new(txn, &[], env, state);
                if let Some(e) = &using_expr {
                    crate::eval::check_constant_errors(e, &ctx)?;
                }
                for (_, row) in &rows {
                    let v = if new_slot {
                        let mut r = row.clone();
                        r.push(Value::Null);
                        match (&generated_expr, &default_expr) {
                            (Some(g), _) => eval(g, &r, &ctx)?,
                            (None, Some(d)) => eval(d, &[], &ctx)?,
                            (None, None) => Value::Null,
                        }
                    } else {
                        let src = match &using_expr {
                            Some(e) => eval(e, row, &ctx)?,
                            None => row[slot].clone(),
                        };
                        cast_value_ctx(src, &column.ty, column.typmod, false).map_err(|e| {
                            if e.code == code::CANNOT_COERCE {
                                SqlError::datatype_mismatch(format!(
                                    "column \"{}\" cannot be cast automatically to type {}",
                                    column.name,
                                    column.ty.name()
                                ))
                                .with_hint(format!(
                                    "You might need to specify \"USING {}::{}\".",
                                    column.name,
                                    column.ty.name()
                                ))
                            } else {
                                e
                            }
                        })?
                    };
                    if let Some(check) = &domain_check {
                        eval(check, std::slice::from_ref(&v), &ctx)?;
                    }
                    new_values.push(v);
                }
            }
            if new_slot && !rewrites {
                return Ok(());
            }
            if !rewrites {
                rebuild_changed_indexes(txn, old, def);
            }
            let mut i = 0;
            let convert = |row: &mut pgmem_storage::Row| {
                while row.len() < old.columns.len() {
                    row.push(old.columns[row.len()].missing.clone());
                }
                if new_slot {
                    row.push(new_values.get(i).cloned().unwrap_or(Value::Null));
                } else if let Some(v) = new_values.get(i) {
                    row[slot] = v.clone();
                }
                i += 1;
            };
            if rewrites || other_values {
                txn.rewrite(old.oid, convert);
            } else {
                txn.relabel(old.oid, convert);
            }
            Ok(())
        }
    }
}

/// Renames column `old` of `table` where `e` reads it. (No stored expression over a table has a subquery.)
pub(crate) fn rename_in_expr(e: &mut ir::Expr, table: &str, old: &str, new: &str) {
    e.walk_mut(&mut |x| {
        if let ir::Expr::Column(parts) = x
            && let Some((last, qualifier)) = parts.split_last_mut()
            && last == old
            && qualifier.last().is_none_or(|q| q == table)
        {
            new.clone_into(last);
        }
    });
}

/// Keeps stored expressions pointing at a renamed column (Postgres stores attnums), and moves
/// sequences owned by the column to its new name.
fn rename_column_refs(def: &mut TableDef, cat: &mut Catalog, old: &str, new: &str) {
    let table = def.name.clone();
    for c in &mut def.columns {
        for d in c.default.iter_mut().chain(&mut c.own_default) {
            rename_in_expr(d, &table, old, new);
        }
        if let Some(g) = &mut c.generated {
            rename_in_expr(g, &table, old, new);
        }
    }
    for con in &mut def.constraints {
        if let ConstraintKind::Check { expr } = &mut con.kind {
            rename_in_expr(expr, &table, old, new);
        }
    }
    for idx in &mut def.indexes {
        idx.exprs.iter_mut().for_each(|e| rename_in_expr(e, &table, old, new));
        if let Some(p) = &mut idx.predicate {
            rename_in_expr(p, &table, old, new);
        }
    }
    let seqs: Vec<pgmem_catalog::SequenceDef> = cat
        .sequences()
        .filter(|s| s.schema == def.schema && s.owned_by.as_ref().is_some_and(|(t, c)| *t == table && c == old))
        .map(|s| (**s).clone())
        .collect();
    for mut s in seqs {
        let key = QualName::new(&s.schema, &s.name);
        if let Some((_, c)) = &mut s.owned_by {
            *c = new.to_owned();
        }
        cat.replace_sequence(&key, s);
    }
}

/// Updates references to a renamed table in other tables' foreign keys and sequence owners.
fn rename_table_refs(cat: &mut Catalog, old: &QualName, new: &str) {
    let renamed = QualName::new(&old.schema, new);
    let tables: Vec<TableDef> = cat.tables().map(|t| (**t).clone()).collect();
    for mut t in tables {
        let mut changed = false;
        for con in &mut t.constraints {
            if let ConstraintKind::ForeignKey { ref_table, .. } = &mut con.kind
                && ref_table == old
            {
                *ref_table = renamed.clone();
                changed = true;
            }
        }
        if changed {
            let key = t.qualified();
            cat.replace_table(&key, t);
        }
    }
    let seqs: Vec<pgmem_catalog::SequenceDef> = cat
        .sequences()
        .filter(|s| s.schema == old.schema && s.owned_by.as_ref().is_some_and(|(t, _)| *t == old.name))
        .map(|s| (**s).clone())
        .collect();
    for mut s in seqs {
        let key = QualName::new(&s.schema, &s.name);
        if let Some((t, _)) = &mut s.owned_by {
            *t = new.to_owned();
        }
        cat.replace_sequence(&key, s);
    }
}

/// 2BP01 for a `DROP` of `what` called `name`, with a DETAIL line for each object that depends on it.
pub(crate) fn dependents_error(what: &str, name: &str, lines: Vec<String>) -> SqlError {
    SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {what} {name} because other objects depend on it"))
        .with_detail(reported(lines.into_iter()))
        .with_hint("Use DROP ... CASCADE to drop the dependent objects too.")
}

pub(crate) fn drop_objects(d: &ir::Drop, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    if d.concurrently {
        if d.names.len() > 1 {
            return Err(SqlError::feature_not_supported("DROP INDEX CONCURRENTLY does not support dropping multiple objects"));
        }
        if d.cascade {
            return Err(SqlError::feature_not_supported("DROP INDEX CONCURRENTLY does not support CASCADE"));
        }
    }
    let kind = match d.object_type {
        ObjectType::Table => "TABLE",
        ObjectType::View => "VIEW",
        ObjectType::MaterializedView => "MATERIALIZED VIEW",
        ObjectType::Index => "INDEX",
        ObjectType::Sequence => "SEQUENCE",
        ObjectType::Schema => return drop_schemas(d, txn, env, state),
        ObjectType::Extension => return Ok(tag("DROP EXTENSION")),
        ObjectType::Type | ObjectType::Domain => return Err(SqlError::internal("DROP TYPE is handled by typeddl")),
        ObjectType::Function => return Err(SqlError::feature_not_supported("DROP FUNCTION is not supported by pgmem")),
    };
    let mut notices = Vec::new();
    // The relations go together, once all of them are found.
    let mut going: Vec<Relation> = Vec::new();
    for name in &d.names {
        let base = name.base().to_owned();
        let rel = match txn.catalog().lookup_relation(name) {
            Err(e) if d.if_exists && e.code == code::INVALID_SCHEMA_NAME => {
                notices.push(Notice { severity: "NOTICE", code: "00000", message: format!("{}, skipping", e.message) });
                continue;
            }
            other => other?,
        };
        if rel.is_none()
            && let Some(t) = txn.catalog().find_composite_relation(name)?
        {
            let article = if d.object_type == ObjectType::Index { "an" } else { "a" };
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not {article} {}", t.name, kind.to_lowercase()))
                .with_hint("Use DROP TYPE to remove a type."));
        }
        let missing = |what: &str| -> SqlResult<()> {
            if d.if_exists { Ok(()) } else { Err(SqlError::new(code::UNDEFINED_TABLE, format!("{what} \"{base}\" does not exist"))) }
        };
        match (d.object_type, rel) {
            (ObjectType::MaterializedView, Some(rel @ Relation::Table(_))) if is_matview(&rel) => going.push(rel),
            (ObjectType::MaterializedView, Some(_)) => {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a materialized view")));
            }
            (ObjectType::Table | ObjectType::View, Some(Relation::Table(t))) if t.matview.is_some() => {
                return Err(SqlError::new(
                    code::WRONG_OBJECT_TYPE,
                    format!("\"{base}\" is not a {}", if d.object_type == ObjectType::View { "view" } else { "table" }),
                )
                .with_hint("Use DROP MATERIALIZED VIEW to remove a materialized view."));
            }
            (ObjectType::Table, Some(rel @ Relation::Table(_)))
            | (ObjectType::View, Some(rel @ Relation::View(_)))
            | (ObjectType::Sequence, Some(rel @ Relation::Sequence(_))) => going.push(rel),
            (ObjectType::Table, Some(other)) => {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a table")).with_hint(format!(
                    "Use DROP {} to remove a {}.",
                    other.kind_name().to_uppercase(),
                    other.kind_name()
                )));
            }
            (ObjectType::View, Some(_)) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a view"))),
            (ObjectType::Sequence, Some(_)) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a sequence"))),
            (ObjectType::Index, Some(Relation::Index { table, index })) => {
                let t = txn.catalog().table_q(&table).cloned().ok_or_else(|| SqlError::undefined_table(&table.name))?;
                crate::partition_index::check_drop(txn.catalog(), &index)?;
                if t.has_constraint(&index.name) {
                    let tname = display_name(txn.catalog(), &table);
                    return Err(SqlError::new(
                        code::DEPENDENT_OBJECTS_STILL_EXIST,
                        format!("cannot drop index {base} because constraint {} on table {tname} requires it", index.name),
                    )
                    .with_hint(format!("You can drop constraint {} on table {tname} instead.", index.name)));
                }
                let fks = crate::fk_deps::on_index(txn.catalog(), index.oid);
                let shown = display_name(txn.catalog(), &QualName::new(&table.schema, &index.name));
                let on = format!("index {}", crate::fk_deps::reported_index(txn.catalog(), &t, &index.name));
                crate::fk_deps::drop_dependents(txn, &fks, ("index", &shown, &on), d.cascade, &mut notices)?;
                // A self-referencing foreign key dropped above changed the table.
                let t = txn.catalog().table_q(&table).cloned().ok_or_else(|| SqlError::undefined_table(&table.name))?;
                let mut def = (*t).clone();
                def.indexes.retain(|i| i.name != index.name);
                txn.catalog_mut().replace_table(&table, def);
                crate::partition_index::drop_children(txn.catalog_mut(), index.oid);
            }
            (ObjectType::Index, Some(_)) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not an index"))),
            (_, None) => {
                let what = match d.object_type {
                    ObjectType::Table => "table",
                    ObjectType::View => "view",
                    ObjectType::MaterializedView => "materialized view",
                    ObjectType::Index => "index",
                    _ => "sequence",
                };
                if d.object_type == ObjectType::Index && !d.if_exists {
                    return Err(SqlError::new(code::UNDEFINED_OBJECT, format!("index \"{base}\" does not exist")));
                }
                missing(what)?;
                notices.push(Notice { severity: "NOTICE", code: "00000", message: format!("{what} \"{base}\" does not exist, skipping") });
            }
            _ => {}
        }
    }
    drop_relations(txn, &going, d.cascade, env, state, &mut notices)?;
    Ok(QueryResult { tag: format!("DROP {kind}"), notices, ..Default::default() })
}

/// A partitioned table's partitions go with it.
pub(crate) fn drop_partitions(cat: &mut Catalog, table: pgmem_catalog::Oid) {
    for p in cat.partition_descendants(table).into_iter().rev() {
        cat.drop_table(&p.qualified());
    }
}

fn is_matview(rel: &Relation) -> bool {
    matches!(rel, Relation::Table(t) if t.matview.is_some())
}

/// Drops tables, views, materialized views or sequences together: refused while other objects depend on them,
/// else those go with CASCADE.
fn drop_relations(
    txn: &mut Txn,
    going: &[Relation],
    cascade: bool,
    env: &SessionEnv,
    state: &StatementState,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    let mut roots: Vec<(pgmem_catalog::Oid, i32)> = Vec::new();
    for rel in going {
        if !roots.contains(&(rel.oid(), 0)) {
            roots.push((rel.oid(), 0));
        }
    }
    let users = crate::relation_drop::users(txn.catalog(), env, &roots);
    if !users.is_empty() && !cascade {
        let what = going.first().map(|r| crate::readers::describe_relation(txn.catalog(), r)).unwrap_or_default();
        let mut e = crate::functions::still_used(&what, &users);
        if going.len() > 1 {
            "cannot drop desired object(s) because other objects depend on them".clone_into(&mut e.message);
        }
        state.notices.borrow_mut().append(notices);
        return Err(e);
    }
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    if !users.is_empty() {
        notices.push(cascade_notice(&users.into_iter().map(|u| u.label).collect::<Vec<_>>()));
    }
    for rel in going {
        let name = QualName::new(rel.schema(), rel.name());
        let cat = txn.catalog_mut();
        drop_partitions(cat, rel.oid());
        match rel {
            Relation::Table(_) => {
                cat.drop_table(&name);
            }
            Relation::View(_) => {
                cat.drop_view(&name);
            }
            Relation::Sequence(_) => {
                cat.drop_sequence(&name);
            }
            Relation::Index { .. } => {}
        }
    }
    Ok(())
}

/// Adds `table` to `out`, and with `recurse` the partitions and inheritance children below it,
/// level by level (`find_all_inheritors`).
fn truncate_targets(catalog: &Catalog, table: &Arc<TableDef>, recurse: bool, out: &mut Vec<Arc<TableDef>>) {
    let mut tree = vec![Arc::clone(table)];
    let mut i = 0;
    while recurse && i < tree.len() {
        tree.extend(catalog.partitions(tree[i].oid).into_iter().map(|(p, _)| p));
        i += 1;
    }
    if recurse {
        tree.extend(catalog.inherit_descendants(table.oid));
    }
    for t in tree {
        if !out.iter().any(|o| o.oid == t.oid) {
            out.push(t);
        }
    }
}

/// The tables outside `targets` that must be truncated with them, by OID (`heap_truncate_find_FKs`):
/// those with a foreign key to one of them, or to a partitioned table one is a partition of.
fn truncate_referencing(catalog: &Catalog, targets: &[Arc<TableDef>]) -> Vec<Arc<TableDef>> {
    let mut referenced: Vec<QualName> = Vec::new();
    for t in targets {
        referenced.push(t.qualified());
        referenced.extend(catalog.partition_ancestors(t.oid).iter().filter_map(|a| Some(catalog.table_by_oid(*a)?.qualified())));
    }
    let refers =
        |c: &pgmem_catalog::Constraint| matches!(&c.kind, ConstraintKind::ForeignKey { ref_table, .. } if referenced.contains(ref_table));
    let mut out: Vec<Arc<TableDef>> =
        catalog.tables().filter(|o| o.constraints.iter().any(refers) && targets.iter().all(|t| t.oid != o.oid)).cloned().collect();
    out.sort_by_key(|t| t.oid);
    out
}

/// Adds to `tables` what `TRUNCATE ... CASCADE` empties with them, in PostgreSQL's order: every table
/// that references one of those so far, then those that reference the new ones, and so on.
fn truncate_add_cascaded(catalog: &Catalog, tables: &mut Vec<Arc<TableDef>>) {
    loop {
        let found = truncate_referencing(catalog, tables);
        if found.is_empty() {
            return;
        }
        tables.extend(found);
    }
}

/// The tables `TRUNCATE ... CASCADE` empties that it does not name.
pub(crate) fn truncate_cascade(catalog: &Catalog, t: &ir::Truncate) -> Vec<Arc<TableDef>> {
    let mut tables = Vec::new();
    for (i, n) in t.tables.iter().enumerate() {
        if let Ok(table) = catalog.lookup_table(n) {
            truncate_targets(catalog, &table, !t.only.get(i).copied().unwrap_or(false), &mut tables);
        }
    }
    let named = tables.len();
    truncate_add_cascaded(catalog, &mut tables);
    tables.split_off(named)
}

/// TRUNCATE (`ExecuteTruncate`): the BEFORE triggers of every table, the truncation, then their
/// AFTER triggers.
fn truncate(t: &ir::Truncate, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let mut tables: Vec<Arc<TableDef>> = Vec::new();
    for (i, n) in t.tables.iter().enumerate() {
        if txn.catalog().lookup_relation(n)?.is_none() && txn.catalog().find_composite_relation(n)?.is_some() {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", n.base())));
        }
        let table = txn.catalog().lookup_table(n)?;
        let only = t.only.get(i).copied().unwrap_or(false);
        if only && txn.catalog().is_partitioned(table.oid) {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, "cannot truncate only a partitioned table")
                .with_hint("Do not specify the ONLY keyword, or use TRUNCATE ONLY on the partitions directly."));
        }
        truncate_targets(txn.catalog(), &table, !only, &mut tables);
    }
    for target in &tables {
        crate::triggers::check_no_pending_events(target, "TRUNCATE", env, state)?;
    }
    // Tables referencing a truncated table must be truncated too (CASCADE adds them).
    if t.cascade {
        let named = tables.len();
        truncate_add_cascaded(txn.catalog(), &mut tables);
        state.notices.borrow_mut().extend(tables[named..].iter().map(|r| Notice {
            severity: "NOTICE",
            code: "00000",
            message: format!("truncate cascades to table \"{}\"", r.name),
        }));
        for target in &tables[named..] {
            crate::triggers::check_no_pending_events(target, "TRUNCATE", env, state)?;
        }
    } else {
        for target in &tables {
            let referencing = truncate_referencing(txn.catalog(), std::slice::from_ref(target));
            if let Some(r) = referencing.iter().find(|r| tables.iter().all(|t| t.oid != r.oid)) {
                return Err(SqlError::feature_not_supported("cannot truncate a table referenced in a foreign key constraint")
                    .with_detail(format!("Table \"{}\" references \"{}\".", r.name, target.name))
                    .with_hint(format!("Truncate table \"{}\" at the same time, or use TRUNCATE ... CASCADE.", r.name)));
            }
        }
    }
    crate::triggers::truncate(&tables, pgmem_catalog::TriggerTiming::Before, txn, env, state)?;
    for def in &tables {
        if !txn.truncates_in_place(def.oid) {
            stored_anew(txn, def);
        }
        txn.truncate(def.oid);
        // The indexes are built again, empty.
        def.indexes.iter().for_each(|_| count_table_scan(txn, def.oid));
        if t.restart_identity {
            let seqs: Vec<pgmem_catalog::SequenceDef> = txn.catalog().owned_sequences(def).map(|s| (**s).clone()).collect();
            for s in seqs {
                txn.reset_sequence(&s);
            }
        }
    }
    crate::triggers::truncate(&tables, pgmem_catalog::TriggerTiming::After, txn, env, state)?;
    Ok(tag("TRUNCATE TABLE"))
}

/// How an object name prints in messages: unqualified when visible on the search path.
pub(crate) fn display_name(cat: &Catalog, q: &QualName) -> String {
    crate::deparse::relation_name(cat, &q.schema, &q.name)
}

/// Foreign keys in other tables that reference `t`: (table, constraint name). Partitions' copies
/// are left out: they go with their parent's.
fn referencing_fks(cat: &Catalog, t: &TableDef) -> Vec<(QualName, String)> {
    let target = t.qualified();
    cat.tables_referring_to(&target)
        .filter(|o| o.qualified() != target)
        .flat_map(|o| {
            o.constraints.iter().filter(|c| cat.foreign_key_parent(c.oid).is_none()).filter_map(|c| match &c.kind {
                ConstraintKind::ForeignKey { ref_table, .. } if *ref_table == target => Some((o.qualified(), c.name.clone())),
                _ => None,
            })
        })
        .collect()
}

/// Drops a foreign key and its copies on the table's partitions.
pub(crate) fn drop_fk(txn: &mut Txn, child: &QualName, con: &str) {
    if let Some(ct) = txn.catalog().table_q(child).cloned() {
        if let Some(c) = ct.constraints.iter().find(|c| c.name == con) {
            for (part, copy) in crate::partition_fk::copies(txn.catalog(), ct.oid, c.oid) {
                let mut def = (*part).clone();
                def.constraints.retain(|x| x.oid != copy.oid);
                txn.catalog_mut().replace_table(&part.qualified(), def);
            }
        }
        let mut def = (*ct).clone();
        def.constraints.retain(|c| c.name != con);
        txn.catalog_mut().replace_table(child, def);
    }
}

/// Creates the schema `name` of `owner`, without the elements of `CREATE SCHEMA`.
pub(crate) fn create_schema(name: String, owner: String, if_not_exists: bool, txn: &mut Txn) -> SqlResult<QueryResult> {
    if name.starts_with("pg_") {
        return Err(SqlError::new(code::RESERVED_NAME, format!("unacceptable schema name \"{name}\""))
            .with_detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    if txn.catalog().schema_exists(&name) {
        if if_not_exists {
            return Ok(notice("CREATE SCHEMA", code::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists, skipping")));
        }
        return Err(SqlError::new(code::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists")));
    }
    let cat = txn.catalog_mut();
    let oid = cat.alloc_oid();
    cat.create_schema(pgmem_catalog::SchemaDef { oid, name, owner })?;
    Ok(tag("CREATE SCHEMA"))
}

/// What dropping `schemas` together takes along, their objects included, in the order Postgres reports it. It follows
/// `pg_depend` (`catalog_views::Dependencies`).
pub(crate) fn schema_users(cat: &Catalog, env: &SessionEnv, schemas: &[SchemaDef]) -> Vec<Dependent> {
    if !are_used(cat, schemas) {
        return Vec::new();
    }
    let oids: Vec<Oid> = schemas.iter().map(|s| s.oid).collect();
    crate::catalog_views::dependents_of(cat, env, crate::catalog_views::NAMESPACE_CLASS_OID, &oids)
}

/// Whether anything is in or names one of `schemas`: a quick look before the graph of dependencies, which takes
/// reading the whole catalog.
pub(crate) fn are_used(cat: &Catalog, schemas: &[SchemaDef]) -> bool {
    let oids: Vec<Oid> = schemas.iter().map(|s| s.oid).collect();
    schemas.iter().any(|s| !is_empty(cat, &s.name)) || !crate::constant_users::ConstantUsers::of(cat, &oids).is_empty()
}

/// Whether nothing is in `schema`.
fn is_empty(cat: &Catalog, schema: &str) -> bool {
    let relations = cat.tables().map(|t| &t.schema).chain(cat.views().map(|v| &v.schema)).chain(cat.sequences().map(|s| &s.schema));
    let routines = cat.functions().map(|f| &f.schema).chain(cat.types().map(|t| &t.schema));
    let others = cat.statistics().map(|s| &s.schema).chain(cat.collations().map(|c| &c.schema));
    let extensions = cat.extensions().map(|e| &e.schema);
    !relations.chain(routines).chain(others).chain(extensions).any(|s| s == schema)
}

/// Leaves one DETAIL line (`view v depends on type t`) of each object, the last one.
pub(crate) fn keep_last_lines(lines: &mut Vec<String>) {
    let object = |line: &str| line.split_once(" depends on ").map_or(line, |(object, _)| object).to_owned();
    let mut seen = std::collections::BTreeSet::new();
    let mut kept: Vec<String> = std::mem::take(lines).into_iter().rev().filter(|l| seen.insert(object(l))).collect();
    kept.reverse();
    *lines = kept;
}

/// Drops `schemas` with everything in them, and `users`, what goes along ([`schema_users`]).
pub(crate) fn drop_schemas_with(
    schemas: &[&str],
    users: Vec<Dependent>,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<()> {
    let cat = txn.catalog();
    // What is in the schemas goes with them, all at once.
    let outside = |u: &Dependent| container(cat, env, u.class, u.oid).is_none_or(|c| !schemas.contains(&c.schema.as_str()));
    let users: Vec<Dependent> = users.into_iter().filter(outside).collect();
    crate::collation::drop_with_users(&[], &users, txn, env, state)?;
    for schema in schemas {
        drop_schema_contents(txn, schema);
        txn.catalog_mut().drop_schema(schema);
    }
    Ok(())
}

/// What an object that can use a collation or function is dropped with: itself, or the table of a
/// constraint, policy, trigger or default, or the domain of a check.
pub(crate) fn container(cat: &Catalog, env: &SessionEnv, class: Oid, oid: Oid) -> Option<QualName> {
    use crate::catalog_views as views;
    let table_of = |oid| cat.table_by_oid(oid).map(|t| t.qualified());
    match class {
        views::CLASS_CLASS_OID => match cat.relation_by_oid(oid) {
            Some(Relation::Index { table, .. }) => Some(table),
            Some(r) => Some(QualName::new(r.schema(), r.name())),
            None => cat.composite_by_relid(oid).map(|t| QualName::new(&t.schema, &t.name)),
        },
        views::TYPE_CLASS_OID => cat.type_by_oid(oid).map(|t| QualName::new(&t.schema, &t.name)),
        views::ATTRDEF_CLASS_OID => views::default_column(cat, env, oid).map(|(t, _)| t),
        views::CONSTRAINT_CLASS_OID => {
            let on_table = cat.tables().find(|t| t.constraints.iter().any(|c| c.oid == oid)).map(|t| t.qualified());
            let checks = |t: &pgmem_catalog::TypeDef| matches!(&t.kind, pgmem_catalog::TypeDefKind::Domain { checks, .. } if checks.iter().any(|c| c.oid == oid));
            on_table.or_else(|| cat.types().find(|t| checks(t)).map(|t| QualName::new(&t.schema, &t.name)))
        }
        views::TRIGGER_CLASS_OID => {
            let on = cat.triggers().find(|t| t.oid == oid)?.table;
            cat.relation_by_oid(on).map(|r| QualName::new(r.schema(), r.name()))
        }
        crate::rls::POLICY_CLASS_OID => table_of(cat.policy_by_oid(oid)?.table),
        crate::statistics::STATISTIC_EXT_CLASS_OID => cat.statistics_by_oid(oid).map(|s| QualName::new(&s.schema, &s.name)),
        views::REWRITE_CLASS_OID => {
            let on = cat.rule_by_oid(oid)?.table;
            cat.relation_by_oid(on).map(|r| QualName::new(r.schema(), r.name()))
        }
        views::PROC_CLASS_OID => cat.function_by_oid(oid).map(|f| crate::functions::dropped_name(f)),
        _ => None,
    }
}

pub(crate) fn drop_schemas(d: &ir::Drop, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let mut notices = Vec::new();
    let mut schemas: Vec<SchemaDef> = Vec::new();
    let mut system = None;
    let mut count = 0;
    for name in d.names.iter().map(ir::ObjectName::base) {
        if pgmem_catalog::is_system_schema(name) || name == "pg_toast" {
            system = system.or(Some(name));
            continue;
        }
        match txn.catalog().schema(name) {
            Some(schema) => {
                // One named twice counts twice.
                count += 1;
                if !schemas.contains(schema) {
                    schemas.push(schema.clone());
                }
            }
            None if d.if_exists => {
                notices.push(Notice { severity: "NOTICE", code: "00000", message: format!("schema \"{name}\" does not exist, skipping") });
            }
            None => return Err(pgmem_catalog::undefined_schema(name)),
        }
    }
    if let Some(name) = system {
        return Err(SqlError::new(
            code::DEPENDENT_OBJECTS_STILL_EXIST,
            format!("cannot drop schema {name} because it is required by the database system"),
        ));
    }
    let users = schema_users(txn.catalog(), env, &schemas);
    let names: Vec<&str> = schemas.iter().map(|s| s.name.as_str()).collect();
    if !users.is_empty() {
        if !d.cascade {
            state.notices.borrow_mut().append(&mut notices);
            let what = format!("schema {}", names.first().copied().unwrap_or_default());
            return Err(crate::functions::still_used_by(&what, count, &users));
        }
        notices.push(cascade_notice(&users.iter().map(|u| u.label.clone()).collect::<Vec<_>>()));
    }
    drop_schemas_with(&names, users, txn, env, state)?;
    Ok(QueryResult { tag: "DROP SCHEMA".into(), notices, ..Default::default() })
}

/// The lines about dependents that a client gets: 100 of them (`MAX_REPORTED_DEPS`), and how many more there are.
pub(crate) fn reported(lines: impl ExactSizeIterator<Item = String>) -> String {
    const MAX: usize = 100;
    let more = lines.len().saturating_sub(MAX);
    let mut shown: Vec<String> = lines.take(MAX).collect();
    if more > 0 {
        shown.push(format!("and {more} other object{} (see server log for list)", if more == 1 { "" } else { "s" }));
    }
    shown.join("\n")
}

/// Postgres' "drop cascades to ..." notice: one line, or a count with the list as detail.
pub(crate) fn cascade_notice(members: &[String]) -> Notice {
    let message = if members.len() == 1 {
        format!("drop cascades to {}", members[0])
    } else {
        let lines = reported(members.iter().map(|m| format!("drop cascades to {m}")));
        format!("drop cascades to {} other objects\n{lines}", members.len())
    };
    Notice { severity: "NOTICE", code: "00000", message }
}

/// The objects with comments of their own that go with relation `rel`, itself included.
pub(crate) fn commented_parts(rel: &Relation) -> Vec<Oid> {
    let mut out = vec![rel.oid()];
    if let Relation::Table(t) = rel {
        out.extend(t.indexes.iter().map(|i| i.oid).chain(t.constraints.iter().map(|c| c.oid)));
    }
    out
}

/// Drops the comments on `schema` and on what is in it.
fn drop_comments_in(cat: &mut Catalog, schema: &str) {
    let tables = cat.tables().filter(|t| t.schema == schema).flat_map(|t| commented_parts(&Relation::Table(Arc::clone(t))));
    let relations = cat.views().filter(|v| v.schema == schema).map(|v| v.oid);
    let relations = tables.chain(relations).chain(cat.sequences().filter(|s| s.schema == schema).map(|s| s.oid));
    let types = cat.types().filter(|t| t.schema == schema).flat_map(|t| crate::typeddl::commented_parts(cat, t));
    let functions = cat.functions().filter(|f| f.schema == schema).map(|f| f.oid);
    let gone: Vec<Oid> = relations.chain(types).chain(functions).chain(cat.schema(schema).map(|s| s.oid)).collect();
    gone.into_iter().for_each(|oid| cat.drop_comments(oid));
}

/// Drops every object in a schema (foreign keys elsewhere that reference its tables go too).
pub(crate) fn drop_schema_contents(txn: &mut Txn, schema: &str) {
    let tables: Vec<Arc<TableDef>> = txn.catalog().tables().filter(|t| t.schema == schema).cloned().collect();
    for t in &tables {
        for (child, con) in referencing_fks(txn.catalog(), t) {
            if child.schema != schema {
                drop_fk(txn, &child, &con);
            }
        }
    }
    let cat = txn.catalog_mut();
    drop_comments_in(cat, schema);
    let stats: Vec<u32> = cat.statistics().filter(|s| s.schema == schema).map(|s| s.oid).collect();
    for oid in stats {
        cat.drop_statistics(oid);
    }
    for t in &tables {
        drop_partitions(cat, t.oid);
        cat.drop_table(&t.qualified());
    }
    let collations: Vec<u32> = cat.collations().filter(|c| c.schema == schema).map(|c| c.oid).collect();
    for oid in collations {
        cat.drop_collation(oid);
    }
    let views: Vec<QualName> = cat.views().filter(|v| v.schema == schema).map(|v| QualName::new(&v.schema, &v.name)).collect();
    for v in views {
        cat.drop_view(&v);
    }
    let seqs: Vec<QualName> = cat.sequences().filter(|s| s.schema == schema).map(|s| QualName::new(&s.schema, &s.name)).collect();
    for s in seqs {
        cat.drop_sequence(&s);
    }
    let types: Vec<QualName> = cat.types().filter(|t| t.schema == schema).map(|t| QualName::new(&t.schema, &t.name)).collect();
    for t in types {
        cat.drop_type(&t);
    }
    let funcs: Vec<pgmem_catalog::Oid> = cat.functions().filter(|f| f.schema == schema).map(|f| f.oid).collect();
    for oid in funcs {
        cat.drop_function(oid);
    }
}

pub(crate) fn alter_schema(name: &str, rename_to: &str, txn: &mut Txn) -> SqlResult<QueryResult> {
    if txn.catalog().schema(name).is_none() {
        return Err(pgmem_catalog::undefined_schema(name));
    }
    if rename_to.starts_with("pg_") {
        return Err(SqlError::new(code::RESERVED_NAME, format!("unacceptable schema name \"{rename_to}\""))
            .with_detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    rename_schema(txn.catalog_mut(), name, rename_to)?;
    Ok(tag("ALTER SCHEMA"))
}

/// Renames a schema, with what refers to it. Also run on the catalog of a transaction that goes on
/// next to the rename (`Database::set_schema_rename`).
pub(crate) fn rename_schema(cat: &mut Catalog, name: &str, rename_to: &str) -> SqlResult<()> {
    cat.rename_schema(name, rename_to)?;
    cat.rewrite_schema_refs(name, rename_to);
    Ok(())
}

/// `ALTER ... SET SCHEMA`: moves a relation or type (a table takes its indexes, row type and
/// owned sequences along, as `AlterTableNamespace` does).
pub(crate) fn set_schema(kind: ObjectType, name: &ir::ObjectName, if_exists: bool, schema: &str, txn: &mut Txn) -> SqlResult<QueryResult> {
    let tag_name = match kind {
        ObjectType::Table => "ALTER TABLE",
        ObjectType::View => "ALTER VIEW",
        ObjectType::Sequence => "ALTER SEQUENCE",
        ObjectType::Domain => "ALTER DOMAIN",
        _ => "ALTER TYPE",
    };
    // `AlterTableNamespace` looks at the relation before the schema.
    let is_relation = matches!(kind, ObjectType::Sequence | ObjectType::Table);
    match is_relation.then(|| txn.catalog().lookup_relation(name)).transpose()?.flatten() {
        Some(Relation::Sequence(s)) => {
            if let Some((table, _)) = &s.owned_by {
                return Err(SqlError::feature_not_supported("cannot move an owned sequence into another schema")
                    .with_detail(format!("Sequence \"{}\" is linked to table \"{table}\".", s.name)));
            }
        }
        Some(rel) if kind == ObjectType::Sequence => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a sequence", rel.name())));
        }
        _ => {}
    }
    let target = txn.catalog().target_schema(schema, name.base())?;
    if matches!(kind, ObjectType::Type | ObjectType::Domain) {
        let def = txn
            .catalog()
            .lookup_type(name)?
            .ok_or_else(|| SqlError::new(code::UNDEFINED_OBJECT, format!("type \"{}\" does not exist", name.base())))?;
        if def.schema == target {
            return Ok(tag(tag_name));
        }
        txn.catalog().ensure_type_movable(def.oid, &def.name, &target)?;
        let mut moved = (*def).clone();
        moved.schema = target.clone();
        txn.catalog_mut().replace_type(&QualName::new(&def.schema, &def.name), moved);
        crate::typeddl::rewrite_type_refs(txn, &def.schema, &def.name, &target, &def.name);
        return Ok(tag(tag_name));
    }
    let Some(rel) = txn.catalog().lookup_relation(name)? else {
        if if_exists {
            return Ok(notice(tag_name, "00000", format!("relation \"{}\" does not exist, skipping", name.base())));
        }
        if let Some(t) = txn.catalog().find_composite_relation(name)? {
            return Err(crate::alter_table::is_composite(&t.name));
        }
        return Err(SqlError::undefined_table(&name.to_string()));
    };
    let old = QualName::new(rel.schema(), rel.name());
    // `CheckSetNamespace`
    if [&old.schema, &target].iter().any(|s| s.starts_with("pg_temp_")) {
        return Err(SqlError::feature_not_supported("cannot move objects into or out of temporary schemas"));
    }
    if old.schema == target {
        return Ok(tag(tag_name));
    }
    if txn.catalog().relation(&target, &old.name).is_some() {
        return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{}\" already exists in schema \"{target}\"", old.name)));
    }
    if matches!(rel, Relation::Table(_) | Relation::View(_)) {
        txn.catalog().ensure_type_movable(rel.oid(), &old.name, &target)?;
    }
    match rel {
        Relation::Table(t) => {
            let owned: Vec<pgmem_catalog::SequenceDef> = txn.catalog().owned_sequences(&t).map(|s| (**s).clone()).collect();
            let mut def = (*t).clone();
            def.schema = target.clone();
            for seq in owned {
                let key = QualName::new(&seq.schema, &seq.name);
                let mut moved = seq.clone();
                moved.schema = target.clone();
                txn.catalog_mut().replace_sequence(&key, moved);
            }
            txn.catalog_mut().replace_table(&old, def);
            // Foreign keys elsewhere follow the table.
            let renamed = QualName::new(&target, &old.name);
            let others: Vec<TableDef> = txn.catalog().tables().map(|t| (**t).clone()).collect();
            for mut o in others {
                let mut changed = false;
                for con in &mut o.constraints {
                    if let ConstraintKind::ForeignKey { ref_table, .. } = &mut con.kind
                        && *ref_table == old
                    {
                        *ref_table = renamed.clone();
                        changed = true;
                    }
                }
                if changed {
                    let key = o.qualified();
                    txn.catalog_mut().replace_table(&key, o);
                }
            }
            crate::typeddl::rewrite_type_refs(txn, &old.schema, &old.name, &target, &old.name);
        }
        Relation::View(v) => {
            let mut def = (*v).clone();
            def.schema.clone_from(&target);
            txn.catalog_mut().replace_view(&old, def);
            crate::typeddl::rewrite_type_refs(txn, &old.schema, &old.name, &target, &old.name);
        }
        Relation::Sequence(s) => {
            let mut def = (*s).clone();
            def.schema.clone_from(&target);
            txn.catalog_mut().replace_sequence(&old, def);
        }
        Relation::Index { .. } => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", old.name)));
        }
    }
    Ok(tag(tag_name))
}

#[allow(dead_code)]
fn unused(_: Scope) {}

/// `v` of a foreign key's column of type `from`, on either side, as the key compares it (`funcs::foreign_key_type`).
/// None equals no key: NULL, and a date past the last timestamp, which compares without an error.
fn foreign_key_part(v: &Value, from: &Type, to: &Type) -> SqlResult<Option<GroupKey>> {
    let v = match v {
        Value::Null => return Ok(None),
        // The padding of a `char(n)` does not count, nor do spaces at the end of a text that is compared as one.
        v if from.base() == Type::Bpchar || *to == Type::Bpchar => crate::cast::bpchar_trim(v.clone()),
        v => v.clone(),
    };
    if from.base() == *to {
        return Ok(Some(v.group_key()));
    }
    let date = matches!(v, Value::Date(_));
    match crate::cast::cast_operand(v, to, -1, true) {
        Ok(v) => Ok(Some(v.group_key())),
        Err(_) if date => Ok(None),
        Err(e) => Err(e),
    }
}

/// The violation of the first row of `def` that references no parent row by the new foreign key `con`.
/// It reads the newest rows at every isolation level, as PostgreSQL does.
pub(crate) fn fk_orphan(txn: &Txn, def: &TableDef, con: &pgmem_catalog::Constraint) -> SqlResult<Option<SqlError>> {
    let ConstraintKind::ForeignKey { columns, ref_table, ref_columns, .. } = &con.kind else { return Ok(None) };
    let parent = if *ref_table == def.qualified() {
        Arc::new(def.clone())
    } else {
        txn.catalog().table_q(ref_table).cloned().ok_or_else(|| SqlError::undefined_table(&ref_table.name))?
    };
    let ref_table = &ref_table.name;
    // The child, the parent, and the partitions that hold the parent's rows.
    let mut tables = vec![Arc::new(def.clone()), Arc::clone(&parent)];
    if txn.catalog().is_partitioned(parent.oid) {
        tables.extend(txn.catalog().partition_leaves(parent.oid));
    }
    let oids: Vec<u32> = tables.iter().map(|t| t.oid).collect();
    let scanned = if txn.isolation() == pgmem_storage::Isolation::ReadCommitted {
        oids.iter().map(|t| txn.scan_current(*t)).collect()
    } else {
        txn.scan_to_check(&oids)
    };
    let mut scanned = tables.iter().zip(scanned).map(|(t, rows)| (t, padded(rows, t)));
    let children = scanned.next().map(|(_, rows)| rows).unwrap_or_default();
    if !txn.catalog().is_partitioned(def.oid) {
        let keys = children.iter().filter(|(_, r)| columns.iter().all(|c| !r[*c].is_null())).count();
        txn.count_seq_scan(def.oid, children.len());
        count_lookups(txn, &parent, ref_columns, keys, keys);
    }
    let types = columns.iter().zip(ref_columns).map(|(c, rc)| {
        let (fk, pk) = (&def.columns[*c], &parent.columns[*rc]);
        // Between two columns of one table, only one of which got a new type.
        crate::funcs::foreign_key_type(&fk.ty, &pk.ty).ok_or_else(|| bind::ddl::incompatible_keys(&con.name, fk, pk))
    });
    let types: Vec<Type> = types.collect::<SqlResult<_>>()?;
    let key_of = |row: &[Value], table: &TableDef, slots: &[usize]| -> SqlResult<Option<Vec<GroupKey>>> {
        slots.iter().zip(&types).map(|(c, ty)| foreign_key_part(&row[*c], &table.columns[*c].ty, ty)).collect()
    };
    let mut parents = std::collections::HashSet::new();
    for (t, rows) in scanned {
        for (_, row) in rows {
            let row = if t.oid == parent.oid { row } else { crate::partition::remap(&row, t, &parent) };
            parents.extend(key_of(&row, &parent, ref_columns)?);
        }
    }
    for (_, row) in children {
        let key: Vec<Value> = columns.iter().map(|c| row[*c].clone()).collect();
        if key.iter().any(Value::is_null) {
            continue;
        }
        if key_of(&row, def, columns)?.is_none_or(|k| !parents.contains(&k)) {
            let names: Vec<&str> = columns.iter().map(|c| def.columns[*c].name.as_str()).collect();
            let detail = if crate::detail_privileges::key_visible(def.oid, columns.iter().map(|c| Some(*c))) {
                format!(
                    "Key ({})=({}) is not present in table \"{ref_table}\".",
                    names.join(", "),
                    key.iter().map(display).collect::<Vec<_>>().join(", ")
                )
            } else {
                format!("Key is not present in table \"{ref_table}\".")
            };
            let e = SqlError::new(
                code::FOREIGN_KEY_VIOLATION,
                format!("insert or update on table \"{}\" violates foreign key constraint \"{}\"", def.name, con.name),
            );
            return Ok(Some(e.with_detail(detail)));
        }
    }
    Ok(None)
}
