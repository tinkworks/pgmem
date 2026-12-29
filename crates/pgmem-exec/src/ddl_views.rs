//! CREATE [OR REPLACE] VIEW, materialized views (CREATE / REFRESH), ALTER VIEW RENAME.

use crate::bind::describe::Doubt;
use crate::bind::{self, Binder, Ctx, Level, Scope};
use crate::eval::{EvalCtx, StatementState};
use crate::run::run_query;
use crate::session::{QueryResult, SessionEnv};
use pgmem_catalog::{ColumnDef, MatView, QualName, Relation, TableDef};
use pgmem_ir as ir;
use pgmem_storage::Txn;
use pgmem_types::{SqlError, SqlResult, Value, code};
use std::collections::HashMap;

fn tag(t: &str) -> QueryResult {
    QueryResult { tag: t.to_owned(), ..Default::default() }
}

/// CREATE [OR REPLACE] VIEW. Replacing keeps the view's OID and may only add columns at the
/// end: the existing ones keep their names and types (42P16).
pub(crate) fn create_view(cv: &ir::CreateView, txn: &mut Txn, binder: &Binder, env: &SessionEnv) -> SqlResult<QueryResult> {
    let mut def = bind::bind_create_view(binder, cv)?;
    let top = Level::new(Scope::default());
    crate::ownership::check_column_types(binder.catalog, env, &binder.bind_query(&cv.query, &Ctx::new(&top))?.columns)?;
    let existing = txn.catalog().view(&def.schema, &def.name).cloned();
    match existing {
        Some(old) if cv.or_replace => {
            if def.columns.len() < old.columns.len() {
                return Err(SqlError::new(code::INVALID_TABLE_DEFINITION, "cannot drop columns from view"));
            }
            for (i, (old_name, old_type)) in old.columns.iter().zip(&old.column_types).enumerate() {
                if def.columns[i] != *old_name {
                    return Err(SqlError::new(
                        code::INVALID_TABLE_DEFINITION,
                        format!("cannot change name of view column \"{old_name}\" to \"{}\"", def.columns[i]),
                    )
                    .with_hint("Use ALTER VIEW ... RENAME COLUMN ... to change name of view column instead."));
                }
                if let Some(new_type) = def.column_types.get(i)
                    && new_type != old_type
                {
                    let name = |(ty, typmod): &(pgmem_types::Type, i32)| crate::deparse::format_type(ty, *typmod);
                    return Err(SqlError::new(
                        code::INVALID_TABLE_DEFINITION,
                        format!("cannot change data type of view column \"{old_name}\" from {} to {}", name(old_type), name(new_type)),
                    ));
                }
            }
            def.oid = old.oid;
            let row_type = crate::catalog_views::rowtype_oid_of(def.oid);
            let added = def.column_types.iter().skip(old.columns.len());
            if added.clone().any(|(ty, _)| crate::rowtype_deps::contains_rowtype(txn.catalog(), ty, row_type)) {
                return Err(crate::rowtype_deps::self_member(&def.name));
            }
            // Stored values of the view's row type get a NULL for each new column.
            for _ in added {
                crate::rowtype_deps::rewrite_stored(txn, row_type, crate::rowtype_deps::FieldChange::Append)?;
            }
        }
        _ => def.oid = txn.catalog_mut().alloc_oid(),
    }
    txn.catalog_mut().create_view(def, cv.or_replace)?;
    Ok(tag("CREATE VIEW"))
}

/// The columns a CREATE TABLE AS / materialized view gets from its query: named by `names`
/// first, then by the query, with the `types` that `stored_column_types` gives them. `planned` when PostgreSQL
/// takes the type modifiers from the plan.
fn query_columns(
    names: &[String],
    bound: &[crate::plan::OutCol],
    types: Vec<(pgmem_types::Type, i32)>,
    planned: bool,
) -> SqlResult<Vec<ColumnDef>> {
    if names.len() > bound.len() {
        return Err(SqlError::syntax("too many column names were specified"));
    }
    let mut columns: Vec<ColumnDef> = Vec::with_capacity(bound.len());
    for (i, (c, (ty, typmod))) in bound.iter().zip(types).enumerate() {
        let name = names.get(i).cloned().unwrap_or_else(|| c.name.clone());
        if columns.iter().any(|x| x.name == name) {
            return Err(SqlError::new(code::DUPLICATE_COLUMN, format!("column \"{name}\" specified more than once")));
        }
        let mut col = ColumnDef::new(name, ty);
        col.typmod = typmod;
        (col.typmod_unknown, col.planned_typmod) = match c.doubt {
            Doubt::Parser(found) if typmod < 0 => (true, found),
            Doubt::Planner(found) if typmod < 0 && planned => (true, found),
            _ => (false, None),
        };
        columns.push(col);
    }
    Ok(columns)
}

/// Leaves the constant NULLs out of each `COALESCE` that makes a column of `query`. PostgreSQL's planner
/// does, and `CREATE TABLE AS` with data takes the columns' type modifiers from the plan: `COALESCE(k, NULL)`
/// keeps the length of `k` there, but not in a view, a materialized view or `WITH NO DATA`.
fn drop_null_arguments(query: &mut ir::Query) {
    fn is_null(e: &ir::Expr) -> bool {
        match e {
            ir::Expr::Literal(ir::Literal::Null) => true,
            ir::Expr::Cast { expr, .. } => is_null(expr),
            _ => false,
        }
    }
    fn simplify(e: &mut ir::Expr) {
        match e {
            ir::Expr::Function(call) if matches!(call.name.0.as_slice(), [name] if name == "coalesce") => {
                if !call.args.iter().all(is_null) {
                    call.args.retain(|a| !is_null(a));
                }
                call.args.iter_mut().for_each(simplify);
            }
            ir::Expr::Case { whens, else_result, .. } => {
                whens.iter_mut().for_each(|(_, result)| simplify(result));
                if let Some(e) = else_result {
                    simplify(e);
                }
            }
            _ => {}
        }
    }
    if let ir::SetExpr::Select(select) = &mut query.body {
        for item in &mut select.projection {
            if let ir::SelectItem::Expr { expr, .. } = item {
                simplify(expr);
            }
        }
    }
}

/// Creates the table for a query result and fills it (`with_data`); returns the row count.
#[allow(clippy::too_many_arguments)]
fn create_from_query(
    name: &ir::ObjectName,
    names: &[String],
    query: &ir::Query,
    with_data: bool,
    matview: bool,
    unlogged: bool,
    (reloptions, toast_reloptions): (Vec<String>, Vec<String>),
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<usize> {
    let schema = binder.catalog.creation_schema(name)?;
    let base = name.base().to_owned();
    let top = Level::new(Scope::default());
    let bound = binder.bind_query(query, &binder.statement_ctx(&top))?;
    if matview && let Some(name) = binder.transition_read.borrow().as_ref() {
        return Err(SqlError::feature_not_supported(format!("transition table \"{name}\" cannot be referenced in a persistent object")));
    }
    let search_path = binder.catalog.resolved_search_path();
    let mut stored = query.clone();
    crate::fielddeps::expand_stars(binder.catalog, &mut stored);
    // A transition table hides a table of its name.
    crate::usertypes::store_relations_except(&mut stored, binder.catalog, crate::transition::is_visible);
    let from_plan = with_data && !matview;
    let types = if from_plan {
        let mut planned = stored.clone();
        drop_null_arguments(&mut planned);
        bind::stored_column_types(binder.catalog, &planned, &search_path, &bound.columns, &binder.transitions)
    } else {
        bind::stored_column_types(binder.catalog, &stored, &search_path, &bound.columns, &binder.transitions)
    };
    let columns = query_columns(names, &bound.columns, types, from_plan)?;
    crate::ownership::check_column_types(binder.catalog, env, &bound.columns)?;
    let rows = if with_data { run_query(bound.rel, &EvalCtx::new(txn, &[], env, state))? } else { Vec::new() };
    let oid = txn.catalog_mut().alloc_oid();
    let matview = if matview {
        let constants = crate::enum_labels::store_reg_constants(binder.catalog, &mut stored)?;
        Some(Box::new(MatView { query: stored, constants, search_path, populated: with_data }))
    } else {
        None
    };
    let has_toast_relation = columns.iter().any(crate::reloptions::column_needs_toast);
    let def = TableDef {
        oid,
        schema,
        name: base,
        columns,
        constraints: Vec::new(),
        indexes: Vec::new(),
        matview,
        of_type: None,
        unlogged,
        replident: 'd',
        reloptions,
        toast_reloptions: if has_toast_relation { toast_reloptions } else { Vec::new() },
        has_toast_relation,
    };
    txn.catalog_mut().create_table(def)?;
    txn.created_table(oid);
    let count = rows.len();
    for row in rows {
        txn.insert(oid, row);
    }
    Ok(count)
}

fn already_exists(binder: &Binder, name: &ir::ObjectName) -> SqlResult<Option<String>> {
    let schema = binder.catalog.creation_schema(name)?;
    let base = name.base();
    Ok(binder.catalog.relation(&schema, base).is_some().then(|| format!("relation \"{base}\" already exists")))
}

/// CREATE MATERIALIZED VIEW: a table holding the query's rows (none WITH NO DATA).
pub(crate) fn create_matview(
    cv: &ir::CreateView,
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    if let Some(msg) = already_exists(binder, &cv.name)? {
        return Err(SqlError::new(code::DUPLICATE_TABLE, msg));
    }
    let reloptions = crate::reloptions::heap(&cv.reloptions)?;
    let n = create_from_query(&cv.name, &cv.columns, &cv.query, cv.with_data, true, false, reloptions, txn, binder, env, state)?;
    Ok(tag(&if cv.with_data { format!("SELECT {n}") } else { "CREATE MATERIALIZED VIEW".to_owned() }))
}

/// CREATE TABLE ... AS query [WITH [NO] DATA] (and SELECT INTO).
pub(crate) fn create_table_as(
    ct: &ir::CreateTable,
    txn: &mut Txn,
    binder: &Binder,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let query = ct.as_query.as_deref().ok_or_else(|| SqlError::internal("CREATE TABLE AS without a query"))?;
    if let Some(msg) = already_exists(binder, &ct.name)? {
        if ct.if_not_exists {
            return Ok(QueryResult {
                tag: "CREATE TABLE AS".into(),
                notices: vec![crate::session::Notice {
                    severity: "NOTICE",
                    code: code::DUPLICATE_TABLE,
                    message: format!("{msg}, skipping"),
                }],
                ..Default::default()
            });
        }
        return Err(SqlError::new(code::DUPLICATE_TABLE, msg));
    }
    let with_data = ct.options.with_data;
    let reloptions = crate::reloptions::table(&ct.options.reloptions, false)?;
    let n = create_from_query(
        &ct.name,
        &ct.options.column_names,
        query,
        with_data,
        false,
        ct.options.unlogged,
        reloptions,
        txn,
        binder,
        env,
        state,
    )?;
    Ok(tag(&if with_data { format!("SELECT {n}") } else { "CREATE TABLE AS".to_owned() }))
}

/// What `REFRESH ... CONCURRENTLY` does (`refresh_by_match_merge`): deletes the rows that are not in `rows`
/// and inserts those that are new, so older snapshots keep the ones they see.
fn replace_different_rows(txn: &mut Txn, matview: pgmem_catalog::Oid, rows: Vec<Vec<Value>>) {
    let key = |row: &[Value]| row.iter().map(Value::group_key).collect::<Vec<_>>();
    let mut stored: HashMap<_, Vec<(u64, Vec<Value>)>> = HashMap::new();
    for (id, row) in txn.scan_latest(matview) {
        stored.entry(key(&row)).or_default().push((id, row));
    }
    let mut new = Vec::new();
    for row in rows {
        // Rows are equal as images: `1.0` and `1.00` differ, and so do `0` and `-0`, so the new one is stored. A NaN is equal to itself,
        // as in the image comparison PostgreSQL makes. `Value`'s `==` answers otherwise for floats (also inside an array or a record);
        // the debug text tells `0.0` from `-0.0` and is the same for every NaN.
        let image = format!("{row:?}");
        let same_row = |r: &Vec<Value>| format!("{r:?}") == image;
        let same = stored.get_mut(&key(&row)).and_then(|of| Some(of.swap_remove(of.iter().position(|(_, r)| same_row(r))?)));
        if same.is_none() {
            new.push(row);
        }
    }
    for (id, _) in stored.into_values().flatten() {
        txn.delete(matview, id);
    }
    for row in new {
        txn.insert(matview, row);
    }
}

/// REFRESH MATERIALIZED VIEW [CONCURRENTLY] name [WITH [NO] DATA].
pub(crate) fn refresh_matview(
    name: &ir::ObjectName,
    concurrently: bool,
    with_data: bool,
    txn: &mut Txn,
    env: &SessionEnv,
    state: &StatementState,
) -> SqlResult<QueryResult> {
    let def = match txn.catalog().find_relation(name)? {
        Some(Relation::Table(t)) if t.matview.is_some() => t,
        Some(_) => return Err(SqlError::new(code::WRONG_OBJECT_TYPE, format!("\"{}\" is not a materialized view", name.base()))),
        None => return Err(SqlError::undefined_table(&name.to_string())),
    };
    let mv = def.matview.clone().ok_or_else(|| SqlError::internal("not a materialized view"))?;
    if concurrently {
        if !mv.populated {
            return Err(SqlError::feature_not_supported("CONCURRENTLY cannot be used when the materialized view is not populated"));
        }
        if !def.indexes.iter().any(|i| i.unique && i.predicate.is_none()) {
            return Err(SqlError::new(
                code::OBJECT_NOT_IN_PREREQUISITE_STATE,
                format!("cannot refresh materialized view \"{}.{}\" concurrently", def.schema, def.name),
            )
            .with_hint("Create a unique index with no WHERE clause on one or more columns of the materialized view."));
        }
    }
    let rows = if with_data {
        let catalog = txn.catalog().clone();
        let binder = Binder::new(&catalog, &[]);
        // The query runs as the materialized view's owner, under the owner's policies.
        binder.set_rls(crate::rls::RlsUser::from_env(&catalog, env).as_owner_of(&catalog, def.oid));
        let top = Level::new(Scope::default());
        let bound = pgmem_types::context::with_search_path(&mv.search_path, || binder.bind_query(&mv.query, &Ctx::new(&top)))?;
        run_query(bound.rel, &EvalCtx::new(txn, &[], env, state))?
    } else {
        Vec::new()
    };
    if concurrently {
        replace_different_rows(txn, def.oid, rows);
    } else {
        txn.truncate(def.oid);
        for row in rows {
            txn.insert(def.oid, row);
        }
    }
    let mut new_def = (*def).clone();
    new_def.matview = Some(Box::new(MatView { populated: with_data, ..*mv }));
    txn.catalog_mut().replace_table(&def.qualified(), new_def);
    Ok(tag("REFRESH MATERIALIZED VIEW"))
}

/// ALTER [MATERIALIZED] VIEW name RENAME TO new_name.
pub(crate) fn rename_view(
    name: &ir::ObjectName,
    new_name: &str,
    materialized: bool,
    if_exists: bool,
    txn: &mut Txn,
) -> SqlResult<QueryResult> {
    let what = if materialized { "ALTER MATERIALIZED VIEW" } else { "ALTER VIEW" };
    let rel = txn.catalog().find_relation(name)?;
    match rel {
        None if if_exists => Ok(QueryResult {
            tag: what.into(),
            notices: vec![crate::session::Notice {
                severity: "NOTICE",
                code: "00000",
                message: format!("relation \"{}\" does not exist, skipping", name.base()),
            }],
            ..Default::default()
        }),
        None => Err(SqlError::undefined_table(&name.to_string())),
        Some(Relation::View(v)) if !materialized => {
            if txn.catalog().relation(&v.schema, new_name).is_some() {
                return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new_name}\" already exists")));
            }
            txn.catalog().ensure_type_name_free(&v.schema, new_name)?;
            let mut def = (*v).clone();
            def.name = new_name.to_owned();
            crate::rls::rename_relation(txn.catalog_mut(), def.oid, new_name);
            crate::rules::rename_relation(txn.catalog_mut(), def.oid, new_name);
            txn.catalog_mut().replace_view(&QualName::new(&v.schema, &v.name), def);
            crate::typeddl::rewrite_type_refs(txn, &v.schema, &v.name, &v.schema, new_name);
            Ok(tag(what))
        }
        Some(Relation::Table(t)) if materialized && t.matview.is_some() => {
            if txn.catalog().relation(&t.schema, new_name).is_some() {
                return Err(SqlError::new(code::DUPLICATE_TABLE, format!("relation \"{new_name}\" already exists")));
            }
            txn.catalog().ensure_type_name_free(&t.schema, new_name)?;
            let old = t.qualified();
            let mut def = (*t).clone();
            def.name = new_name.to_owned();
            crate::rls::rename_relation(txn.catalog_mut(), def.oid, new_name);
            crate::rules::rename_relation(txn.catalog_mut(), def.oid, new_name);
            txn.catalog_mut().replace_table(&old, def);
            crate::typeddl::rewrite_type_refs(txn, &old.schema, &old.name, &old.schema, new_name);
            Ok(tag(what))
        }
        Some(_) => Err(SqlError::new(
            code::WRONG_OBJECT_TYPE,
            format!("\"{}\" is not a {}", name.base(), if materialized { "materialized view" } else { "view" }),
        )),
    }
}
