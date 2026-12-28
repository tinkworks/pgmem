//! DDL execution against the transaction's catalog.

use crate::bind::ddl::{AlterOutcome, CreateTablePlan, Validation};
use crate::bind::{self, Binder, Ctx, Level, Scope};
use crate::cast::cast_value_ctx;
use crate::eval::{EvalCtx, StatementState, eval, eval_pred};
use crate::row_checks::RowChecks;
use crate::rowtype_deps::FieldChange;
use crate::session::{Notice, QueryResult, SessionEnv};
use pgmem_catalog::{Catalog, ColumnDef, ConstraintKind, QualName, Relation, TableDef};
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
                None => crate::catalog_views::builtin_cast_oid(s.oid(), t.oid())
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
            let Some(CreateTablePlan { mut table, sequences, comments, statistics, inherit }) =
                bind::bind_create_table(binder, ct, state, true)?
            else {
                let name = ct.name.base();
                return Ok(notice("CREATE TABLE", code::DUPLICATE_TABLE, format!("relation \"{name}\" already exists, skipping")));
            };
            let cat = txn.catalog_mut();
            for mut seq in sequences {
                seq.oid = cat.alloc_oid();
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
            txn.created_table(oid);
            Ok(QueryResult { tag: "CREATE TABLE".into(), ..Default::default() })
        }
        Statement::CreateView(cv) if cv.materialized => crate::ddl_views::create_matview(cv, txn, binder, env, state),
        Statement::CreateView(cv) => crate::ddl_views::create_view(cv, txn, binder, env),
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
    if crate::ddl_sequences::alter_identity(txn, &table, action, recurse, state)? {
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
    match bind::bind_alter_table(&b, &table, action, state)? {
        AlterOutcome::Nothing => {
            // Skipped here, but PostgreSQL still visits the partitions.
            if matches!(action, ir::AlterTableAction::DropExpression { .. }) {
                alter_partitions(txn, &table, table.oid, action, recurse, env, state)?;
            }
            Ok(current.clone())
        }
        AlterOutcome::Replace { def, rename_from, sequences, validate } => {
            if retype {
                crate::rowtype_deps::check_alter(txn.catalog(), &table, action)?;
                column_view_dependencies(txn, &table, action)?;
            }
            let mut def = *def;
            assign_oids(txn.catalog_mut(), &mut def);
            let mut renamed_seqs = Vec::new();
            for mut seq in sequences {
                seq.oid = txn.catalog_mut().alloc_oid();
                renamed_seqs.push(seq);
            }
            for seq in renamed_seqs {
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
            let checks = queue_checks(txn, &table, &def, validate, &snapshot, env, state)?;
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
                        None => Ok(()),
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

/// The rows of `def` a new constraint, index or partition bound must hold for ([`Txn::scan_to_check`]).
pub(crate) fn rows_to_check(txn: &Txn, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    txn.scan_to_check(&[def.oid]).into_iter().flat_map(|rows| padded(rows, def)).collect()
}

fn padded(mut rows: Vec<(u64, Vec<Value>)>, def: &TableDef) -> Vec<(u64, Vec<Value>)> {
    rows.iter_mut().for_each(|(_, r)| crate::dml::pad(r, def));
    rows
}

/// `CREATE UNIQUE INDEX` / `ADD PRIMARY KEY` over existing rows.
pub(crate) fn validate_unique(txn: &Txn, def: &TableDef, index: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    scan_index_keys(txn, def, index, true, env, state)
}

/// What building `CREATE INDEX` does to the existing rows: computes every key, so an error in an
/// expression or predicate fails the statement, and a unique index fails on duplicates.
pub(crate) fn validate_index_build(txn: &Txn, def: &TableDef, index: &str, env: &SessionEnv, state: &StatementState) -> SqlResult<()> {
    let Some(idx) = def.indexes.iter().find(|i| i.name == index) else { return Ok(()) };
    if !idx.unique && idx.exprs.is_empty() && idx.predicate.is_none() {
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
        if enforce_unique && !seen.insert(key) {
            let cols: Vec<String> =
                if u.exprs.is_empty() { u.columns.iter().map(|c| def.columns[*c].name.clone()).collect() } else { vec!["expr".into()] };
            let keys: Vec<Option<usize>> = if u.exprs.is_empty() { u.columns.iter().map(|c| Some(*c)).collect() } else { vec![None] };
            let detail = crate::detail_privileges::key_visible(def.oid, keys)
                .then(|| format!("Key ({})=({}) is duplicated.", cols.join(", "), vals.iter().map(display).collect::<Vec<_>>().join(", ")));
            let e = SqlError::new(code::UNIQUE_VIOLATION, format!("could not create unique index \"{index}\""));
            return Err(crate::dml::with_detail(e, detail));
        }
    }
    Ok(())
}

/// Whether PostgreSQL rewrites the table for a converted or added column (`slot` of `old`, now
/// `column`): not for a stable default, a virtual column, or a longer or unlimited string type.
fn rewrites_table(catalog: &Catalog, old: &TableDef, column: &ColumnDef, slot: usize, using: bool) -> bool {
    if column.generated.is_some() {
        return column.generated_kind == ir::GeneratedKind::Stored;
    }
    let Some(before) = old.columns.get(slot) else {
        return column.default.as_ref().is_some_and(|d| bind::ddl::expr_is_volatile(catalog, d));
    };
    let string = |t: &Type| matches!(t, Type::Text | Type::Varchar);
    let relabels = before.ty == column.ty || (string(&before.ty) && string(&column.ty));
    let widens = column.typmod == -1
        || column.typmod == before.typmod
        || (before.ty == Type::Varchar && column.ty == Type::Varchar && before.typmod != -1 && before.typmod < column.typmod);
    using || !relabels || !widens
}

/// Converts the column an action rewrites and queues its checks on existing rows. Outside ALTER
/// TABLE (a new partition's constraints) there is no queue: they are returned, to run at once.
fn queue_checks(
    txn: &mut Txn,
    old: &TableDef,
    def: &TableDef,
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
            checks.constraint(def, &con.name)?;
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
    def: &TableDef,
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
        Validation::Constraint(name) => checks.constraint(def, &name),
        Validation::ConvertColumn { slot, using } => {
            let column = def.columns[slot].clone();
            // Compute new values with an immutable view, then rewrite.
            let mut catalog = snapshot.clone();
            catalog.replace_table(&old.qualified(), old.clone());
            let b = Binder::new(&catalog, &[]);
            let new_slot = slot >= old.columns.len();
            if column.not_null && column.not_null_validated {
                checks.not_null(def.oid, slot);
            }
            let rewrites = rewrites_table(snapshot, old, &column, slot, using.is_some());
            if rewrites {
                checks.rewritten(def.oid);
            }
            let (using_expr, default_expr, generated_expr) = {
                let level = Level::new(bind::dml::physical_scope(old, &old.name));
                let ctx = Ctx::new(&level);
                let u = using.as_ref().map(|u| b.bind_expr(u, &ctx)).transpose()?;
                let rules_def = Arc::new(def.clone());
                let mut cat2 = snapshot.clone();
                cat2.replace_table(&def.qualified(), def.clone());
                let b2 = Binder::new(&cat2, &[]);
                let rules = b2.bind_row_rules(&rules_def)?;
                (u, rules.defaults[slot].clone(), rules.generated[slot].clone())
            };
            let rows = padded_rows(txn, old);
            let mut new_values = Vec::with_capacity(rows.len());
            // Converting into a domain checks its constraints on every value.
            let domain_check = if column.ty.is_domain() {
                Some(bind::coerce_assignment(&b, crate::plan::Expr::Col(0), &column.ty.base(), &column.ty, column.typmod, &column.name)?)
            } else {
                None
            };
            {
                let ctx = EvalCtx::new(txn, &[], env, state);
                if let Some((e, _)) = &using_expr {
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
                            Some((e, _)) => eval(e, row, &ctx)?,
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
            // The value of a new column is nowhere else.
            if rewrites || new_slot {
                txn.rewrite(old.oid, convert);
            } else {
                txn.relabel(old.oid, convert);
            }
            Ok(())
        }
    }
}

pub(crate) fn rename_in_expr(e: &mut ir::Expr, table: &str, old: &str, new: &str) {
    if let ir::Expr::Column(parts) = e {
        let n = parts.len();
        if parts[n - 1] == old && (n == 1 || parts[n - 2] == table) {
            parts[n - 1] = new.to_owned();
        }
        return;
    }
    // Walk children via Debug-free structural recursion.
    match e {
        ir::Expr::Unary { expr, .. }
        | ir::Expr::Not(expr)
        | ir::Expr::IsNull { expr, .. }
        | ir::Expr::IsBool { expr, .. }
        | ir::Expr::Cast { expr, .. }
        | ir::Expr::Collate { expr, .. } => rename_in_expr(expr, table, old, new),
        ir::Expr::Binary { left, right, .. }
        | ir::Expr::And(left, right)
        | ir::Expr::Or(left, right)
        | ir::Expr::IsDistinctFrom { left, right, .. } => {
            rename_in_expr(left, table, old, new);
            rename_in_expr(right, table, old, new);
        }
        ir::Expr::Between { expr, low, high, .. } => {
            rename_in_expr(expr, table, old, new);
            rename_in_expr(low, table, old, new);
            rename_in_expr(high, table, old, new);
        }
        ir::Expr::InList { expr, list, .. } => {
            rename_in_expr(expr, table, old, new);
            list.iter_mut().for_each(|x| rename_in_expr(x, table, old, new));
        }
        ir::Expr::Like { expr, pattern, .. } | ir::Expr::SimilarTo { expr, pattern, .. } => {
            rename_in_expr(expr, table, old, new);
            rename_in_expr(pattern, table, old, new);
        }
        ir::Expr::Case { operand, whens, else_result } => {
            if let Some(o) = operand {
                rename_in_expr(o, table, old, new);
            }
            for (w, t) in whens {
                rename_in_expr(w, table, old, new);
                rename_in_expr(t, table, old, new);
            }
            if let Some(x) = else_result {
                rename_in_expr(x, table, old, new);
            }
        }
        ir::Expr::Function(f) => f.args.iter_mut().for_each(|x| rename_in_expr(x, table, old, new)),
        ir::Expr::Array(items) | ir::Expr::Row(items) => items.iter_mut().for_each(|x| rename_in_expr(x, table, old, new)),
        ir::Expr::AnyAll { left, right, .. } => {
            rename_in_expr(left, table, old, new);
            if let ir::AnyAllRight::Array(a) = right {
                rename_in_expr(a, table, old, new);
            }
        }
        _ => {}
    }
}

/// Keeps stored expressions pointing at a renamed column (Postgres stores attnums), and moves
/// sequences owned by the column to its new name.
fn rename_column_refs(def: &mut TableDef, cat: &mut Catalog, old: &str, new: &str) {
    let table = def.name.clone();
    for c in &mut def.columns {
        if let Some(d) = &mut c.default {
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

pub(crate) fn dependents_error(what: &str, name: &str, detail: String) -> SqlError {
    SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, format!("cannot drop {what} {name} because other objects depend on it"))
        .with_detail(detail)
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
    // Tables and views dropped by this statement: they and their columns are no dependents of
    // the others.
    let named: Vec<QualName> = d
        .names
        .iter()
        .filter_map(|n| match txn.catalog().lookup_relation(n) {
            Ok(Some(Relation::Table(x))) => Some(x.qualified()),
            Ok(Some(Relation::View(x))) => Some(QualName::new(&x.schema, &x.name)),
            _ => None,
        })
        .collect();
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
            (ObjectType::MaterializedView, Some(Relation::Table(t))) if t.matview.is_some() => {
                drop_users(txn, t.oid, "materialized view", &t.qualified(), &named, d.cascade, env, state, &mut notices)?;
                txn.catalog_mut().drop_table(&t.qualified());
            }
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
            (ObjectType::Table, Some(Relation::Table(t))) => drop_table(txn, &t, &named, d.cascade, env, state, &mut notices)?,
            (ObjectType::Table, Some(other)) => {
                return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a table")).with_hint(format!(
                    "Use DROP {} to remove a {}.",
                    other.kind_name().to_uppercase(),
                    other.kind_name()
                )));
            }
            (ObjectType::View, Some(Relation::View(v))) => {
                let name = QualName::new(&v.schema, &v.name);
                drop_users(txn, v.oid, "view", &name, &named, d.cascade, env, state, &mut notices)?;
                txn.catalog_mut().drop_view(&name);
            }
            (ObjectType::View, Some(_)) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{base}\" is not a view"))),
            (ObjectType::Sequence, Some(Relation::Sequence(s))) => {
                let defaults = crate::deps::defaults_using_sequence(txn.catalog(), s.oid);
                let users = crate::readers::user_lines(txn.catalog(), s.oid, &named);
                if !defaults.is_empty() || !users.is_empty() {
                    let describe = |(t, slot): &(QualName, usize), cat: &Catalog| {
                        let col = cat.table_q(t).map(|d| d.columns[*slot].name.clone()).unwrap_or_default();
                        format!("default value for column {col} of table {}", display_name(cat, t))
                    };
                    if !d.cascade {
                        let mut lines: Vec<String> =
                            defaults.iter().map(|x| format!("{} depends on sequence {base}", describe(x, txn.catalog()))).collect();
                        lines.extend(users);
                        return Err(dependents_error("sequence", &base, lines.join("\n")));
                    }
                    let mut dropped = Vec::new();
                    for x in &defaults {
                        dropped.push(describe(x, txn.catalog()));
                        if let Some(t) = txn.catalog().table_q(&x.0).cloned() {
                            let mut def = (*t).clone();
                            def.columns[x.1].default = None;
                            txn.catalog_mut().replace_table(&x.0, def);
                        }
                    }
                    crate::readers::drop_users(txn, s.oid, &named, &mut dropped, env, state)?;
                    notices.push(cascade_notice(&dropped));
                }
                txn.catalog_mut().drop_sequence(&QualName::new(&s.schema, &s.name));
            }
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
    Ok(QueryResult { tag: format!("DROP {kind}"), notices, ..Default::default() })
}

/// DROP TABLE of one table: refused while other objects depend on it (its row type's users,
/// inheritance children not dropped too, views, foreign keys), else those go with CASCADE.
fn drop_table(
    txn: &mut Txn,
    t: &Arc<TableDef>,
    named: &[QualName],
    cascade: bool,
    env: &SessionEnv,
    state: &StatementState,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    let shown = display_name(txn.catalog(), &t.qualified());
    let referencing = referencing_fks(txn.catalog(), t);
    let mut lines = crate::readers::user_lines(txn.catalog(), t.oid, named);
    if !cascade && (!lines.is_empty() || !referencing.is_empty()) {
        for (child, con) in &referencing {
            lines.push(format!("constraint {con} on table {} depends on table {shown}", display_name(txn.catalog(), child)));
        }
        return Err(still_used("table", &shown, &lines, named));
    }
    let mut members = Vec::new();
    crate::readers::drop_users(txn, t.oid, named, &mut members, env, state)?;
    for (child, con) in &referencing {
        drop_fk(txn, child, con);
        members.push(format!("constraint {con} on table {}", display_name(txn.catalog(), child)));
    }
    if !members.is_empty() {
        notices.push(cascade_notice(&members));
    }
    // A partitioned table's partitions go with it.
    for p in txn.catalog().partition_descendants(t.oid).into_iter().rev() {
        txn.catalog_mut().drop_table(&p.qualified());
    }
    txn.catalog_mut().drop_table(&t.qualified());
    Ok(())
}

/// `DROP` refused because of the objects in `lines`: about the relation, or about all of them
/// when the statement drops several.
fn still_used(what: &str, name: &str, lines: &[String], named: &[QualName]) -> SqlError {
    if named.len() > 1 {
        return SqlError::new(code::DEPENDENT_OBJECTS_STILL_EXIST, "cannot drop desired object(s) because other objects depend on them")
            .with_detail(lines.join("\n"))
            .with_hint("Use DROP ... CASCADE to drop the dependent objects too.");
    }
    dependents_error(what, name, lines.join("\n"))
}

/// What depends on the view or materialized view `oid` a `DROP` names, through its row type or
/// by reading it: the drop is refused, or they go with CASCADE.
#[allow(clippy::too_many_arguments)]
fn drop_users(
    txn: &mut Txn,
    oid: pgmem_catalog::Oid,
    what: &str,
    name: &QualName,
    named: &[QualName],
    cascade: bool,
    env: &SessionEnv,
    state: &StatementState,
    notices: &mut Vec<Notice>,
) -> SqlResult<()> {
    let shown = display_name(txn.catalog(), name);
    let lines = crate::readers::user_lines(txn.catalog(), oid, named);
    if lines.is_empty() {
        return Ok(());
    }
    if !cascade {
        return Err(still_used(what, &shown, &lines, named));
    }
    let mut members = Vec::new();
    crate::readers::drop_users(txn, oid, named, &mut members, env, state)?;
    notices.push(cascade_notice(&members));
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
        txn.truncate(def.oid);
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
    if crate::reg::relation_visible(cat, &q.schema, &q.name) { q.name.clone() } else { q.to_string() }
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

pub(crate) fn create_schema(cs: &ir::CreateSchema, txn: &mut Txn, user: &str) -> SqlResult<QueryResult> {
    let name = match (&cs.name, &cs.authorization) {
        (Some(n), _) => n.clone(),
        (None, Some(a)) => a.clone(),
        (None, None) => return Err(SqlError::syntax("syntax error at or near \"SCHEMA\"")),
    };
    if name.starts_with("pg_") {
        return Err(SqlError::new(code::RESERVED_NAME, format!("unacceptable schema name \"{name}\""))
            .with_detail("The prefix \"pg_\" is reserved for system schemas."));
    }
    if txn.catalog().schema_exists(&name) {
        if cs.if_not_exists {
            return Ok(notice("CREATE SCHEMA", code::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists, skipping")));
        }
        return Err(SqlError::new(code::DUPLICATE_SCHEMA, format!("schema \"{name}\" already exists")));
    }
    let cat = txn.catalog_mut();
    let oid = cat.alloc_oid();
    let owner = cs.authorization.clone().unwrap_or_else(|| user.to_owned());
    cat.create_schema(pgmem_catalog::SchemaDef { oid, name, owner })?;
    Ok(tag("CREATE SCHEMA"))
}

/// The objects in a schema, as `DROP SCHEMA ... CASCADE` reports them ("table app.items"), in
/// creation (OID) order. Postgres names procedures "function" here too.
fn schema_members(cat: &Catalog, schema: &str) -> Vec<(pgmem_catalog::Oid, String)> {
    let mut found: Vec<(pgmem_catalog::Oid, String)> = Vec::new();
    // Partitions are dropped with their parent, so they are not listed.
    for t in cat.tables().filter(|t| t.schema == schema && cat.partition_of(t.oid).is_none()) {
        let kind = if t.matview.is_some() { "materialized view" } else { "table" };
        found.push((t.oid, format!("{kind} {}", display_name(cat, &t.qualified()))));
    }
    for v in cat.views().filter(|v| v.schema == schema) {
        found.push((v.oid, format!("view {}", display_name(cat, &QualName::new(schema, &v.name)))));
    }
    for s in cat.sequences().filter(|s| s.schema == schema && s.owned_by.is_none()) {
        found.push((s.oid, format!("sequence {}", display_name(cat, &QualName::new(schema, &s.name)))));
    }
    let on_path = cat.resolved_search_path().iter().any(|p| p == schema);
    let qual = |name: &str| if on_path { name.to_owned() } else { format!("{schema}.{name}") };
    // Postgres labels domains (and enums, composites) "type".
    for t in cat.types().filter(|t| t.schema == schema) {
        // A multirange type goes with its range type, which is what is listed.
        if let pgmem_catalog::TypeDefKind::Multirange { range, .. } = &t.kind {
            if cat.type_by_oid(*range).is_some_and(|r| r.schema != schema) {
                found.push((*range, format!("type {}", pgmem_types::Type::Range(*range).name())));
            }
            continue;
        }
        found.push((t.oid, format!("type {}", qual(&t.name))));
    }
    for f in cat.functions().filter(|f| f.schema == schema && cat.range_constructor(f.oid).is_none()) {
        let args = f.input_types().iter().map(pgmem_types::Type::name).collect::<Vec<_>>().join(",");
        found.push((f.oid, format!("function {}({args})", qual(&f.name))));
    }
    for e in cat.extensions().filter(|e| e.schema == schema) {
        found.push((e.oid, format!("extension {}", e.name)));
    }
    // Those of the schema's own tables go with the tables.
    let elsewhere = |st: &pgmem_catalog::StatisticsDef| cat.table_by_oid(st.table).is_none_or(|t| t.schema != schema);
    for st in cat.statistics().filter(|st| st.schema == schema && elsewhere(st)) {
        found.push((st.oid, format!("statistics object {}", qual(&st.name))));
    }
    for c in cat.collations().filter(|c| c.schema == schema) {
        found.push((c.oid, format!("collation {}", crate::collation::display(cat, c.oid).unwrap_or_default())));
    }
    // PostgreSQL reports dependents in creation (OID) order.
    found.sort_by_key(|(oid, _)| *oid);
    found
}

/// The relations, types, functions and statistics objects in `schema`, by name.
pub(crate) fn schema_names(cat: &Catalog, schema: &str) -> Vec<QualName> {
    let relations = cat.tables().map(|t| (&t.schema, &t.name)).chain(cat.views().map(|v| (&v.schema, &v.name)));
    let named = relations.chain(cat.types().map(|t| (&t.schema, &t.name)));
    let named = named.chain(cat.statistics().map(|s| (&s.schema, &s.name)));
    let functions = cat.functions().filter(|f| f.schema == schema).map(|f| crate::functions::dropped_name(f));
    named.filter(|(s, _)| *s == schema).map(|(s, n)| QualName::new(s, n)).chain(functions).collect()
}

/// The DETAIL lines for `DROP SCHEMA` without CASCADE: the objects in it, each with what
/// depends on it outside of `dropping`. What depends on several is with the last of them.
pub(crate) fn schema_lines(cat: &Catalog, env: &SessionEnv, schema: &str, dropping: &[QualName]) -> Vec<String> {
    let (groups, silent, _) = schema_users(cat, env, schema, dropping);
    let mut out = Vec::new();
    for (lines, users) in groups {
        out.extend(lines);
        out.extend(users.iter().filter(|u| !silent.contains(&(u.oid, u.sub))).map(crate::catalog_views::Dependent::line));
    }
    keep_last_lines(&mut out);
    out
}

/// What goes with a schema.
enum Member {
    /// An object in it, as `DROP SCHEMA ... CASCADE` reports it.
    Object(String),
    /// A definition elsewhere that names the schema in a constant, and what depends on that.
    Users(Vec<crate::catalog_views::Dependent>),
}

/// The members of `schema`, by age. What is in `dropping` does not count as a user.
fn members(
    cat: &Catalog,
    env: &SessionEnv,
    dependencies: &crate::catalog_views::Dependencies,
    schema: &str,
    dropping: &[QualName],
) -> Vec<(pgmem_catalog::Oid, Member)> {
    let mut out: Vec<_> = schema_members(cat, schema).into_iter().map(|(oid, label)| (oid, Member::Object(label))).collect();
    if let Some(def) = cat.schema(schema)
        && !crate::constant_users::ConstantUsers::of(cat, &[def.oid]).is_empty()
    {
        let is_part =
            |u: &crate::catalog_views::Dependent| container(cat, env, u).is_none_or(|c| c.schema == schema || dropping.contains(&c));
        out.extend(dependencies.naming_schema(def.oid, is_part).into_iter().map(|(oid, users)| (oid, Member::Users(users))));
    }
    out.sort_by_key(|(oid, _)| *oid);
    out
}

/// The lines for one object of a schema, and what else uses it (see [`outside_users`]).
type MemberUsers = (Vec<String>, Vec<crate::catalog_views::Dependent>);

/// For each object in `schema`, what depends on it outside of `dropping`; and which of these users
/// `DROP SCHEMA` does not report, as they go with another one. Last, the functions and collations that
/// have such users.
fn schema_users(
    cat: &Catalog,
    env: &SessionEnv,
    schema: &str,
    dropping: &[QualName],
) -> (Vec<MemberUsers>, Vec<(pgmem_catalog::Oid, i32)>, Vec<pgmem_catalog::Oid>) {
    let dependencies = crate::catalog_views::Dependencies::new(cat, env);
    let mut used = Vec::new();
    let mut seen = Vec::new();
    let mut groups = Vec::new();
    let members = members(cat, env, &dependencies, schema, dropping);
    // What the lines of the schema's types and of the row types of listed readers name, columns
    // included. (A column has its relation's OID, which stands for the relation in `seen`.)
    let mut listed = Vec::new();
    let objects = || members.iter().filter(|(_, m)| matches!(m, Member::Object(_)));
    for (oid, _) in objects().filter(|(oid, _)| cat.type_by_oid(*oid).is_some()) {
        crate::typeddl::listed_objects(cat, *oid, dropping, &mut listed);
    }
    for (oid, _) in objects() {
        crate::typeddl::with_extension(*oid, || {
            for ty in crate::extensions::types_of(cat, *oid) {
                crate::typeddl::listed_objects(cat, ty.oid(), dropping, &mut listed);
            }
        });
    }
    for (oid, member) in members.into_iter().rev() {
        let (lines, mut users) = match member {
            Member::Users(users) => (Vec::new(), users),
            Member::Object(member) => {
                let mut lines = vec![format!("{member} depends on schema {schema}")];
                let before = seen.len();
                lines.extend(crate::readers::more_user_lines(cat, oid, dropping, &mut seen));
                for reader in &seen[before..] {
                    crate::typeddl::listed_objects(cat, crate::catalog_views::rowtype_oid_of(*reader), dropping, &mut listed);
                }
                let users = outside_users(cat, env, &dependencies, schema, oid, dropping);
                if !users.is_empty() {
                    used.push(oid);
                }
                (lines, users)
            }
        };
        users.retain(|u| !listed.contains(&(u.oid, u.sub)) && (u.sub != 0 || !seen.contains(&u.oid)));
        seen.extend(users.iter().filter(|u| u.sub == 0).map(|u| u.oid));
        listed.extend(users.iter().map(|u| (u.oid, u.sub)));
        groups.push((lines, users));
    }
    groups.reverse();
    // Only now is everything known that a user can go with.
    listed.extend(seen.into_iter().map(|oid| (oid, 0)));
    let silent = crate::catalog_views::silent_users(cat, env, groups.iter().flat_map(|(_, users)| users), &listed);
    (groups, silent, used)
}

/// Leaves one DETAIL line (`view v depends on type t`) of each object, the last one.
pub(crate) fn keep_last_lines(lines: &mut Vec<String>) {
    let object = |line: &str| line.split_once(" depends on ").map_or(line, |(object, _)| object).to_owned();
    let mut seen = std::collections::BTreeSet::new();
    let mut kept: Vec<String> = std::mem::take(lines).into_iter().rev().filter(|l| seen.insert(object(l))).collect();
    kept.reverse();
    *lines = kept;
}

/// Drops the objects in `schema` and what depends on them; returns what the notice lists, in the
/// order of [`schema_lines`].
pub(crate) fn drop_schema_cascade(
    txn: &mut Txn,
    schema: &str,
    dropping: &[QualName],
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<Vec<String>> {
    let mut groups = Vec::new();
    let (_, silent, used) = schema_users(txn.catalog(), env, schema, dropping);
    let all = {
        let cat = txn.catalog();
        members(cat, env, &crate::catalog_views::Dependencies::new(cat, env), schema, dropping)
    };
    for (oid, member) in all.into_iter().rev() {
        let mut dropped = match member {
            Member::Object(member) => vec![member],
            Member::Users(mut users) => {
                // Without those that went with a newer one.
                let named: Vec<_> = txn.catalog().schema(schema).map(|s| s.oid).into_iter().collect();
                let left = crate::catalog_views::dependents_of(txn.catalog(), env, crate::catalog_views::NAMESPACE_CLASS_OID, &named);
                users.retain(|u| left.iter().any(|l| (l.class, l.oid, l.sub) == (u.class, u.oid, u.sub)));
                groups.push(users.iter().filter(|u| !silent.contains(&(u.oid, u.sub))).map(|u| u.label.clone()).collect());
                crate::collation::drop_with_users(&[], &users, txn, env, state)?;
                continue;
            }
        };
        let extension = txn.catalog().extensions().find(|e| e.oid == oid).map(|e| e.name.clone());
        if let Some(name) = extension {
            dropped.extend(crate::extensions::drop_one(&name, true, dropping, txn, env, state)?);
            groups.push(dropped);
            continue;
        }
        crate::readers::drop_users(txn, oid, dropping, &mut dropped, env, state)?;
        if !used.contains(&oid) {
            groups.push(dropped);
            continue;
        }
        let cat = txn.catalog().clone();
        let users = outside_users(&cat, env, &crate::catalog_views::Dependencies::new(&cat, env), schema, oid, dropping);
        dropped.extend(users.iter().filter(|u| !silent.contains(&(u.oid, u.sub))).map(|u| u.label.clone()));
        crate::collation::drop_with_users(cat.collation_by_oid(oid).map(|_| oid).as_slice(), &users, txn, env, state)?;
        groups.push(dropped);
    }
    drop_schema_contents(txn, schema);
    Ok(groups.into_iter().rev().flatten().collect())
}

/// What outside `schema` and `dropping` uses its member `oid`, when that is a collation or a function.
fn outside_users(
    cat: &Catalog,
    env: &SessionEnv,
    dependencies: &crate::catalog_views::Dependencies,
    schema: &str,
    oid: pgmem_catalog::Oid,
    dropping: &[QualName],
) -> Vec<crate::catalog_views::Dependent> {
    use crate::catalog_views::{COLLATION_CLASS_OID, PROC_CLASS_OID};
    let class = if cat.collation_by_oid(oid).is_some() {
        COLLATION_CLASS_OID
    } else if cat.function_by_oid(oid).is_some() {
        PROC_CLASS_OID
    } else {
        return Vec::new();
    };
    let mut users = dependencies.of(class, &[oid]);
    users.retain(|u| container(cat, env, u).is_none_or(|c| c.schema != schema && !dropping.contains(&c)));
    users
}

/// What an object that can use a collation or function is dropped with: itself, or the table of a
/// constraint, policy, trigger or default, or the domain of a check.
pub(crate) fn container(cat: &Catalog, env: &SessionEnv, u: &crate::catalog_views::Dependent) -> Option<QualName> {
    use crate::catalog_views as views;
    let table = |oid| cat.table_by_oid(oid).map(|t| t.qualified());
    match u.class {
        views::CLASS_CLASS_OID => match cat.relation_by_oid(u.oid) {
            Some(Relation::Index { table, .. }) => Some(table),
            Some(r) => Some(QualName::new(r.schema(), r.name())),
            None => cat.composite_by_relid(u.oid).map(|t| QualName::new(&t.schema, &t.name)),
        },
        views::TYPE_CLASS_OID => cat.type_by_oid(u.oid).map(|t| QualName::new(&t.schema, &t.name)),
        views::ATTRDEF_CLASS_OID => views::default_column(cat, env, u.oid).map(|(t, _)| t),
        views::CONSTRAINT_CLASS_OID => {
            let on_table = cat.tables().find(|t| t.constraints.iter().any(|c| c.oid == u.oid)).map(|t| t.qualified());
            let checks = |t: &pgmem_catalog::TypeDef| matches!(&t.kind, pgmem_catalog::TypeDefKind::Domain { checks, .. } if checks.iter().any(|c| c.oid == u.oid));
            on_table.or_else(|| cat.types().find(|t| checks(t)).map(|t| QualName::new(&t.schema, &t.name)))
        }
        views::TRIGGER_CLASS_OID => {
            let on = cat.triggers().find(|t| t.oid == u.oid)?.table;
            cat.relation_by_oid(on).map(|r| QualName::new(r.schema(), r.name()))
        }
        crate::rls::POLICY_CLASS_OID => table(cat.policy_by_oid(u.oid)?.table),
        crate::statistics::STATISTIC_EXT_CLASS_OID => cat.statistics_by_oid(u.oid).map(|s| QualName::new(&s.schema, &s.name)),
        views::REWRITE_CLASS_OID => {
            let on = cat.rule_by_oid(u.oid)?.table;
            cat.relation_by_oid(on).map(|r| QualName::new(r.schema(), r.name()))
        }
        views::PROC_CLASS_OID => cat.function_by_oid(u.oid).map(|f| crate::functions::dropped_name(f)),
        _ => None,
    }
}

pub(crate) fn drop_schemas(d: &ir::Drop, txn: &mut Txn, env: &SessionEnv, state: &StatementState) -> SqlResult<QueryResult> {
    let mut notices = Vec::new();
    let dropping: Vec<QualName> = d.names.iter().flat_map(|n| schema_names(txn.catalog(), n.base())).collect();
    for name in &d.names {
        let schema = name.base().to_owned();
        if pgmem_catalog::is_system_schema(&schema) || schema == "pg_toast" {
            return Err(SqlError::new(
                code::DEPENDENT_OBJECTS_STILL_EXIST,
                format!("cannot drop schema {schema} because it is required by the database system"),
            ));
        }
        if txn.catalog().schema(&schema).is_none() {
            if d.if_exists {
                notices.push(Notice {
                    severity: "NOTICE",
                    code: "00000",
                    message: format!("schema \"{schema}\" does not exist, skipping"),
                });
                continue;
            }
            return Err(pgmem_catalog::undefined_schema(&schema));
        }
        if d.cascade {
            let dropped = drop_schema_cascade(txn, &schema, &dropping, env, state)?;
            if !dropped.is_empty() {
                notices.push(cascade_notice(&dropped));
            }
        } else {
            let lines = schema_lines(txn.catalog(), env, &schema, &dropping);
            if !lines.is_empty() {
                return Err(dependents_error("schema", &schema, lines.join("\n")));
            }
        }
        txn.catalog_mut().drop_schema(&schema);
    }
    Ok(QueryResult { tag: "DROP SCHEMA".into(), notices, ..Default::default() })
}

/// Postgres' "drop cascades to ..." notice: one line, or a count with the list as detail.
pub(crate) fn cascade_notice(members: &[String]) -> Notice {
    let message = if members.len() == 1 {
        format!("drop cascades to {}", members[0])
    } else {
        let lines: Vec<String> = members.iter().map(|m| format!("drop cascades to {m}")).collect();
        format!("drop cascades to {} other objects\n{}", members.len(), lines.join("\n"))
    };
    Notice { severity: "NOTICE", code: "00000", message }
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
    let stats: Vec<u32> = cat.statistics().filter(|s| s.schema == schema).map(|s| s.oid).collect();
    for oid in stats {
        cat.drop_statistics(oid);
    }
    for t in &tables {
        cat.drop_comments(t.oid);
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
        cat.drop_comments(oid);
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
    // Stored references (serial defaults) name the schema.
    let tables: Vec<TableDef> = cat.tables().filter(|t| t.schema == rename_to).map(|t| (**t).clone()).collect();
    for mut t in tables {
        for c in &mut t.columns {
            if let Some(ir::Expr::Function(f)) = &mut c.default
                && f.name.base() == "nextval"
                && let Some(ir::Expr::Literal(ir::Literal::String(s))) = f.args.first_mut()
                && let Ok(parts) = crate::reg::parse_qualified(s)
                && parts.len() == 2
                && parts[0] == name
            {
                *s = format!("{}.{}", crate::funcs::string::quote_ident(rename_to), crate::funcs::string::quote_ident(&parts[1]));
            }
        }
        let key = t.qualified();
        cat.replace_table(&key, t);
    }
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
                crate::body_moves::follow_relation(txn, &key, &target);
                retarget_nextval(&mut def, &key, &target);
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
            if s.owned_by.is_some() {
                return Err(SqlError::feature_not_supported("cannot move an owned sequence into another schema"));
            }
            let mut def = (*s).clone();
            def.schema.clone_from(&target);
            txn.catalog_mut().replace_sequence(&old, def);
        }
        Relation::Index { .. } => {
            return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a table", old.name)));
        }
    }
    crate::body_moves::follow_relation(txn, &old, &target);
    Ok(tag(tag_name))
}

/// Points `nextval('schema.seq')` defaults at a sequence's new schema.
fn retarget_nextval(def: &mut TableDef, seq: &QualName, schema: &str) {
    for c in &mut def.columns {
        if let Some(ir::Expr::Function(f)) = &mut c.default
            && f.name.base() == "nextval"
            && let Some(ir::Expr::Literal(ir::Literal::String(s))) = f.args.first_mut()
            && let Ok(parts) = crate::reg::parse_qualified(s)
            && parts.last() == Some(&seq.name)
            && (parts.len() == 1 || parts[0] == seq.schema)
        {
            *s = format!("{}.{}", crate::funcs::string::quote_ident(schema), crate::funcs::string::quote_ident(&seq.name));
        }
    }
}

#[allow(dead_code)]
fn unused(_: Scope) {}

/// The first row of `def` that references no parent row by foreign key `con`, with its error.
/// READ COMMITTED reads the latest committed state (a check deferred to commit may have waited
/// for another transaction), the stricter levels their snapshot, unless the foreign key is `new`:
/// PostgreSQL checks the newest rows then.
pub(crate) fn fk_orphan(txn: &Txn, def: &TableDef, con: &pgmem_catalog::Constraint, new: bool) -> SqlResult<Option<(u64, SqlError)>> {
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
    } else if new {
        txn.scan_to_check(&oids)
    } else {
        oids.iter().map(|t| txn.scan(*t)).collect()
    };
    let mut scanned = tables.iter().zip(scanned).map(|(t, rows)| (t, padded(rows, t)));
    let children = scanned.next().map(|(_, rows)| rows).unwrap_or_default();
    let parents: Vec<Vec<Value>> = scanned
        .flat_map(|(t, rows)| rows.into_iter().map(|(_, r)| if t.oid == parent.oid { r } else { crate::partition::remap(&r, t, &parent) }))
        .collect();
    for (id, row) in children {
        let key: Vec<Value> = columns.iter().map(|c| row[*c].clone()).collect();
        if key.iter().any(Value::is_null) {
            continue;
        }
        let found = parents
            .iter()
            .any(|p| ref_columns.iter().zip(&key).all(|(rc, k)| pgmem_types::compare_values(&p[*rc], k).is_ok_and(|o| o.is_eq())));
        if !found {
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
            return Ok(Some((id, e.with_detail(detail))));
        }
    }
    Ok(None)
}
